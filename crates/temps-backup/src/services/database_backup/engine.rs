// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Dumping one database out of a shared server, and loading such a dump into
//! another database on the same server.
//!
//! Everything runs through `docker exec` in the server's own container, with
//! the tools the server image already ships (`pg_dump`/`pg_restore`/`psql`,
//! `mariadb-dump`/`mariadb`), so no sidecar image is pulled and nothing is
//! bind-mounted. A dump's stdout is streamed into an S3 multipart upload and a
//! restore's stdin is streamed from the S3 object, so memory stays bounded by
//! one upload part whatever the database's size, and no file is written on the
//! Temps host.
//!
//! Credentials travel in the exec's environment (`PGPASSWORD`, `MYSQL_PWD`),
//! never in argv. Database names reach the tools as single arguments and are
//! checked by [`is_safe_database_name`] first, so a name can never be read as
//! an option, a connection string or SQL.

use std::sync::Arc;

use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecResults};
use bollard::Docker;
use futures::StreamExt;
use temps_docker_util::{exec_capture, ExecCaptureOptions, OutputLimit};
use temps_providers::externalsvc::s3_multipart::MultipartUpload;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

/// How much of a tool's stderr an error keeps: the end, where it explains.
const STDERR_TAIL: usize = 8 * 1024;
/// How long Temps waits for a short administrative statement (exists,
/// create, drop). Stopping the wait does not stop the statement, so the
/// database server is told to end it sooner itself: the client gives up
/// connecting after [`ADMIN_CONNECT_SECS`], and the server ends a statement
/// that waits for a lock (MariaDB, MySQL) or runs at all (PostgreSQL) longer
/// than [`ADMIN_STATEMENT_SECS`]. So a restore that fails on this wait does
/// not leave its `CREATE` or `DROP` running behind it, to create or drop the
/// database after the restore reported failure. (On MariaDB a statement
/// holding no lock is not bounded; creating or dropping a database waits for
/// locks, then only creates or removes its files.)
const ADMIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// How much of an admin statement's answer is read; a longer one is refused.
const ADMIN_OUTPUT_LIMIT: usize = 64 * 1024;
/// How many sessions `end_sessions` lists at a time: 1000 ids of at most 20
/// digits stay well inside [`ADMIN_OUTPUT_LIMIT`].
const SESSIONS_PER_ROUND: usize = 1000;
/// How many times `end_sessions` lists and kills before leaving the rest to
/// the drop (which waits for them, up to [`ADMIN_STATEMENT_SECS`]).
const SESSION_ROUNDS: usize = 10;
/// How long the admin client may take to connect.
const ADMIN_CONNECT_SECS: u64 = 30;
/// How long the server lets one admin statement run or wait for a lock.
const ADMIN_STATEMENT_SECS: u64 = 60;
const _: () = assert!(
    ADMIN_CONNECT_SECS + ADMIN_STATEMENT_SECS < ADMIN_TIMEOUT.as_secs(),
    "the server must end an admin statement before Temps stops waiting for it"
);

/// The database engines a single database can be dumped from.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum DatabaseEngine {
    Postgres,
    Mariadb,
}

impl DatabaseEngine {
    /// The engine of an `external_services.service_type`, if one database of
    /// it can be dumped on its own.
    pub fn from_service_type(service_type: &str) -> Option<Self> {
        match service_type {
            "postgres" => Some(Self::Postgres),
            "mariadb" | "mysql" => Some(Self::Mariadb),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Mariadb => "mariadb",
        }
    }

    pub fn from_stored(value: &str) -> Option<Self> {
        match value {
            "postgres" => Some(Self::Postgres),
            "mariadb" => Some(Self::Mariadb),
            _ => None,
        }
    }

    /// The stored `database_backups.format` of this engine's dumps.
    pub fn format(self) -> &'static str {
        match self {
            // `pg_dump -Fc`: compressed, restored with `pg_restore`.
            Self::Postgres => "pg_custom",
            // `mariadb-dump | gzip`: plain SQL, gzipped.
            Self::Mariadb => "sql_gzip",
        }
    }

    /// The file name suffix of a downloaded dump.
    pub fn file_extension(self) -> &'static str {
        match self {
            Self::Postgres => "dump",
            Self::Mariadb => "sql.gz",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Postgres => "application/octet-stream",
            Self::Mariadb => "application/gzip",
        }
    }

    /// Databases a restore may never create or replace: the server's own.
    fn reserved_databases(self) -> &'static [&'static str] {
        match self {
            Self::Postgres => &["postgres", "template0", "template1"],
            Self::Mariadb => &["mysql", "information_schema", "performance_schema", "sys"],
        }
    }
}

/// A database name that every tool here reads as exactly that name: 1 to 63
/// bytes of letters, digits and `_`, not starting with a digit. Temps' own
/// database names (normalized project/environment slugs and custom link
/// names) all qualify.
pub fn is_safe_database_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name.chars().all(|c| c.is_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
}

