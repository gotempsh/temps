// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Attaching a project to a sandbox that was created without one.
//!
//! A sandbox gets its project's linked services (`runtime-environment`), its
//! project's members and its project's telemetry only through `project_id`,
//! which until now only `POST /v1/sandboxes` could set. A workspace created
//! before its project existed could never be given a database. Attaching is
//! one-way and once: a sandbox already attached to another project is
//! refused, so nothing it was given by one project is carried to another.

use super::*;
use sea_orm::sea_query::Expr;
use temps_entities::projects;

/// What attaching a project did.
#[derive(Debug, Clone)]
pub struct ProjectAttachment {
    /// The sandbox, attached.
    pub sandbox: sandboxes::Model,
    /// `false` when it was already attached to that project: nothing changed.
    pub changed: bool,
}

impl SandboxService {
    /// Attach `project_id` to the sandbox `public_id_value`, which `user_id`
    /// created. Authorization over the project is the caller's (the handler
    /// checks the credential's scope and the user's access to the project).
    ///
    /// Idempotent for the project it already has. Refused with
    /// [`SandboxError::AlreadyAttachedToProject`] for a sandbox attached to
    /// another one, with [`SandboxError::ManagedByAgentRun`] for an agent
    /// run's sandbox, and with a validation error for an AI application's
    /// managed workspace, whose project its application decides. A project
    /// that doesn't exist or was deleted is [`SandboxError::ProjectNotFound`].
    pub async fn attach_project(
        &self,
        public_id_value: &str,
        user_id: i32,
        project_id: i32,
    ) -> Result<ProjectAttachment, SandboxError> {
        let row = self.find_by_public_id(public_id_value, user_id).await?;
        if let Some(run_id) = row.agent_run_id {
            return Err(SandboxError::ManagedByAgentRun {
                sandbox_id: row.public_id,
                run_id,
            });
        }
        if row.name.starts_with(APPLICATION_WORKSPACE_NAME_PREFIX) {
            return Err(SandboxError::Validation {
                message: format!(
                    "Sandbox {} is an AI application's workspace; its application decides its \
                     project",
                    row.public_id
                ),
            });
        }
        if let Some(current) = row.project_id.filter(|current| *current != project_id) {
            return Err(SandboxError::AlreadyAttachedToProject {
                sandbox_id: row.public_id,
                project_id: current,
                requested: project_id,
            });
        }
        // Before any answer, the no-op included: a sandbox keeps its
        // `project_id` after its project is deleted, and attaching it to a
        // deleted project must not read as success.
        let live: Option<i32> = projects::Entity::find_by_id(project_id)
            .filter(projects::Column::DeletedAt.is_null())
            .select_only()
            .column(projects::Column::Id)
            .into_tuple()
            .one(self.db.as_ref())
            .await?;
        live.ok_or(SandboxError::ProjectNotFound { project_id })?;
        if row.project_id == Some(project_id) {
            return Ok(ProjectAttachment {
                sandbox: row,
                changed: false,
            });
        }

        // Only while it still has no project: two attaches racing cannot both
        // win, and the loser is told which project the sandbox has.
        let updated = sandboxes::Entity::update_many()
            .col_expr(sandboxes::Column::ProjectId, Expr::value(project_id))
            .filter(sandboxes::Column::Id.eq(row.id))
            .filter(sandboxes::Column::ProjectId.is_null())
            .exec(self.db.as_ref())
            .await?;
        if updated.rows_affected > 0 {
            // This request attached it: the row is the one read above with
            // the project set, so recording the change never depends on
            // reading the row again.
            let sandbox = sandboxes::Model {
                project_id: Some(project_id),
                ..row
            };
            self.record_event(
                sandbox.id,
                "project_attached",
                Some(serde_json::json!({ "project_id": project_id })),
            )
            .await;
            return Ok(ProjectAttachment {
                sandbox,
                changed: true,
            });
        }
        // Another request attached it first: say which project it has.
        let sandbox = self.find_by_public_id(public_id_value, user_id).await?;
        match sandbox.project_id {
            Some(attached) if attached == project_id => Ok(ProjectAttachment {
                sandbox,
                changed: false,
            }),
            other => Err(SandboxError::AlreadyAttachedToProject {
                sandbox_id: sandbox.public_id,
                project_id: other.unwrap_or_default(),
                requested: project_id,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::sandbox_service::tests::preview_test_service_with_db;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};

    const CREATOR: i32 = 1;
    const PROJECT: i32 = 7;
    const PUBLIC_ID: &str = "sbx_0123456789abcdef";

    fn sandbox(project_id: Option<i32>) -> sandboxes::Model {
        let now = Utc::now();
        sandboxes::Model {
            id: 11,
            node_id: None,
            public_id: PUBLIC_ID.to_string(),
            user_id: Some(CREATOR),
            agent_run_id: None,
            name: "recipes".into(),
            status: "running".into(),
            image: None,
            work_dir: "/workspace".into(),
            timeout_secs: 3600,
            metadata: None,
            backend: None,
            created_at: now,
            last_activity_at: now,
            expires_at: now,
            lifecycle: "workspace".into(),
            project_id,
            source_repo_url: None,
            preview_password_hash: None,
            preview_password_hint: None,
            preview_access: Default::default(),
            preview_allowed_cidrs: Vec::new(),
            public_access: Default::default(),
            egress_policy: Default::default(),
            egress_recording: false,
        }
    }

    /// The project's id, as the existence check reads it.
    fn project(id: i32) -> std::collections::BTreeMap<String, sea_orm::Value> {
        std::collections::BTreeMap::from([("id".to_string(), sea_orm::Value::Int(Some(id)))])
    }

    fn no_project() -> Vec<std::collections::BTreeMap<String, sea_orm::Value>> {
        Vec::new()
    }

    fn service(db: MockDatabase) -> (SandboxService, Arc<sea_orm::DatabaseConnection>) {
        let db = Arc::new(db.into_connection());
        (preview_test_service_with_db(db.clone()), db)
    }

    fn statements(service: SandboxService, db: Arc<sea_orm::DatabaseConnection>) -> String {
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("only reference")
            .into_transaction_log();
        format!("{log:?}")
    }

    #[tokio::test]
    async fn a_sandbox_without_a_project_is_attached_and_it_is_recorded() {
        let (service, db) = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![sandbox(None)]])
                .append_query_results([vec![project(PROJECT)]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                // The timeline event, with no read of the row in between.
                .append_exec_results([MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }]),
        );
        let attached = service
            .attach_project(PUBLIC_ID, CREATOR, PROJECT)
            .await
            .expect("attached");
        assert!(attached.changed);
        assert_eq!(attached.sandbox.project_id, Some(PROJECT));
        let sql = statements(service, db);
        assert!(
            sql.contains("\\\"project_id\\\" IS NULL"),
            "only while it has none: {sql}"
        );
        assert!(
            sql.contains("\\\"deleted_at\\\" IS NULL"),
            "a live project: {sql}"
        );
        assert!(sql.contains("project_attached"), "{sql}");
        assert_eq!(
            sql.matches("FROM \\\"sandboxes\\\"").count(),
            1,
            "the row is read once, before the write: {sql}"
        );
    }

    #[tokio::test]
    async fn attaching_the_project_it_has_changes_nothing() {
        let (service, db) = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![sandbox(Some(PROJECT))]])
                .append_query_results([vec![project(PROJECT)]]),
        );
        let attached = service
            .attach_project(PUBLIC_ID, CREATOR, PROJECT)
            .await
            .expect("already attached");
        assert!(!attached.changed);
        let sql = statements(service, db);
        assert!(!sql.contains("UPDATE"), "{sql}");
    }

    #[tokio::test]
    async fn the_project_it_has_but_deleted_is_not_found_not_a_no_op() {
        let (service, db) = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![sandbox(Some(PROJECT))]])
                .append_query_results([no_project()]),
        );
        match service.attach_project(PUBLIC_ID, CREATOR, PROJECT).await {
            Err(SandboxError::ProjectNotFound { project_id }) => assert_eq!(project_id, PROJECT),
            other => panic!("expected ProjectNotFound, got {other:?}"),
        }
        let sql = statements(service, db);
        assert!(sql.contains("\\\"deleted_at\\\" IS NULL"), "{sql}");
        assert!(!sql.contains("UPDATE"), "{sql}");
    }

    #[tokio::test]
    async fn a_sandbox_attached_to_another_project_is_refused_naming_both() {
        let (service, db) = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![sandbox(Some(3))]]),
        );
        match service.attach_project(PUBLIC_ID, CREATOR, PROJECT).await {
            Err(error @ SandboxError::AlreadyAttachedToProject { .. }) => {
                let message = error.to_string();
                assert!(
                    message.contains(PUBLIC_ID) && message.contains("project 3"),
                    "{message}"
                );
                assert!(message.contains(&PROJECT.to_string()), "{message}");
            }
            other => panic!("expected AlreadyAttachedToProject, got {other:?}"),
        }
        assert!(!statements(service, db).contains("UPDATE"));
    }

    #[tokio::test]
    async fn a_project_that_does_not_exist_is_not_found_with_its_id() {
        let (service, db) = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![sandbox(None)]])
                .append_query_results([no_project()]),
        );
        match service.attach_project(PUBLIC_ID, CREATOR, PROJECT).await {
            Err(SandboxError::ProjectNotFound { project_id }) => assert_eq!(project_id, PROJECT),
            other => panic!("expected ProjectNotFound, got {other:?}"),
        }
        assert!(!statements(service, db).contains("UPDATE"));
    }

    #[tokio::test]
    async fn an_agent_runs_sandbox_is_refused() {
        let row = sandboxes::Model {
            agent_run_id: Some(5),
            ..sandbox(None)
        };
        let (service, _db) =
            service(MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![row]]));
        match service.attach_project(PUBLIC_ID, CREATOR, PROJECT).await {
            Err(SandboxError::ManagedByAgentRun { run_id, .. }) => assert_eq!(run_id, 5),
            other => panic!("expected ManagedByAgentRun, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_ai_applications_workspace_is_refused_naming_it() {
        let row = sandboxes::Model {
            name: format!("{APPLICATION_WORKSPACE_NAME_PREFIX}app_1"),
            ..sandbox(None)
        };
        let (service, db) =
            service(MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![row]]));
        match service.attach_project(PUBLIC_ID, CREATOR, PROJECT).await {
            Err(SandboxError::Validation { message }) => {
                assert!(message.contains(PUBLIC_ID), "{message}");
                assert!(message.contains("AI application"), "{message}");
            }
            other => panic!("expected Validation, got {other:?}"),
        }
        assert!(!statements(service, db).contains("UPDATE"));
    }

    #[tokio::test]
    async fn a_failed_write_is_a_database_error_and_records_nothing() {
        let (service, db) = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![sandbox(None)]])
                .append_query_results([vec![project(PROJECT)]])
                .append_exec_errors([sea_orm::DbErr::Custom("simulated failure".into())]),
        );
        match service.attach_project(PUBLIC_ID, CREATOR, PROJECT).await {
            Err(SandboxError::Database(error)) => {
                assert!(error.to_string().contains("simulated failure"), "{error}");
            }
            other => panic!("expected Database, got {other:?}"),
        }
        assert!(!statements(service, db).contains("project_attached"));
    }

    #[tokio::test]
    async fn a_failed_project_check_is_a_database_error_and_changes_nothing() {
        let (service, db) = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![sandbox(None)]])
                .append_query_errors([sea_orm::DbErr::Custom("simulated failure".into())]),
        );
        match service.attach_project(PUBLIC_ID, CREATOR, PROJECT).await {
            Err(SandboxError::Database(_)) => {}
            other => panic!("expected Database, got {other:?}"),
        }
        assert!(!statements(service, db).contains("UPDATE"));
    }

    #[tokio::test]
    async fn losing_a_race_to_the_same_project_changes_nothing_and_records_nothing() {
        let (service, db) = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![sandbox(None)]])
                .append_query_results([vec![project(PROJECT)]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                .append_query_results([vec![sandbox(Some(PROJECT))]]),
        );
        let attached = service
            .attach_project(PUBLIC_ID, CREATOR, PROJECT)
            .await
            .expect("the other request attached the same project");
        assert!(!attached.changed);
        assert!(!statements(service, db).contains("project_attached"));
    }

    #[tokio::test]
    async fn losing_a_race_to_another_attach_says_which_project_won() {
        let (service, _db) = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![sandbox(None)]])
                .append_query_results([vec![project(PROJECT)]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                .append_query_results([vec![sandbox(Some(3))]]),
        );
        match service.attach_project(PUBLIC_ID, CREATOR, PROJECT).await {
            Err(SandboxError::AlreadyAttachedToProject {
                project_id,
                requested,
                ..
            }) => {
                assert_eq!((project_id, requested), (3, PROJECT));
            }
            other => panic!("expected AlreadyAttachedToProject, got {other:?}"),
        }
    }
}
