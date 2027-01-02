// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The environment lock every new deployment is inserted under, and what is
//! checked under it for a deployment a person starts by hand.

use super::*;
use temps_core::Clearance;
use temps_entities::approval_settings::{self, ConfirmError};

/// Lock the environment row that orders deployment generations. All code paths
/// that insert a deployment must take this lock before assigning `created_at`
/// and inserting, so failover recovery can reliably detect newer user work.
///
/// A deployment started by hand takes it through [`lock_environment_to_deploy`].
pub(crate) async fn lock_environment_for_deployment_generation(
    transaction: &DatabaseTransaction,
    project_id: i32,
    environment_id: i32,
) -> Result<environments::Model, DbErr> {
    environments::Entity::find_by_id(environment_id)
        .filter(environments::Column::ProjectId.eq(project_id))
        .filter(environments::Column::DeletedAt.is_null())
        .lock(sea_orm::sea_query::LockType::Update)
        .one(transaction)
        .await?
        .ok_or_else(|| {
            DbErr::RecordNotFound(format!(
                "environment {environment_id} for project {project_id} was not found or is deleted"
            ))
        })
}

/// Nobody was asked about a deployment started by hand: the environment was
/// not protected, or approvals were off, when the request was checked.
pub(crate) const NOBODY_ASKED: Clearance = Clearance::NotAsked {
    action: "deploy_to_protected_environment",
};

/// Why a deployment started by hand was not created.
#[derive(Debug, Error)]
pub enum DeploymentInsertError {
    #[error(
        "could not create a deployment in environment {environment_id} of project {project_id}: \
         {source}"
    )]
    Database {
        project_id: i32,
        environment_id: i32,
        #[source]
        source: DbErr,
    },
    /// The project's next deployment number (the `<n>` in its `<project>-<n>`
    /// slug) could not be allocated. Nothing was created.
    #[error("could not allocate the next deployment number for project {project_id}: {source}")]
    Number {
        project_id: i32,
        #[source]
        source: DbErr,
    },
    /// Protection or approvals were turned on after the request was checked.
    #[error(
        "environment '{environment_name}' ({environment_id}) of project {project_id} is protected \
         and second-person approvals are on, and nobody approved this deployment"
    )]
    NeedsSecondPerson {
        project_id: i32,
        environment_id: i32,
        environment_name: String,
    },
    /// The deployment was approved, and its approval's time is over.
    #[error(transparent)]
    Clearance(#[from] temps_core::ClearanceRefused),
}

impl DeploymentInsertError {
    pub(crate) fn is_unique_violation(&self) -> bool {
        matches!(self, Self::Database { source, .. } if is_unique_violation(source))
    }
}

/// [`lock_environment_for_deployment_generation`] for a deployment a person
/// starts by hand, refused when it needs a second person who was not asked.
///
/// The handler checked that when the request arrived. The archive an upload
/// streams can take as long as its sender likes after that, so protection or
/// approvals turned on meanwhile would be passed by. A save of the
/// environment's settings takes the same lock, so its protection cannot change
/// between this check and the insert.
pub(crate) async fn lock_environment_to_deploy(
    transaction: &DatabaseTransaction,
    project_id: i32,
    environment_id: i32,
    clearance: &Clearance,
) -> Result<environments::Model, DeploymentInsertError> {
    let database = |source: DbErr| DeploymentInsertError::Database {
        project_id,
        environment_id,
        source,
    };
    let environment =
        lock_environment_for_deployment_generation(transaction, project_id, environment_id)
            .await
            .map_err(database)?;
    if clearance.not_asked().is_some() {
        refuse_unasked(transaction, &environment).await?;
    }
    Ok(environment)
}

