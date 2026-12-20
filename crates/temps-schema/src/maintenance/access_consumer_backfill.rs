// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Give the sessions and grants written before ADR-131 phase 2 their consumer
//! reference.

use super::access_foundation_backfill::{
    run_access_foundation_backfill_until, AccessFoundationBackfillSummary,
};
use crate::error::{SchemaError, SchemaResult};
use sea_orm::{ConnectionTrait, DatabaseConnection};
pub use temps_migrations::AccessConsumerBackfillSummary;

/// Fill the consumer reference of every older access session and grant, in
/// committed batches. Safe on every startup and a no-op once complete. Readers
/// derive the consumer of a row not filled yet from its sandbox, so run it
/// detached rather than before serving.
pub async fn run_access_consumer_backfill(
    db: &DatabaseConnection,
) -> SchemaResult<AccessConsumerBackfillSummary> {
    temps_migrations::backfill_access_consumer_references(db)
        .await
        .map_err(|source| SchemaError::AccessConsumerBackfill { source })
}

/// Like [`run_access_consumer_backfill`], but stops between batches once
/// `stop` says so, after the batch under way commits or rolls back.
pub async fn run_access_consumer_backfill_until(
    db: &DatabaseConnection,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> SchemaResult<AccessConsumerBackfillSummary> {
    temps_migrations::backfill_access_consumer_references_until(db, stop)
        .await
        .map_err(|source| SchemaError::AccessConsumerBackfill { source })
}

/// What one run of [`run_access_data_model_backfill_until`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AccessDataModelBackfillSummary {
    /// The copy of the access data that predates the foundation migration.
    pub foundation: AccessFoundationBackfillSummary,
    /// The consumer reference fill, once the copy is complete; `None` while
    /// it is not, or when the run was stopped before reaching it.
    pub consumers: Option<AccessConsumerBackfillSummary>,
    /// Phase 2's references were validated against existing rows by this run,
    /// which only happens once both steps above are complete.
    pub references_validated: bool,
    /// The run returned early, between batches or steps, because its caller
    /// asked it to stop.
    pub stopped: bool,
}

/// The access data model's work after the migrations commit, in order: copy
/// what predates the foundation migration, then fill the consumer reference
/// of older sessions and grants, then add phase 2's foreign keys and
/// validate its references against existing rows. Each step relies on the
/// one before (the references point at the copied consumers and
/// revisions), so a later step never starts before the earlier one is
/// complete. Checks `stop` before every transaction it starts (each batch,
/// each foreign key, each validation), so a stop waits for at most the one
/// under way, which always commits or rolls back first. Safe on every
/// startup, and a few catalog reads once complete.
pub async fn run_access_data_model_backfill_until(
    db: &DatabaseConnection,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> SchemaResult<AccessDataModelBackfillSummary> {
    let foundation = run_access_foundation_backfill_until(db, stop).await?;
    let mut summary = AccessDataModelBackfillSummary {
        foundation,
        stopped: foundation.stopped,
        ..Default::default()
    };
    if !foundation.complete {
        return Ok(summary);
    }
    if stop() {
        summary.stopped = true;
        return Ok(summary);
    }
    let consumers = run_access_consumer_backfill_until(db, stop).await?;
    summary.consumers = Some(consumers);
    // Pending only when a copy started again between the two steps (a
    // downgrade and upgrade meanwhile): the next run picks it up.
    if consumers.stopped || consumers.foundation_pending {
        summary.stopped = consumers.stopped;
        return Ok(summary);
    }
    if references_validated(db).await? {
        summary.references_validated = true;
        return Ok(summary);
    }
    if stop() {
        summary.stopped = true;
        return Ok(summary);
    }
    match temps_migrations::add_post_copy_foreign_keys(db, stop)
        .await
        .map_err(|source| SchemaError::AccessReferenceForeignKeys { source })?
    {
        temps_migrations::PostCopyForeignKeys::NotApplicable => return Ok(summary),
        temps_migrations::PostCopyForeignKeys::Stopped => {
            summary.stopped = true;
            return Ok(summary);
        }
        temps_migrations::PostCopyForeignKeys::Added => {}
    }
    // A row no revision can record fails validation on every run; name it
    // instead, so an operator can fix it.
    let unrecorded = temps_migrations::unrecorded_references(db)
        .await
        .map_err(|source| SchemaError::AccessReferenceCheck {
            operation: "look for grants and sessions whose version has no recorded revision",
            source,
        })?;
    if !unrecorded.is_empty() {
        return Err(SchemaError::AccessUnrecordedReferences {
            grants: unrecorded.grants,
            sessions: unrecorded.sessions,
        });
    }
    if !validate_access_references(db, stop).await? {
        summary.stopped = true;
        return Ok(summary);
    }
    summary.references_validated = true;
    Ok(summary)
}

/// Whether every constraint of phase 2's references is present and
/// validated: one catalog read, so a complete run does nothing else.
async fn references_validated(db: &DatabaseConnection) -> SchemaResult<bool> {
    let names: Vec<String> = temps_migrations::ACCESS_REFERENCE_CONSTRAINTS
        .iter()
        .map(|(constraint, _)| (*constraint).to_string())
        .collect();
    let expected = names.len() as i64;
    let row = db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS validated FROM pg_constraint c \
             JOIN pg_namespace n ON n.oid = c.connamespace \
             WHERE n.nspname = current_schema() AND c.conname = ANY($1) AND c.convalidated",
            [names.into()],
        ))
        .await
        .map_err(|source| SchemaError::AccessReferenceCheck {
            operation: "read which access reference constraints are validated",
            source,
        })?;
    let validated = row
        .map(|row| row.try_get::<i64>("", "validated"))
        .transpose()
        .map_err(|source| SchemaError::AccessReferenceCheck {
            operation: "decode which access reference constraints are validated",
            source,
        })?
        .unwrap_or(0);
    Ok(validated == expected)
}

