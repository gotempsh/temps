// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Keep Temps' own PostgreSQL from retaining WAL it will never archive.
//!
//! The Compose package starts Temps' database with `archive_mode=on` and no
//! `archive_command`, so that enabling control-plane backups later only needs
//! an `ALTER SYSTEM SET archive_command` and a reload, not a restart (see
//! [`super::walg`]). Until then PostgreSQL treats every WAL segment as waiting
//! to be archived and never removes one, and `archive_timeout` closes a 16 MB
//! segment every minute: an install that never configures backups fills its
//! disk at roughly 23 GB a day.
//!
//! WAL written before any base backup exists cannot be used to restore
//! anything, so until backups are configured the segments are discarded:
//! `archive_command` is set to `/bin/true`, which PostgreSQL treats as a
//! successful archive. Configuring backups replaces it with the WAL-G command,
//! as before. A server whose `archive_command` is already set, or which does
//! not archive at all, is left alone.
//!
//! Only a database the package started opts in: it runs with
//! `-c temps.wal_guard=on` ([`OWNERSHIP_SETTING`]). Any other database, such as
//! an operator-managed cluster whose archiving is paused on purpose (an empty
//! `archive_command` queues WAL until the archive is back), is never changed:
//! marking those queued segments archived would break point-in-time recovery
//! across the gap. Even there, only a server whose `archive_command` was
//! never set is changed: an empty command an operator set (in a configuration
//! file, with `ALTER SYSTEM`, or on the command line) is a deliberate pause,
//! and a command or `archive_library` staged in a configuration file but not
//! yet reloaded is a change in progress. Both are left alone, as is a server
//! archiving through `archive_library`, and a change is reported only once
//! the server applies it.

use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use tracing::{info, warn};

/// `archive_command` that marks a segment archived without keeping it.
pub const DISCARD_ARCHIVE_COMMAND: &str = "/bin/true";

/// The setting the Compose package starts Temps' database with (`on`) to say
/// that database is the package's own, and Temps may discard its unarchived
/// WAL.
pub const OWNERSHIP_SETTING: &str = "temps.wal_guard";

/// What [`stop_unarchived_wal_retention`] found and did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalRetentionOutcome {
    /// `archive_mode` is off: PostgreSQL recycles WAL normally.
    NotArchiving,
    /// An `archive_command` is configured; it decides what happens to WAL.
    ArchiveCommandSet,
    /// WAL was being retained with nothing to archive it; it is now
    /// discarded until backups are configured.
    NowDiscarding,
    /// The database does not carry [`OWNERSHIP_SETTING`]: it is not the
    /// package's own, and its archive settings are its operator's.
    NotOwned,
    /// WAL goes to an `archive_library`; an `archive_command` beside it is
    /// not allowed.
    ArchiveLibrarySet,
    /// An operator set the empty `archive_command` (its `pg_settings.source`
    /// is not `default`): a deliberate pause, during which the server keeps
    /// WAL until archiving resumes.
    PausedByOperator { setting_source: String },
    /// A configuration file sets `archive_command` or `archive_library` for
    /// the next reload: an operator's change in progress.
    ChangeStaged,
}

/// Why the archive settings of Temps' database could not be read or changed.
#[derive(Debug, thiserror::Error)]
pub enum WalRetentionError {
    #[error("Failed to read archive settings of Temps' own database: {0}")]
    Read(#[source] sea_orm::DbErr),

    #[error(
        "Temps' own database has archive_mode={archive_mode} and no archive_command, so it keeps \
         every WAL segment until the disk is full, but the role Temps connects as is not a \
         superuser and cannot change it. As a superuser, run: ALTER SYSTEM SET archive_command \
         = '{DISCARD_ARCHIVE_COMMAND}'; SELECT pg_reload_conf();"
    )]
    NotSuperuser { archive_mode: String },

    #[error(
        "Failed to stop Temps' own database from retaining unarchived WAL (archive_mode \
         {archive_mode}, no archive_command) while running '{statement}': {source}"
    )]
    Change {
        archive_mode: String,
        statement: &'static str,
        #[source]
        source: sea_orm::DbErr,
    },

    #[error(
        "Asked Temps' own database to discard unarchived WAL (archive_command = \
         '{DISCARD_ARCHIVE_COMMAND}'), but after reloading its configuration it still reports \
         archive_command = '{effective}' (from the {setting_source}); it keeps every WAL segment. Check \
         the server's configuration and logs"
    )]
    NotApplied {
        effective: String,
        setting_source: String,
    },
}