/// Whether `name` is one of the server's own databases for `engine`.
pub fn is_reserved_database(engine: DatabaseEngine, name: &str) -> bool {
    engine
        .reserved_databases()
        .iter()
        .any(|reserved| reserved.eq_ignore_ascii_case(name))
}

impl ServerAccess {
    /// Whether `name` belongs to the server itself rather than to a project:
    /// one of the engine's system databases, or the database the server was
    /// created with.
    pub fn is_server_owned(&self, name: &str) -> bool {
        is_reserved_database(self.engine, name)
            || self
                .configured_database
                .as_deref()
                .is_some_and(|configured| configured == name)
    }
}

/// How to reach the server inside its container.
#[derive(Clone)]
pub struct ServerAccess {
    pub engine: DatabaseEngine,
    pub service_id: i32,
    pub container: String,
    /// The PostgreSQL user the service was created with; `root` for MariaDB.
    pub user: String,
    pub password: String,
    /// Connect to PostgreSQL over local TCP instead of the socket; set by
    /// [`ServerAccess::probe`] when the socket refuses the user.
    pub over_tcp: bool,
    /// The database the server was created with (its configured `database`),
    /// if any: the server's own, so a restore never replaces it, even when a
    /// project's custom link names it.
    pub configured_database: Option<String>,
}

impl std::fmt::Debug for ServerAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerAccess")
            .field("engine", &self.engine)
            .field("service_id", &self.service_id)
            .field("container", &self.container)
            .field("user", &self.user)
            .field("password", &"***")
            .field("over_tcp", &self.over_tcp)
            .finish()
    }
}

/// Why dumping or restoring one database failed.
#[derive(Debug, thiserror::Error)]
pub enum DatabaseDumpError {
    #[error(
        "Could not {step} for {operation} in container '{container}' of service {service_id}: \
         {reason}"
    )]
    Exec {
        service_id: i32,
        container: String,
        operation: &'static str,
        step: &'static str,
        reason: String,
    },
    #[error(
        "{operation} in container '{container}' of service {service_id} exited with code \
         {exit_code}: {stderr}"
    )]
    Failed {
        service_id: i32,
        container: String,
        operation: &'static str,
        exit_code: i64,
        stderr: String,
    },
    #[error(
        "Dumping database '{database}' in container '{container}' of service {service_id} \
         produced no output"
    )]
    EmptyDump {
        service_id: i32,
        container: String,
        database: String,
    },
    #[error("Database name '{name}' is not one Temps dumps or restores: {reason}")]
    UnsafeName { name: String, reason: &'static str },
    #[error("Backup storage object '{key}' in bucket '{bucket}': {reason}")]
    Storage {
        bucket: String,
        key: String,
        reason: String,
    },
    #[error("{operation} of database '{database}' on service {service_id} was cancelled")]
    Cancelled {
        service_id: i32,
        operation: &'static str,
        database: String,
    },
}

fn require_safe_name(name: &str) -> Result<(), DatabaseDumpError> {
    if is_safe_database_name(name) {
        Ok(())
    } else {
        Err(DatabaseDumpError::UnsafeName {
            name: name.to_string(),
            reason: "only letters, digits and '_' (at most 63 bytes, not starting with a digit)",
        })
    }
}

/// `"name"` as a PostgreSQL identifier.
fn pg_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `'value'` as a SQL string literal.
fn sql_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// `` `name` `` as a MariaDB identifier.
fn maria_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Pick the MariaDB client and dump tool the image has.
const MARIADB_TOOLS: &str = "if command -v mariadb >/dev/null 2>&1; then client=mariadb; \
     else client=mysql; fi; \
     if command -v mariadb-dump >/dev/null 2>&1; then dump=mariadb-dump; else dump=mysqldump; fi; ";

/// Run `$1 | gzip` (dump) or `gunzip | $1` (restore) with either stage's
/// failure failing the script: POSIX `sh` has no `pipefail`, so the first
/// stage's status leaves the pipeline on descriptor 3.
fn mariadb_dump_script() -> String {
    format!(
        "{MARIADB_TOOLS}exec 4>&1; \
         status=$({{ {{ $dump --single-transaction --quick --routines --triggers --events \
         -uroot \"$1\" 3>&- 4>&-; echo $? >&3; }} | gzip >&4 3>&- 4>&-; }} 3>&1); \
         gzip_status=$?; \
         [ \"$status\" = 0 ] && status=$gzip_status; \
         [ \"$status\" = 0 ] && exit 0; \
         echo \"temps: the dump failed with status ${{status:-unknown}}, gzip with status \
         $gzip_status\" >&2; exit \"${{status:-1}}\""
    )
}

fn mariadb_restore_script() -> String {
    format!(
        "{MARIADB_TOOLS}exec 4>&1; \
         status=$({{ {{ gunzip -c 3>&- 4>&-; echo $? >&3; }} | $client -uroot \"$1\" >&4 3>&- \
         4>&-; }} 3>&1); \
         client_status=$?; \
         [ \"$status\" = 0 ] && status=$client_status; \
         [ \"$status\" = 0 ] && exit 0; \
         echo \"temps: gunzip exited with status ${{status:-unknown}}, the client with status \
         $client_status\" >&2; exit \"${{status:-1}}\""
    )
}

