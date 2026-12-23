// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a restore into a new service does when it fails after it started
//! provisioning: stop any helper still writing into the half-created
//! service, then remove everything it created under the new name and say
//! what was removed, or keep it (the run staying active) while a helper
//! could not be confirmed stopped.

use super::*;

/// Stop any restore helper still writing into the half-created new service
/// before it is removed. `Err` says why one could not be confirmed stopped.
pub(super) async fn fence_new_service_helpers(
    mgr: &Arc<ExternalServiceManager>,
    run_id: i32,
    new_name: &str,
    service_type: ServiceType,
) -> Result<(), temps_providers::externalsvc::restore_helper::RestoreFenceError> {
    use crate::services::restore_reconcile::RestoreHelperFence;

    let fence = crate::services::restore_reconcile::ManagerRestoreFence::new(mgr.clone());
    let fence_target = crate::services::restore_reconcile::FenceTarget {
        service_name: new_name.to_string(),
        service_type: service_type.to_string(),
        imported_container: None,
    };
    fence.fence(&fence_target).await.map(|_| ()).map_err(|e| {
        warn!(
            "Restore run {} stopping: could not stop restore helpers for '{}': {}",
            run_id, new_name, e
        );
        e
    })
}

/// A new-service restore failed after it started provisioning: remove
/// everything it created under the new name (its container, with its network
/// attachments, and its volume; it has no service record or DNS records yet,
/// those are written only once it succeeded), then report `error` with what
/// was removed. Safe because the run checked that it owns every name the
/// service derives (`ensure_new_service_name_unclaimed`).
pub(super) async fn fail_new_service(
    db: &DatabaseConnection,
    mgr: &Arc<ExternalServiceManager>,
    run_id: i32,
    new_name: &str,
    service_type: ServiceType,
    error: RestoreError,
) -> RestoreError {
    if keeps_new_service(&error) {
        return error;
    }
    let fenced = fence_new_service_helpers(mgr, run_id, new_name, service_type).await;
    let manager = crate::services::restore_cancel::ManagerServiceTeardown::new(mgr.clone());
    settle_failed_new_service(
        db,
        &manager,
        &manager,
        run_id,
        new_name,
        service_type,
        fenced,
        error,
    )
    .await
}

/// Whether a failed new-service restore must keep what it created: a helper
/// that could not be confirmed stopped may still write into the service, and
/// the run keeps holding it until it is.
fn keeps_new_service(error: &RestoreError) -> bool {
    matches!(
        error,
        RestoreError::StagedRestoreStillRunning { .. }
            | RestoreError::NewServiceHelpersNotStopped { .. }
    )
}

/// What a failed new-service restore does once it tried to stop its helpers
/// (`fenced`): removes what it created when they are stopped, and otherwise
/// keeps it, the run staying active, since a surviving helper could still
/// write into it or race another restore reusing the name.
#[allow(
    clippy::too_many_arguments,
    reason = "the removal's collaborators are injected so tests can fake them"
)]
async fn settle_failed_new_service<C: sea_orm::ConnectionTrait>(
    conn: &C,
    teardown: &dyn crate::services::restore_cancel::UnpersistedServiceTeardown,
    probe: &dyn crate::services::restore_cancel::NewServiceResourceProbe,
    run_id: i32,
    new_name: &str,
    service_type: ServiceType,
    fenced: Result<(), temps_providers::externalsvc::restore_helper::RestoreFenceError>,
    error: RestoreError,
) -> RestoreError {
    if let Err(source) = fenced {
        return RestoreError::NewServiceHelpersNotStopped {
            restore_run_id: run_id,
            service_name: new_name.to_string(),
            source,
            failure: Box::new(error),
        };
    }
    remove_failed_new_service(conn, teardown, probe, run_id, new_name, service_type, error).await
}

/// The removal half of [`fail_new_service`], once its helpers are fenced:
/// remove the new service's container and volume, confirm nothing is left
/// under its name, log what was removed and report `error` with it.
async fn remove_failed_new_service<C: sea_orm::ConnectionTrait>(
    conn: &C,
    teardown: &dyn crate::services::restore_cancel::UnpersistedServiceTeardown,
    probe: &dyn crate::services::restore_cancel::NewServiceResourceProbe,
    run_id: i32,
    new_name: &str,
    service_type: ServiceType,
    error: RestoreError,
) -> RestoreError {
    let cleanup = crate::services::restore_cancel::teardown_cancelled_new_service(
        conn,
        teardown,
        probe,
        new_name,
        service_type,
    )
    .await;
    match &cleanup {
        crate::services::restore_cancel::CancelCleanup::NewServiceRemoved { .. } => info!(
            run_id,
            service = new_name,
            "Failed restore removed what it created for the new service '{}': its container \
             (with its network attachments) and its volume",
            new_name
        ),
        crate::services::restore_cancel::CancelCleanup::NewServiceLeftBehind { reason, .. } => {
            warn!(
                run_id,
                service = new_name,
                "Failed restore could not remove what it created for the new service '{}': {}",
                new_name,
                reason
            )
        }
        crate::services::restore_cancel::CancelCleanup::TargetUntouched => {}
    }
    failed_new_service_error(error, new_name, &cleanup)
}

