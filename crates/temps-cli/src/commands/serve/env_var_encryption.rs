// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Runs the encryption of environment variables still stored as plain text
//! beside the other maintenance tasks of `temps serve`.

use std::future::Future;
use std::sync::Arc;

use temps_audit::AuditService;
use temps_core::{AuditLogger, EncryptionService, HandoffGates};
use temps_environments::{EnvVarEncryptionBackfill, EnvVarEncryptionBackfillError};
use temps_geo::{GeoIpService, IpAddressService, MockGeoIpService};

use super::{next_post_migration_index_retry, self_update, POST_MIGRATION_INDEX_INITIAL_RETRY};

const NAME: &str = "environment variable encryption";

/// Encrypts the environment variables saved before values were encrypted, in
/// the background: the server neither waits for it nor fails with it.
pub(super) fn encrypt_plain_text_env_vars(
    gates: &HandoffGates,
    db: Arc<sea_orm::DatabaseConnection>,
    encryption_service: Arc<EncryptionService>,
) -> impl Future<Output = ()> + Send + 'static {
    let backfill = Arc::new(EnvVarEncryptionBackfill::new(
        db.clone(),
        encryption_service,
        startup_audit_logger(db),
    ));
    encrypt_plain_text(gates, NAME, move |stopping| {
        let backfill = backfill.clone();
        async move {
            match backfill.run_until(&*stopping).await {
                Ok(_) => Ok(()),
                Err(error @ EnvVarEncryptionBackfillError::KeyNotRecorded) => {
                    Err(NotEncrypted::UntilRestart(error.to_string()))
                }
                Err(error @ EnvVarEncryptionBackfillError::Database { .. }) => {
                    Err(NotEncrypted::ForNow(error.to_string()))
                }
            }
        }
    })
}

/// Why a run that encrypts what is stored as plain text ended early.
pub(super) enum NotEncrypted {
    /// The database is away. It is tried again.
    ForNow(String),
    /// The key does not open the stored values. Only a restart with another key
    /// can change that.
    UntilRestart(String),
}

/// Whether this process is stopping or handing over. A run asks between rows.
pub(super) type Stopping = Arc<dyn Fn() -> bool + Send + Sync>;

/// Run a job that encrypts what an earlier release stored as plain text.
///
/// Sequenced like the access data model backfill: a successor does not write
/// before it is released, and a handover or a plain shutdown waits for the row
/// under way instead of dropping it.
pub(super) fn encrypt_plain_text<Run, Ran>(
    gates: &HandoffGates,
    name: &'static str,
    run: Run,
) -> impl Future<Output = ()> + Send + 'static
where
    Run: Fn(Stopping) -> Ran + Send + Sync + 'static,
    Ran: Future<Output = Result<(), NotEncrypted>> + Send + 'static,
{
    let stop = gates.stop.clone();
    let drain = gates.drain.clone();
    self_update::handoff::gated(gates, name, async move {
        let _drain_hold = drain.hold(name);
        let stopping: Stopping = {
            let (stop, drain) = (stop.clone(), drain.clone());
            Arc::new(move || stop.is_fired() || drain.is_fired())
        };
        let mut retry_delay = POST_MIGRATION_INDEX_INITIAL_RETRY;
        loop {
            match run(stopping.clone()).await {
                Ok(()) => return,
                Err(NotEncrypted::UntilRestart(error)) => {
                    tracing::error!(task = name, "{error}");
                    return;
                }
                Err(NotEncrypted::ForNow(error)) => {
                    if stopping() {
                        return;
                    }
                    tracing::warn!(
                        task = name,
                        retry_in = ?retry_delay,
                        %error,
                        "Encrypting what is stored as plain text failed; retrying"
                    );
                    tokio::select! {
                        () = tokio::time::sleep(retry_delay) => {}
                        () = stop.wait() => return,
                        () = drain.wait() => return,
                    }
                    retry_delay = next_post_migration_index_retry(retry_delay);
                }
            }
        }
    })
}

/// The audit sink of a task no request caused: there is no client address, so
/// the geolocation reader is never consulted.
pub(super) fn startup_audit_logger(db: Arc<sea_orm::DatabaseConnection>) -> Arc<dyn AuditLogger> {
    let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
    Arc::new(AuditService::new(
        db.clone(),
        Arc::new(IpAddressService::new(db, geoip)),
    ))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn encryption() -> Arc<EncryptionService> {
        Arc::new(EncryptionService::new(&"ab".repeat(32)).unwrap())
    }

    /// Every query fails, so the task alone would retry forever.
    fn failing_database() -> Arc<sea_orm::DatabaseConnection> {
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection())
    }

    #[tokio::test]
    async fn it_waits_for_release_and_ends_at_handover() {
        let gates = HandoffGates::successor();
        let task = tokio::spawn(encrypt_plain_text_env_vars(
            &gates,
            failing_database(),
            encryption(),
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            gates.stop.outstanding().is_empty(),
            "a successor writes nothing before it is released"
        );

        gates.start.fire();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(gates.stop.outstanding(), [NAME]);
        gates.stop.fire();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("it ends when this process hands over")
            .unwrap();
    }

    #[tokio::test]
    async fn a_plain_shutdown_waits_for_it_to_end() {
        let gates = HandoffGates::standalone();
        let task = tokio::spawn(encrypt_plain_text_env_vars(
            &gates,
            failing_database(),
            encryption(),
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(gates.drain.outstanding(), [NAME]);
        let outstanding = gates.drain.release(Duration::from_secs(5)).await;
        assert!(outstanding.is_empty(), "it ended: {outstanding:?}");
        task.await.unwrap();
    }

    /// The whole task against a real database, audit row included.
    #[tokio::test]
    async fn a_start_encrypts_what_was_saved_as_plain_text_and_audits_it() {
        use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping startup encryption test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("startup encryption test database failed: {error}"),
        };
        let db = database.connection();
        db.execute_unprepared(
            "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
                 created_at, updated_at, slug) \
             VALUES ('shop', 'repo', 'owner', '.', 'main', 'nodejs', NOW(), NOW(), 'shop'); \
             INSERT INTO env_vars(project_id, key, value, created_at, updated_at) \
             SELECT id, 'TOKEN', 'plain', NOW(), NOW() FROM projects",
        )
        .await
        .unwrap();
        temps_config::data_keys::DataKeys::new(
            database.connection_arc(),
            encryption(),
            Arc::new(encryption().local_key_provider()),
        )
        .ensure_derivation_key()
        .await
        .unwrap();

        encrypt_plain_text_env_vars(
            &HandoffGates::standalone(),
            database.connection_arc(),
            encryption(),
        )
        .await;

        let row = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT value, is_encrypted, (SELECT count(*) FROM audit_logs \
                     WHERE operation_type = 'LEGACY_ENVIRONMENT_VARIABLES_ENCRYPTED' \
                     AND user_id IS NULL) AS audited FROM env_vars",
            ))
            .await
            .unwrap()
            .unwrap();
        assert!(row.try_get::<bool>("", "is_encrypted").unwrap());
        let value: String = row.try_get("", "value").unwrap();
        assert_eq!(encryption().decrypt_string(&value).unwrap(), "plain");
        assert_eq!(row.try_get::<i64>("", "audited").unwrap(), 1);
    }
}