impl ServerAccess {
    fn env(&self) -> Vec<String> {
        match self.engine {
            DatabaseEngine::Postgres => vec![format!("PGPASSWORD={}", self.password)],
            DatabaseEngine::Mariadb => vec![
                format!("MYSQL_PWD={}", self.password),
                format!("MARIADB_PWD={}", self.password),
            ],
        }
    }

    fn pg_connection_args(&self, database: &str) -> Vec<String> {
        let mut args = Vec::new();
        if self.over_tcp {
            args.extend(["-h".to_string(), "127.0.0.1".to_string()]);
        }
        args.extend([
            "-w".to_string(),
            "-U".to_string(),
            self.user.clone(),
            "-d".to_string(),
            database.to_string(),
        ]);
        args
    }

    /// The command that writes `database`'s dump to stdout.
    pub fn dump_command(&self, database: &str) -> Result<Vec<String>, DatabaseDumpError> {
        require_safe_name(database)?;
        Ok(match self.engine {
            DatabaseEngine::Postgres => {
                let mut command: Vec<String> = ["pg_dump", "-Fc", "--no-owner", "--no-privileges"]
                    .iter()
                    .map(|arg| arg.to_string())
                    .collect();
                command.extend(self.pg_connection_args(database));
                command
            }
            DatabaseEngine::Mariadb => vec![
                "sh".to_string(),
                "-c".to_string(),
                mariadb_dump_script(),
                "temps-database-dump".to_string(),
                database.to_string(),
            ],
        })
    }

    /// The command that loads a dump read from stdin into `database`.
    pub fn restore_command(&self, database: &str) -> Result<Vec<String>, DatabaseDumpError> {
        require_safe_name(database)?;
        Ok(match self.engine {
            DatabaseEngine::Postgres => {
                // One transaction: a dump that fails part way leaves nothing.
                let mut command: Vec<String> = [
                    "pg_restore",
                    "--no-owner",
                    "--no-privileges",
                    "--single-transaction",
                ]
                .iter()
                .map(|arg| arg.to_string())
                .collect();
                command.extend(self.pg_connection_args(database));
                command
            }
            DatabaseEngine::Mariadb => vec![
                "sh".to_string(),
                "-c".to_string(),
                mariadb_restore_script(),
                "temps-database-restore".to_string(),
                database.to_string(),
            ],
        })
    }

    /// The command that runs one administrative statement and prints its
    /// result unadorned.
    fn admin_command(&self, sql: &str) -> Vec<String> {
        match self.engine {
            DatabaseEngine::Postgres => {
                let mut command: Vec<String> =
                    ["psql", "-X", "-A", "-t", "-q", "-v", "ON_ERROR_STOP=1"]
                        .iter()
                        .map(|arg| arg.to_string())
                        .collect();
                command.extend(self.pg_connection_args("postgres"));
                command.extend(["-c".to_string(), sql.to_string()]);
                command
            }
            // `lock_wait_timeout` bounds what can hold a database statement
            // up on both MariaDB and MySQL: waiting for the locks of
            // statements still running on that database.
            DatabaseEngine::Mariadb => vec![
                "sh".to_string(),
                "-c".to_string(),
                format!(
                    "{MARIADB_TOOLS}exec $client -N -B -uroot \
                     --connect-timeout={ADMIN_CONNECT_SECS} \
                     -e \"SET SESSION lock_wait_timeout={ADMIN_STATEMENT_SECS}; $1\""
                ),
                "temps-database-admin".to_string(),
                sql.to_string(),
            ],
        }
    }

    /// The environment of an admin statement: the credentials, and on
    /// PostgreSQL the connect and statement bounds (see [`ADMIN_TIMEOUT`]).
    fn admin_env(&self) -> Vec<String> {
        let mut env = self.env();
        if self.engine == DatabaseEngine::Postgres {
            env.push(format!("PGCONNECT_TIMEOUT={ADMIN_CONNECT_SECS}"));
            env.push(format!(
                "PGOPTIONS=-c statement_timeout={ADMIN_STATEMENT_SECS}s"
            ));
        }
        env
    }

    pub fn exists_sql(&self, database: &str) -> String {
        match self.engine {
            DatabaseEngine::Postgres => format!(
                "SELECT count(*) FROM pg_catalog.pg_database WHERE datname = {}",
                sql_literal(database)
            ),
            DatabaseEngine::Mariadb => format!(
                "SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = {}",
                sql_literal(database)
            ),
        }
    }

    pub fn create_sql(&self, database: &str) -> String {
        match self.engine {
            DatabaseEngine::Postgres => format!(
                "CREATE DATABASE {} OWNER {}",
                pg_ident(database),
                pg_ident(&self.user)
            ),
            DatabaseEngine::Mariadb => format!("CREATE DATABASE {}", maria_ident(database)),
        }
    }

