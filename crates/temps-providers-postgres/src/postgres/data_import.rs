// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! PostgreSQL support for importing data from an external server.
//!
//! The copy is `pg_dump | psql`, run with the service's own image so the
//! client tools match the server they write into. It is atomic: the dump is
//! wrapped in `BEGIN` … `COMMIT` and the `COMMIT` is only emitted after
//! `pg_dump` succeeded, so a source that fails half-way (or a helper that is
//! killed) closes the session with the transaction still open and PostgreSQL
//! rolls it back. `psql --single-transaction` would not do: it commits on
//! end of input, partial input included.

use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use sqlx::Connection;

use super::project_login::{INITIALIZING_DATABASE_PREFIX, INSTALL_COMMON_EXTENSIONS};
use super::{shell_escape, PostgresConfig, PostgresService};
use crate::data_import::source::{
    parse_source_url, percent_encode_userinfo, scrub_secrets, SourceUrlRules,
};
use crate::data_import::{
    bounded_step, DataImportEngine, DataImportError, DataImportSpec, ImportSource,
    TargetInspection, TargetPreparation, TransferEnv, TransferPlan, TransferTarget,
};
use crate::externalsvc::ServiceConfig;

/// Databases every PostgreSQL server has, never an import target.
const RESERVED_DATABASES: [&str; 3] = ["postgres", "template0", "template1"];

/// Bound on each control-plane SQL step (inspect, drop, create, measure).
const ADMIN_SQL_TIMEOUT: Duration = Duration::from_secs(60);

const SOURCE_RULES: SourceUrlRules<'static> = SourceUrlRules {
    schemes: &["postgres", "postgresql"],
    default_port: 5432,
    // libpq honours host, hostaddr, port, dbname, passfile, sslrootcert, …
    // in the query string. Any of them would let a URL whose hosts passed the
    // SSRF guard connect elsewhere or read files inside the helper.
    allowed_options: &[
        "sslmode",
        "connect_timeout",
        "application_name",
        "target_session_attrs",
    ],
    options_case_insensitive: false,
    max_hosts: 8,
    default_database: None,
};

const SSL_MODES: [&str; 6] = [
    "disable",
    "allow",
    "prefer",
    "require",
    "verify-ca",
    "verify-full",
];

const TARGET_SESSION_ATTRS: [&str; 6] = [
    "any",
    "read-write",
    "read-only",
    "primary",
    "standby",
    "prefer-standby",
];

/// User relations outside the system schemas, excluding objects an extension
/// owns (PostGIS' `spatial_ref_sys`, for instance), which do not make a
/// database "hold data".
const COUNT_USER_RELATIONS_SQL: &str = "SELECT count(*) FROM pg_catalog.pg_class c \
     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
     WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') \
       AND n.nspname NOT LIKE 'pg\\_toast%' \
       AND n.nspname NOT LIKE 'pg\\_temp\\_%' \
       AND c.relkind IN ('r', 'p', 'v', 'm', 'f') \
       AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d \
                       WHERE d.classid = 'pg_catalog.pg_class'::regclass \
                         AND d.objid = c.oid AND d.deptype = 'e')";

/// `BEGIN`, the dump, and `COMMIT` only if the dump succeeded.
pub(super) const PRODUCER: &str = "printf 'BEGIN;\\n' && \
     pg_dump --no-owner --no-privileges --no-publications --no-subscriptions --no-password \
     --dbname=\"$TEMPS_IMPORT_SOURCE\" && \
     printf 'COMMIT; -- Temps import complete\\n'";

