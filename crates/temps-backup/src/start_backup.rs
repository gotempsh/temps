// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The dump Temps makes before it seals stored values with data keys
//! ([`temps_config::data_keys::backup`]).
//!
//! The dump itself is made as the pre-migration backup makes it
//! ([`crate::pre_migration`]): a `pg_dump` on this machine or in a one-shot
//! container, with the telemetry tables as schema only. Two things are added,
//! because this one is the only way back:
//!
//! - it is made from an exported snapshot, and in the same snapshot the rows of
//!   every table are counted and every sealed value is digested;
//! - the finished file is read back with `pg_restore`, and has to give the same
//!   counts and digests ([`contents`]).
//!
//! It is written to `<data dir>/backups/data-keys/`, a directory only the user
//! Temps runs as can read. The installation key is not in it.

mod contents;
mod read_back;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use contents::Contents;
use sea_orm::{
    AccessMode, ConnectionTrait, DatabaseConnection, IsolationLevel, Statement, TransactionTrait,
};
use temps_config::data_keys::backup::{
    free_space, BackupError, BackupPlan, DatabaseBackup, MadeBackup, RECORDS,
};
use tracing::{info, warn};

use crate::engines::control_plane::resolve_excluded_data;
use crate::engines::pg_client_tools::{find_on_path, probe_docker};
use crate::pre_migration::{
    acquire_backup_lock, choose_dump_method, pg_dump_args, prepare_directory,
    read_server_version_num, remove_orphaned_containers_locked, remove_quietly,
    restrict_file_permissions, run_docker_pg_dump, run_host_pg_dump, server_major, DumpConnection,
    DumpMethod, PreMigrationBackupError, CONTAINER_DUMP_PATH, DOCKER_PING_TIMEOUT,
};

/// Below the data directory.
pub const DIRECTORY: &str = "backups/data-keys";
const FILE_PREFIX: &str = "temps-before-data-keys-";
const PARTIAL: &str = ".partial";
/// Left free on the disk whatever the dump takes.
const RESERVE: u64 = 512 * 1024 * 1024;

/// Dumps the control plane's own database.
pub struct StartBackup {
    db: Arc<DatabaseConnection>,
    database_url: String,
    /// `None` where nothing written to disk lasts.
    data_dir: Option<PathBuf>,
}

/// How the dump is made, and how it is read back.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Tools {
    Host { dump: DumpMethod, restore: PathBuf },
    Docker { dump: DumpMethod, image: String },
}