/// How often an in-flight validation looks at `stop`.
const VALIDATION_STOP_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// How long a cancellation request may take, connection included.
const CANCEL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Asks PostgreSQL to cancel the statement backend `pid` runs. `Ok(true)`
/// when PostgreSQL accepted the request; `Err` names why it could not be
/// sent.
type CancelRequest =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, String>> + Send>>;

/// Cancel over a connection of its own, outside the pool: the validation
/// holds one of the pool's connections, and `temps migrate`'s pool has only
/// that one, so a cancel through the pool would wait for the validation it
/// is meant to stop.
fn cancel_over_own_connection(
    options: std::sync::Arc<sqlx::postgres::PgConnectOptions>,
) -> impl Fn(i32) -> CancelRequest + Send + Sync {
    move |pid| {
        let options = options.clone();
        Box::pin(async move {
            use sqlx::Connection;
            let request = async {
                let mut connection = sqlx::PgConnection::connect_with(&options).await?;
                let accepted: bool = sqlx::query_scalar("SELECT pg_cancel_backend($1)")
                    .bind(pid)
                    .fetch_one(&mut connection)
                    .await?;
                // Closing only tidies up; the request has been answered.
                let _ = connection.close().await;
                Ok::<bool, sqlx::Error>(accepted)
            };
            match tokio::time::timeout(CANCEL_TIMEOUT, request).await {
                Ok(Ok(accepted)) => Ok(accepted),
                Ok(Err(error)) => Err(format!("cancel of backend {pid} failed: {error}")),
                Err(_) => Err(format!(
                    "cancel of backend {pid} did not complete within {}s",
                    CANCEL_TIMEOUT.as_secs()
                )),
            }
        })
    }
}

/// The statements a validation sends, boxed so the future that awaits
/// them stays `Send` for every lifetime a spawned task needs.
type Sent<'c, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, sqlx::Error>> + Send + 'c>>;

fn backend_pid<'c>(connection: &'c mut sqlx::PgConnection) -> Sent<'c, i32> {
    Box::pin(sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(connection))
}

