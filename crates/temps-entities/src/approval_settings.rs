// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The instance's second-person approval settings (ADR-136).
//!
//! One row with `id = 1`, created by the migration with approvals off. No row
//! means the same defaults.

use sea_orm::entity::prelude::*;
use sea_orm::{DatabaseConnection, DatabaseTransaction, QuerySelect, TransactionTrait};
use serde::{Deserialize, Serialize};
use temps_core::{Clearance, ClearanceRefused, DBDateTime};

/// The only row's id; a `CHECK` on the table allows no other.
pub const SETTINGS_ROW_ID: i32 = 1;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "approval_settings")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: i32,
    /// Whether the gated actions wait for a second person. Defaults to `false`.
    pub enabled: bool,
    /// How long an account's second factor must have been enrolled before it
    /// can approve, in hours. Defaults to 24; 0 lets a new factor approve at once.
    pub approver_mfa_min_age_hours: i32,
    /// How long a request waits for a decision before it expires, in hours.
    /// Defaults to 24.
    pub request_ttl_hours: i32,
    /// The administrator who last saved the settings.
    pub updated_by: Option<i32>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

/// Whether approvals are on, in a transaction that is about to commit a
/// change nobody was asked about. The row stays share-locked until the
/// transaction ends, so approvals are turned on either before this, and it
/// answers `true`, or after the change has committed.
///
/// Taken after the change's own row locks. The transaction that saves the
/// settings waits for no lock while it holds this row.
pub async fn enabled_for_write<C: ConnectionTrait>(transaction: &C) -> Result<bool, DbErr> {
    Ok(Entity::find_by_id(SETTINGS_ROW_ID)
        .lock_shared()
        .one(transaction)
        .await?
        .is_some_and(|settings| settings.enabled))
}