    pub fn drop_sql(&self, database: &str) -> String {
        match self.engine {
            // FORCE ends the sessions still connected (PostgreSQL 13+).
            DatabaseEngine::Postgres => format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                pg_ident(database)
            ),
            DatabaseEngine::Mariadb => format!("DROP DATABASE IF EXISTS {}", maria_ident(database)),
        }
    }

    pub(super) async fn run_admin(
        &self,
        docker: &Docker,
        operation: &'static str,
        sql: &str,
    ) -> Result<String, DatabaseDumpError> {
        let command = self.admin_command(sql);
        let env = self.admin_env();
        let output = exec_capture(
            docker,
            &self.container,
            CreateExecOptions {
                cmd: Some(command),
                env: Some(env),
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                ..Default::default()
            },
            ExecCaptureOptions::separate(
                OutputLimit::Head(ADMIN_OUTPUT_LIMIT),
                OutputLimit::Tail(STDERR_TAIL),
            )
            .timeout(ADMIN_TIMEOUT),
        )
        .await
        .map_err(|error| DatabaseDumpError::Exec {
            service_id: self.service_id,
            container: self.container.clone(),
            operation,
            step: "run the statement",
            reason: error.to_string(),
        })?;
        let exit_code = output.exit_code.unwrap_or(-1);
        if exit_code != 0 {
            return Err(DatabaseDumpError::Failed {
                service_id: self.service_id,
                container: self.container.clone(),
                operation,
                exit_code,
                stderr: output.stderr.trim().to_string(),
            });
        }
        // An answer cut short could end mid-value, which would read as a
        // different, valid one: refuse it rather than act on part of it.
        if output.stdout_truncated {
            return Err(DatabaseDumpError::Exec {
                service_id: self.service_id,
                container: self.container.clone(),
                operation,
                step: "read the statement's answer",
                reason: format!("it was longer than {ADMIN_OUTPUT_LIMIT} bytes"),
            });
        }
        Ok(output.stdout)
    }

    /// Choose how to reach PostgreSQL: the socket when it accepts the user,
    /// local TCP (with the password) otherwise. A no-op for MariaDB.
    pub async fn probe(&mut self, docker: &Docker) -> Result<(), DatabaseDumpError> {
        if self.engine != DatabaseEngine::Postgres {
            return Ok(());
        }
        self.over_tcp = false;
        let socket = self
            .run_admin(docker, "Connecting to PostgreSQL", "SELECT 1")
            .await;
        if socket.is_ok() {
            return Ok(());
        }
        self.over_tcp = true;
        self.run_admin(docker, "Connecting to PostgreSQL", "SELECT 1")
            .await
            .map(|_| ())
    }

    pub async fn database_exists(
        &self,
        docker: &Docker,
        database: &str,
    ) -> Result<bool, DatabaseDumpError> {
        require_safe_name(database)?;
        let output = self
            .run_admin(
                docker,
                "Looking up the database",
                &self.exists_sql(database),
            )
            .await?;
        Ok(output.trim().parse::<i64>().unwrap_or(0) > 0)
    }

    pub async fn create_database(
        &self,
        docker: &Docker,
        database: &str,
    ) -> Result<(), DatabaseDumpError> {
        require_safe_name(database)?;
        self.run_admin(docker, "Creating the database", &self.create_sql(database))
            .await
            .map(|_| ())
    }

    /// Up to [`SESSIONS_PER_ROUND`] sessions connected to `database`, other
    /// than the one asking and those already being killed. Names are matched
    /// as the server tells databases apart: `PROCESSLIST.DB` compares without
    /// regard to case, so on a server where `shop` and `Shop` are two
    /// databases (`lower_case_table_names = 0`) the match is exact; where
    /// names are compared in lowercase (1 and 2) it stays case-insensitive.
    pub fn sessions_sql(&self, database: &str) -> String {
        let name = sql_literal(database);
        format!(
            "SELECT ID FROM information_schema.PROCESSLIST WHERE \
             IF(@@lower_case_table_names = 0, CAST(DB AS BINARY) = CAST({name} AS BINARY), \
             DB = {name}) \
             AND ID <> CONNECTION_ID() AND COMMAND <> 'Killed' ORDER BY ID \
             LIMIT {SESSIONS_PER_ROUND}"
        )
    }

    /// End every session connected to `database`, and what it is running,
    /// before the database is replaced; return how many were ended. On
    /// PostgreSQL `DROP DATABASE … WITH (FORCE)` does this itself, so this
    /// is MariaDB's: its drop only waits for statements in flight, and a
    /// restore client that outlived its Temps (it had already been sent the
    /// whole dump) would go on writing into the replacement.
    pub async fn end_sessions(
        &self,
        docker: &Docker,
        database: &str,
    ) -> Result<usize, DatabaseDumpError> {
        const OPERATION: &str = "Ending the sessions connected to the database";
        require_safe_name(database)?;
        if self.engine != DatabaseEngine::Mariadb {
            return Ok(0);
        }
        // In rounds, so each answer stays short, until none is left (a
        // killed session is no longer listed) or the rounds run out.
        let mut ended = 0;
        for _ in 0..SESSION_ROUNDS {
            let listed = self
                .run_admin(docker, OPERATION, &self.sessions_sql(database))
                .await?;
            let ids: Vec<u64> = listed
                .lines()
                .filter_map(|line| line.trim().parse::<u64>().ok())
                .collect();
            if ids.is_empty() {
                break;
            }
            for id in ids {
                match self
                    .run_admin(docker, OPERATION, &format!("KILL CONNECTION {id}"))
                    .await
                {
                    Ok(_) => ended += 1,
                    // ER_NO_SUCH_THREAD: it ended between the list and the kill.
                    Err(DatabaseDumpError::Failed { ref stderr, .. })
                        if stderr.contains("ERROR 1094") => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(ended)
    }

    pub async fn drop_database(
        &self,
        docker: &Docker,
        database: &str,
    ) -> Result<(), DatabaseDumpError> {
        require_safe_name(database)?;
        self.run_admin(docker, "Dropping the database", &self.drop_sql(database))
            .await
            .map(|_| ())
    }

    /// Dump `database` and stream it to `key` in `bucket` by multipart
    /// upload; return the uploaded size. A failed, empty or cancelled dump
    /// leaves no object behind.
    pub async fn dump_to_s3(
        &self,
        docker: &Docker,
        client: aws_sdk_s3::Client,
        bucket: &str,
        key: &str,
        database: &str,
        cancel: &CancellationToken,
    ) -> Result<u64, DatabaseDumpError> {
        const OPERATION: &str = "Dumping the database";
        let command = self.dump_command(database)?;
        let exec_error = |step: &'static str, reason: String| DatabaseDumpError::Exec {
            service_id: self.service_id,
            container: self.container.clone(),
            operation: OPERATION,
            step,
            reason,
        };
        let exec = docker
            .create_exec(
                &self.container,
                CreateExecOptions {
                    cmd: Some(command),
                    env: Some(self.env()),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await
            .map_err(|error| exec_error("create its exec", error.to_string()))?;
        let StartExecResults::Attached { mut output, .. } = docker
            .start_exec(&exec.id, None)
            .await
            .map_err(|error| exec_error("start its exec", error.to_string()))?
        else {
            return Err(exec_error(
                "attach to its exec",
                "the exec started detached".to_string(),
            ));
        };
        let storage_error = |reason: String| DatabaseDumpError::Storage {
            bucket: bucket.to_string(),
            key: key.to_string(),
            reason,
        };
        let mut upload = MultipartUpload::start_in(
            client,
            bucket,
            key,
            &format!("database {database}"),
            self.engine.content_type(),
        )
        .await
        .map_err(|error| storage_error(error.to_string()))?;
        let mut stderr = String::new();
        loop {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => {
                    upload.abort().await;
                    return Err(DatabaseDumpError::Cancelled {
                        service_id: self.service_id,
                        operation: OPERATION,
                        database: database.to_string(),
                    });
                }
                chunk = output.next() => chunk,
            };
            match chunk {
                None => break,
                Some(Ok(LogOutput::StdOut { message })) => {
                    if let Err(error) = upload.write(&message).await {
                        upload.abort().await;
                        return Err(storage_error(error.to_string()));
                    }
                }
                Some(Ok(LogOutput::StdErr { message })) => {
                    push_tail(&mut stderr, &message);
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    upload.abort().await;
                    return Err(exec_error("read its output", error.to_string()));
                }
            }
        }
        let exit_code = match docker.inspect_exec(&exec.id).await {
            Ok(info) => info.exit_code.unwrap_or(-1),
            Err(error) => {
                upload.abort().await;
                return Err(exec_error("read its exit code", error.to_string()));
            }
        };
        if exit_code != 0 {
            upload.abort().await;
            return Err(DatabaseDumpError::Failed {
                service_id: self.service_id,
                container: self.container.clone(),
                operation: OPERATION,
                exit_code,
                stderr: stderr.trim().to_string(),
            });
        }
        if upload.written() == 0 {
            upload.abort().await;
            return Err(DatabaseDumpError::EmptyDump {
                service_id: self.service_id,
                container: self.container.clone(),
                database: database.to_string(),
            });
        }
        upload
            .finish()
            .await
            .map_err(|error| storage_error(error.to_string()))
    }

    /// Stream the dump at `key` in `bucket` into `database`, which must
    /// already exist.
    /// Load `body`, a dump opened with [`open_dump`] from `bucket`/`key`,
    /// into `database`.
    pub async fn restore_from_s3(
        &self,
        docker: &Docker,
        body: aws_sdk_s3::primitives::ByteStream,
        bucket: &str,
        key: &str,
        database: &str,
        cancel: &CancellationToken,
    ) -> Result<(), DatabaseDumpError> {
        const OPERATION: &str = "Restoring the database";
        let command = self.restore_command(database)?;
        let storage_error = |reason: String| DatabaseDumpError::Storage {
            bucket: bucket.to_string(),
            key: key.to_string(),
            reason,
        };
        let mut body = body;

        let exec_error = |step: &'static str, reason: String| DatabaseDumpError::Exec {
            service_id: self.service_id,
            container: self.container.clone(),
            operation: OPERATION,
            step,
            reason,
        };
        let exec = docker
            .create_exec(
                &self.container,
                CreateExecOptions {
                    cmd: Some(command),
                    env: Some(self.env()),
                    attach_stdin: Some(true),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await
            .map_err(|error| exec_error("create its exec", error.to_string()))?;
        let StartExecResults::Attached {
            mut output,
            mut input,
        } = docker
            .start_exec(&exec.id, None)
            .await
            .map_err(|error| exec_error("start its exec", error.to_string()))?
        else {
            return Err(exec_error(
                "attach to its exec",
                "the exec started detached".to_string(),
            ));
        };

        // Read the tool's output while its input is written, so a tool that
        // writes while it reads never blocks on a full pipe.
        let stderr = Arc::new(tokio::sync::Mutex::new(String::new()));
        let reader = {
            let stderr = Arc::clone(&stderr);
            tokio::spawn(async move {
                while let Some(chunk) = output.next().await {
                    match chunk {
                        Ok(LogOutput::StdErr { message }) | Ok(LogOutput::StdOut { message }) => {
                            push_tail(&mut *stderr.lock().await, &message);
                        }
                        Ok(_) => {}
                        Err(error) => return Err(error.to_string()),
                    }
                }
                Ok(())
            })
        };
        let abort_reader = AbortOnDrop(reader.abort_handle());

        loop {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(DatabaseDumpError::Cancelled {
                        service_id: self.service_id,
                        operation: OPERATION,
                        database: database.to_string(),
                    });
                }
                chunk = body.try_next() => chunk,
            };
            match chunk {
                Ok(Some(bytes)) => {
                    if let Err(error) = input.write_all(&bytes).await {
                        // The tool exited early; its exit code and stderr
                        // explain why, so read them below.
                        tracing::debug!(
                            service_id = self.service_id,
                            database,
                            error = %error,
                            "restore input closed before the dump was fully written"
                        );
                        break;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    return Err(storage_error(format!("reading the dump: {error}")));
                }
            }
        }
        // End of input: the tool sees EOF and finishes.
        let _ = input.shutdown().await;
        drop(input);
        let read = reader
            .await
            .map_err(|error| exec_error("read its output", error.to_string()))?;
        drop(abort_reader);
        read.map_err(|reason| exec_error("read its output", reason))?;

        let exit_code = docker
            .inspect_exec(&exec.id)
            .await
            .map_err(|error| exec_error("read its exit code", error.to_string()))?
            .exit_code
            .unwrap_or(-1);
        if exit_code != 0 {
            return Err(DatabaseDumpError::Failed {
                service_id: self.service_id,
                container: self.container.clone(),
                operation: OPERATION,
                exit_code,
                stderr: stderr.lock().await.trim().to_string(),
            });
        }
        Ok(())
    }
}

/// Aborts a spawned task when dropped, so an early return never leaves the
/// output reader running.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn push_tail(buffer: &mut String, bytes: &[u8]) {
    buffer.push_str(&String::from_utf8_lossy(bytes));
    if buffer.len() > 2 * STDERR_TAIL {
        let mut start = buffer.len() - STDERR_TAIL;
        while !buffer.is_char_boundary(start) {
            start += 1;
        }
        buffer.drain(..start);
    }
}

/// `<bucket_path>/database_backups/<engine>/<service>/<database>/<stamp>-<id>.<ext>`:
/// where one dump is stored in the backup storage, next to (never inside) the
/// whole-server backups' prefixes.
pub fn dump_key(
    bucket_path: &str,
    engine: DatabaseEngine,
    service_name: &str,
    database: &str,
    backup_id: i32,
    at: chrono::DateTime<chrono::Utc>,
) -> String {
    let prefix = bucket_path.trim_matches('/');
    let file = format!(
        "{}-{backup_id}.{}",
        at.format("%Y%m%dT%H%M%SZ"),
        engine.file_extension()
    );
    let path = format!(
        "database_backups/{}/{}/{database}/{file}",
        engine.as_str(),
        key_segment(service_name)
    );
    if prefix.is_empty() {
        path
    } else {
        format!("{prefix}/{path}")
    }
}

/// `name` as one key segment: a service's display name may contain `/` (an
/// imported `team/primary`), which would otherwise add segments and make the
/// key fail [`key_belongs_to`]. The segment only groups a service's dumps;
/// the dump is identified by its database and id.
fn key_segment(name: &str) -> String {
    let segment: String = name
        .chars()
        .map(|c| if c == '/' || c == '\\' { '_' } else { c })
        .collect();
    match segment.as_str() {
        "" | "." | ".." => "service".to_string(),
        _ => segment,
    }
}

/// Open the dump at `bucket`/`key` for reading. A restore opens it before it
/// touches the target database, so a missing or unreadable dump changes
/// nothing.
pub async fn open_dump(
    client: &aws_sdk_s3::Client,
    bucket: &str,
    key: &str,
) -> Result<aws_sdk_s3::primitives::ByteStream, DatabaseDumpError> {
    client
        .get_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .map(|object| object.body)
        .map_err(|error| DatabaseDumpError::Storage {
            bucket: bucket.to_string(),
            key: key.to_string(),
            reason: aws_sdk_s3::error::DisplayErrorContext(&error).to_string(),
        })
}

/// Whether `key` is where [`dump_key`] puts backup `backup_id` of `database`:
/// `<prefix>/database_backups/<engine>/<service>/<database>/<when>-<id>.<ext>`.
/// A stored key is checked against the row's own identity before it is read,
/// served or deleted, so a wrong key can never hand one project another dump.
///
/// The five segments [`dump_key`] writes must be non-empty and neither `.`
/// nor `..`. The prefix is the storage source's `bucket_path`, which an
/// administrator configures and [`dump_key`] keeps as it is, so it is not
/// checked: a path such as `tenant//daily` must keep its dumps reachable.
pub fn key_belongs_to(key: &str, engine: DatabaseEngine, database: &str, backup_id: i32) -> bool {
    let segments: Vec<&str> = key.split('/').collect();
    let [.., root, engine_segment, service, database_segment, file] = segments.as_slice() else {
        return false;
    };
    let written = [*root, *engine_segment, *service, *database_segment, *file];
    if written
        .iter()
        .any(|segment| segment.is_empty() || *segment == "." || *segment == "..")
    {
        return false;
    }
    *root == "database_backups"
        && *engine_segment == engine.as_str()
        && *database_segment == database
        && file.ends_with(&format!("-{backup_id}.{}", engine.file_extension()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access(engine: DatabaseEngine) -> ServerAccess {
        ServerAccess {
            engine,
            service_id: 7,
            container: "postgres-shared".to_string(),
            user: "admin".to_string(),
            password: "s3cret".to_string(),
            over_tcp: false,
            configured_database: Some("appdb".to_string()),
        }
    }

    #[test]
    fn only_plain_names_are_dumped_or_restored() {
        for good in [
            "shop",
            "shop_production",
            "_sandbox",
            "db_1shop",
            "tienda_ñ",
        ] {
            assert!(is_safe_database_name(good), "{good}");
        }
        for bad in [
            "",
            "1shop",
            "host=evil",
            "--help",
            "shop;drop",
            "shop name",
            "shop\"x",
            "shop'x",
            "shop`x",
            &"a".repeat(64),
        ] {
            assert!(!is_safe_database_name(bad), "{bad}");
        }
    }

    #[test]
    fn the_server_databases_are_reserved() {
        assert!(is_reserved_database(DatabaseEngine::Postgres, "postgres"));
        assert!(is_reserved_database(DatabaseEngine::Postgres, "template1"));
        assert!(!is_reserved_database(DatabaseEngine::Postgres, "shop"));
        assert!(is_reserved_database(DatabaseEngine::Mariadb, "mysql"));
        assert!(!is_reserved_database(DatabaseEngine::Mariadb, "postgres"));
    }

    #[test]
    fn postgres_dump_names_the_one_database_and_keeps_the_password_out_of_argv() {
        let access = access(DatabaseEngine::Postgres);
        let command = access.dump_command("shop").expect("command");
        assert_eq!(command[0], "pg_dump");
        assert!(command.contains(&"-Fc".to_string()));
        let d = command.iter().position(|arg| arg == "-d").expect("-d");
        assert_eq!(command[d + 1], "shop");
        assert!(!command.iter().any(|arg| arg.contains("s3cret")));
        assert_eq!(access.env(), vec!["PGPASSWORD=s3cret".to_string()]);
        assert!(!command.contains(&"-h".to_string()), "socket by default");

        let mut tcp = access.clone();
        tcp.over_tcp = true;
        let command = tcp.dump_command("shop").expect("command");
        let h = command.iter().position(|arg| arg == "-h").expect("-h");
        assert_eq!(command[h + 1], "127.0.0.1");
    }

    #[test]
    fn an_unsafe_name_is_refused_before_any_command_is_built() {
        let access = access(DatabaseEngine::Postgres);
        assert!(matches!(
            access.dump_command("host=evil dbname=other"),
            Err(DatabaseDumpError::UnsafeName { .. })
        ));
        assert!(matches!(
            access.restore_command("x; DROP DATABASE shop"),
            Err(DatabaseDumpError::UnsafeName { .. })
        ));
    }

    #[test]
    fn postgres_restore_runs_in_one_transaction_into_the_target() {
        let command = access(DatabaseEngine::Postgres)
            .restore_command("shop_restored")
            .expect("command");
        assert_eq!(command[0], "pg_restore");
        assert!(command.contains(&"--single-transaction".to_string()));
        assert!(command.contains(&"--no-owner".to_string()));
        let d = command.iter().position(|arg| arg == "-d").expect("-d");
        assert_eq!(command[d + 1], "shop_restored");
    }

    #[test]
    fn mariadb_passes_the_database_as_one_positional_argument() {
        let access = access(DatabaseEngine::Mariadb);
        let command = access.dump_command("shop").expect("command");
        assert_eq!(&command[..2], &["sh".to_string(), "-c".to_string()]);
        assert!(command[2].contains("\"$1\""));
        assert!(command[2].contains("gzip"));
        assert_eq!(command.last().map(String::as_str), Some("shop"));
        assert!(!command.iter().any(|arg| arg.contains("s3cret")));
        assert!(access.env().contains(&"MYSQL_PWD=s3cret".to_string()));
        let restore = access.restore_command("shop_copy").expect("restore");
        assert!(restore[2].contains("gunzip"));
        assert_eq!(restore.last().map(String::as_str), Some("shop_copy"));
    }

    #[test]
    fn statements_quote_the_names() {
        let pg = access(DatabaseEngine::Postgres);
        assert_eq!(
            pg.create_sql("shop_restored"),
            "CREATE DATABASE \"shop_restored\" OWNER \"admin\""
        );
        assert_eq!(
            pg.drop_sql("shop_restored"),
            "DROP DATABASE IF EXISTS \"shop_restored\" WITH (FORCE)"
        );
        assert!(pg.exists_sql("shop").ends_with("datname = 'shop'"));
        let maria = access(DatabaseEngine::Mariadb);
        assert_eq!(maria.create_sql("shop"), "CREATE DATABASE `shop`");
        assert!(maria.exists_sql("shop").ends_with("SCHEMA_NAME = 'shop'"));
    }

    #[test]
    fn the_debug_form_masks_the_password() {
        let rendered = format!("{:?}", access(DatabaseEngine::Postgres));
        assert!(!rendered.contains("s3cret"), "{rendered}");
    }

    #[test]
    fn dumps_live_under_their_own_prefix() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-07T03:00:00Z")
            .expect("time")
            .with_timezone(&chrono::Utc);
        assert_eq!(
            dump_key(
                "/backups/",
                DatabaseEngine::Postgres,
                "shared",
                "shop",
                42,
                at
            ),
            "backups/database_backups/postgres/shared/shop/20261207T030000Z-42.dump"
        );
        assert_eq!(
            dump_key("", DatabaseEngine::Mariadb, "shared", "shop", 1, at),
            "database_backups/mariadb/shared/shop/20261207T030000Z-1.sql.gz"
        );
    }

    #[test]
    fn a_stored_key_must_be_the_dumps_own() {
        let at = chrono::Utc::now();
        let key = dump_key(
            "tenant",
            DatabaseEngine::Postgres,
            "shared-pg",
            "shop",
            5,
            at,
        );
        assert!(key_belongs_to(&key, DatabaseEngine::Postgres, "shop", 5));
        assert!(
            !key_belongs_to(&key, DatabaseEngine::Postgres, "shop", 6),
            "another dump"
        );
        assert!(
            !key_belongs_to(&key, DatabaseEngine::Postgres, "blog", 5),
            "another database"
        );
        assert!(
            !key_belongs_to(&key, DatabaseEngine::Mariadb, "shop", 5),
            "another engine"
        );
        let bare = dump_key("", DatabaseEngine::Mariadb, "maria", "shop", 7, at);
        assert!(key_belongs_to(&bare, DatabaseEngine::Mariadb, "shop", 7));
        for service in ["team/primary", "..", "", "a\\b"] {
            let key = dump_key("tenant", DatabaseEngine::Postgres, service, "shop", 5, at);
            assert!(
                key_belongs_to(&key, DatabaseEngine::Postgres, "shop", 5),
                "a dump of service {service:?} stays reachable: {key}"
            );
        }
        for prefix in ["tenant//daily", "/tenant/./daily/", "a/../b"] {
            let under = dump_key(prefix, DatabaseEngine::Postgres, "shared-pg", "shop", 5, at);
            assert!(
                key_belongs_to(&under, DatabaseEngine::Postgres, "shop", 5),
                "a dump under the configured path {prefix:?} stays reachable"
            );
        }
        for forged in [
            "backups/whole-server.tar.gz",
            "database_backups/postgres/x/shop/../blog/a-5.dump",
            "database_backups/postgres/x/shop//a-5.dump",
            "database_backups/postgres//shop/a-5.dump",
            "database_backups/postgres/../shop/a-5.dump",
            "tenant/other/postgres/x/shop/a-5.dump",
        ] {
            assert!(
                !key_belongs_to(forged, DatabaseEngine::Postgres, "shop", 5),
                "{forged}"
            );
        }
    }
}
