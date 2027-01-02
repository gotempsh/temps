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
    compose_security::{ComposeSecurityCheck, ComposeSecurityPolicy},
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
    /// The control plane's own host policy file pins a check the request
    /// asked to disable (ADR-135). Nothing is stored.
    #[error("Compose security settings for project {project_id} were not saved: {source}")]
    PinnedByHostPolicy {
        project_id: i32,
        #[source]
        source: temps_host_policy::PinnedComposeException,
    },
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
        let error = match error {
            // The refusal keeps its own type, code and list of checks, so a
            // client can show which switch the server will not accept.
            ComposeSecurityError::PinnedByHostPolicy { source, .. } => return source.into(),
            other => other,
        };
        let status = match &error {
            ComposeSecurityError::Clearance(refused) => return Problem::from(refused.clone()),
            ComposeSecurityError::Conflict { .. } => StatusCode::CONFLICT,
            ComposeSecurityError::NotFound { .. } => StatusCode::NOT_FOUND,
            ComposeSecurityError::NotCompose { .. }
            | ComposeSecurityError::AcknowledgementRequired { .. }
            | ComposeSecurityError::PinnedByHostPolicy { .. } => StatusCode::BAD_REQUEST,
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
    host_policy: &temps_host_policy::LocalHostPolicy,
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
    // ADR-135: no new exception is stored for a check this server's own host
    // policy file pins, whoever asks. One stored before the pin may stay: it
    // applies nowhere while the pin lasts, and only a request that leaves it
    // out removes it. Compared with the row under this transaction's lock,
    // not with what the editor says was stored.
    host_policy
        .ensure_exceptions_storable(&policy, &previous)
        .map_err(|source| ComposeSecurityError::PinnedByHostPolicy { project_id, source })?;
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

/// What the control plane's own host policy file does to a project's Compose
/// security settings (ADR-135): the checks it pins, and the stored exceptions
/// that no longer apply because of it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposeHostPolicyReport {
    /// Checks this server pins, in catalog order. An exception for one of
    /// them is refused at save time and ignored at deploy time.
    pub pinned_checks: Vec<ComposeSecurityCheck>,
    /// Exceptions stored for the project whose check is now pinned. They stay
    /// in the database and stop applying.
    pub inactive_exceptions: Vec<ComposeSecurityCheck>,
    /// Why, and how to change it. `None` when nothing is pinned.
    pub notice: Option<String>,
}

