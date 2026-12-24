// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use http::StatusCode;
use sea_orm::{
    sea_query::OnConflict, ActiveValue::Set, EntityTrait, QuerySelect, TransactionTrait,
};
use temps_core::problemdetails::Problem;
use temps_core::{Clearance, ClearanceRefused};
use temps_entities::{
    approval_settings::{self, ConfirmError},
    compose_security::ComposeSecurityPolicy,
    compose_security_legacy_migrations, compose_security_policies, compose_security_policy_changes,
    projects,
};

#[derive(Debug, thiserror::Error)]
pub enum ComposeSecurityError {
    #[error("Compose security settings for project {project_id} changed since they were loaded. Refresh and review the current policy before retrying.")]
    Conflict { project_id: i32 },
    #[error("Project {project_id} was not found while accessing Compose security settings")]
    NotFound { project_id: i32 },
    #[error("Project {project_id} does not use Docker Compose")]
    NotCompose { project_id: i32 },
    #[error("Explicit risk acknowledgement is required to disable Compose security checks for project {project_id}")]
    AcknowledgementRequired { project_id: i32 },
    /// What let the change past its approval gate no longer holds (ADR-136).
    #[error(transparent)]
    Clearance(#[from] ClearanceRefused),
    #[error("Failed to {operation} Compose security settings for project {project_id}: {source}")]
    Database {
        project_id: i32,
        operation: &'static str,
        #[source]
        source: sea_orm::DbErr,
    },
}
impl From<ComposeSecurityError> for Problem {
    fn from(error: ComposeSecurityError) -> Self {
        let status = match &error {
            ComposeSecurityError::Clearance(refused) => return Problem::from(refused.clone()),
            ComposeSecurityError::Conflict { .. } => StatusCode::CONFLICT,
            ComposeSecurityError::NotFound { .. } => StatusCode::NOT_FOUND,
            ComposeSecurityError::NotCompose { .. }
            | ComposeSecurityError::AcknowledgementRequired { .. } => StatusCode::BAD_REQUEST,
            ComposeSecurityError::Database { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        };
        temps_core::problemdetails::new(status)
            .with_title("Compose security settings")
            .with_detail(error.to_string())
    }
}

fn db_error(
    project_id: i32,
    operation: &'static str,
    source: sea_orm::DbErr,
) -> ComposeSecurityError {
    ComposeSecurityError::Database {
        project_id,
        operation,
        source,
    }
}

fn require_compose(
    project_id: i32,
    project: Option<(i32, temps_entities::preset::Preset)>,
) -> Result<(), ComposeSecurityError> {
    let project = project.ok_or(ComposeSecurityError::NotFound { project_id })?;
    if project.1 != temps_entities::preset::Preset::DockerCompose {
        return Err(ComposeSecurityError::NotCompose { project_id });
    }
    Ok(())
}

pub async fn read(
    db: &temps_database::DbConnection,
    project_id: i32,
) -> Result<ComposeSecurityPolicy, ComposeSecurityError> {
    require_compose(
        project_id,
        projects::Entity::find_by_id(project_id)
            .select_only()
            .column(projects::Column::Id)
            .column(projects::Column::Preset)
            .into_tuple::<(i32, temps_entities::preset::Preset)>()
            .one(db)
            .await
            .map_err(|e| db_error(project_id, "read project for", e))?,
    )?;
    Ok(compose_security_policies::Entity::find_by_id(project_id)
        .one(db)
        .await
        .map_err(|e| db_error(project_id, "read", e))?
        .map(|row| row.policy)
        .unwrap_or_default())
}

/// A new policy, and what the person sending it saw and acknowledged.
#[derive(Debug, Clone)]
pub struct PolicyChange {
    pub policy: ComposeSecurityPolicy,
    /// The risk of the checks it turns off was acknowledged.
    pub acknowledged: bool,
    /// The policy it replaces, as it was read; refused when another save
    /// landed since.
    pub expected_policy: ComposeSecurityPolicy,
    pub acknowledge_legacy_migration: bool,
}

/// Replace a project's policy. `clearance` is what the approval gate
/// answered, confirmed here once the project row is locked: an approved
/// policy names the one it replaces, and one nobody was asked about is
/// refused once approvals are on.
pub async fn update(
    db: &temps_database::DbConnection,
    project_id: i32,
    actor: i32,
    change: PolicyChange,
    clearance: &Clearance,
) -> Result<ComposeSecurityPolicy, ComposeSecurityError> {
    let PolicyChange {
        policy,
        acknowledged,
        expected_policy,
        acknowledge_legacy_migration,
    } = change;
    let tx = db
        .begin()
        .await
        .map_err(|e| db_error(project_id, "begin update of", e))?;
    require_compose(
        project_id,
        projects::Entity::find_by_id(project_id)
            .select_only()
            .column(projects::Column::Id)
            .column(projects::Column::Preset)
            .lock_exclusive()
            .into_tuple::<(i32, temps_entities::preset::Preset)>()
            .one(&tx)
            .await
            .map_err(|e| db_error(project_id, "lock project for", e))?,
    )?;
    let previous = compose_security_policies::Entity::find_by_id(project_id)
        .one(&tx)
        .await
        .map_err(|e| db_error(project_id, "read previous", e))?
        .map(|row| row.policy)
        .unwrap_or_default();
    if previous != expected_policy {
        return Err(ComposeSecurityError::Conflict { project_id });
    }
    if policy
        .disabled_checks
        .difference(&previous.disabled_checks)
        .next()
        .is_some()
        && !acknowledged
    {
        return Err(ComposeSecurityError::AcknowledgementRequired { project_id });
    }
    approval_settings::confirm::<_, ConfirmError>(clearance, &tx, String::new)
        .await
        .map_err(|error| match error {
            ConfirmError::Refused(refused) => ComposeSecurityError::Clearance(refused),
            ConfirmError::Database(source) => db_error(project_id, "read approvals for", source),
        })?;
    compose_security_policies::Entity::insert(compose_security_policies::ActiveModel {
        project_id: Set(project_id),
        policy: Set(policy.clone()),
        accepted_by: Set(actor),
        updated_at: Set(chrono::Utc::now()),
    })
    .on_conflict(
        OnConflict::column(compose_security_policies::Column::ProjectId)
            .update_columns([
                compose_security_policies::Column::Policy,
                compose_security_policies::Column::AcceptedBy,
                compose_security_policies::Column::UpdatedAt,
            ])
            .to_owned(),
    )
    .exec_without_returning(&tx)
    .await
    .map_err(|e| db_error(project_id, "save", e))?;
    compose_security_policy_changes::Entity::insert(compose_security_policy_changes::ActiveModel {
        project_id: Set(project_id),
        previous: Set(previous.clone()),
        policy: Set(policy),
        accepted_by: Set(actor),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    })
    .exec_without_returning(&tx)
    .await
    .map_err(|e| db_error(project_id, "record grant history for", e))?;
    if acknowledge_legacy_migration {
        compose_security_legacy_migrations::Entity::delete_by_id(project_id)
            .exec(&tx)
            .await
            .map_err(|e| db_error(project_id, "acknowledge legacy migration for", e))?;
    }
    tx.commit()
        .await
        .map_err(|e| db_error(project_id, "commit", e))?;
    Ok(previous)
}

pub async fn legacy_migration_pending(
    db: &temps_database::DbConnection,
    project_id: i32,
) -> Result<bool, ComposeSecurityError> {
    Ok(
        compose_security_legacy_migrations::Entity::find_by_id(project_id)
            .one(db)
            .await
            .map_err(|e| db_error(project_id, "read legacy migration for", e))?
            .is_some(),
    )
}

/// A project's Compose security policy, for the routes that read and change
/// it. It holds only the database, so those routes do not depend on the whole
/// project service.
pub struct ComposeSecurityService {
    db: std::sync::Arc<temps_database::DbConnection>,
}

impl ComposeSecurityService {
    pub fn new(db: std::sync::Arc<temps_database::DbConnection>) -> Self {
        Self { db }
    }