/// Drops the `pg_attver` column option from the dump's
/// `ALTER [FOREIGN] TABLE ... ALTER COLUMN ... SET (...)` statements, leaving
/// any other option on the column untouched.
///
/// Recent PostgreSQL minor releases set this option on every column
/// themselves, and an older `pg_dump` copies it into the dump as if it were
/// the user's, which a server of an older minor release rejects
/// (`unrecognized parameter "pg_attver"`), failing the whole import. A
/// release that knows it sets its own value and leaves it out of dumps, so
/// dropping it loses nothing.
///
/// Only a whole statement that starts a line is rewritten: the program
/// follows SQL's quoting (`'...'` and `E'...'` strings, `"..."` identifiers,
/// `$tag$` bodies, comments) and skips `COPY` data, so the same text inside a
/// comment, a function body or a row is never changed. It is plain POSIX
/// `awk`, which every service image has (Debian's `mawk`, BusyBox's); the
/// quote characters come in as variables so the program can sit in the
/// shell's single quotes.
///
/// It runs on the consumer side: the producer's `COMMIT` must still depend
/// only on `pg_dump`'s status, which a pipe inside the producer would hide
/// (`sh` has no `pipefail`). Should it fail, `psql` reads no `COMMIT` and the
/// transaction rolls back.
const STRIP_SERVER_COLUMN_OPTIONS_AWK: &str = r#"
function strip(s,   head, opts, n, parts, i, kept) {
  match(s, / SET \([^()]*\);$/)
  head = substr(s, 1, RSTART - 1)
  opts = substr(s, RSTART + 6, RLENGTH - 8)
  n = split(opts, parts, ", ")
  kept = ""
  for (i = 1; i <= n; i++)
    if (parts[i] !~ /^pg_attver=/) kept = kept (kept == "" ? "" : ", ") parts[i]
  return kept == "" ? "" : head " SET (" kept ");"
}
function scan(s,   i, n, c, rest) {
  n = length(s)
  i = 1
  while (i <= n) {
    c = substr(s, i, 1)
    if (st == "") {
      if (c == "-" && substr(s, i + 1, 1) == "-") return
      if (c == "/" && substr(s, i + 1, 1) == "*") { st = "c"; depth = 1; i += 2; continue }
      if (c == SQ) {
        st = "s"; start = 0
        esc = i > 1 && substr(s, i - 1, 1) ~ /[Ee]/ && (i == 2 || substr(s, i - 2, 1) !~ /[A-Za-z0-9_$]/)
        i++; continue
      }
      if (c == DQ) { st = "d"; start = 0; i++; continue }
      if (c == "$" && (i == 1 || substr(s, i - 1, 1) !~ /[A-Za-z0-9_$]/)) {
        rest = substr(s, i + 1)
        if (match(rest, /^[A-Za-z_][A-Za-z0-9_]*[$]/) || match(rest, /^[$]/)) {
          tag = "$" substr(rest, 1, RLENGTH); st = "q"; start = 0; i += 1 + RLENGTH; continue
        }
      }
      if (c == ";") start = 1
      else if (c != " " && c != "\t" && c != "\r") start = 0
      i++; continue
    }
    if (st == "s") {
      if (esc && c == "\\") { i += 2; continue }
      if (c == SQ) { if (substr(s, i + 1, 1) == SQ) { i += 2; continue } st = "" }
      i++; continue
    }
    if (st == "d") {
      if (c == DQ) { if (substr(s, i + 1, 1) == DQ) { i += 2; continue } st = "" }
      i++; continue
    }
    if (st == "q") {
      if (substr(s, i, length(tag)) == tag) { st = ""; i += length(tag); continue }
      i++; continue
    }
    if (substr(s, i, 2) == "/*") { depth++; i += 2; continue }
    if (substr(s, i, 2) == "*/") { depth--; i += 2; if (depth == 0) st = ""; continue }
    i++
  }
}
BEGIN { start = 1; st = ""; copy = 0 }
copy { print; if ($0 == "\\.") copy = 0; next }
st == "" && start && /^\\/ { print; next }
st == "" && start && /^COPY .* FROM stdin;$/ { print; copy = 1; next }
st == "" && start && $0 == "COMMIT; -- Temps import complete" {
  print ENVIRON["TEMPS_IMPORT_ADOPT"]
  print
  next
}
st == "" && start && /^ALTER (FOREIGN )?TABLE .* ALTER COLUMN .* SET \([^()]*\);$/ && /pg_attver=/ {
  line = strip($0)
  if (line != "") print line
  next
}
{ scan($0); print }
"#;

/// Stops at the first error; output other than errors is discarded.
const PSQL: &str = "psql --no-psqlrc --quiet --no-password --set ON_ERROR_STOP=1 \
     --dbname=\"$TEMPS_IMPORT_TARGET\" >/dev/null";

const SCOPED_OWNER_FROM: &str = "FROM pg_catalog.pg_database database_entry
    JOIN pg_catalog.pg_roles owner ON owner.oid = database_entry.datdba
    JOIN pg_catalog.pg_auth_members membership ON membership.member = owner.oid
    JOIN pg_catalog.pg_roles guard ON guard.oid = membership.roleid
    WHERE guard.rolname = 'temps_project_login_guard'
      AND owner.rolname ~ '^temps_project_[a-f0-9]{32}$'
      AND NOT (owner.rolsuper OR owner.rolreplication OR owner.rolcreaterole OR owner.rolcreatedb OR owner.rolbypassrls)";

/// Transfer the imported application objects before the transaction commits.
/// The administrator still imports the dump, so it can restore declarations
/// and comments for administrator-owned extensions.
fn import_adoption_sql() -> String {
    let ownership_changes = super::project_login::ADOPT_DATABASE_OBJECTS
        .trim_end()
        .trim_end_matches(';')
        .replace("$1", "session_user")
        .replace("$2", ":'temps_import_owner'");
    format!(
        "SELECT count(*) > 0 AS temps_import_scoped,
                coalesce(max(owner.rolname::text), '') AS temps_import_owner
         {SCOPED_OWNER_FROM} AND database_entry.datname = pg_catalog.current_database()
         \\gset
         \\if :temps_import_scoped
         SET LOCAL search_path = pg_catalog;
         {INSTALL_COMMON_EXTENSIONS}
         SELECT command FROM ({ownership_changes}) AS changes
         ORDER BY CASE type WHEN 'schema' THEN 0 WHEN 'table' THEN 1 ELSE 2 END, identity
         \\gexec
         \\endif"
    )
}

/// The shell filter strips server-managed column options and inserts the
/// project ownership transfer immediately before the producer's commit.
fn filter_dump() -> String {
    let adoption = shell_escape(&import_adoption_sql());
    format!("TEMPS_IMPORT_ADOPT={adoption} awk -v SQ=\\' -v DQ=\\\" '{STRIP_SERVER_COLUMN_OPTIONS_AWK}'")
}

pub(super) fn consumer() -> String {
    format!("{} | {PSQL}", filter_dump())
}

