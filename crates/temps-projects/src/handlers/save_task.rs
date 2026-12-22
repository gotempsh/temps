// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Running a project save so that a client disconnect cannot cut it short.

use super::audit::{AuditContext, ProjectUpdatedAudit, ProjectUpdatedFields};
use crate::services::types::ProjectError;
use axum::http::StatusCode;
use std::sync::Arc;
use temps_core::problemdetails::{self, Problem};
use temps_core::AuditLogger;
use tracing::{error, warn, Instrument};

/// Run a project save on its own task, and wait for it.
///
/// A save can create a webhook at the Git provider, commit, and remove the
/// webhook it replaced. Axum drops a handler's future when the client
/// disconnects, which would stop between two of those and skip the audit
/// entry of a change that was made. Dropping the `JoinHandle` detaches the
/// task instead of cancelling it.
pub(super) async fn run_save<T, F>(project_id: i32, save: F) -> Result<T, Problem>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T, Problem>> + Send + 'static,
{
    let task = tokio::spawn(
        async move {
            let result = save.await;
            // Logged here: once the client is gone, nobody else sees it.
            if let Err(problem) = &result {
                let detail = problem
                    .body
                    .get("detail")
                    .and_then(|detail| detail.as_str())
                    .unwrap_or_default();
                warn!(
                    project_id,
                    status = problem.status_code.as_u16(),
                    detail,
                    "Project save failed"
                );
            }
            result
        }
        .in_current_span(),
    );
    match task.await {
        Ok(result) => result,
        Err(join_error) => {
            error!(project_id, %join_error, "Project save task did not complete");
            Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Project Save Did Not Complete")
                .with_detail(format!(
                    "Saving project {project_id} did not complete: {join_error}. Reload the \
                     project to see whether it was saved."
                )))
        }
    }
}

/// Reinstall a project's repository webhook and record it, as one
/// [`run_save`]: the webhook it replaces is deleted at the provider after the
/// new one is saved, which can outlast the client.
pub(super) async fn run_webhook_reinstall<T, F>(
    project_id: i32,
    audit_service: Arc<dyn AuditLogger>,
    context: AuditContext,
    reinstall: F,
) -> Result<T, Problem>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T, ProjectError>> + Send + 'static,
{
    run_save(project_id, async move {
        let hook_id = reinstall.await.map_err(Problem::from)?;
        let audit = ProjectUpdatedAudit {
            context,
            project_id,
            project_name: format!("project-{project_id}"),
            project_slug: String::new(),
            updated_fields: ProjectUpdatedFields {
                name: None,
                repo_name: None,
                repo_owner: None,
                directory: None,
                main_branch: None,
                preset: None,
                automatic_deploy: None,
                compose_configuration_updated: None,
                hosting: None,
            },
        };
        if let Err(error) = audit_service.create_audit_log(&audit).await {
            error!(project_id, %error, "Failed to audit a webhook reinstall");
        }
        Ok(hook_id)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use temps_core::audit::{AuditOperation, AuditResult};

    #[derive(Default)]
    struct CountingAudit(AtomicUsize);

    #[async_trait::async_trait]
    impl AuditLogger for CountingAudit {
        async fn create_audit_log(&self, operation: &dyn AuditOperation) -> AuditResult<()> {
            assert_eq!(operation.user_id(), Some(42));
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn audit_context() -> AuditContext {
        AuditContext {
            user_id: 42,
            ip_address: None,
            user_agent: "test".to_string(),
        }
    }

    /// The client disconnects while the provider deletes the old webhook.
    #[tokio::test]
    async fn a_reinstall_is_audited_after_its_client_is_gone() {
        let audit = Arc::new(CountingAudit::default());
        let (deleted, old_webhook_deleted) = tokio::sync::oneshot::channel::<()>();
        let request = run_webhook_reinstall(7, audit.clone(), audit_context(), async move {
            let _ = old_webhook_deleted.await;
            Ok(21)
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), request)
                .await
                .is_err(),
            "the reinstall is still waiting"
        );
        deleted.send(()).expect("the reinstall is still waiting");
        for _ in 0..100 {
            if audit.0.load(Ordering::SeqCst) == 1 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the reinstall was not audited");
    }

    #[tokio::test]
    async fn a_failed_reinstall_is_not_audited() {
        let audit = Arc::new(CountingAudit::default());
        let refused: Result<i64, _> =
            run_webhook_reinstall(7, audit.clone(), audit_context(), async {
                Err(ProjectError::SourceChangedWhileSaving { project_id: 7 })
            })
            .await;
        assert_eq!(
            refused.expect_err("nothing was reinstalled").status_code,
            StatusCode::CONFLICT
        );
        assert_eq!(audit.0.load(Ordering::SeqCst), 0);
    }

    /// The client disconnects while the save waits for the Git provider.
    #[tokio::test]
    async fn a_save_finishes_after_its_client_is_gone() {
        let finished = Arc::new(AtomicBool::new(false));
        let (answer, answered) = tokio::sync::oneshot::channel::<()>();
        let flag = finished.clone();
        let request = run_save(7, async move {
            let _ = answered.await;
            flag.store(true, Ordering::SeqCst);
            Ok(())
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), request)
                .await
                .is_err(),
            "the save is still waiting"
        );
        answer.send(()).expect("the save is still waiting");
        for _ in 0..100 {
            if finished.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the save was cancelled with its request");
    }

    #[tokio::test]
    async fn a_failed_or_panicking_save_is_answered_as_an_error() {
        let conflict: Result<(), _> = run_save(7, async {
            Err(problemdetails::new(StatusCode::CONFLICT).with_title("Conflict"))
        })
        .await;
        assert_eq!(
            conflict.expect_err("the save failed").status_code,
            StatusCode::CONFLICT
        );

        let panicked: Result<(), _> = run_save(7, async { panic!("boom") }).await;
        let problem = panicked.expect_err("the save panicked");
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        let detail = problem
            .body
            .get("detail")
            .and_then(|detail| detail.as_str())
            .unwrap_or_default();
        assert!(detail.contains("project 7"), "{detail}");
    }
}
