// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Project deletion and the delivery-binding guard that precedes it.

use super::*;

impl ProjectService {
    /// Fail with [`ProjectError::DeliveryBindingsExist`] when the project
    /// still has CDN delivery bindings, naming the affected hostnames.
    pub async fn ensure_no_delivery_bindings(&self, project_id: i32) -> Result<(), ProjectError> {
        Self::refuse_delivery_bindings(self.db.as_ref(), project_id).await
    }

    /// [`Self::ensure_no_delivery_bindings`] on `connection`, so a caller
    /// holding the project row lock counts bindings inside its transaction.
    async fn refuse_delivery_bindings<C: ConnectionTrait>(
        connection: &C,
        project_id: i32,
    ) -> Result<(), ProjectError> {
        let bindings: Vec<(i32, String)> = domain_delivery_bindings::Entity::find()
            .filter(domain_delivery_bindings::Column::ProjectId.eq(project_id))
            .select_only()
            .column(domain_delivery_bindings::Column::Id)
            .column(domain_delivery_bindings::Column::Hostname)
            .order_by_asc(domain_delivery_bindings::Column::Hostname)
            .into_tuple()
            .all(connection)
            .await?;
        if bindings.is_empty() {
            return Ok(());
        }
        let (binding_ids, hostnames): (Vec<i32>, Vec<String>) = bindings.into_iter().unzip();
        Err(ProjectError::DeliveryBindingsExist {
            project_id,
            binding_count: hostnames.len(),
            hostnames,
            binding_ids,
        })
    }