impl PostgresService {
    fn import_config(&self, config: &ServiceConfig) -> Result<PostgresConfig, DataImportError> {
        self.get_postgres_config(config.clone()).map_err(|e| {
            DataImportError::target(
                &config.name,
                "read the PostgreSQL configuration",
                e.to_string(),
            )
        })
    }

    /// Control-plane connection to `database`, the way provisioning connects.
    async fn import_connect(
        &self,
        service: &str,
        pg: &PostgresConfig,
        database: &str,
    ) -> Result<sqlx::PgConnection, DataImportError> {
        let url = format!(
            "postgres://{}:{}@{}:{}/{}?sslmode=disable",
            percent_encode_userinfo(&pg.username),
            percent_encode_userinfo(&pg.password),
            pg.host,
            pg.port,
            database
        );
        let operation = format!("connect to database '{database}'");
        // The whole inspect/prepare step is bounded by `bounded_step`; the
        // statement timeout also makes the server abandon a statement (a
        // `DROP DATABASE` waiting on locks) instead of finishing it after the
        // step has given up.
        let options = sqlx::postgres::PgConnectOptions::from_str(&url)
            .map_err(|e| {
                DataImportError::target(
                    service,
                    &operation,
                    scrub_secrets(&e.to_string(), &[url.clone(), pg.password.clone()]),
                )
            })?
            .options([(
                "statement_timeout",
                format!("{}s", ADMIN_SQL_TIMEOUT.as_secs()),
            )]);
        tokio::time::timeout(
            ADMIN_SQL_TIMEOUT,
            sqlx::PgConnection::connect_with(&options),
        )
        .await
        .map_err(|_| {
            DataImportError::target(
                service,
                &operation,
                format!("timed out after {}s", ADMIN_SQL_TIMEOUT.as_secs()),
            )
        })?
        .map_err(|e| {
            DataImportError::target(
                service,
                &operation,
                scrub_secrets(&e.to_string(), &[url.clone(), pg.password.clone()]),
            )
        })
    }

    /// Body of `inspect_target`, bounded there.
    async fn import_inspect(
        &self,
        config: &ServiceConfig,
        database: &str,
    ) -> Result<TargetInspection, DataImportError> {
        let service = config.name.as_str();
        let pg = self.import_config(config)?;
        let mut admin = self.import_connect(service, &pg, "postgres").await?;
        let size: Option<i64> = sqlx::query_scalar(
            "SELECT pg_database_size(datname) FROM pg_catalog.pg_database WHERE datname = $1",
        )
        .bind(database)
        .fetch_optional(&mut admin)
        .await
        .map_err(|e| sql_error(service, "check whether the database exists", &pg, e))?;
        let _ = admin.close().await;

        let Some(size) = size else {
            return Ok(TargetInspection {
                exists: false,
                object_count: 0,
                size_bytes: None,
            });
        };
        let mut conn = self.import_connect(service, &pg, database).await?;
        let object_count: i64 = sqlx::query_scalar(COUNT_USER_RELATIONS_SQL)
            .fetch_one(&mut conn)
            .await
            .map_err(|e| sql_error(service, &format!("count tables in '{database}'"), &pg, e))?;
        let _ = conn.close().await;
        Ok(TargetInspection {
            exists: true,
            object_count,
            size_bytes: Some(size),
        })
    }

    /// Body of `prepare_target`, bounded there.
    async fn import_prepare(
        &self,
        config: &ServiceConfig,
        database: &str,
        preparation: TargetPreparation,
        staging: &mut Option<(String, String)>,
    ) -> Result<(), DataImportError> {
        // Re-validated here: the name is interpolated into DDL below.
        self.validate_target_database(database)?;
        let service = config.name.as_str();
        if preparation == TargetPreparation::UseExisting {
            return Ok(());
        }
        if preparation == TargetPreparation::Recreate {
            let pg = self.import_config(config)?;
            let mut admin = self.import_connect(service, &pg, "postgres").await?;
            let version: i32 =
                sqlx::query_scalar("SELECT current_setting('server_version_num')::int")
                    .fetch_one(&mut admin)
                    .await
                    .map_err(|e| sql_error(service, "read the server version", &pg, e))?;
            if version < 130_000 {
                sqlx::query(
                    "SELECT pg_terminate_backend(pid) FROM pg_catalog.pg_stat_activity \
                     WHERE datname = $1 AND pid <> pg_backend_pid()",
                )
                .bind(database)
                .execute(&mut admin)
                .await
                .map_err(|e| {
                    sql_error(
                        service,
                        &format!("disconnect sessions from '{database}'"),
                        &pg,
                        e,
                    )
                })?;
            }
            // WITH (FORCE) terminates the sessions still attached: replacing
            // a database the application is connected to is what replace means.
            let drop = if version >= 130_000 {
                format!("DROP DATABASE IF EXISTS \"{database}\" WITH (FORCE)")
            } else {
                format!("DROP DATABASE IF EXISTS \"{database}\"")
            };
            let owner: Option<String> = sqlx::query_scalar(&format!(
                "SELECT owner.rolname::text {SCOPED_OWNER_FROM} AND database_entry.datname = $1"
            ))
            .bind(database)
            .fetch_optional(&mut admin)
            .await
            .map_err(|e| sql_error(service, "identify the project's database owner", &pg, e))?;
            if let Some(owner) = owner {
                return Self::replace_scoped_import_database(
                    service, &pg, &mut admin, database, &owner, &drop, staging,
                )
                .await;
            }
            sqlx::query(&drop)
                .execute(&mut admin)
                .await
                .map_err(|e| sql_error(service, &format!("drop database '{database}'"), &pg, e))?;
            let _ = admin.close().await;
        }
        // Same path as project provisioning: created by, and owned by, the
        // service user.
        self.create_database(config.clone(), database)
            .await
            .map_err(|e| {
                DataImportError::target(
                    service,
                    format!("create database '{database}'"),
                    e.to_string(),
                )
            })
    }