    /// The policy in force for `project_id`: the default when none was saved.
    pub async fn policy(
        &self,
        project_id: i32,
    ) -> Result<ComposeSecurityPolicy, ComposeSecurityError> {
        read(self.db.as_ref(), project_id).await
    }

    /// Whether the project still has grants from before per-check policies
    /// that nobody has reviewed.
    pub async fn legacy_migration_pending(
        &self,
        project_id: i32,
    ) -> Result<bool, ComposeSecurityError> {
        legacy_migration_pending(self.db.as_ref(), project_id).await
    }

    /// Saves the policy (see [`update`]) and returns the one it replaced.
    pub async fn update(
        &self,
        project_id: i32,
        actor: i32,
        change: PolicyChange,
        clearance: &Clearance,
    ) -> Result<ComposeSecurityPolicy, ComposeSecurityError> {
        update(self.db.as_ref(), project_id, actor, change, clearance).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Value};
    use std::collections::BTreeMap;
    use temps_entities::compose_security::ComposeSecurityCheck;

    fn project(preset: &str) -> BTreeMap<&'static str, Value> {
        BTreeMap::from([("id", 7.into()), ("preset", preset.into())])
    }
    fn granted() -> ComposeSecurityPolicy {
        ComposeSecurityPolicy {
            disabled_checks: [ComposeSecurityCheck::Extends].into(),
        }
    }
    fn row(policy: ComposeSecurityPolicy) -> compose_security_policies::Model {
        compose_security_policies::Model {
            project_id: 7,
            policy,
            accepted_by: 1,
            updated_at: chrono::Utc::now(),
        }
    }