    /// Fail with [`ProjectError::TelemetryDetachPending`] while any telemetry
    /// table still holds a foreign key into the project delete cascade.
    ///
    /// The foreign keys are dropped by post-migration maintenance after the
    /// server starts. Until then `DELETE FROM projects` would fire them on
    /// every chunk of `events`, `proxy_logs` and `error_events`, locking each
    /// one in a single transaction (about four locks per chunk), which on a
    /// large history fails with "out of shared memory" and is slow regardless.
    /// A catalog lookup on a handful of rows, with the names resolved in
    /// `current_schema()` as the maintenance step resolves them.
    pub async fn ensure_telemetry_detached(&self, project_id: i32) -> Result<(), ProjectError> {
        let to_array = |tables: &[&str]| -> Vec<String> {
            tables.iter().map(|table| table.to_string()).collect()
        };
        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT c.conrelid::regclass::text || '.' || c.conname AS foreign_key \
                 FROM pg_constraint c \
                 WHERE c.contype = 'f' \
                   AND c.conrelid = ANY (SELECT to_regclass(quote_ident(current_schema()) || '.' || quote_ident(t)) \
                                         FROM unnest($1::text[]) AS t) \
                   AND c.confrelid = ANY (SELECT to_regclass(quote_ident(current_schema()) || '.' || quote_ident(t)) \
                                          FROM unnest($2::text[]) AS t) \
                 ORDER BY 1",
                [
                    to_array(&super::data_purge::PURGED_TABLES).into(),
                    to_array(&super::data_purge::DETACHED_PARENTS).into(),
                ],
            ))
            .await?;
        let foreign_keys = rows
            .iter()
            .map(|row| row.try_get::<String>("", "foreign_key"))
            .collect::<Result<Vec<_>, _>>()?;
        if foreign_keys.is_empty() {
            return Ok(());
        }
        warn!(
            project_id,
            remaining = foreign_keys.len(),
            "Refusing to delete project {} until post-migration maintenance drops the telemetry \
             foreign keys: {}",
            project_id,
            foreign_keys.join(", ")
        );
        Err(ProjectError::TelemetryDetachPending {
            project_id,
            foreign_keys,
        })
    }

    /// Persist deletion intent before cancelling workflows or touching Docker.
    /// Deployment workers reject projects with this fence, closing the window
    /// where a new container could appear after the cleanup snapshot.
    ///
    /// The project row is locked `FOR UPDATE`, delivery bindings are counted
    /// and the fence is written in one transaction. A domain delivery
    /// reservation share-locks the same row and refuses a fenced project, so
    /// either it commits first and its binding is seen here, or it waits for
    /// this fence and refuses. A binding can therefore never appear behind the
    /// fence, where it would block the final delete while its cleanup refuses
    /// the deleted project. Retrying an already-fenced project is a no-op.
    ///
    /// Refused first while the telemetry tables are still in the delete
    /// cascade ([`Self::ensure_telemetry_detached`]), so nothing is fenced or
    /// torn down for a delete that cannot finish.
    pub async fn begin_project_deletion(&self, project_id: i32) -> Result<(), ProjectError> {
        self.ensure_telemetry_detached(project_id).await?;
        let txn = self.db.begin().await?;
        let outcome = Self::fence_locked_project(&txn, project_id).await;
        // End the transaction before returning, refusal included, so the row
        // lock is released when the caller sees the result rather than when
        // the pool gets round to rolling back a dropped transaction.
        match outcome {
            Ok(fenced) => {
                txn.commit().await?;
                if fenced {
                    info!(project_id, "Marked project for deletion");
                }
                Ok(())
            }
            Err(error) => {
                if let Err(rollback_error) = txn.rollback().await {
                    error!(
                        "Failed to roll back the deletion fence of project {} after it failed with '{}': {}",
                        project_id, error, rollback_error
                    );
                }
                Err(error)
            }
        }
    }

    /// The checks and the fence of [`Self::begin_project_deletion`], on
    /// `txn`. Returns whether this call wrote the fence: `false` when the
    /// project was already fenced.
    async fn fence_locked_project(
        txn: &DatabaseTransaction,
        project_id: i32,
    ) -> Result<bool, ProjectError> {
        let project = projects::Entity::find_by_id(project_id)
            .lock_exclusive()
            .one(txn)
            .await?
            .ok_or_else(|| ProjectError::NotFound(format!("project {} not found", project_id)))?;
        // Refuse before fencing or touching containers: a delivery binding
        // owns DNS records and CDN hostnames that only the delivery service
        // can clean up, and its foreign key would block the final delete.
        Self::refuse_delivery_bindings(txn, project_id).await?;
        if project.is_deleted {
            return Ok(false);
        }

        let mut active: projects::ActiveModel = project.into();
        active.is_deleted = Set(true);
        active.deleted_at = Set(Some(chrono::Utc::now()));
        active.updated_at = Set(chrono::Utc::now());
        active.update(txn).await?;
        Ok(true)
    }

    pub async fn delete_project(
        &self,
        project_id: i32,
        project_name: &str,
    ) -> Result<(), ProjectError> {
        self.ensure_no_delivery_bindings(project_id).await?;
        self.ensure_telemetry_detached(project_id).await?;

        // Fetch environments before deletion to emit cleanup jobs.
        // We only need id, name, and project_id — use select_only to avoid loading full models.
        let environments_to_delete: Vec<(i32, String, i32)> =
            temps_entities::environments::Entity::find()
                .filter(temps_entities::environments::Column::ProjectId.eq(project_id))
                .select_only()
                .column(temps_entities::environments::Column::Id)
                .column(temps_entities::environments::Column::Name)
                .column(temps_entities::environments::Column::ProjectId)
                .into_tuple()
                .all(self.db.as_ref())
                .await
                .map_err(|e| ProjectError::Other(e.to_string()))?;

        // Emit EnvironmentDeleted jobs before deletion so subscribers can clean up
        for (env_id, env_name, env_project_id) in &environments_to_delete {
            let env_deleted_job = Job::EnvironmentDeleted(temps_core::EnvironmentDeletedJob {
                environment_id: *env_id,
                environment_name: env_name.clone(),
                project_id: *env_project_id,
            });

            if let Err(e) = self.queue_service.send(env_deleted_job).await {
                warn!(
                    "Failed to emit EnvironmentDeleted job for environment {}: {}",
                    env_id, e
                );
            }
        }

        // Read the repository webhook this project registered on GitHub
        // while its row still exists, and remove the hook only once the rows
        // are gone: a delete that fails or is contended leaves the project in
        // place, and it must keep receiving pushes.
        let github_hook = self.registered_github_webhook(project_id).await?;

        self.delete_project_rows(project_id, project_name).await?;

        if let Some(hook) = github_hook {
            self.remove_github_webhook_of_deleted_project(project_id, hook)
                .await;
        }

        // Emit ProjectDeleted job for async cleanup (e.g. status monitors)
        let project_deleted_job = Job::ProjectDeleted(ProjectDeletedJob {
            project_id,
            project_name: project_name.to_string(),
        });

        if let Err(e) = self.queue_service.send(project_deleted_job).await {
            warn!(
                "Failed to emit ProjectDeleted job for project {}: {}",
                project_id, e
            );
        }

        info!(
            "Project {} and all related data deleted successfully",
            project_id
        );

        Ok(())
    }

    /// The GitHub repository webhook stored on `project_id`'s row, if it
    /// registered one. The hook ID was stored by this project's own
    /// registration, so it identifies this project's hook and no other, even
    /// when several projects deploy from the same repository.
    pub(super) async fn registered_github_webhook(
        &self,
        project_id: i32,
    ) -> Result<Option<RegisteredGithubWebhook>, ProjectError> {
        let project = projects::Entity::find_by_id(project_id)
            .one(self.db.as_ref())
            .await?;
        Ok(project.and_then(|project| {
            // A stored hook is kept even without a connection: a settings
            // save can clear the connection and leave the hook ID, and that
            // hook still needs removing by hand.
            project
                .github_webhook_id
                .map(|hook_id| RegisteredGithubWebhook {
                    connection_id: project.git_provider_connection_id,
                    owner: project.repo_owner,
                    repo: project.repo_name,
                    hook_id,
                })
        }))
    }

    /// Remove the repository webhook of a project that was just deleted.
    /// Best-effort: the project is already gone, so a hook GitHub refuses to
    /// delete is logged with what to remove by hand rather than failing the
    /// delete (#2465).
    async fn remove_github_webhook_of_deleted_project(
        &self,
        project_id: i32,
        hook: RegisteredGithubWebhook,
    ) {
        let outcome = match hook.connection_id {
            Some(connection_id) => {
                self.delete_github_webhook_for_connection(
                    connection_id,
                    &hook.owner,
                    &hook.repo,
                    hook.hook_id,
                )
                .await
            }
            None => Err("the project has no Git connection to remove it with".to_string()),
        };
        match outcome {
            Ok(true) => info!(
                "Removed GitHub repository webhook {} of deleted project {} from {}/{}",
                hook.hook_id, project_id, hook.owner, hook.repo
            ),
            Ok(false) => warn!(
                "Project {} was deleted, but its GitHub repository webhook {} on {}/{} was not removed because its connection is no longer a GitHub personal access token or OAuth connection; delete it in the repository's webhook settings",
                project_id, hook.hook_id, hook.owner, hook.repo
            ),
            Err(error) => warn!(
                "Project {} was deleted, but its GitHub repository webhook {} on {}/{} could not be removed and must be deleted in the repository's webhook settings: {}",
                project_id, hook.hook_id, hook.owner, hook.repo, error
            ),
        }
    }

    /// Delete the project row in one transaction, retried when it meets a
    /// deadlock or a serialization failure.
    ///
    /// Control-plane data (deployments, environments, domains, crons,
    /// env_vars, services, etc.) goes with the row through ON DELETE CASCADE,
    /// which locks those rows in cascade order. Work still finishing on the
    /// project (a deployment completing, a request being logged) can hold one
    /// of them while it waits for the project row, and PostgreSQL then aborts
    /// one side with a deadlock. The aborted attempt rolls back entirely, so
    /// it is retried as a whole; once the attempts are spent the caller gets
    /// [`ProjectError::DeleteContended`] naming the project, with nothing
    /// removed.
    ///
    /// The high-volume telemetry tables hold no foreign key to the project,
    /// so they are not part of this statement: their rows are purged in the
    /// background, from the purge row committed in the same transaction, so
    /// the project can't disappear without one.
    async fn delete_project_rows(
        &self,
        project_id: i32,
        project_name: &str,
    ) -> Result<(), ProjectError> {
        let retry = temps_core::retry::RetryConfig::new(DELETE_ATTEMPTS)
            .with_base_delay(std::time::Duration::from_millis(200))
            .with_max_delay(std::time::Duration::from_secs(2));
        let mut attempts = 0;
        retry
            .retry_if(
                || {
                    attempts += 1;
                    async move {
                        let txn = self.db.begin().await?;
                        let deleted = temps_entities::projects::Entity::delete_by_id(project_id)
                            .exec(&txn)
                            .await?;
                        if deleted.rows_affected > 0 {
                            super::data_purge::ProjectDataPurger::enqueue(
                                &txn,
                                project_id,
                                project_name,
                            )
                            .await?;
                        }
                        txn.commit().await
                    }
                },
                is_transaction_conflict,
            )
            .await
            .map_err(|source| {
                if is_transaction_conflict(&source) {
                    ProjectError::DeleteContended {
                        project_id,
                        attempts,
                        source,
                    }
                } else {
                    ProjectError::from(source)
                }
            })
    }
}

/// A GitHub repository webhook a project registered, as stored on its row.
pub(super) struct RegisteredGithubWebhook {
    pub(super) connection_id: Option<i32>,
    pub(super) owner: String,
    pub(super) repo: String,
    pub(super) hook_id: i64,
}

/// Attempts at the final row delete before giving up with
/// [`ProjectError::DeleteContended`].
const DELETE_ATTEMPTS: u32 = 4;

/// Whether PostgreSQL aborted the transaction because it conflicted with a
/// concurrent one (deadlock `40P01`, serialization failure `40001`): the whole
/// transaction rolled back and can be run again.
fn is_transaction_conflict(error: &sea_orm::DbErr) -> bool {
    use sea_orm::{sqlx::Error as SqlxError, DbErr, RuntimeErr};
    match error {
        DbErr::Exec(RuntimeErr::SqlxError(SqlxError::Database(error)))
        | DbErr::Query(RuntimeErr::SqlxError(SqlxError::Database(error))) => {
            matches!(error.code().as_deref(), Some("40P01" | "40001"))
        }
        _ => false,
    }
}