    async fn replace_scoped_import_database(
        service: &str,
        pg: &PostgresConfig,
        admin: &mut sqlx::PgConnection,
        database: &str,
        owner: &str,
        drop: &str,
        staging: &mut Option<(String, String)>,
    ) -> Result<(), DataImportError> {
        let name = format!(
            "{INITIALIZING_DATABASE_PREFIX}{}",
            uuid::Uuid::new_v4().simple()
        );
        let failed = |error| {
            sql_error(
                service,
                "replace the database with the project owner",
                pg,
                error,
            )
        };
        // Keep the operation-owned name outside the timed future, even if the
        // server finishes CREATE DATABASE after the connection is dropped.
        *staging = Some((name.clone(), owner.to_string()));
        sqlx::query(&format!("CREATE DATABASE \"{name}\" OWNER \"{owner}\""))
            .execute(&mut *admin)
            .await
            .map_err(failed)?;
        sqlx::query(&format!(
            "REVOKE CONNECT ON DATABASE \"{name}\" FROM PUBLIC"
        ))
        .execute(&mut *admin)
        .await
        .map_err(failed)?;
        sqlx::query(drop)
            .execute(&mut *admin)
            .await
            .map_err(failed)?;
        sqlx::query(&format!(
            "ALTER DATABASE \"{name}\" RENAME TO \"{database}\""
        ))
        .execute(&mut *admin)
        .await
        .map_err(failed)?;
        *staging = None;
        Ok(())
    }

    async fn clean_import_staging(
        &self,
        config: &ServiceConfig,
        name: &str,
        owner: &str,
    ) -> Result<(), DataImportError> {
        let pg = self.import_config(config)?;
        let service = config.name.as_str();
        let mut admin = self.import_connect(service, &pg, "postgres").await?;
        let failed = |error| sql_error(service, "clean up import staging", &pg, error);
        let matches_owner: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_database WHERE datname = $1
             AND pg_catalog.pg_get_userbyid(datdba)::text = $2)",
        )
        .bind(name)
        .bind(owner)
        .fetch_one(&mut admin)
        .await
        .map_err(failed)?;
        if matches_owner {
            sqlx::query(&format!("DROP DATABASE IF EXISTS \"{name}\""))
                .execute(&mut admin)
                .await
                .map_err(failed)?;
        }
        Ok(())
    }
}

fn sql_error(
    service: &str,
    operation: &str,
    pg: &PostgresConfig,
    e: sqlx::Error,
) -> DataImportError {
    DataImportError::target(
        service,
        operation,
        scrub_secrets(&e.to_string(), std::slice::from_ref(&pg.password)),
    )
}

/// Reject option values libpq would misread or that make no sense here.
fn validate_source_options(source: &ImportSource) -> Result<(), DataImportError> {
    for (name, value) in source.options() {
        let valid = match name.as_str() {
            "sslmode" => SSL_MODES.contains(&value.as_str()),
            "target_session_attrs" => TARGET_SESSION_ATTRS.contains(&value.as_str()),
            "connect_timeout" => !value.is_empty() && value.chars().all(|c| c.is_ascii_digit()),
            _ => value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')),
        };
        if !valid {
            return Err(DataImportError::invalid_source(format!(
                "option '{name}' has an unsupported value '{value}'"
            )));
        }
    }
    Ok(())
}

#[async_trait]
impl DataImportEngine for PostgresService {
    fn import_spec(&self) -> DataImportSpec {
        DataImportSpec {
            engine_label: "PostgreSQL".to_string(),
            source_schemes: SOURCE_RULES.schemes.iter().map(|s| s.to_string()).collect(),
            source_url_example: "postgres://user:password@db.example.com:5432/app?sslmode=require"
                .to_string(),
            allowed_source_options: SOURCE_RULES
                .allowed_options
                .iter()
                .map(|s| s.to_string())
                .collect(),
            atomic: true,
            object_noun: "table".to_string(),
            max_target_length: 63,
        }
    }

    fn parse_source(&self, raw: &str) -> Result<ImportSource, DataImportError> {
        let source = parse_source_url(raw, &SOURCE_RULES)?;
        validate_source_options(&source)?;
        Ok(source)
    }

    fn validate_target_database(&self, database: &str) -> Result<(), DataImportError> {
        Self::validate_database_name(database)
            .map_err(|e| DataImportError::invalid_target_database(database, e.to_string()))?;
        if RESERVED_DATABASES.contains(&database) {
            return Err(DataImportError::invalid_target_database(
                database,
                "it is a PostgreSQL system database",
            ));
        }
        Ok(())
    }

    async fn inspect_target(
        &self,
        config: &ServiceConfig,
        database: &str,
    ) -> Result<TargetInspection, DataImportError> {
        bounded_step(
            &config.name,
            &format!("inspect database '{database}'"),
            self.import_inspect(config, database),
        )
        .await
    }