fn run_statements<'c>(
    connection: &'c mut sqlx::PgConnection,
    sql: &'c str,
) -> Sent<'c, sqlx::postgres::PgQueryResult> {
    sqlx::Executor::execute(connection, sql)
}

/// Whether `error` is PostgreSQL reporting a cancelled statement (57014).
fn is_query_cancelled(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|error| error.code())
        .is_some_and(|code| code == "57014")
}

/// Validate the constraints phase 2 added `NOT VALID`. Each is one
/// transaction: `VALIDATE CONSTRAINT` takes a lock that lets reads and
/// writes through, and an already validated constraint is skipped at once.
/// Checks `stop` before each, and while one runs: a validation scans its
/// whole table and may take minutes, longer than a shutdown or handover
/// waits, so on a stop its statement is cancelled and rolled back. Returns
/// false once stopped; the ones left are validated by the next run.
async fn validate_access_references(
    db: &DatabaseConnection,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> SchemaResult<bool> {
    let cancel = cancel_over_own_connection(db.get_postgres_connection_pool().connect_options());
    validate_access_references_with(db, stop, &cancel).await
}

/// [`validate_access_references`] with the cancel request given, so a test
/// can make it fail. A validation counts as stopped only when PostgreSQL
/// accepted the cancel and the statement then failed as cancelled: a cancel
/// is only a request, so any other failure (a lost connection, a constraint
/// that does not hold) is returned as the error it is, and the caller
/// reports an outcome it cannot vouch for instead of a clean stop.
///
/// A backend a cancel was aimed at is closed, never handed back to the
/// pool: a request that got no reply in time may still reach PostgreSQL
/// later, and would cancel whatever the pooled backend ran next.
async fn validate_access_references_with(
    db: &DatabaseConnection,
    stop: &(dyn Fn() -> bool + Send + Sync),
    cancel: &(dyn Fn(i32) -> CancelRequest + Send + Sync),
) -> SchemaResult<bool> {
    use sqlx::Connection;
    let pool = db.get_postgres_connection_pool();
    for &(constraint, table) in temps_migrations::ACCESS_REFERENCE_CONSTRAINTS {
        if stop() {
            return Ok(false);
        }
        let failed = |error: sqlx::Error| SchemaError::VaultConstraint {
            constraint,
            table,
            reason: error.to_string(),
        };
        let mut connection = pool.acquire().await.map_err(failed)?;
        let mut tx = connection.begin().await.map_err(failed)?;
        let pid = backend_pid(&mut tx).await.map_err(failed)?;
        let sql = format!(
            "SET LOCAL lock_timeout='5s'; SET LOCAL statement_timeout='600s'; \
             ALTER TABLE {table} VALIDATE CONSTRAINT {constraint}"
        );
        // Sent on a task of its own, so the validation keeps being polled
        // while the request connects.
        let mut cancelling: Option<tokio::task::JoinHandle<Result<bool, String>>> = None;
        let result = {
            let validate = run_statements(&mut tx, &sql);
            tokio::pin!(validate);
            loop {
                tokio::select! {
                    result = &mut validate => break result,
                    () = tokio::time::sleep(VALIDATION_STOP_POLL), if cancelling.is_none() => {
                        if stop() {
                            cancelling = Some(tokio::spawn(cancel(pid)));
                        }
                    }
                }
            }
        };
        let cancel_outcome = match cancelling {
            Some(request) => Some(
                request
                    .await
                    .unwrap_or_else(|error| Err(format!("cancel task failed: {error}"))),
            ),
            None => None,
        };
        let outcome = match result {
            // Finished before the cancel reached it: keep it, and stop at
            // the next constraint. The cancel was waited for above, while
            // this transaction holds the backend idle, where PostgreSQL
            // ignores one that arrives, so an answered request cannot
            // cancel the `COMMIT`.
            Ok(_) => tx.commit().await,
            Err(error) => {
                if let Err(rollback) = tx.rollback().await {
                    tracing::debug!(
                        constraint,
                        table,
                        error = %rollback,
                        "Could not roll back a failed validation; its backend ends the transaction"
                    );
                }
                Err(error)
            }
        };
        if let Some(cancel_outcome) = &cancel_outcome {
            connection.close_on_drop();
            if let Err(reason) = cancel_outcome {
                tracing::warn!(
                    constraint,
                    table,
                    pid,
                    reason,
                    "A cancel's outcome is unknown; closing the backend it was aimed at \
                     instead of reusing it"
                );
            }
        }
        drop(connection);
        if let Err(error) = outcome {
            if matches!(cancel_outcome, Some(Ok(true))) && is_query_cancelled(&error) {
                tracing::info!(
                    constraint,
                    table,
                    "Stopped validating an access reference; the next run validates it"
                );
                return Ok(false);
            }
            if let Some(cancel) = cancel_outcome {
                tracing::warn!(
                    constraint,
                    table,
                    cancel = ?cancel,
                    error = %error,
                    "A stop was requested while validating an access reference, but the \
                     validation failed without a confirmed cancellation"
                );
            }
            return Err(failed(error));
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, Statement, TransactionTrait};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// A sandbox with a grant and a session keyed by the empty string, the
    /// lowest key there is, both written without their consumer reference as
    /// the previous binary left them.
    const FIXTURE: &str = r#"
INSERT INTO users (id,name,email) VALUES (9721,'Backfill user','access-backfill@example.com');
INSERT INTO projects (id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at)
 VALUES (9721,'Backfill','repo','owner','/','main','nodejs','access-backfill-tests',now(),now());
INSERT INTO sandboxes (id,public_id,name,user_id,project_id,status,backend)
 VALUES (9721,'sbx_backfill','backfill',9721,9721,'running','docker');
INSERT INTO access_services(id,project_id,name,policy,max_ttl_seconds,enabled,credential_encrypted,version)
 VALUES ('svc_backfill',9721,'Backfill','{"v":1}',600,true,'encrypted-fixture',1);
INSERT INTO access_vaults(id,project_id,name,service_ids) VALUES ('vault_backfill',9721,'Backfill',ARRAY['svc_backfill']);
INSERT INTO access_bundles(id,project_id,vault_id,name,service_ids,ttl_seconds,version)
 VALUES ('bundle_backfill',9721,'vault_backfill','Backfill',ARRAY['svc_backfill'],60,1);
INSERT INTO access_grants(id,project_id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at)
 VALUES ('',9721,'svc_backfill',9721,1,'{"v":1}',9721,now()+interval '1 hour');
INSERT INTO access_sessions(id,project_id,vault_id,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at)
 VALUES ('',9721,'vault_backfill','bundle_backfill','Backfill',1,'sandbox','sbx_backfill',9721,9721,'{}',ARRAY[''],now(),now()+interval '1 hour');
UPDATE access_grants SET access_consumer_id = NULL WHERE id = '';
UPDATE access_sessions SET access_consumer_id = NULL WHERE id = '';
"#;

    async fn strings(db: &DatabaseConnection, sql: &str) -> Vec<String> {
        db.query_all(Statement::from_string(DatabaseBackend::Postgres, sql))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get_by_index::<String>(0).unwrap())
            .collect()
    }

    /// Phase 2's reference constraints not validated yet.
    async fn unvalidated(db: &DatabaseConnection) -> Vec<String> {
        let names = temps_migrations::ACCESS_REFERENCE_CONSTRAINTS
            .iter()
            .map(|(name, _)| format!("'{name}'"))
            .collect::<Vec<_>>()
            .join(",");
        strings(
            db,
            &format!(
                "SELECT c.conname::text FROM pg_constraint c \
                 JOIN pg_namespace n ON n.oid = c.connamespace \
                 WHERE n.nspname = current_schema() AND NOT c.convalidated \
                   AND c.conname IN ({names}) ORDER BY 1"
            ),
        )
        .await
    }

    async fn database() -> Option<temps_test_utils::TestDatabase> {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model backfill: database unavailable");
            return None;
        }
        Some(
            temps_test_utils::TestDatabase::with_migrations()
                .await
                .unwrap(),
        )
    }

    /// The fill starts before every key, so a row keyed by the empty string
    /// is filled on both tables.
    #[tokio::test]
    async fn the_lowest_key_of_each_table_is_filled() {
        let Some(mut test) = database().await else {
            return;
        };
        let db = test.connection_arc();
        db.execute_unprepared(FIXTURE).await.unwrap();
        let summary = run_access_data_model_backfill_until(db.as_ref(), &|| false)
            .await
            .unwrap();
        assert!(summary.references_validated, "{summary:?}");
        assert_eq!(
            strings(
                &db,
                "SELECT 'grant ' || access_consumer_id FROM access_grants WHERE id = '' \
                 UNION ALL SELECT 'session ' || access_consumer_id FROM access_sessions WHERE id = '' ORDER BY 1"
            )
            .await,
            [
                "grant consumer_sandbox_9721",
                "session consumer_sandbox_9721"
            ]
        );
        drop(db);
        test.cleanup().await;
    }

    /// A grant at a version its service never reached (the old schema
    /// allowed one) has no revision to point at. The run names it instead of
    /// failing to validate on every start, and finishes once it is fixed.
    #[tokio::test]
    async fn a_reference_no_revision_records_is_named() {
        let Some(mut test) = database().await else {
            return;
        };
        let db = test.connection_arc();
        db.execute_unprepared(FIXTURE).await.unwrap();
        db.execute_unprepared(
            r#"INSERT INTO access_grants(id,project_id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at)
               VALUES ('grant_ahead',9721,'svc_backfill',9721,5,'{"v":5}',9721,now()+interval '1 hour')"#,
        )
        .await
        .unwrap();
        let error = run_access_data_model_backfill_until(db.as_ref(), &|| false)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, SchemaError::AccessUnrecordedReferences { grants, sessions }
                if grants == &["grant_ahead".to_string()] && sessions.is_empty()),
            "{error}"
        );
        assert!(error.to_string().contains("grant_ahead"), "{error}");
        assert!(!unvalidated(&db).await.is_empty());

        db.execute_unprepared(
            "UPDATE access_grants SET service_version = 1 WHERE id = 'grant_ahead'",
        )
        .await
        .unwrap();
        let summary = run_access_data_model_backfill_until(db.as_ref(), &|| false)
            .await
            .unwrap();
        assert!(summary.references_validated, "{summary:?}");
        assert!(unvalidated(&db).await.is_empty());
        drop(db);
        test.cleanup().await;
    }

    /// A stop while a validation waits is honoured at once: that validation
    /// is cancelled and rolled back and the ones after it are not started,
    /// and the next run validates them all.
    #[tokio::test]
    async fn a_stop_during_validation_leaves_the_rest_to_the_next_run() {
        let Some(mut test) = database().await else {
            return;
        };
        let db = test.connection_arc();
        db.execute_unprepared(FIXTURE).await.unwrap();
        temps_migrations::backfill_access_foundation(db.as_ref())
            .await
            .unwrap();
        temps_migrations::backfill_access_consumer_references(db.as_ref())
            .await
            .unwrap();
        assert_eq!(
            temps_migrations::add_post_copy_foreign_keys(db.as_ref(), &|| false)
                .await
                .unwrap(),
            temps_migrations::PostCopyForeignKeys::Added
        );
        let pending = unvalidated(&db).await;
        assert_eq!(
            pending.len(),
            temps_migrations::ACCESS_REFERENCE_CONSTRAINTS.len()
        );

        // Another session holds the first constraint's table, so its
        // validation waits on the lock until the stop cancels it.
        let (first, table) = temps_migrations::ACCESS_REFERENCE_CONSTRAINTS[0];
        let holder = db.begin().await.unwrap();
        holder
            .execute_unprepared(&format!(
                "LOCK TABLE {table} IN SHARE UPDATE EXCLUSIVE MODE"
            ))
            .await
            .unwrap();
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = {
            let stopping = stopping.clone();
            move || stopping.load(Ordering::Acquire)
        };
        let run = {
            let db = db.clone();
            tokio::spawn(async move { validate_access_references(db.as_ref(), &stop).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        stopping.store(true, Ordering::Release);
        let finished = tokio::time::timeout(std::time::Duration::from_secs(3), run)
            .await
            .expect("the stop cancels a waiting validation before its lock timeout")
            .unwrap()
            .unwrap();
        assert!(!finished, "the run reports that it stopped");
        holder.rollback().await.unwrap();
        assert_eq!(
            unvalidated(&db).await,
            pending,
            "neither {first} nor any constraint after it was validated"
        );

        let summary = run_access_data_model_backfill_until(db.as_ref(), &|| false)
            .await
            .unwrap();
        assert!(summary.references_validated, "{summary:?}");
        assert!(unvalidated(&db).await.is_empty());
        drop(db);
        test.cleanup().await;
    }

    /// The fixture with the foreign keys added and nothing validated yet.
    async fn references_to_validate(db: &DatabaseConnection) {
        db.execute_unprepared(FIXTURE).await.unwrap();
        temps_migrations::backfill_access_foundation(db)
            .await
            .unwrap();
        temps_migrations::backfill_access_consumer_references(db)
            .await
            .unwrap();
        assert_eq!(
            temps_migrations::add_post_copy_foreign_keys(db, &|| false)
                .await
                .unwrap(),
            temps_migrations::PostCopyForeignKeys::Added
        );
    }

    /// `temps migrate` runs this on a pool of one connection, which the
    /// validation holds: the cancel goes over a connection of its own, so a
    /// stop still ends a validation that waits.
    #[tokio::test]
    async fn a_stop_cancels_validation_on_a_one_connection_pool() {
        let Some(mut test) = database().await else {
            return;
        };
        let db = test.connection_arc();
        references_to_validate(db.as_ref()).await;
        let mut options = sea_orm::ConnectOptions::new(test.database_url.clone());
        options
            .max_connections(1)
            .min_connections(1)
            .sqlx_logging(false);
        let single = Arc::new(sea_orm::Database::connect(options).await.unwrap());

        let (_, table) = temps_migrations::ACCESS_REFERENCE_CONSTRAINTS[0];
        let holder = db.begin().await.unwrap();
        holder
            .execute_unprepared(&format!(
                "LOCK TABLE {table} IN SHARE UPDATE EXCLUSIVE MODE"
            ))
            .await
            .unwrap();
        let stopping = Arc::new(AtomicBool::new(false));
        let run = {
            let single = single.clone();
            let stopping = stopping.clone();
            tokio::spawn(async move {
                validate_access_references(single.as_ref(), &move || {
                    stopping.load(Ordering::Acquire)
                })
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        stopping.store(true, Ordering::Release);
        let finished = tokio::time::timeout(std::time::Duration::from_secs(3), run)
            .await
            .expect("the cancel does not wait for the pool's only connection")
            .unwrap()
            .unwrap();
        assert!(!finished, "a confirmed cancel is a stop");
        holder.rollback().await.unwrap();
        assert_eq!(
            unvalidated(&db).await.len(),
            temps_migrations::ACCESS_REFERENCE_CONSTRAINTS.len()
        );
        drop(single);
        drop(db);
        test.cleanup().await;
    }

    /// A stop is only a request. When the cancel cannot be sent and the
    /// validation then loses its connection, the run reports that failure
    /// rather than a clean stop.
    #[tokio::test]
    async fn a_failure_after_an_unconfirmed_cancel_is_an_error() {
        let Some(mut test) = database().await else {
            return;
        };
        let db = test.connection_arc();
        references_to_validate(db.as_ref()).await;
        let (_, table) = temps_migrations::ACCESS_REFERENCE_CONSTRAINTS[0];
        let holder = db.begin().await.unwrap();
        holder
            .execute_unprepared(&format!(
                "LOCK TABLE {table} IN SHARE UPDATE EXCLUSIVE MODE"
            ))
            .await
            .unwrap();
        let stopping = Arc::new(AtomicBool::new(false));
        let run = {
            let db = db.clone();
            let stopping = stopping.clone();
            tokio::spawn(async move {
                // The request never reaches PostgreSQL, and the validation's
                // connection is lost meanwhile.
                let terminate = {
                    let db = db.clone();
                    move |pid: i32| -> CancelRequest {
                        let db = db.clone();
                        Box::pin(async move {
                            db.execute(Statement::from_sql_and_values(
                                DatabaseBackend::Postgres,
                                "SELECT pg_terminate_backend($1)",
                                [pid.into()],
                            ))
                            .await
                            .map_err(|error| error.to_string())?;
                            Err("cancel could not be sent".to_string())
                        })
                    }
                };
                validate_access_references_with(
                    db.as_ref(),
                    &move || stopping.load(Ordering::Acquire),
                    &terminate,
                )
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        stopping.store(true, Ordering::Release);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), run)
            .await
            .expect("the validation ends once its connection is lost")
            .unwrap();
        assert!(
            matches!(outcome, Err(SchemaError::VaultConstraint { .. })),
            "{outcome:?}"
        );
        holder.rollback().await.unwrap();
        drop(db);
        test.cleanup().await;
    }

    /// A failed read is reported as the read it was, not as adding the
    /// foreign keys.
    #[tokio::test]
    async fn a_failed_read_names_the_read() {
        let db = sea_orm::MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection reset".into())])
            .into_connection();
        let error = references_validated(&db).await.unwrap_err();
        let message = error.to_string();
        assert!(
            matches!(error, SchemaError::AccessReferenceCheck { .. }),
            "{message}"
        );
        assert!(
            message.contains("read which access reference constraints are validated"),
            "{message}"
        );
        assert!(!message.contains("add the"), "{message}");
    }

    /// A validation that finishes while its cancel is still connecting
    /// waits for that cancel before it commits and hands the backend back,
    /// so the late cancel never lands on the next statement the pooled
    /// backend runs.
    #[tokio::test]
    async fn a_late_cancel_never_reaches_the_next_statement() {
        use sqlx::Connection;
        let Some(mut test) = database().await else {
            return;
        };
        let db = test.connection_arc();
        references_to_validate(db.as_ref()).await;
        let mut options = sea_orm::ConnectOptions::new(test.database_url.clone());
        options
            .max_connections(1)
            .min_connections(1)
            .sqlx_logging(false);
        let single = Arc::new(sea_orm::Database::connect(options).await.unwrap());

        // A session of its own holds the first table, so the validation
        // waits until the cancel request lets it go.
        let (_, table) = temps_migrations::ACCESS_REFERENCE_CONSTRAINTS[0];
        let mut holder = sqlx::PgConnection::connect(&test.database_url)
            .await
            .unwrap();
        sqlx::query("BEGIN").execute(&mut holder).await.unwrap();
        sqlx::query(&format!(
            "LOCK TABLE {table} IN SHARE UPDATE EXCLUSIVE MODE"
        ))
        .execute(&mut holder)
        .await
        .unwrap();
        let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut holder)
            .await
            .unwrap();

        let stopping = Arc::new(AtomicBool::new(false));
        let run = {
            let single = single.clone();
            let db = db.clone();
            let stopping = stopping.clone();
            tokio::spawn(async move {
                // The request is slow to connect: the validation finishes
                // first, and only then is the cancel sent.
                let late = move |pid: i32| -> CancelRequest {
                    let db = db.clone();
                    Box::pin(async move {
                        db.execute(Statement::from_sql_and_values(
                            DatabaseBackend::Postgres,
                            "SELECT pg_terminate_backend($1)",
                            [holder_pid.into()],
                        ))
                        .await
                        .map_err(|error| error.to_string())?;
                        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                        db.execute(Statement::from_sql_and_values(
                            DatabaseBackend::Postgres,
                            "SELECT pg_cancel_backend($1)",
                            [pid.into()],
                        ))
                        .await
                        .map_err(|error| error.to_string())?;
                        Ok(true)
                    })
                };
                validate_access_references_with(
                    single.as_ref(),
                    &move || stopping.load(Ordering::Acquire),
                    &late,
                )
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        stopping.store(true, Ordering::Release);
        let finished = tokio::time::timeout(std::time::Duration::from_secs(5), run)
            .await
            .expect("the validation returns")
            .unwrap()
            .unwrap();
        assert!(!finished, "it stops after the constraint it finished");
        drop(holder);
        assert_eq!(
            unvalidated(&db).await.len(),
            temps_migrations::ACCESS_REFERENCE_CONSTRAINTS.len() - 1,
            "the constraint that finished was committed"
        );
        // The pool's only backend runs the next statement untouched.
        single
            .execute_unprepared("SELECT pg_sleep(1)")
            .await
            .expect("no cancel lands on the next statement");
        drop(single);
        drop(db);
        test.cleanup().await;
    }

    /// A cancel that gets no reply in time may still be on its way: the
    /// backend it was aimed at is closed instead of going back to the pool,
    /// so the cancel cannot land on whatever the pool runs next.
    #[tokio::test]
    async fn an_unanswered_cancel_never_reaches_the_next_statement() {
        use sqlx::Connection;
        let Some(mut test) = database().await else {
            return;
        };
        let db = test.connection_arc();
        references_to_validate(db.as_ref()).await;
        let mut options = sea_orm::ConnectOptions::new(test.database_url.clone());
        options
            .max_connections(1)
            .min_connections(1)
            .sqlx_logging(false);
        let single = Arc::new(sea_orm::Database::connect(options).await.unwrap());

        let (_, table) = temps_migrations::ACCESS_REFERENCE_CONSTRAINTS[0];
        let mut holder = sqlx::PgConnection::connect(&test.database_url)
            .await
            .unwrap();
        sqlx::query("BEGIN").execute(&mut holder).await.unwrap();
        sqlx::query(&format!(
            "LOCK TABLE {table} IN SHARE UPDATE EXCLUSIVE MODE"
        ))
        .execute(&mut holder)
        .await
        .unwrap();
        let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut holder)
            .await
            .unwrap();

        let target = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let stopping = Arc::new(AtomicBool::new(false));
        let run = {
            let single = single.clone();
            let db = db.clone();
            let target = target.clone();
            let stopping = stopping.clone();
            tokio::spawn(async move {
                // The request gets no reply in time; whether PostgreSQL
                // received it is unknown. The holder lets go meanwhile, so
                // the validation finishes.
                let unanswered = move |pid: i32| -> CancelRequest {
                    let db = db.clone();
                    let target = target.clone();
                    Box::pin(async move {
                        target.store(pid, Ordering::Release);
                        db.execute(Statement::from_sql_and_values(
                            DatabaseBackend::Postgres,
                            "SELECT pg_terminate_backend($1)",
                            [holder_pid.into()],
                        ))
                        .await
                        .map_err(|error| error.to_string())?;
                        Err(format!("cancel of backend {pid} did not complete in time"))
                    })
                };
                validate_access_references_with(
                    single.as_ref(),
                    &move || stopping.load(Ordering::Acquire),
                    &unanswered,
                )
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        stopping.store(true, Ordering::Release);
        let finished = tokio::time::timeout(std::time::Duration::from_secs(5), run)
            .await
            .expect("the validation returns")
            .unwrap()
            .unwrap();
        assert!(!finished, "it stops after the constraint it finished");
        drop(holder);
        assert_eq!(
            unvalidated(&db).await.len(),
            temps_migrations::ACCESS_REFERENCE_CONSTRAINTS.len() - 1,
            "the constraint that finished was committed"
        );

        // The pool's next statement is under way when the lost request
        // finally reaches PostgreSQL.
        let next = {
            let single = single.clone();
            tokio::spawn(async move { single.execute_unprepared("SELECT pg_sleep(2)").await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT pg_cancel_backend($1)",
            [target.load(Ordering::Acquire).into()],
        ))
        .await
        .unwrap();
        next.await
            .unwrap()
            .expect("the late cancel does not reach the pool's next statement");
        drop(single);
        drop(db);
        test.cleanup().await;
    }
}