/// Compare a project's stored policy with this server's host policy.
pub fn host_policy_report(
    host_policy: &temps_host_policy::LocalHostPolicy,
    stored: &ComposeSecurityPolicy,
    catalog: impl IntoIterator<Item = ComposeSecurityCheck>,
) -> ComposeHostPolicyReport {
    let pins = host_policy.policy().compose_pins();
    let pinned_checks: Vec<ComposeSecurityCheck> = catalog
        .into_iter()
        .filter(|check| pins.pins(*check))
        .collect();
    let notice = (!pinned_checks.is_empty()).then(|| {
        format!(
            "Pinned by the host policy on {}. {}",
            host_policy.node(),
            temps_host_policy::HOST_POLICY_CHANGE_INSTRUCTIONS
        )
    });
    ComposeHostPolicyReport {
        pinned_checks,
        inactive_exceptions: host_policy.policy().pinned_exceptions(stored),
        notice,
    }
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
/// it. It holds only what those routes need, so they do not depend on the
/// whole project service.
pub struct ComposeSecurityService {
    db: std::sync::Arc<temps_database::DbConnection>,
    /// The control plane's own host policy file (ADR-135). Required, so a
    /// wiring mistake cannot read as "no restrictions".
    host_policy: temps_host_policy::LocalHostPolicy,
}

impl ComposeSecurityService {
    pub fn new(
        db: std::sync::Arc<temps_database::DbConnection>,
        host_policy: temps_host_policy::LocalHostPolicy,
    ) -> Self {
        Self { db, host_policy }
    }

    /// What this server's host policy does to `stored`: the checks it pins
    /// and the stored exceptions that stopped applying.
    pub fn host_policy_report(
        &self,
        stored: &ComposeSecurityPolicy,
        catalog: impl IntoIterator<Item = ComposeSecurityCheck>,
    ) -> ComposeHostPolicyReport {
        host_policy_report(&self.host_policy, stored, catalog)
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
        update(
            self.db.as_ref(),
            project_id,
            actor,
            change,
            &self.host_policy,
            clearance,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Value};
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use temps_host_policy::{ComposePins, HostPolicy, LocalHostPolicy};

    fn no_file() -> LocalHostPolicy {
        LocalHostPolicy::unrestricted()
    }
    fn pinning(checks: &[ComposeSecurityCheck]) -> LocalHostPolicy {
        LocalHostPolicy::control_plane(Arc::new(HostPolicy::from_denials(
            [],
            ComposePins::Checks(checks.iter().copied().collect()),
        )))
    }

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
                &no_file(),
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
                &no_file(),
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
                &no_file(),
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
                &no_file(),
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
                &no_file(),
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
            &no_file(),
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
    async fn an_exception_the_host_policy_pins_is_refused_naming_the_check_and_stores_nothing() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[project("docker-compose")]])
            .append_query_results([Vec::<compose_security_policies::Model>::new()])
            .into_connection();
        let requested = ComposeSecurityPolicy {
            disabled_checks: [
                ComposeSecurityCheck::Privileged,
                ComposeSecurityCheck::Extends,
            ]
            .into(),
        };
        let error = update(
            &db,
            7,
            1,
            change(requested, true, ComposeSecurityPolicy::default(), false),
            &pinning(&[ComposeSecurityCheck::Privileged]),
            &Clearance::Settled,
        )
        .await
        .unwrap_err();
        match &error {
            ComposeSecurityError::PinnedByHostPolicy { project_id, source } => {
                assert_eq!(*project_id, 7);
                assert_eq!(source.checks, vec![ComposeSecurityCheck::Privileged]);
                assert_eq!(source.node, "control-plane");
            }
            other => panic!("expected PinnedByHostPolicy, got {other:?}"),
        }
        let problem: Problem = error.into();
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
        assert_eq!(
            problem.body["code"],
            temps_host_policy::PINNED_COMPOSE_EXCEPTION_CODE
        );
        assert_eq!(problem.body["checks"], serde_json::json!(["privileged"]));
        let detail = problem.body["detail"].as_str().unwrap();
        assert!(detail.contains("`privileged`"), "{detail}");
        assert!(!detail.contains("`extends`"), "{detail}");
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("ROLLBACK"));
        assert!(!log.contains("INSERT"));
    }

    /// The host's file may pin a check while the request waits: a second
    /// person's approval (ADR-136) does not stand in for the host's (ADR-135).
    #[tokio::test]
    async fn an_approved_exception_is_still_refused_where_the_host_policy_pins_it() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[project("docker-compose")]])
            .append_query_results([Vec::<compose_security_policies::Model>::new()])
            .into_connection();
        let requested = ComposeSecurityPolicy {
            disabled_checks: [ComposeSecurityCheck::Privileged].into(),
        };
        let error = update(
            &db,
            7,
            1,
            change(requested, true, ComposeSecurityPolicy::default(), false),
            &pinning(&[ComposeSecurityCheck::Privileged]),
            &Clearance::Approved {
                request_id: 41,
                action: "change_compose_security".to_string(),
                held_state: None,
                run: Default::default(),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ComposeSecurityError::PinnedByHostPolicy { project_id: 7, .. }
        ));
        assert!(!format!("{:?}", db.into_transaction_log()).contains("INSERT"));
    }

    #[tokio::test]
    async fn the_same_request_is_stored_when_no_host_policy_pins_the_check() {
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
        let requested = ComposeSecurityPolicy {
            disabled_checks: [ComposeSecurityCheck::Privileged].into(),
        };
        // A host that pins a different check does not refuse this one.
        update(
            &db,
            7,
            1,
            change(requested, true, ComposeSecurityPolicy::default(), false),
            &pinning(&[ComposeSecurityCheck::DockerSocket]),
            &Clearance::Settled,
        )
        .await
        .unwrap();
        assert!(format!("{:?}", db.into_transaction_log()).contains("COMMIT"));
    }

    #[tokio::test]
    async fn a_stored_exception_that_is_now_pinned_can_still_be_removed() {
        let stored = ComposeSecurityPolicy {
            disabled_checks: [
                ComposeSecurityCheck::Privileged,
                ComposeSecurityCheck::Extends,
            ]
            .into(),
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[project("docker-compose")]])
            .append_query_results([[row(stored.clone())]])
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
        let host = pinning(&[ComposeSecurityCheck::Privileged]);
        // Leaving the pinned exception out removes it.
        assert_eq!(
            update(
                &db,
                7,
                1,
                change(granted(), false, stored.clone(), false),
                &host,
                &Clearance::Settled
            )
            .await
            .unwrap(),
            stored
        );
    }

    /// An unrelated change must not cost the project an exception a host only
    /// suspended: the request carries it along and it is stored again.
    #[tokio::test]
    async fn an_unrelated_save_keeps_the_stored_exception_a_pin_suspended() {
        let stored = ComposeSecurityPolicy {
            disabled_checks: [
                ComposeSecurityCheck::Privileged,
                ComposeSecurityCheck::Extends,
            ]
            .into(),
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[project("docker-compose")]])
            .append_query_results([[row(stored.clone())]])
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
        let requested = ComposeSecurityPolicy {
            disabled_checks: [ComposeSecurityCheck::Privileged].into(),
        };
        update(
            &db,
            7,
            1,
            change(requested, false, stored, false),
            &pinning(&[ComposeSecurityCheck::Privileged]),
            &Clearance::Settled,
        )
        .await
        .unwrap();
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("COMMIT"));
        let saved = log
            .split("INSERT INTO")
            .skip(1)
            .find(|statement| statement.contains("compose_security_policies"))
            .expect("the policy is saved");
        assert!(saved.contains("privileged"), "{saved}");
        assert!(!saved.contains("extends"), "{saved}");
    }

    /// The editor's claim of what was stored does not let a pinned exception
    /// in: only the stored row counts.
    #[tokio::test]
    async fn a_pinned_exception_is_refused_even_if_the_editor_claims_it_was_stored() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[project("docker-compose")]])
            .append_query_results([Vec::<compose_security_policies::Model>::new()])
            .into_connection();
        let claimed = ComposeSecurityPolicy {
            disabled_checks: [ComposeSecurityCheck::Privileged].into(),
        };
        let error = update(
            &db,
            7,
            1,
            change(claimed.clone(), true, claimed, false),
            &pinning(&[ComposeSecurityCheck::Privileged]),
            &Clearance::Settled,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ComposeSecurityError::PinnedByHostPolicy { project_id: 7, .. }
        ));
        assert!(!format!("{:?}", db.into_transaction_log()).contains("INSERT"));
    }

    #[test]
    fn the_report_lists_pinned_checks_and_stored_exceptions_that_stopped_applying() {
        let catalog = [
            ComposeSecurityCheck::Extends,
            ComposeSecurityCheck::Privileged,
            ComposeSecurityCheck::DockerSocket,
        ];
        let stored = ComposeSecurityPolicy {
            disabled_checks: [
                ComposeSecurityCheck::Privileged,
                ComposeSecurityCheck::Extends,
            ]
            .into(),
        };
        // No file: nothing pinned, nothing inactive, no notice.
        assert_eq!(
            host_policy_report(&no_file(), &stored, catalog),
            ComposeHostPolicyReport::default()
        );
        let report = host_policy_report(
            &pinning(&[
                ComposeSecurityCheck::Privileged,
                ComposeSecurityCheck::DockerSocket,
            ]),
            &stored,
            catalog,
        );
        assert_eq!(
            report.pinned_checks,
            vec![
                ComposeSecurityCheck::Privileged,
                ComposeSecurityCheck::DockerSocket
            ]
        );
        assert_eq!(
            report.inactive_exceptions,
            vec![ComposeSecurityCheck::Privileged]
        );
        let notice = report.notice.unwrap();
        assert!(notice.contains("control-plane"), "{notice}");
        assert!(notice.contains("restart"), "{notice}");
        // `all` pins the whole catalog.
        let all = LocalHostPolicy::control_plane(Arc::new(HostPolicy::from_denials(
            [],
            ComposePins::All,
        )));
        assert_eq!(
            host_policy_report(&all, &stored, catalog).pinned_checks,
            catalog.to_vec()
        );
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