    async fn prepare_target(
        &self,
        config: &ServiceConfig,
        database: &str,
        preparation: TargetPreparation,
        _release_claim: Option<i32>,
    ) -> Result<(), DataImportError> {
        let mut staging = None;
        let result = bounded_step(
            &config.name,
            &format!("prepare database '{database}'"),
            self.import_prepare(config, database, preparation, &mut staging),
        )
        .await;
        if let Some((name, owner)) = staging {
            if let Err(error) = bounded_step(
                &config.name,
                "remove the incomplete import staging database",
                self.clean_import_staging(config, &name, &owner),
            )
            .await
            {
                tracing::warn!(service = %config.name, database, staging = %name, %error, "Could not remove the failed PostgreSQL import preparation database");
            }
        }
        result
    }

    fn target_container(&self, config: &ServiceConfig) -> Result<String, DataImportError> {
        Ok(self.get_live_container_name(&self.import_config(config)?))
    }

    async fn transfer_plan(
        &self,
        config: &ServiceConfig,
        source: &ImportSource,
        target: &TransferTarget<'_>,
    ) -> Result<TransferPlan, DataImportError> {
        let pg = self.import_config(config)?;
        let target_url = format!(
            "postgres://{}:{}@{}:{}/{}?sslmode=disable",
            percent_encode_userinfo(&pg.username),
            percent_encode_userinfo(&pg.password),
            target.host,
            target.port,
            target.database
        );
        Ok(TransferPlan {
            image: pg.docker_image,
            producer: PRODUCER.to_string(),
            consumer: consumer(),
            env: vec![
                TransferEnv::secret("TEMPS_IMPORT_SOURCE", source.raw()),
                TransferEnv::secret("TEMPS_IMPORT_TARGET", target_url),
                TransferEnv::secret("TEMPS_IMPORT_TARGET_PASSWORD", pg.password),
            ],
        })
    }

    fn failure_hint(&self, output: &str) -> Option<String> {
        postgres_failure_hint(output)
    }
}