/// [`confirm`]'s answer for a caller whose error type says which operation
/// a database error came from, and so has no `From<DbErr>`.
#[derive(Debug, thiserror::Error)]
pub enum ConfirmError {
    #[error(transparent)]
    Refused(#[from] ClearanceRefused),
    #[error(transparent)]
    Database(#[from] DbErr),
}

/// Confirm a gate's answer where the change is written (ADR-136 D5): in the
/// write's transaction, once it holds the rows it changes and before it
/// commits.
///
/// - An approved change is refused when its target is no longer what the
///   approver read about; `now` is the fingerprint of the locked target.
/// - A change nobody was asked about is refused when approvals are on by now.
/// - A settled one reads nothing.
///
/// The instance's setting is a floor here: a replacement
/// `SensitiveActionAuthorizer` may ask for more than the default one, and
/// what it lets through unasked still needs approvals to be off.
pub async fn confirm<C, E>(
    clearance: &Clearance,
    transaction: &C,
    now: impl FnOnce() -> String,
) -> Result<(), E>
where
    C: ConnectionTrait,
    E: From<ClearanceRefused> + From<DbErr>,
{
    clearance.ensure_current(now)?;
    if let Some(action) = clearance.not_asked() {
        if enabled_for_write(transaction).await? {
            return Err(ClearanceRefused::NowRequired {
                action: action.to_string(),
            }
            .into());
        }
    }
    Ok(())
}

/// How long an approved change waits for one database lock, in milliseconds.
/// A change that is stopped while it waits keeps the locks it holds until
/// PostgreSQL has answered that wait, because the rollback is sent after it.
/// Every lock a gated write waits for is held for one short transaction.
const LOCK_WAIT_MS: u32 = 60_000;

/// Begin the transaction a gate cleared. Each lock an approved change waits
/// for in it is given up after [`LOCK_WAIT_MS`], or sooner where the database
/// is set to. One whose write has started is not stopped any more, and waits
/// like any other: giving up would leave it half made.
pub async fn begin_cleared(
    db: &DatabaseConnection,
    clearance: &Clearance,
) -> Result<DatabaseTransaction, DbErr> {
    let transaction = db.begin().await?;
    if clearance.can_be_stopped() {
        // For this transaction only. The view has the setting in
        // milliseconds, where 0 is no limit.
        transaction
            .execute_unprepared(&format!(
                "SELECT set_config('lock_timeout', '{LOCK_WAIT_MS}', true) FROM pg_settings \
                 WHERE name = 'lock_timeout' AND setting::bigint NOT BETWEEN 1 AND {LOCK_WAIT_MS}"
            ))
            .await?;
    }
    Ok(transaction)
}

/// Commit what a gate cleared. This is where an approved change starts its
/// write: nothing is left to wait for, and when its time is over everything
/// before this is rolled back.
pub async fn commit_cleared<E>(
    transaction: DatabaseTransaction,
    clearance: &Clearance,
) -> Result<(), E>
where
    E: From<ClearanceRefused> + From<DbErr>,
{
    if let Err(refused) = clearance.start() {
        // Before the answer, so that the locks are free when it arrives.
        transaction.rollback().await?;
        return Err(refused.into());
    }
    transaction.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};

    use super::*;

    #[derive(Debug, PartialEq)]
    enum Refused {
        Clearance(ClearanceRefused),
        Database,
    }
    impl From<ClearanceRefused> for Refused {
        fn from(refused: ClearanceRefused) -> Self {
            Self::Clearance(refused)
        }
    }
    impl From<DbErr> for Refused {
        fn from(_: DbErr) -> Self {
            Self::Database
        }
    }

    fn row(enabled: bool) -> Model {
        let now = chrono::Utc::now();
        Model {
            id: SETTINGS_ROW_ID,
            enabled,
            approver_mfa_min_age_hours: 24,
            request_ttl_hours: 24,
            updated_by: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn not_asked() -> Clearance {
        Clearance::NotAsked {
            action: "create_user",
        }
    }

    #[tokio::test]
    async fn a_change_nobody_was_asked_about_is_refused_once_approvals_are_on() {
        for (stored, expected) in [
            (vec![row(false)], Ok(())),
            (vec![], Ok(())),
            (
                vec![row(true)],
                Err(Refused::Clearance(ClearanceRefused::NowRequired {
                    action: "create_user".to_string(),
                })),
            ),
        ] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([stored])
                .into_connection();
            assert_eq!(confirm(&not_asked(), &db, String::new).await, expected);
            let log = format!("{:?}", db.into_transaction_log());
            assert!(log.contains("FOR SHARE"), "held until the commit: {log}");
        }
    }

    #[tokio::test]
    async fn settings_that_cannot_be_read_refuse_the_change() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("unavailable".to_string())])
            .into_connection();
        assert_eq!(
            confirm(&not_asked(), &db, String::new).await,
            Err(Refused::Database)
        );
    }

    /// The database has no answer prepared, so a read fails the test.
    #[tokio::test]
    async fn a_settled_or_approved_change_does_not_read_the_settings() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let approved = Clearance::Approved {
            request_id: 3,
            action: "create_user".to_string(),
            held_state: Some("then".to_string()),
            run: Default::default(),
        };
        assert_eq!(
            confirm::<_, Refused>(&Clearance::Settled, &db, || panic!("nothing to compare")).await,
            Ok(())
        );
        assert_eq!(
            confirm::<_, Refused>(&approved, &db, || "then".to_string()).await,
            Ok(())
        );
        assert!(matches!(
            confirm::<_, Refused>(&approved, &db, || "now".to_string()).await,
            Err(Refused::Clearance(ClearanceRefused::Stale {
                request_id: 3,
                ..
            }))
        ));
    }

    /// Writes a row in a transaction `clearance` covers, and returns what
    /// answered and the statements that were sent.
    async fn written(clearance: &Clearance) -> (Result<(), Refused>, String) {
        let done = MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([done.clone(), done])
            .into_connection();
        let transaction = begin_cleared(&db, clearance).await.unwrap();
        transaction
            .execute_unprepared("UPDATE projects SET name = 'shop'")
            .await
            .unwrap();
        let answer = commit_cleared(transaction, clearance).await;
        (answer, format!("{:?}", db.into_transaction_log()))
    }

    #[tokio::test]
    async fn an_approved_change_starts_where_it_is_committed() {
        let change = temps_core::ApprovedChange::new(3, "create_user");
        let approved = Clearance::approved(&change);
        let (answer, log) = written(&approved).await;
        assert_eq!(answer, Ok(()));
        assert!(log.contains("COMMIT") && !log.contains("ROLLBACK"), "{log}");
        assert!(!change.run().end(), "its approval waits for it");

        let late = temps_core::ApprovedChange::new(3, "create_user");
        assert!(late.run().end());
        let (answer, log) = written(&Clearance::approved(&late)).await;
        assert!(matches!(
            answer,
            Err(Refused::Clearance(ClearanceRefused::RunEnded {
                request_id: 3,
                ..
            }))
        ));
        assert!(log.contains("ROLLBACK") && !log.contains("COMMIT"), "{log}");
    }

    /// Anybody else is waiting for the answer, and waits as before. So does
    /// the next step of an approved change that has made its first.
    #[tokio::test]
    async fn only_an_approved_change_that_can_be_stopped_gives_up_waiting_for_a_lock() {
        let approved = || Clearance::approved(&temps_core::ApprovedChange::new(3, "create_user"));
        let started = approved();
        started.start().unwrap();
        for (clearance, limited) in [
            (approved(), true),
            (started, false),
            (not_asked(), false),
            (Clearance::Settled, false),
        ] {
            let (answer, log) = written(&clearance).await;
            assert_eq!(answer, Ok(()));
            assert_eq!(log.contains("set_config('lock_timeout'"), limited, "{log}");
        }
    }
}