impl StartBackup {
    /// `data_dir` is `None` for a server whose directory does not outlast it.
    pub fn new(
        db: Arc<DatabaseConnection>,
        database_url: String,
        data_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            db,
            database_url,
            data_dir,
        }
    }

    fn directory(&self) -> Result<PathBuf, BackupError> {
        self.data_dir
            .as_ref()
            .map(|dir| dir.join(DIRECTORY))
            .ok_or_else(|| BackupError::NotPossible {
                reason: "this server keeps nothing on its disk".to_string(),
            })
    }

    async fn tools(&self) -> Result<(u32, Tools), BackupError> {
        let version = read_server_version_num(self.db.as_ref())
            .await
            .map_err(|error| self.failed(error))?;
        let major = server_major(version);
        let docker = |image: String| Tools::Docker {
            dump: DumpMethod::Docker {
                image: image.clone(),
            },
            image,
        };
        let tools = match choose_dump_method(major)
            .await
            .map_err(|error| self.failed(error))?
        {
            DumpMethod::Docker { image } => docker(image),
            DumpMethod::HostPgDump { binary, major: own } => {
                // The one it came with reads what it writes.
                let restore = binary.with_file_name("pg_restore");
                if restore.is_file() {
                    Tools::Host {
                        dump: DumpMethod::HostPgDump { binary, major: own },
                        restore,
                    }
                } else {
                    probe_docker(DOCKER_PING_TIMEOUT).await.map_err(|docker| {
                        BackupError::NotPossible {
                            reason: format!(
                                "there is no pg_restore next to {}, to check the backup with, \
                                 and {docker}",
                                binary.display()
                            ),
                        }
                    })?;
                    docker(format!("postgres:{major}"))
                }
            }
        };
        Ok((major, tools))
    }

    fn failed(&self, error: PreMigrationBackupError) -> BackupError {
        match error {
            PreMigrationBackupError::NoDumpTool {
                server_major,
                host,
                docker,
            } => BackupError::NotPossible {
                reason: format!(
                    "there is no pg_dump for PostgreSQL {server_major} on this server ({host}) and \
                     no Docker to run one ({docker})"
                ),
            },
            error => BackupError::Failed {
                reason: error.to_string(),
                external: is_external(&self.database_url),
            },
        }
    }

    fn problem(&self, reason: impl std::fmt::Display) -> BackupError {
        BackupError::Failed {
            reason: reason.to_string(),
            external: is_external(&self.database_url),
        }
    }

    /// What the tables in the dump take in the database. Compressed, the dump is
    /// smaller. Sealing every value again needs room for a second copy of the
    /// tables with values, which matters when the database is on the same disk.
    async fn needed(&self, tools: &Tools) -> Result<u64, BackupError> {
        let excluded = resolve_excluded_data(self.db.as_ref())
            .await
            .map_err(|error| self.problem(error))?;
        let bytes = |sql: String, values: Vec<sea_orm::Value>| async move {
            let row = self
                .db
                .query_one(Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::Postgres,
                    sql,
                    values,
                ))
                .await
                .and_then(|row| row.map_or(Ok(0), |row| row.try_get::<i64>("", "bytes")))
                .map_err(|error| self.problem(error))?;
            Ok::<_, BackupError>(u64::try_from(row).unwrap_or(0))
        };
        const TABLES: &str = "SELECT COALESCE(sum(pg_table_size(c.oid)), 0)::bigint AS bytes \
                              FROM pg_class c WHERE c.relkind IN ('r', 'm') \
                              AND c.relnamespace = 'public'::regnamespace AND ";
        let dump = bytes(
            format!("{TABLES} NOT c.relname = ANY(string_to_array($1, ','))"),
            vec![excluded.tables.join(",").into()],
        )
        .await?;
        let with_values = bytes(
            format!("{TABLES} c.relname = ANY(string_to_array($1, ','))"),
            vec![contents::tables_with_values().join(",").into()],
        )
        .await?;
        // A container's dump is copied out as an archive that is then unpacked.
        let copies = match tools {
            Tools::Host { .. } => 1,
            Tools::Docker { .. } => 2,
        };
        Ok(dump * copies + with_values + RESERVE)
    }

    async fn write(
        &self,
        tools: &Tools,
        partial: &Path,
    ) -> Result<(contents::Expected, u64), BackupError> {
        let connection = DumpConnection::from_database_url(&self.database_url)
            .map_err(|error| self.failed(error))?;
        let excluded = resolve_excluded_data(self.db.as_ref())
            .await
            .map_err(|error| self.problem(error))?;
        let transaction = self
            .db
            .begin_with_config(
                Some(IsolationLevel::RepeatableRead),
                Some(AccessMode::ReadOnly),
            )
            .await
            .map_err(|error| self.problem(error))?;
        // It waits for the dump, however long that takes.
        transaction
            .execute_unprepared(
                "SET LOCAL idle_in_transaction_session_timeout = 0; \
                 SET LOCAL statement_timeout = 0; SET LOCAL lock_timeout = '10s'",
            )
            .await
            .map_err(|error| self.problem(error))?;
        let snapshot: String = transaction
            .query_one(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT pg_export_snapshot() AS snapshot",
            ))
            .await
            .and_then(|row| row.map_or(Ok(String::new()), |row| row.try_get("", "snapshot")))
            .map_err(|error| self.problem(error))?;
        let mut left_out = excluded.tables.clone();
        left_out.push(RECORDS.to_string());
        let expected = contents::of_database(&transaction, &left_out)
            .await
            .map_err(|error| self.problem(error))?;

        let mut patterns = excluded.patterns;
        patterns.push(format!("public.{RECORDS}"));
        let args = |output: &str| {
            let mut args = pg_dump_args(&connection.uri, output, &patterns);
            args.push(format!("--snapshot={snapshot}"));
            args
        };
        let password = connection.password.as_deref();
        match tools {
            Tools::Host { dump, .. } => {
                let DumpMethod::HostPgDump { binary, .. } = dump else {
                    return Err(self.problem("no pg_dump was chosen"));
                };
                let (program, args) = politely(binary, args(&partial.display().to_string()));
                run_host_pg_dump(&program, args, password, dump, partial).await
            }
            Tools::Docker { dump, image } => {
                let args = args(CONTAINER_DUMP_PATH);
                run_docker_pg_dump(image, args, password, dump, partial, partial).await
            }
        }
        .map_err(|error| self.failed(error))?;
        // The snapshot is needed until pg_dump has it, and not longer.
        transaction
            .rollback()
            .await
            .map_err(|error| self.problem(error))?;
        let size = tokio::fs::metadata(partial)
            .await
            .map_err(|error| self.problem(error))?
            .len();
        Ok((expected, size))
    }

    async fn read_back(&self, tools: &Tools, partial: &Path) -> Result<Contents, BackupError> {
        match tools {
            Tools::Host { restore, .. } => read_back::on_host(restore, partial).await,
            Tools::Docker { image, .. } => read_back::in_container(image, partial).await,
        }
        .map_err(|reason| BackupError::Differs {
            reason: format!("it could not be read back: {reason}"),
        })
    }
}