fn postgres_failure_hint(output: &str) -> Option<String> {
    let lower = output.to_lowercase();
    let hint = if lower.contains("server version mismatch") {
        "the source runs a newer PostgreSQL major version than this service, and pg_dump cannot \
         read servers newer than itself; upgrade this service first, or import into a service \
         running the source's major version or newer"
    } else if lower.contains("password authentication failed") {
        "the source rejected the user name or password"
    } else if lower.contains("no pg_hba.conf entry") {
        "the source does not accept connections from this server; allow this server's public \
         address in the source's pg_hba.conf or firewall (and use sslmode=require if it only \
         accepts TLS)"
    } else if lower.contains("does not support ssl") {
        "the source does not support TLS; use sslmode=prefer or sslmode=disable"
    } else if lower.contains("certificate verify failed") || lower.contains("certificate") {
        "the source's TLS certificate could not be verified; use sslmode=require to encrypt \
         without verifying it"
    } else if lower.contains("connection refused")
        || lower.contains("timeout expired")
        || lower.contains("could not connect")
        || lower.contains("network is unreachable")
    {
        "the source could not be reached from this server; check its address, port and firewall"
    } else if lower.contains("permission denied for") {
        "the source user cannot read every object; connect as the database owner or grant it \
         read access to every table, sequence and schema"
    } else if lower.contains("is not available")
        || lower.contains("could not open extension control file")
    {
        "the source uses a PostgreSQL extension this service's image does not include"
    } else if lower.contains("already exists") {
        "an object in the dump already exists in the target; enable replace to import into a \
         fresh database"
    } else {
        return None;
    };
    Some(hint.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_import::runner::compose_script;

    fn service() -> PostgresService {
        let docker = std::sync::Arc::new(
            bollard::Docker::connect_with_http(
                "http://127.0.0.1:1",
                1,
                bollard::API_DEFAULT_VERSION,
            )
            .expect("docker client value"),
        );
        PostgresService::new("orders".to_string(), docker)
    }

    fn config() -> ServiceConfig {
        ServiceConfig {
            name: "orders".to_string(),
            service_type: crate::externalsvc::ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": "5433",
                "database": "postgres",
                "username": "app",
                "password": "p@ss:w/rd",
                "docker_image": "gotempsh/postgres-walg:18-bookworm",
            }),
        }
    }

    #[test]
    fn accepts_both_schemes_and_allowed_options() {
        let engine = service();
        for url in [
            "postgres://u:p@db.example.com/app",
            "postgresql://u:p@db.example.com:6543/app?sslmode=verify-full&connect_timeout=10",
            "postgres://u:p@a.example.com,b.example.com/app?target_session_attrs=read-write",
        ] {
            engine.parse_source(url).expect(url);
        }
    }

    #[test]
    fn refuses_bad_option_values() {
        let engine = service();
        for url in [
            "postgres://u:p@db.example.com/app?sslmode=sometimes",
            "postgres://u:p@db.example.com/app?connect_timeout=ten",
            "postgres://u:p@db.example.com/app?application_name=a%20b",
        ] {
            let error = engine.parse_source(url).expect_err(url);
            assert!(
                matches!(error, DataImportError::InvalidSource { .. }),
                "{url}"
            );
        }
    }

    #[test]
    fn target_name_follows_provisioning_rules_and_refuses_system_databases() {
        let engine = service();
        engine
            .validate_target_database("shop_production")
            .expect("valid");
        for bad in ["Shop", "1shop", "shop-prod", "", "postgres", "template1"] {
            let error = engine.validate_target_database(bad).expect_err(bad);
            assert!(
                matches!(error, DataImportError::InvalidTargetDatabase { .. }),
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn plan_uses_the_service_image_and_keeps_secrets_in_env() {
        let engine = service();
        let source = engine
            .parse_source("postgres://reader:s3cret@db.example.com/shop")
            .expect("source");
        let plan = engine
            .transfer_plan(
                &config(),
                &source,
                &TransferTarget {
                    host: "postgres-orders",
                    port: "5432",
                    database: "shop_production",
                },
            )
            .await
            .expect("plan");
        assert_eq!(plan.image, "gotempsh/postgres-walg:18-bookworm");
        let target = plan
            .env
            .iter()
            .find(|e| e.name == "TEMPS_IMPORT_TARGET")
            .expect("target env");
        assert!(target.secret);
        assert_eq!(
            target.value,
            "postgres://app:p%40ss%3Aw%2Frd@postgres-orders:5432/shop_production?sslmode=disable"
        );
        let script = compose_script(&plan.producer, &plan.consumer);
        for secret in ["s3cret", "p@ss:w/rd", "p%40ss"] {
            assert!(
                !script.contains(secret),
                "secret {secret} leaked into the command"
            );
        }
    }

    #[test]
    fn commit_is_only_emitted_after_a_successful_dump() {
        // The atomicity guarantee rests on this ordering.
        let begin = PRODUCER.find("BEGIN").expect("begin");
        let dump = PRODUCER.find("pg_dump").expect("dump");
        let commit = PRODUCER.find("COMMIT").expect("commit");
        assert!(begin < dump && dump < commit);
        assert!(PRODUCER.contains("--no-owner"));
        assert!(!consumer().contains("--single-transaction"));
        assert!(consumer().contains("ON_ERROR_STOP=1"));
        // The filter is on the target side, never between pg_dump and COMMIT.
        assert!(!PRODUCER.contains('|'));
    }

    /// Runs the filter the way the helper does, through `sh -c`.
    fn strip(dump: &str) -> String {
        use std::io::Write;
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg(filter_dump())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("sh");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(dump.as_bytes())
            .expect("write");
        let output = child.wait_with_output().expect("filter ran");
        assert!(output.status.success());
        String::from_utf8(output.stdout).expect("utf-8")
    }

    #[test]
    fn server_managed_column_options_are_dropped_and_nothing_else() {
        let dump = r#"\restrict k3y
SET statement_timeout = 0;
CREATE TABLE public.items (id integer NOT NULL, name text);
ALTER TABLE ONLY public.items ALTER COLUMN id SET (pg_attver=22075360);
ALTER TABLE ONLY public.items ALTER COLUMN name SET (pg_attver=22075360, n_distinct=5);
ALTER TABLE ONLY public.items ALTER COLUMN name SET (n_distinct=5, pg_attver=1);
ALTER TABLE ONLY public.items ALTER COLUMN name SET (n_distinct=5, pg_attver=1, n_distinct_inherited=2);
ALTER FOREIGN TABLE ONLY public.remote ALTER COLUMN id SET (pg_attver=7);
ALTER TABLE ONLY public.items ALTER COLUMN name SET STATISTICS 100;
COMMENT ON TABLE public.items IS 'it''s a list;
ALTER TABLE ONLY public.items ALTER COLUMN id SET (pg_attver=1);
end';
CREATE FUNCTION public.f() RETURNS text LANGUAGE sql AS $_$
SELECT 1;
ALTER TABLE ONLY public.items ALTER COLUMN id SET (pg_attver=2);
$_$;
CREATE FUNCTION public.g() RETURNS void LANGUAGE plpgsql AS $$ BEGIN
ALTER TABLE ONLY public.items ALTER COLUMN id SET (pg_attver=5);
END $$;
COMMENT ON COLUMN public.items.name IS E'back\\slash\' quote;
ALTER TABLE ONLY public.items ALTER COLUMN id SET (pg_attver=6);
';
/* a comment;
ALTER TABLE ONLY public.items ALTER COLUMN id SET (pg_attver=8);
*/
CREATE VIEW "odd;
name" AS SELECT 1;
ALTER TABLE ONLY public.items ALTER COLUMN id SET (pg_attver=10);
COPY public.items (id, name) FROM stdin;
1	ALTER TABLE ONLY public.items ALTER COLUMN id SET (pg_attver=3);
2	it's
\.
ALTER TABLE ONLY public.items ALTER COLUMN id SET (pg_attver=9);
"#;
        // Only the statements that start a line outside any string, body,
        // comment or COPY block lose the option; one left with no option
        // is dropped whole.
        let expected = r#"\restrict k3y
SET statement_timeout = 0;
CREATE TABLE public.items (id integer NOT NULL, name text);
ALTER TABLE ONLY public.items ALTER COLUMN name SET (n_distinct=5);
ALTER TABLE ONLY public.items ALTER COLUMN name SET (n_distinct=5);
ALTER TABLE ONLY public.items ALTER COLUMN name SET (n_distinct=5, n_distinct_inherited=2);
ALTER TABLE ONLY public.items ALTER COLUMN name SET STATISTICS 100;
COMMENT ON TABLE public.items IS 'it''s a list;
ALTER TABLE ONLY public.items ALTER COLUMN id SET (pg_attver=1);
end';
CREATE FUNCTION public.f() RETURNS text LANGUAGE sql AS $_$
SELECT 1;
ALTER TABLE ONLY public.items ALTER COLUMN id SET (pg_attver=2);
$_$;
CREATE FUNCTION public.g() RETURNS void LANGUAGE plpgsql AS $$ BEGIN
ALTER TABLE ONLY public.items ALTER COLUMN id SET (pg_attver=5);
END $$;
COMMENT ON COLUMN public.items.name IS E'back\\slash\' quote;
ALTER TABLE ONLY public.items ALTER COLUMN id SET (pg_attver=6);
';
/* a comment;
ALTER TABLE ONLY public.items ALTER COLUMN id SET (pg_attver=8);
*/
CREATE VIEW "odd;
name" AS SELECT 1;
COPY public.items (id, name) FROM stdin;
1	ALTER TABLE ONLY public.items ALTER COLUMN id SET (pg_attver=3);
2	it's
\.
"#;
        assert_eq!(strip(dump), expected);
    }

    #[test]
    fn hints_cover_the_common_failures() {
        let cases = [
            (
                "pg_dump: error: aborting because of server version mismatch",
                "newer PostgreSQL",
            ),
            (
                "FATAL:  password authentication failed for user \"x\"",
                "user name or password",
            ),
            ("FATAL:  no pg_hba.conf entry for host", "pg_hba.conf"),
            (
                "connection to server failed: Connection refused",
                "could not be reached",
            ),
            ("ERROR:  relation \"users\" already exists", "replace"),
        ];
        for (output, expected) in cases {
            let hint = postgres_failure_hint(output).expect(output);
            assert!(hint.contains(expected), "{output} -> {hint}");
        }
        assert_eq!(postgres_failure_hint("something else entirely"), None);
    }

    /// Docker end-to-end: a PostgreSQL 16 source with data is imported into
    /// a PostgreSQL 18 target through the real runner, re-imported with
    /// replace (no duplicates), and a source that refuses the login leaves
    /// the freshly prepared target empty — the BEGIN without COMMIT rolled
    /// back.
    #[tokio::test]
    async fn imports_a_pg16_source_into_a_pg18_target_atomically() {
        use futures::FutureExt;
        let Some(mut docker) = TestDocker::connect().await else {
            println!("Docker not available, skipping");
            return;
        };
        let result = std::panic::AssertUnwindSafe(postgres_scenario(&mut docker))
            .catch_unwind()
            .await;
        docker.finish(result).await;
    }

    use crate::data_import::runner::{run_helper, HelperOutcome, HelperRequest};
    use crate::data_import::test_support::{leftover_helpers, TestDocker};
    use crate::data_import::{plan_target_preparation, TargetPreparation};

    const TARGET_IMAGE: &str = "gotempsh/postgres-walg:18-bookworm";
    /// Pinned: PostgreSQL 16.16 and later mark columns with a `pg_attver`
    /// option that only pg_dump 18.7 and later leave out, and the target
    /// image above runs an older 18.x whose server rejects it. Move this
    /// forward once the target image is rebuilt on 18.7 or later.
    const SOURCE_IMAGE: &str = "postgres:16.15-bookworm";
    const TARGET_PASSWORD: &str = "t@rget:pa/ss";

    async fn count_items(docker: &TestDocker, target: &str) -> String {
        let (ok, output) = docker
            .sh(
                target,
                "psql -h 127.0.0.1 -U app -d shop_production -tAc 'SELECT count(*) FROM items'",
                vec![format!("PGPASSWORD={TARGET_PASSWORD}")],
            )
            .await;
        assert!(ok, "count failed: {output}");
        output.trim().to_string()
    }

    async fn transfer(
        docker: &TestDocker,
        engine: &PostgresService,
        config: &ServiceConfig,
        target: &str,
        source_url: &str,
        run_id: i32,
    ) -> HelperOutcome {
        let source = engine.parse_source(source_url).expect("source");
        let plan = engine
            .transfer_plan(
                config,
                &source,
                &TransferTarget {
                    host: target,
                    port: "5432",
                    database: "shop_production",
                },
            )
            .await
            .expect("plan");
        let mut secrets = source.secrets();
        secrets.extend(
            plan.env
                .iter()
                .filter(|e| e.secret)
                .map(|e| e.value.clone()),
        );
        let name = format!("temps-data-import-test-{run_id}");
        let outcome = run_helper(
            &docker.docker,
            &HelperRequest {
                run_id,
                service_id: 1,
                container_name: &name,
                plan: &plan,
                network: &docker.network,
                extra_hosts: vec![],
                timeout: Duration::from_secs(300),
                secrets: &secrets,
            },
        )
        .await
        .expect("helper ran");
        assert_eq!(leftover_helpers(&docker.docker, run_id).await, 0);
        outcome
    }

    async fn postgres_scenario(docker: &mut TestDocker) {
        if !docker.ensure_images(&[SOURCE_IMAGE, TARGET_IMAGE]).await {
            return;
        }
        let source = docker
            .run(
                "pg-source",
                SOURCE_IMAGE,
                vec!["POSTGRES_PASSWORD=source-pass".to_string()],
                None,
            )
            .await;
        let target = docker
            .run(
                "pg-target",
                TARGET_IMAGE,
                vec![
                    "POSTGRES_USER=app".to_string(),
                    format!("POSTGRES_PASSWORD={TARGET_PASSWORD}"),
                    "POSTGRES_DB=postgres".to_string(),
                ],
                Some("5432/tcp"),
            )
            .await;
        let ready = "pg_isready -h 127.0.0.1 -q";
        docker
            .wait_for(&source.name, ready, vec![], Duration::from_secs(90))
            .await;
        docker
            .wait_for(&target.name, ready, vec![], Duration::from_secs(90))
            .await;
        let (seeded, output) = docker
            .sh(
                &source.name,
                "psql -h 127.0.0.1 -U postgres -c 'CREATE DATABASE shop' && \
                 psql -h 127.0.0.1 -U postgres -d shop -v ON_ERROR_STOP=1 -c \
                 \"CREATE TABLE items (id serial PRIMARY KEY, name text NOT NULL); \
                   INSERT INTO items (name) SELECT 'item-' || g FROM generate_series(1, 250) g;\"",
                vec!["PGPASSWORD=source-pass".to_string()],
            )
            .await;
        assert!(seeded, "seeding the source failed: {output}");

        let host_port = target.host_port.expect("published port");
        let config = ServiceConfig {
            name: "e2e".to_string(),
            service_type: crate::externalsvc::ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "host": "127.0.0.1",
                "port": host_port.to_string(),
                "database": "postgres",
                "username": "app",
                "password": TARGET_PASSWORD,
                "docker_image": TARGET_IMAGE,
                "container_name": target.name,
            }),
        };
        let engine = PostgresService::new(
            "e2e".to_string(),
            std::sync::Arc::new(docker.docker.clone()),
        );
        assert_eq!(
            engine.target_container(&config).expect("container"),
            target.name
        );
        let good_source = format!("postgres://postgres:source-pass@{}:5432/shop", source.name);

        // 1. Fresh import into a database that does not exist yet.
        let inspection = engine
            .inspect_target(&config, "shop_production")
            .await
            .expect("inspect");
        assert!(!inspection.exists);
        let preparation = plan_target_preparation(1, "shop_production", inspection, false, "table")
            .expect("plan");
        assert_eq!(preparation, TargetPreparation::Create);
        engine
            .prepare_target(&config, "shop_production", preparation, None)
            .await
            .expect("prepare");
        let run_base = (std::process::id() as i32 % 10_000) * 10;
        let outcome = transfer(
            docker,
            &engine,
            &config,
            &target.name,
            &good_source,
            run_base + 1,
        )
        .await;
        assert!(
            matches!(outcome, HelperOutcome::Succeeded { .. }),
            "{outcome:?}"
        );
        assert_eq!(count_items(docker, &target.name).await, "250");
        let (ok, owner) = docker
            .sh(
                &target.name,
                "psql -h 127.0.0.1 -U app -d shop_production -tAc \
                 \"SELECT tableowner FROM pg_tables WHERE tablename = 'items'\"",
                vec![format!("PGPASSWORD={TARGET_PASSWORD}")],
            )
            .await;
        assert!(ok, "{owner}");
        assert_eq!(
            owner.trim(),
            "app",
            "imported objects belong to the service user"
        );

        // 2. The database now holds data: refused without replace…
        let inspection = engine
            .inspect_target(&config, "shop_production")
            .await
            .expect("inspect");
        assert!(inspection.exists);
        assert_eq!(inspection.object_count, 1);
        assert!(inspection.size_bytes.unwrap_or(0) > 0);
        assert!(plan_target_preparation(1, "shop_production", inspection, false, "table").is_err());

        // …and replaced, not duplicated, with it.
        engine
            .prepare_target(
                &config,
                "shop_production",
                TargetPreparation::Recreate,
                None,
            )
            .await
            .expect("recreate");
        let outcome = transfer(
            docker,
            &engine,
            &config,
            &target.name,
            &good_source,
            run_base + 2,
        )
        .await;
        assert!(
            matches!(outcome, HelperOutcome::Succeeded { .. }),
            "{outcome:?}"
        );
        assert_eq!(count_items(docker, &target.name).await, "250");

        // 3. A source that refuses the login fails on the source side, its
        //    password never shows, and nothing is committed.
        engine
            .prepare_target(
                &config,
                "shop_production",
                TargetPreparation::Recreate,
                None,
            )
            .await
            .expect("recreate");
        let bad_source = format!("postgres://postgres:wrong-pass@{}:5432/shop", source.name);
        let outcome = transfer(
            docker,
            &engine,
            &config,
            &target.name,
            &bad_source,
            run_base + 3,
        )
        .await;
        let HelperOutcome::SourceFailed { output } = outcome else {
            panic!("expected a source failure, got {outcome:?}");
        };
        assert!(!output.contains("wrong-pass"), "{output}");
        assert!(!output.contains(TARGET_PASSWORD), "{output}");
        assert!(
            engine
                .failure_hint(&output)
                .is_some_and(|hint| hint.contains("user name or password")),
            "{output}"
        );
        let inspection = engine
            .inspect_target(&config, "shop_production")
            .await
            .expect("inspect");
        assert_eq!(
            inspection.object_count, 0,
            "a failed import must leave no tables"
        );
    }
}