/// Refuse a deployment nobody was asked about when its locked `environment`
/// is protected and approvals are on. An unprotected environment never reads
/// the settings.
pub(crate) async fn refuse_unasked(
    transaction: &DatabaseTransaction,
    environment: &environments::Model,
) -> Result<(), DeploymentInsertError> {
    let (project_id, environment_id) = (environment.project_id, environment.id);
    if environment.protected
        && temps_entities::approval_settings::enabled_for_write(transaction)
            .await
            .map_err(|source| DeploymentInsertError::Database {
                project_id,
                environment_id,
                source,
            })?
    {
        warn!(
            project_id,
            environment_id,
            "Refused a deployment: its environment needs a second person since the request was \
             checked"
        );
        return Err(DeploymentInsertError::NeedsSecondPerson {
            project_id,
            environment_id,
            environment_name: environment.name.clone(),
        });
    }
    Ok(())
}

/// Insert a deployment a person started by hand, under
/// [`lock_environment_to_deploy`]. An approved one starts here: it is not
/// created once its approval's time is over.
///
/// Its slug, `<slug_prefix>-<n>`, is set here, in the same transaction. The
/// number comes from a row every deployment of the project writes, so a wait
/// for it has the limit of this transaction, and it is taken last, so that
/// waiting for the environment does not hold up the project's others.
pub(crate) async fn insert_deployment_with_generation_lock(
    db: &temps_database::DbConnection,
    project_id: i32,
    environment_id: i32,
    clearance: &Clearance,
    slug_prefix: &str,
    mut deployment: deployments::ActiveModel,
) -> Result<deployments::Model, DeploymentInsertError> {
    let database = |source: DbErr| DeploymentInsertError::Database {
        project_id,
        environment_id,
        source,
    };
    let transaction = approval_settings::begin_cleared(db, clearance)
        .await
        .map_err(database)?;
    lock_environment_to_deploy(&transaction, project_id, environment_id, clearance).await?;
    deployment.slug =
        Set(numbering::allocate_deployment_slug(&transaction, project_id, slug_prefix).await?);
    let generation_time = chrono::Utc::now();
    deployment.created_at = Set(generation_time);
    deployment.updated_at = Set(generation_time);
    let deployment = deployment.insert(&transaction).await.map_err(database)?;
    approval_settings::commit_cleared::<ConfirmError>(transaction, clearance)
        .await
        .map_err(|error| match error {
            ConfirmError::Refused(refused) => refused.into(),
            ConfirmError::Database(source) => database(source),
        })?;
    Ok(deployment)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseConnection, MockDatabase};

    fn environment(protected: bool) -> environments::Model {
        serde_json::from_value(serde_json::json!({
            "id": 9, "project_id": 5, "name": "production", "slug": "production",
            "subdomain": "shop-production", "host": "shop.example.test", "upstreams": [],
            "created_at": chrono::Utc::now(), "updated_at": chrono::Utc::now(),
            "is_preview": false, "protected": protected, "sleeping": false
        }))
        .unwrap()
    }

    fn settings(enabled: bool) -> approval_settings::Model {
        let now = chrono::Utc::now();
        approval_settings::Model {
            id: approval_settings::SETTINGS_ROW_ID,
            enabled,
            approver_mfa_min_age_hours: 24,
            request_ttl_hours: 24,
            updated_by: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn approved() -> temps_core::ApprovedChange {
        temps_core::ApprovedChange::new(3, "deploy_to_protected_environment")
    }

    async fn lock(
        db: &DatabaseConnection,
        clearance: &Clearance,
    ) -> Result<environments::Model, DeploymentInsertError> {
        let transaction = db.begin().await.unwrap();
        lock_environment_to_deploy(&transaction, 5, 9, clearance).await
    }

    fn locking(protected: bool) -> MockDatabase {
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![environment(protected)]])
    }

    #[tokio::test]
    async fn an_environment_protected_since_the_check_needs_a_second_person() {
        let db = locking(true)
            .append_query_results([vec![settings(true)]])
            .into_connection();
        let error = lock(&db, &NOBODY_ASKED)
            .await
            .expect_err("nobody approved it");
        assert!(
            matches!(
                &error,
                DeploymentInsertError::NeedsSecondPerson {
                    project_id: 5,
                    environment_id: 9,
                    environment_name,
                } if environment_name == "production"
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn what_a_second_person_approved_is_not_asked_about_again() {
        // No settings to read: asking again would fail the call.
        lock(
            &locking(true).into_connection(),
            &Clearance::approved(&approved()),
        )
        .await
        .expect("approved");
    }

    #[tokio::test]
    async fn protection_changes_nothing_while_approvals_are_off() {
        for stored in [None, Some(false)] {
            let db = locking(true)
                .append_query_results([stored.map(settings).into_iter().collect::<Vec<_>>()])
                .into_connection();
            lock(&db, &NOBODY_ASKED).await.expect("approvals off");
        }
    }

    #[tokio::test]
    async fn an_unprotected_environment_never_reads_the_settings() {
        lock(&locking(false).into_connection(), &NOBODY_ASKED)
            .await
            .expect("not protected");
    }

    #[tokio::test]
    async fn unreadable_settings_refuse_the_deployment() {
        let db = locking(true)
            .append_query_errors([DbErr::Custom("connection reset".to_string())])
            .into_connection();
        let error = lock(&db, &NOBODY_ASKED)
            .await
            .expect_err("an unreadable setting must not read as off");
        assert!(
            matches!(
                error,
                DeploymentInsertError::Database {
                    environment_id: 9,
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_refused_deployment_is_not_inserted() {
        let db = locking(true)
            .append_query_results([vec![settings(true)]])
            .into_connection();
        insert_deployment_with_generation_lock(
            &db,
            5,
            9,
            &NOBODY_ASKED,
            "shop",
            <deployments::ActiveModel as Default>::default(),
        )
        .await
        .expect_err("nobody approved it");
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("FOR UPDATE"), "{log}");
        assert!(!log.contains("INSERT"), "{log}");
        assert!(log.contains("ROLLBACK"), "{log}");
    }

    /// The number comes from a row every deployment of the project writes, so
    /// it is not held while this one waits for its environment. The mock
    /// cannot tell the transaction from its pool: that the number is given
    /// back with a refused deployment is checked against PostgreSQL in
    /// `job_processor`.
    #[tokio::test]
    async fn a_deployment_is_numbered_once_it_holds_its_environment() {
        let limited = sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let db = locking(true)
            .append_exec_results([limited])
            .append_query_results([[std::collections::BTreeMap::from([(
                "last_number",
                sea_orm::Value::from(7_i64),
            )])]])
            .append_query_errors([DbErr::Custom("connection reset".to_string())])
            .into_connection();
        insert_deployment_with_generation_lock(
            &db,
            5,
            9,
            &Clearance::approved(&approved()),
            "shop",
            <deployments::ActiveModel as Default>::default(),
        )
        .await
        .expect_err("the insert fails");
        let log = format!("{:?}", db.into_transaction_log());
        let mut before = 0;
        for next in [
            "set_config('lock_timeout'",
            "FOR UPDATE",
            "UPDATE project_deployment_counters",
            "INSERT INTO",
            "shop-7",
            "ROLLBACK",
        ] {
            let at = log.find(next).unwrap_or_else(|| panic!("{next}: {log}"));
            assert!(before < at, "{next}: {log}");
            before = at;
        }
    }

    /// Looking up images and workers can take long. A rollback or promotion
    /// that started before that could no longer be stopped while it only
    /// prepares; the insert above starts it, and `trigger_pipeline_inner` a
    /// queued rebuild (ADR-136).
    #[test]
    fn a_rollback_or_promotion_only_starts_where_it_is_made() {
        for (source, looks) in [
            (include_str!("rollback.rs"), "rollback"),
            (include_str!("promote.rs"), "promote"),
        ] {
            assert!(source.contains("clearance.still_current("), "{looks}");
            assert!(!source.contains("clearance.ensure_current("), "{looks}");
            assert!(!source.contains("clearance.start("), "{looks}");
        }
    }
}