/// Whether a server with these settings retains WAL with nothing to archive
/// it.
pub fn retains_unarchived_wal(archive_mode: &str, archive_command: &str) -> bool {
    matches!(archive_mode.trim(), "on" | "always") && archive_command.trim().is_empty()
}

/// Make Temps' own database discard WAL that nothing will archive (see the
/// module documentation). Safe to call on every start.
pub async fn stop_unarchived_wal_retention<C: ConnectionTrait>(
    db: &C,
) -> Result<WalRetentionOutcome, WalRetentionError> {
    let settings = read_settings(db).await?;
    if settings.owned.as_deref().map(str::trim) != Some("on") {
        return Ok(WalRetentionOutcome::NotOwned);
    }
    if !matches!(settings.archive_mode.trim(), "on" | "always") {
        return Ok(WalRetentionOutcome::NotArchiving);
    }
    if settings.archive_library_set {
        return Ok(WalRetentionOutcome::ArchiveLibrarySet);
    }
    if !retains_unarchived_wal(&settings.archive_mode, &settings.archive_command) {
        return Ok(WalRetentionOutcome::ArchiveCommandSet);
    }
    if settings.command_source.trim() != "default" {
        return Ok(WalRetentionOutcome::PausedByOperator {
            setting_source: settings.command_source,
        });
    }
    if settings.superuser != Some(true) {
        return Err(WalRetentionError::NotSuperuser {
            archive_mode: settings.archive_mode,
        });
    }
    // Read only now: `pg_file_settings` is for superusers, and an ordinary
    // role must reach the outcomes above.
    if change_staged(db).await? {
        return Ok(WalRetentionOutcome::ChangeStaged);
    }

    // `ALTER SYSTEM` cannot run inside a transaction block: two statements.
    db.execute_unprepared("ALTER SYSTEM SET archive_command = '/bin/true'")
        .await
        .map_err(|source| WalRetentionError::Change {
            archive_mode: settings.archive_mode.clone(),
            statement: "ALTER SYSTEM SET archive_command = '/bin/true'",
            source,
        })?;
    let reloaded = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT pg_reload_conf() AS reloaded",
        ))
        .await
        .map_err(|source| WalRetentionError::Change {
            archive_mode: settings.archive_mode.clone(),
            statement: "SELECT pg_reload_conf()",
            source,
        })?
        .and_then(|row| row.try_get::<bool>("", "reloaded").ok())
        .unwrap_or(false);
    if !reloaded {
        return Err(WalRetentionError::NotApplied {
            effective: settings.archive_command,
            setting_source: "server, which did not reload its configuration".to_string(),
        });
    }

    // The reload reaches each backend at its next command: look again until
    // the setting this session reads is the one written, within a bound.
    let mut last = settings;
    for attempt in 0..RELOAD_CHECKS {
        if attempt > 0 {
            tokio::time::sleep(RELOAD_CHECK_INTERVAL).await;
        }
        last = read_settings(db).await?;
        if last.archive_command.trim() == DISCARD_ARCHIVE_COMMAND {
            return Ok(WalRetentionOutcome::NowDiscarding);
        }
    }
    Err(WalRetentionError::NotApplied {
        effective: last.archive_command,
        setting_source: last.command_source,
    })
}