#[async_trait::async_trait]
impl DatabaseBackup for StartBackup {
    async fn plan(&self) -> Result<BackupPlan, BackupError> {
        let directory = self.directory()?;
        let (_, tools) = self.tools().await?;
        let needed = self.needed(&tools).await?;
        // The directory may not be there yet.
        let free = directory
            .ancestors()
            .find_map(|existing| existing.exists().then(|| free_space(existing)).flatten());
        Ok(BackupPlan {
            directory: directory.display().to_string(),
            needed,
            free,
        })
    }

    fn path(&self, name: &str) -> String {
        self.data_dir
            .as_deref()
            .unwrap_or(Path::new(""))
            .join(DIRECTORY)
            .join(format!("{FILE_PREFIX}{name}.dump"))
            .display()
            .to_string()
    }

    async fn make(&self, name: &str) -> Result<MadeBackup, BackupError> {
        let directory = self.directory()?;
        prepare_directory(&directory).map_err(|error| self.failed(error))?;
        let _lock = acquire_backup_lock(&directory).map_err(|error| self.failed(error))?;
        remove_leftovers_locked(&directory).await;
        let (_, tools) = self.tools().await?;
        self.plan().await?.fits()?;

        let path = PathBuf::from(self.path(name));
        let partial = PathBuf::from(format!("{}{PARTIAL}", path.display()));
        let started = std::time::Instant::now();
        let made = async {
            let (expected, size) = self.write(&tools, &partial).await?;
            restrict_file_permissions(&partial);
            let found = self.read_back(&tools, &partial).await?;
            expected
                .compare(&found)
                .map_err(|reason| BackupError::Differs { reason })?;
            let file = tokio::fs::File::open(&partial)
                .await
                .map_err(|error| self.problem(error))?;
            file.sync_all().await.map_err(|error| self.problem(error))?;
            tokio::fs::rename(&partial, &path)
                .await
                .map_err(|error| self.problem(error))?;
            Ok::<_, BackupError>(MadeBackup {
                path: path.display().to_string(),
                size,
                tables: expected.tables(),
                rows: expected.rows(),
                sealed_values: expected.sealed_values(),
            })
        }
        .await;
        match &made {
            Ok(made) => info!(
                path = made.path,
                bytes = made.size,
                seconds = started.elapsed().as_secs(),
                "Backed up the database before data keys"
            ),
            Err(_) => remove_quietly(&partial).await,
        }
        made
    }

    async fn remove_leftovers(&self) {
        let Ok(directory) = self.directory() else {
            return;
        };
        if !directory.is_dir() {
            return;
        }
        // Held while a backup is made, and given back by the system when its
        // process ends in whatever way.
        if let Ok(_lock) = acquire_backup_lock(&directory) {
            remove_leftovers_locked(&directory).await;
        }
    }

    async fn delete(&self, path: &str) -> std::io::Result<()> {
        remove_quietly(Path::new(&format!("{path}{PARTIAL}"))).await;
        match tokio::fs::remove_file(path).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            Ok(()) | Err(_) => Ok(()),
        }
    }
}

/// Only while holding the lock of `directory`, so nobody is writing these.
async fn remove_leftovers_locked(directory: &Path) {
    // The containers first: one that still writes would keep the room.
    remove_orphaned_containers_locked(directory).await;
    remove_partial_files(directory);
}

fn remove_partial_files(directory: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // The archive a container's dump is copied out in ends in `.tar`.
        if name.starts_with(FILE_PREFIX) && (name.ends_with(PARTIAL) || name.ends_with(".tar")) {
            if let Err(error) = std::fs::remove_file(entry.path()) {
                warn!(path = %entry.path().display(), %error, "Could not remove an unfinished backup");
            }
        }
    }
}

/// The command at the lowest priority, where there is `nice`: the server goes on
/// working next to it, on one core perhaps.
fn politely(program: &Path, args: Vec<String>) -> (PathBuf, Vec<String>) {
    match find_on_path("nice") {
        Some(nice) => {
            let mut all = vec!["-n".to_string(), "19".to_string()];
            all.push(program.display().to_string());
            all.extend(args);
            (nice, all)
        }
        None => (program.to_path_buf(), args),
    }
}

/// Whether the database is somewhere else than this server and its containers: a
/// name with a dot in it, or an address that is not this machine's.
fn is_external(database_url: &str) -> bool {
    let Ok(url) = url::Url::parse(database_url) else {
        return false;
    };
    let Some(host) = url.host_str().filter(|host| !host.is_empty()) else {
        // A socket.
        return false;
    };
    let address = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(address) = address.parse::<std::net::IpAddr>() {
        return !address.is_loopback();
    }
    host.contains('.') && host != "host.docker.internal"
}

#[cfg(test)]
mod tests;
