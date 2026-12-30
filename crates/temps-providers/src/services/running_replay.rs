// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What keeps Temps from writing into a service while the replay of a dump
//! writes into it, or while nobody knows whether it still does.
//!
//! An in-place restore of a PostgreSQL dump records on its run that the replay
//! starts and that it ended (`restore_runs.login_rules`). When Docker does not say
//! that it ended, or Temps restarts, the run ends but that record stays until the
//! replay is known to have ended. Everything Temps does that writes into the
//! databases of a service asks here first.

use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};
use temps_entities::external_services;
use temps_entities::restore_runs::{Column, Entity, LOGIN_RULES_REMOVED};

use super::{ExternalServiceError, ExternalServiceManager};

/// The restore run whose replay may be writing into `service_id`, if any. An
/// operation that itself is recorded calls this while it holds the row lock of the
/// service, as a restore does before it starts.
pub async fn replay_that_may_run<C: ConnectionTrait>(
    conn: &C,
    service_id: i32,
) -> Result<Option<i32>, DbErr> {
    Ok(Entity::find()
        .filter(Column::SourceServiceId.eq(service_id))
        .filter(Column::LoginRules.eq(LOGIN_RULES_REMOVED))
        .order_by_desc(Column::Id)
        .one(conn)
        .await?
        .map(|run| run.id))
}

impl ExternalServiceManager {
    /// Refuse to write into the databases of `service` while the replay of a dump
    /// may be writing into them.
    pub(crate) async fn refuse_during_replay(
        &self,
        service: &external_services::Model,
    ) -> Result<(), ExternalServiceError> {
        // Only PostgreSQL restores record it.
        if service.service_type != "postgres" {
            return Ok(());
        }
        match replay_that_may_run(self.db.as_ref(), service.id).await? {
            Some(restore_run_id) => Err(ExternalServiceError::RestoreMayBeWriting {
                service_id: service.id,
                restore_run_id,
            }),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{encrypted_service_model, mock_service_manager_with_db};
    use super::super::UpdateExternalServiceRequest;
    use super::*;
    use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
    use std::sync::Arc;
    use temps_core::workflow_journal::ManagedWorkflowJournal;
    use temps_entities::restore_runs;
    use temps_providers_core::query::ContainerPath;
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    const SERVICE: i32 = 4;

    /// What every operation that writes into the databases of [`SERVICE`] answers.
    /// Its server does not exist: only the refusal comes before it is needed.
    async fn answers(
        db: &Arc<sea_orm::DatabaseConnection>,
        manager: &Arc<ExternalServiceManager>,
    ) -> Vec<(&'static str, String)> {
        fn text<T>(result: Result<T, impl std::fmt::Display>) -> String {
            match result {
                Ok(_) => "accepted".to_string(),
                Err(error) => error.to_string(),
            }
        }
        let image = "postgres:16.1";
        let update = UpdateExternalServiceRequest {
            name: None,
            parameters: Default::default(),
            docker_image: Some(image.to_string()),
        };
        let sandbox = temps_core::SandboxScope {
            sandbox_public_id: "sbx_test".to_string(),
            project_id: None,
        };
        let console = crate::QueryService::new(manager.clone());
        let journal =
            crate::workflow_journal::PostgresWorkflowJournal::new(db.clone(), manager.clone());
        let (_, handovers) = manager.settle_postgres_logins().await.expect("a pass");
        vec![
            (
                "a deployment",
                text(manager.get_runtime_env_vars(SERVICE, 1, 1).await),
            ),
            (
                "a sandbox",
                text(manager.issue_sandbox_runtime_env(SERVICE, &sandbox).await),
            ),
            (
                "the end of a login switch",
                handovers
                    .into_iter()
                    .map(|handover| handover.error.to_string())
                    .collect(),
            ),
            (
                "an image upgrade",
                text(manager.upgrade_service(SERVICE, image.to_string()).await),
            ),
            (
                "an image change",
                text(manager.update_service(SERVICE, update).await),
            ),
            (
                "a restore from the command line",
                text(manager.refuse_restore_during_in_place_run(SERVICE).await),
            ),
            (
                "the console",
                text(
                    console
                        .list_entities(SERVICE, &ContainerPath::from_slice(&["shop", "public"]))
                        .await,
                ),
            ),
            ("a workflow journal", text(journal.check(SERVICE, 1).await)),
        ]
    }

    #[tokio::test]
    async fn nothing_writes_into_a_service_while_the_end_of_a_restore_is_unknown() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                println!("No container runtime, skipping: {error}");
                return;
            }
            Err(error) => panic!("could not set up the test database: {error}"),
        };
        let db = test_db.connection_arc();
        let parameters = serde_json::json!({
            "host": "127.0.0.1",
            "port": "1",
            "username": "postgres",
            "password": "secret",
            "database": "postgres",
            "docker_image": "postgres:16.0",
        });
        encrypted_service_model(SERVICE, parameters)
            .into_active_model()
            .reset_all()
            .insert(db.as_ref())
            .await
            .expect("the service");
        db.execute_unprepared(&format!(
            "INSERT INTO users (id, name, email, email_verified, created_at, updated_at) VALUES \
             (1, 'Tester', 'tester@example.com', true, now(), now());
             INSERT INTO projects (id, name, repo_name, repo_owner, directory, main_branch, preset, \
             slug, created_at, updated_at) VALUES \
             (1, 'Shop', 'repo', 'owner', '/', 'main', 'nodejs', 'shop', now(), now());
             INSERT INTO project_services (project_id, service_id, created_at, updated_at) VALUES \
             (1, {SERVICE}, now(), now());
             INSERT INTO postgres_login_handovers (service_id, environment_id, database_name, \
             previous_login, switched_at, recorded_at) VALUES \
             ({SERVICE}, 9, 'shop', gen_random_uuid(), now(), now());"
        ))
        .await
        .expect("a project that uses it");
        let restore = restore_runs::ActiveModel {
            source_service_id: Set(SERVICE),
            mode: Set("in_place".to_string()),
            status: Set("failed".to_string()),
            phase: Set("restore".to_string()),
            parameter_overrides: Set(serde_json::json!({})),
            log_id: Set("log".to_string()),
            attempt: Set(1),
            created_by: Set(1),
            login_rules: Set(Some(LOGIN_RULES_REMOVED.to_string())),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("a restore nobody knows the end of");
        let manager = Arc::new(mock_service_manager_with_db(db.clone()));

        const REFUSED: &str = "may still be writing";
        for (what, answer) in answers(&db, &manager).await {
            assert!(answer.contains(REFUSED), "{what}: {answer}");
        }

        let mut ended = restore.into_active_model();
        ended.login_rules = Set(None);
        ended.update(db.as_ref()).await.expect("it ended");
        for (what, answer) in answers(&db, &manager).await {
            assert!(!answer.contains(REFUSED), "{what}: {answer}");
        }
    }
}