/// How many times, and how often, the effective `archive_command` is read
/// after a reload before the change counts as not applied.
const RELOAD_CHECKS: usize = 10;
const RELOAD_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);

/// Whether a configuration file (`postgresql.conf`, `postgresql.auto.conf`
/// or an include) sets `archive_command` or `archive_library` for the next
/// reload. Needs a superuser.
async fn change_staged<C: ConnectionTrait>(db: &C) -> Result<bool, WalRetentionError> {
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM pg_file_settings \
                            WHERE name IN ('archive_command', 'archive_library')) AS staged",
        ))
        .await
        .map_err(WalRetentionError::Read)?;
    Ok(row
        .and_then(|row| row.try_get::<bool>("", "staged").ok())
        .unwrap_or(true))
}

/// The archive settings [`stop_unarchived_wal_retention`] decides on.
#[derive(Debug, Clone)]
struct ArchiveSettings {
    owned: Option<String>,
    archive_mode: String,
    archive_command: String,
    command_source: String,
    /// An `archive_library` is in effect.
    archive_library_set: bool,
    superuser: Option<bool>,
}

async fn read_settings<C: ConnectionTrait>(db: &C) -> Result<ArchiveSettings, WalRetentionError> {
    // `archive_library` exists from PostgreSQL 15 on: `current_setting(.., true)`
    // is NULL before. Every value here is readable by any role.
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            format!(
                "SELECT current_setting('{OWNERSHIP_SETTING}', true) AS owned, \
                    current_setting('archive_mode') AS archive_mode, \
                    current_setting('archive_command') AS archive_command, \
                    (SELECT source FROM pg_settings WHERE name = 'archive_command') \
                        AS command_source, \
                    COALESCE(current_setting('archive_library', true), '') <> '' \
                        AS archive_library_set, \
                    (SELECT rolsuper FROM pg_roles WHERE rolname = current_user) AS superuser"
            ),
        ))
        .await
        .map_err(WalRetentionError::Read)?
        .ok_or_else(|| {
            WalRetentionError::Read(sea_orm::DbErr::RecordNotFound(
                "archive settings query returned no row".to_string(),
            ))
        })?;
    Ok(ArchiveSettings {
        owned: row.try_get("", "owned").map_err(WalRetentionError::Read)?,
        archive_mode: row
            .try_get("", "archive_mode")
            .map_err(WalRetentionError::Read)?,
        archive_command: row
            .try_get("", "archive_command")
            .map_err(WalRetentionError::Read)?,
        command_source: row
            .try_get::<Option<String>>("", "command_source")
            .map_err(WalRetentionError::Read)?
            .unwrap_or_else(|| "default".to_string()),
        archive_library_set: row
            .try_get::<Option<bool>>("", "archive_library_set")
            .map_err(WalRetentionError::Read)?
            .unwrap_or(false),
        superuser: row
            .try_get("", "superuser")
            .map_err(WalRetentionError::Read)?,
    })
}