/// `error`, with what the failed restore removed for the new service.
fn failed_new_service_error(
    error: RestoreError,
    new_name: &str,
    cleanup: &crate::services::restore_cancel::CancelCleanup,
) -> RestoreError {
    let note = crate::services::restore_cancel::cleanup_note(false, cleanup);
    let reason = match error {
        RestoreError::ExternalService { reason } => reason,
        RestoreError::Internal { reason } => reason,
        other => other.to_string(),
    };
    RestoreError::ExternalService {
        reason: format!("{reason}. The new service '{new_name}' was not registered. {note}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};

    /// Removes a failed restore's service and reports what Docker still
    /// holds under its name afterwards.
    struct FakeNewServiceTeardown {
        removed: std::sync::Mutex<Vec<String>>,
        removal: Result<(), String>,
        left_after_removal: Vec<String>,
    }

    impl FakeNewServiceTeardown {
        fn new(removal: Result<(), String>, left_after_removal: Vec<String>) -> Self {
            Self {
                removed: std::sync::Mutex::new(Vec::new()),
                removal,
                left_after_removal,
            }
        }

        fn removed(&self) -> Vec<String> {
            self.removed
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        }
    }

    #[async_trait::async_trait]
    impl crate::services::restore_cancel::UnpersistedServiceTeardown for FakeNewServiceTeardown {
        async fn remove(&self, name: &str, _service_type: ServiceType) -> Result<(), String> {
            self.removed
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(name.to_string());
            self.removal.clone()
        }
    }

    #[async_trait::async_trait]
    impl crate::services::restore_cancel::NewServiceResourceProbe for FakeNewServiceTeardown {
        async fn existing(
            &self,
            _name: &str,
            _service_type: ServiceType,
        ) -> Result<Vec<String>, String> {
            Ok(self.left_after_removal.clone())
        }
    }

    fn no_registered_service() -> DatabaseConnection {
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::external_services::Model>::new()])
            .into_connection()
    }

    /// Reported: a new-service restore that failed left its container
    /// running and its volume behind. It removes them, and says so.
    #[tokio::test]
    async fn a_failed_new_service_restore_removes_what_it_created() {
        let db = no_registered_service();
        let teardown = FakeNewServiceTeardown::new(Ok(()), Vec::new());

        let error = remove_failed_new_service(
            &db,
            &teardown,
            &teardown,
            11,
            "orders-copy",
            ServiceType::Postgres,
            RestoreError::ExternalService {
                reason: "the backup's store is unreachable from the restore's container"
                    .to_string(),
            },
        )
        .await;

        assert_eq!(teardown.removed(), vec!["orders-copy".to_string()]);
        let message = error.to_string();
        assert!(
            message.contains("the backup's store is unreachable"),
            "the cause is kept: {message}"
        );
        assert!(
            message.contains("'orders-copy' was not registered"),
            "{message}"
        );
        assert!(
            message.contains("was removed; nothing was left behind"),
            "{message}"
        );
    }

    /// A helper that could not be stopped may still write into the new
    /// service: nothing is removed, and the failure keeps the run active,
    /// saying both what failed and why the service was kept.
    #[tokio::test]
    async fn a_failed_new_service_restore_whose_helper_survives_keeps_the_service() {
        let teardown = FakeNewServiceTeardown::new(Ok(()), Vec::new());

        let error = settle_failed_new_service(
            &no_registered_service(),
            &teardown,
            &teardown,
            11,
            "orders-copy",
            ServiceType::Postgres,
            Err(fence_failure("docker unreachable")),
            RestoreError::Internal {
                reason: "backup-fetch exited with status 1".to_string(),
            },
        )
        .await;

        assert!(teardown.removed().is_empty(), "nothing is removed");
        assert!(keeps_new_service(&error), "{error:?}");
        let source = std::error::Error::source(&error).map(ToString::to_string);
        assert!(
            source.is_some_and(|source| source.contains("docker unreachable")),
            "the fence failure is kept as the source: {error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("backup-fetch exited"), "{message}");
        assert!(message.contains("docker unreachable"), "{message}");
        assert!(message.contains("'orders-copy'"), "{message}");
        assert!(message.contains("the run stays active"), "{message}");
    }

    /// Helpers stopped: the failure removes what it created, as before.
    #[tokio::test]
    async fn a_failed_new_service_restore_with_its_helpers_stopped_removes_the_service() {
        let db = no_registered_service();
        let teardown = FakeNewServiceTeardown::new(Ok(()), Vec::new());

        let error = settle_failed_new_service(
            &db,
            &teardown,
            &teardown,
            11,
            "orders-copy",
            ServiceType::Postgres,
            Ok(()),
            RestoreError::Internal {
                reason: "backup-fetch exited with status 1".to_string(),
            },
        )
        .await;

        assert_eq!(teardown.removed(), vec!["orders-copy".to_string()]);
        assert!(!keeps_new_service(&error), "{error:?}");
    }

    /// A removal Docker refuses, or one that leaves something behind, is
    /// reported with what to remove by hand, never as a clean failure.
    #[tokio::test]
    async fn a_failed_new_service_restore_reports_what_it_could_not_remove() {
        let refused = FakeNewServiceTeardown::new(Err("daemon unreachable".into()), Vec::new());
        let error = remove_failed_new_service(
            &no_registered_service(),
            &refused,
            &refused,
            11,
            "orders-copy",
            ServiceType::Postgres,
            RestoreError::Internal {
                reason: "backup-fetch exited with status 1".to_string(),
            },
        )
        .await;
        let message = error.to_string();
        assert!(message.contains("backup-fetch exited"), "{message}");
        assert!(message.contains("daemon unreachable"), "{message}");
        assert!(
            message.contains("Remove its container and volume"),
            "{message}"
        );

        let partial = FakeNewServiceTeardown::new(
            Ok(()),
            vec!["volume postgres-orders-copy_data".to_string()],
        );
        let message = remove_failed_new_service(
            &no_registered_service(),
            &partial,
            &partial,
            11,
            "orders-copy",
            ServiceType::Postgres,
            RestoreError::Internal {
                reason: "backup-fetch exited with status 1".to_string(),
            },
        )
        .await
        .to_string();
        assert!(
            message.contains("volume postgres-orders-copy_data"),
            "{message}"
        );
    }

    /// A service registered under the name in the meantime is someone
    /// else's: nothing is removed.
    #[tokio::test]
    async fn a_failed_new_service_restore_never_removes_a_registered_service() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![temps_entities::external_services::Model {
                id: 42,
                name: "orders-copy".to_string(),
                ..super::super::tests::crashed_run_service()
            }]])
            .into_connection();
        let teardown = FakeNewServiceTeardown::new(Ok(()), Vec::new());

        let message = remove_failed_new_service(
            &db,
            &teardown,
            &teardown,
            11,
            "orders-copy",
            ServiceType::Postgres,
            RestoreError::Internal {
                reason: "backup-fetch exited with status 1".to_string(),
            },
        )
        .await
        .to_string();

        assert!(teardown.removed().is_empty());
        assert!(message.contains("service 42"), "{message}");
    }

    /// Only a staged download that may still be writing keeps the service.
    #[test]
    fn only_a_helper_not_confirmed_stopped_keeps_the_new_service() {
        assert!(keeps_new_service(
            &RestoreError::NewServiceHelpersNotStopped {
                restore_run_id: 11,
                service_name: "orders-copy".to_string(),
                source: fence_failure("docker unreachable"),
                failure: Box::new(RestoreError::Internal {
                    reason: "exec failed".to_string(),
                }),
            }
        ));
        assert!(keeps_new_service(
            &RestoreError::StagedRestoreStillRunning {
                restore_run_id: 11,
                target: "orders-copy".to_string(),
                reason: "the download helper did not stop".to_string(),
            }
        ));
        assert!(!keeps_new_service(&RestoreError::ExternalService {
            reason: "unreachable store".to_string(),
        }));
        assert!(!keeps_new_service(&RestoreError::Internal {
            reason: "exec failed".to_string(),
        }));
    }

    fn fence_failure(
        reason: &str,
    ) -> temps_providers::externalsvc::restore_helper::RestoreFenceError {
        temps_providers::externalsvc::restore_helper::RestoreFenceError::List {
            target_container: "postgres-orders-copy".to_string(),
            reason: reason.to_string(),
        }
    }
}