    fn change(
        policy: ComposeSecurityPolicy,
        acknowledged: bool,
        expected_policy: ComposeSecurityPolicy,
        acknowledge_legacy_migration: bool,
    ) -> PolicyChange {
        PolicyChange {
            policy,
            acknowledged,
            expected_policy,
            acknowledge_legacy_migration,
        }
    }

    #[tokio::test]
    async fn missing_policy_defaults_to_all_checks_enabled() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[project("docker-compose")]])
            .append_query_results([Vec::<compose_security_policies::Model>::new()])
            .into_connection();
        assert_eq!(
            read(&db, 7).await.unwrap(),
            ComposeSecurityPolicy::default()
        );
    }

    #[tokio::test]
    async fn read_returns_saved_exceptions() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[project("docker-compose")]])
            .append_query_results([[row(granted())]])
            .into_connection();
        assert_eq!(read(&db, 7).await.unwrap(), granted());
    }

    #[tokio::test]
    async fn missing_project_and_wrong_preset_are_distinct() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<&str, Value>>::new()])
            .into_connection();
        assert!(matches!(
            read(&db, 7).await,
            Err(ComposeSecurityError::NotFound { project_id: 7 })
        ));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[project("dockerfile")]])
            .into_connection();
        assert!(matches!(
            read(&db, 7).await,
            Err(ComposeSecurityError::NotCompose { project_id: 7 })
        ));
    }

    #[tokio::test]
    async fn database_failure_never_defaults_to_an_empty_policy() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[project("docker-compose")]])
            .append_query_errors([sea_orm::DbErr::Custom("policy read failed".into())])
            .into_connection();
        assert!(matches!(
            read(&db, 7).await,
            Err(ComposeSecurityError::Database {
                project_id: 7,
                operation: "read",
                ..
            })
        ));
    }

    #[tokio::test]
    async fn new_exception_requires_acknowledgement_and_rolls_back() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[project("docker-compose")]])
            .append_query_results([Vec::<compose_security_policies::Model>::new()])
            .into_connection();
        assert!(matches!(
            update(
                &db,
                7,
                1,
                change(granted(), false, ComposeSecurityPolicy::default(), false),
                &Clearance::Settled
            )
            .await,
            Err(ComposeSecurityError::AcknowledgementRequired { project_id: 7 })
        ));
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("ROLLBACK"));
        assert!(!log.contains("INSERT"));
    }

    #[tokio::test]
    async fn accepted_update_persists_policy_and_history_in_one_transaction() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[project("docker-compose")]])
            .append_query_results([Vec::<compose_security_policies::Model>::new()])
            .append_exec_results([
                MockExecResult {
                    last_insert_id: 7,
                    rows_affected: 1,
                },
                MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                },
            ])
            .into_connection();
        assert_eq!(
            update(
                &db,
                7,
                1,
                change(granted(), true, ComposeSecurityPolicy::default(), false),
                &Clearance::Settled
            )
            .await
            .unwrap(),
            ComposeSecurityPolicy::default()
        );
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("compose_security_policies"));
        assert!(log.contains("compose_security_policy_changes"));
        assert!(log.contains("COMMIT"));
    }

    #[tokio::test]
    async fn history_failure_rolls_back_the_grant() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[project("docker-compose")]])
            .append_query_results([Vec::<compose_security_policies::Model>::new()])
            .append_exec_results([MockExecResult {
                last_insert_id: 7,
                rows_affected: 1,
            }])
            .append_exec_errors([sea_orm::DbErr::Custom("history unavailable".into())])
            .into_connection();
        assert!(matches!(
            update(
                &db,
                7,
                1,
                change(granted(), true, ComposeSecurityPolicy::default(), false),
                &Clearance::Settled
            )
            .await,
            Err(ComposeSecurityError::Database {
                operation: "record grant history for",
                ..
            })
        ));
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("ROLLBACK"));
        assert!(!log.contains("COMMIT"));
    }

    #[tokio::test]
    async fn restoring_checks_does_not_require_risk_acceptance() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[project("docker-compose")]])
            .append_query_results([[row(granted())]])
            .append_exec_results([
                MockExecResult {
                    last_insert_id: 7,
                    rows_affected: 1,
                },
                MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                },
            ])
            .into_connection();
        assert_eq!(
            update(
                &db,
                7,
                1,
                change(ComposeSecurityPolicy::default(), false, granted(), false),
                &Clearance::Settled
            )
            .await
            .unwrap(),
            granted()
        );
    }
    #[tokio::test]
    async fn stale_editor_cannot_restore_a_revoked_privileged_exception() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[project("docker-compose")]])
            .append_query_results([[row(ComposeSecurityPolicy::default())]])
            .into_connection();
        let stale = ComposeSecurityPolicy {
            disabled_checks: [ComposeSecurityCheck::Privileged].into(),
        };
        let mut proposed = stale.clone();
        proposed
            .disabled_checks
            .insert(ComposeSecurityCheck::Extends);
        assert!(matches!(
            update(
                &db,
                7,
                1,
                change(proposed, true, stale, false),
                &Clearance::Settled
            )
            .await,
            Err(ComposeSecurityError::Conflict { project_id: 7 })
        ));
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("ROLLBACK"));
        assert!(!log.contains("INSERT"));
    }
    /// ADR-136: approvals were off when the gate looked, and are on by the
    /// time the policy is written.
    #[tokio::test]
    async fn a_policy_nobody_was_asked_about_is_refused_once_approvals_are_on() {
        let now = chrono::Utc::now();
        let settings = temps_entities::approval_settings::Model {
            id: temps_entities::approval_settings::SETTINGS_ROW_ID,
            enabled: true,
            approver_mfa_min_age_hours: 24,
            request_ttl_hours: 24,
            updated_by: None,
            created_at: now,
            updated_at: now,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[project("docker-compose")]])
            .append_query_results([Vec::<compose_security_policies::Model>::new()])
            .append_query_results([[settings]])
            .into_connection();
        let error = update(
            &db,
            7,
            1,
            change(granted(), true, ComposeSecurityPolicy::default(), false),
            &Clearance::NotAsked {
                action: "change_compose_security",
            },
        )
        .await
        .expect_err("it needs a second person by now");
        assert!(
            matches!(
                error,
                ComposeSecurityError::Clearance(temps_core::ClearanceRefused::NowRequired { .. })
            ),
            "{error:?}"
        );
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("ROLLBACK"));
        assert!(!log.contains("INSERT"));
    }
    #[tokio::test]
    async fn durable_legacy_notice_reads_pending_completed_and_database_failure() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[compose_security_legacy_migrations::Model { project_id: 7 }]])
            .append_query_results([Vec::<compose_security_legacy_migrations::Model>::new()])
            .append_query_errors([sea_orm::DbErr::Custom(
                "migration notice unavailable".into(),
            )])
            .into_connection();
        assert!(legacy_migration_pending(&db, 7).await.unwrap());
        assert!(!legacy_migration_pending(&db, 7).await.unwrap());
        assert!(matches!(
            legacy_migration_pending(&db, 7).await,
            Err(ComposeSecurityError::Database {
                operation: "read legacy migration for",
                ..
            })
        ));
    }
}