/// [`stop_unarchived_wal_retention`], logging what it found. Never fails the
/// caller: a database it cannot change keeps working, with a warning that
/// says what to run.
pub async fn guard_unarchived_wal<C: ConnectionTrait>(db: &C) {
    match stop_unarchived_wal_retention(db).await {
        Ok(WalRetentionOutcome::NowDiscarding) => warn!(
            "Temps' database had archive_mode on and no archive_command, so it was keeping every \
             WAL segment until the disk filled. Set archive_command to '{}': WAL is discarded \
             until backups are configured, which replaces it with the backup command",
            DISCARD_ARCHIVE_COMMAND
        ),
        Ok(WalRetentionOutcome::PausedByOperator { setting_source }) => warn!(
            %setting_source,
            "Temps' database has archive_mode on and an empty archive_command set by the {}: \
             Temps treats this as a deliberate pause and leaves it, so PostgreSQL keeps every \
             WAL segment until archiving resumes. If nothing will archive WAL, set \
             archive_command to '{}' there",
            setting_source,
            DISCARD_ARCHIVE_COMMAND
        ),
        Ok(outcome) => info!(?outcome, "Temps' database WAL archiving checked"),
        Err(error) => warn!(%error, "Temps' database may be retaining WAL it never archives"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Value};
    use std::collections::BTreeMap;

    /// One read of the archive settings, for a database the package owns,
    /// with `command` set by the default and no archive library.
    fn settings(mode: &str, command: &str, superuser: bool) -> BTreeMap<&'static str, Value> {
        BTreeMap::from([
            ("owned", Value::from(Some("on".to_string()))),
            ("archive_mode", Value::from(mode.to_string())),
            ("archive_command", Value::from(command.to_string())),
            ("command_source", Value::from(Some("default".to_string()))),
            ("archive_library_set", Value::from(Some(false))),
            ("superuser", Value::from(Some(superuser))),
        ])
    }

    fn with(
        mut row: BTreeMap<&'static str, Value>,
        key: &'static str,
        value: Value,
    ) -> BTreeMap<&'static str, Value> {
        row.insert(key, value);
        row
    }

    fn staged(staged: bool) -> BTreeMap<&'static str, Value> {
        BTreeMap::from([("staged", Value::from(Some(staged)))])
    }

    fn reloaded(ok: bool) -> BTreeMap<&'static str, Value> {
        BTreeMap::from([("reloaded", Value::from(Some(ok)))])
    }

    fn executed() -> MockExecResult {
        MockExecResult {
            last_insert_id: 0,
            rows_affected: 0,
        }
    }

    #[test]
    fn only_archiving_without_a_command_retains_wal() {
        assert!(retains_unarchived_wal("on", ""));
        assert!(retains_unarchived_wal("always", "  "));
        assert!(!retains_unarchived_wal("off", ""));
        assert!(!retains_unarchived_wal(
            "on",
            ". /var/lib/postgresql/walg.env && wal-g wal-push %p"
        ));
        assert!(!retains_unarchived_wal("on", DISCARD_ARCHIVE_COMMAND));
    }

    /// The package's own database is switched to discard, and the change is
    /// reported once the server reads it back.
    #[tokio::test]
    async fn archiving_without_a_command_is_switched_to_discard() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![settings("on", "", true)]])
            .append_query_results([vec![staged(false)]])
            .append_exec_results([executed()])
            .append_query_results([vec![reloaded(true)]])
            .append_query_results([vec![settings("on", DISCARD_ARCHIVE_COMMAND, true)]])
            .into_connection();

        let outcome = stop_unarchived_wal_retention(&db).await.unwrap();

        assert_eq!(outcome, WalRetentionOutcome::NowDiscarding);
        let statements: Vec<String> = db
            .into_transaction_log()
            .iter()
            .map(|t| format!("{t:?}"))
            .collect();
        assert!(
            statements
                .iter()
                .any(|s| s.contains("ALTER SYSTEM SET archive_command = '/bin/true'")),
            "{statements:?}"
        );
        assert!(
            statements.iter().any(|s| s.contains(OWNERSHIP_SETTING)),
            "{statements:?}"
        );
    }

    /// Nothing is changed on a database the package does not own (an
    /// operator's, with archiving paused on purpose), one archiving through a
    /// library, one with a command set, or one not archiving.
    #[tokio::test]
    async fn anything_but_the_packages_idle_database_is_left_alone() {
        for (row, expected) in [
            (
                with(
                    settings("on", "", true),
                    "owned",
                    Value::from(None::<String>),
                ),
                WalRetentionOutcome::NotOwned,
            ),
            (
                with(
                    settings("on", "", true),
                    "archive_library_set",
                    Value::from(Some(true)),
                ),
                WalRetentionOutcome::ArchiveLibrarySet,
            ),
            (
                settings(
                    "on",
                    ". /var/lib/postgresql/walg.env && wal-g wal-push %p",
                    true,
                ),
                WalRetentionOutcome::ArchiveCommandSet,
            ),
            (settings("off", "", true), WalRetentionOutcome::NotArchiving),
        ] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![row]])
                .into_connection();

            let outcome = stop_unarchived_wal_retention(&db).await.unwrap();

            assert_eq!(outcome, expected);
            assert_eq!(db.into_transaction_log().len(), 1, "only the read ran");
        }
    }

    /// An empty command an operator set (a configuration file, `ALTER
    /// SYSTEM`, the command line) is a deliberate pause: left alone, for any
    /// role, before anything privileged is read or written.
    #[tokio::test]
    async fn an_operators_empty_command_is_a_pause_left_alone() {
        for (source, superuser) in [
            ("configuration file", true),
            ("command line", true),
            ("configuration file", false),
        ] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![with(
                    settings("on", "", superuser),
                    "command_source",
                    Value::from(Some(source.to_string())),
                )]])
                .into_connection();

            let outcome = stop_unarchived_wal_retention(&db).await.unwrap();

            assert_eq!(
                outcome,
                WalRetentionOutcome::PausedByOperator {
                    setting_source: source.to_string()
                }
            );
            assert_eq!(db.into_transaction_log().len(), 1, "only the read ran");
        }
    }

    /// A command or library a configuration file stages for the next reload
    /// is an operator's change in progress: never overwritten.
    #[tokio::test]
    async fn a_staged_archive_change_is_left_alone() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![settings("on", "", true)]])
            .append_query_results([vec![staged(true)]])
            .into_connection();

        let outcome = stop_unarchived_wal_retention(&db).await.unwrap();

        assert_eq!(outcome, WalRetentionOutcome::ChangeStaged);
        let log = db.into_transaction_log();
        assert_eq!(log.len(), 2, "nothing was written");
        assert!(format!("{:?}", log[1]).contains("pg_file_settings"));
    }

    /// The settings read needs no privilege beyond any role's: the restricted
    /// `pg_file_settings` view is read only once the role is a superuser.
    #[tokio::test]
    async fn the_first_read_never_touches_pg_file_settings() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![settings("on", "", false)]])
            .into_connection();

        stop_unarchived_wal_retention(&db).await.unwrap_err();

        let log = db.into_transaction_log();
        assert_eq!(log.len(), 1);
        assert!(!format!("{:?}", log[0]).contains("pg_file_settings"));
    }

    /// A reload that fails, or a setting that never takes effect, is an
    /// error: the WAL is still kept.
    #[tokio::test]
    async fn a_change_the_server_does_not_apply_is_not_reported_as_done() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![settings("on", "", true)]])
            .append_query_results([vec![staged(false)]])
            .append_exec_results([executed()])
            .append_query_results([vec![reloaded(false)]])
            .into_connection();
        let error = stop_unarchived_wal_retention(&db).await.unwrap_err();
        assert!(
            matches!(error, WalRetentionError::NotApplied { .. }),
            "{error}"
        );

        let mut db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![settings("on", "", true)]])
            .append_query_results([vec![staged(false)]])
            .append_exec_results([executed()])
            .append_query_results([vec![reloaded(true)]]);
        for _ in 0..RELOAD_CHECKS {
            db = db.append_query_results([vec![settings("on", "", true)]]);
        }
        let error = stop_unarchived_wal_retention(&db.into_connection())
            .await
            .unwrap_err();
        assert!(
            matches!(error, WalRetentionError::NotApplied { .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_role_that_cannot_change_it_gets_the_statement_to_run() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![settings("on", "", false)]])
            .into_connection();

        let error = stop_unarchived_wal_retention(&db)
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("not a superuser"), "{error}");
        assert!(
            error.contains("ALTER SYSTEM SET archive_command = '/bin/true'"),
            "{error}"
        );
    }
}
