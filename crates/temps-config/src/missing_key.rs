// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Refuses to create a new installation key for a database that already holds
//! values encrypted with another one.
//!
//! The key is created on the first start. When its file is missing later (a
//! rebuilt host, a volume that was not mounted, another data directory), a new
//! key would open none of the stored secrets, and values written from then on
//! would need the new one: putting the old file back would no longer be enough.

use std::path::{Path, PathBuf};

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement};
use thiserror::Error;

use crate::{installation_key_source, ConfigServiceError, SecretSource, ENCRYPTION_KEY_FILE};

/// Which values of a column are encrypted.
#[derive(Debug, Clone, Copy)]
enum Sealed {
    /// Every value that is not empty.
    Whole,
    /// Those in the rows where this boolean column is true.
    When(&'static str),
    /// Those that start with one of these markers. One without any was
    /// written before the column was encrypted.
    Marked(&'static [&'static str]),
    /// The strings at these paths of a JSON document.
    At(&'static [&'static str]),
    /// The strings at this path that carry the marker.
    MarkedAt(&'static str, &'static str),
}

impl Sealed {
    /// The SQL condition for a row that holds an encrypted value. `like_regex`
    /// matches only strings, so a JSON `null` does not count.
    fn condition(self, column: &str) -> String {
        match self {
            Self::Whole => format!("{column} <> ''"),
            Self::When(flag) => format!("{column} <> '' AND {flag}"),
            Self::Marked(markers) => markers
                .iter()
                .map(|marker| format!("{column} LIKE '{marker}%'"))
                .collect::<Vec<_>>()
                .join(" OR "),
            Self::At(paths) => paths
                .iter()
                .map(|path| {
                    format!("jsonb_path_exists({column}::jsonb, '{path} ? (@ like_regex \".\")')")
                })
                .collect::<Vec<_>>()
                .join(" OR "),
            Self::MarkedAt(path, marker) => format!(
                "jsonb_path_exists({column}::jsonb, '{path} ? (@ starts with \"{marker}\")')"
            ),
        }
    }
}

/// The columns with values encrypted with the installation key. A test fails
/// when a column named `*_encrypted` is missing here. The webhook secret of
/// `git_providers` is left out: the check cannot tell an encrypted one from a
/// plain one.
const ENCRYPTED: &[(&str, &str, Sealed)] = &[
    ("access_services", "credential_encrypted", Sealed::Whole),
    ("agent_secrets", "encrypted_value", Sealed::Whole),
    ("ai_gateway_objects", "byok_key_encrypted", Sealed::Whole),
    (
        "ai_pending_actions",
        "params",
        Sealed::At(&["$.__temps_encrypted_v1"]),
    ),
    ("ai_provider_keys", "api_key_encrypted", Sealed::Whole),
    ("ai_secret_slots", "ciphertext", Sealed::Whole),
    ("analytics_identity_salts", "salt", Sealed::Whole),
    ("approval_requests", "request_body_encrypted", Sealed::Whole),
    (
        "approval_requests",
        "sealed_details_encrypted",
        Sealed::Whole,
    ),
    ("audit_chain_state", "signing_key_encrypted", Sealed::Whole),
    ("ci_build_executor", "config_encrypted", Sealed::Whole),
    ("ci_builds", "executor_encrypted", Sealed::Whole),
    ("ci_builds", "spec_encrypted", Sealed::Whole),
    ("cli_login_sessions", "api_key_plaintext", Sealed::Whole),
    (
        "cloudflare_access_providers",
        "api_token_encrypted",
        Sealed::Whole,
    ),
    (
        "delivery_profiles",
        "bunny_api_key_encrypted",
        Sealed::Whole,
    ),
    (
        "deployment_jobs",
        "job_config",
        Sealed::At(&[
            "$.build_args_encrypted",
            "$.environment_variables_encrypted",
            "$.environment_vars_encrypted",
            "$.remote_environment_variables_encrypted",
            "$.secrets_encrypted",
        ]),
    ),
    ("deployment_tokens", "encrypted_token", Sealed::Whole),
    ("dns_providers", "credentials", Sealed::Whole),
    ("domains", "private_key", Sealed::Whole),
    ("email_providers", "credentials", Sealed::Whole),
    // Every installation has one after its first start: the key that names and
    // signatures are derived from.
    ("encryption_data_key_wraps", "wrapped_key", Sealed::Whole),
    ("env_vars", "value", Sealed::When("is_encrypted")),
    (
        "environment_postgres_logins",
        "password_encrypted",
        Sealed::Whole,
    ),
    (
        "external_service_tls",
        "private_key_encrypted",
        Sealed::Whole,
    ),
    ("external_services", "config", Sealed::Whole),
    ("gate_keys", "private_key_encrypted", Sealed::Whole),
    ("git_provider_connections", "access_token", Sealed::Whole),
    ("git_provider_connections", "refresh_token", Sealed::Whole),
    (
        "git_providers",
        "auth_config",
        Sealed::MarkedAt("$.**", "temps-encrypted-v1:"),
    ),
    ("http_checks", "encrypted_credential", Sealed::Whole),
    ("http_checks", "encrypted_spec", Sealed::Whole),
    ("ingress_connectors", "secret_encrypted", Sealed::Whole),
    (
        "ingress_connectors",
        "settings",
        Sealed::At(&["$.setup_secrets"]),
    ),
    (
        "managed_service_certificate_authorities",
        "private_key_encrypted",
        Sealed::Whole,
    ),
    ("node_pairings", "secret_encrypted", Sealed::Whole),
    ("nodes", "token_encrypted", Sealed::Whole),
    ("notification_providers", "config", Sealed::Whole),
    ("oidc_providers", "client_secret_encrypted", Sealed::Whole),
    ("project_agents", "api_key_encrypted", Sealed::Whole),
    (
        "project_agents",
        "mcp_servers_config",
        Sealed::MarkedAt("$", "temps-encrypted-agent-config-v1:"),
    ),
    (
        "project_agents",
        "tools_config",
        Sealed::MarkedAt("$", "temps-encrypted-agent-config-v1:"),
    ),
    ("project_dsns", "forward_dsn_encrypted", Sealed::Whole),
    ("project_group_env_vars", "value", Sealed::Whole),
    // Its URL, environment and headers: found by their marker, wherever it is.
    (
        "project_mcp_definitions",
        "config",
        Sealed::MarkedAt("$.**", "temps-encrypted-v1:"),
    ),
    (
        "project_postgres_logins",
        "password_encrypted",
        Sealed::Whole,
    ),
    ("projects", "bitbucket_webhook_token", Sealed::Whole),
    ("projects", "generic_webhook_token", Sealed::Whole),
    ("projects", "gitea_webhook_signing_token", Sealed::Whole),
    ("projects", "github_webhook_signing_token", Sealed::Whole),
    ("projects", "gitlab_webhook_signing_token", Sealed::Whole),
    ("registry_logins", "password_encrypted", Sealed::Whole),
    ("restore_runs", "restored_login_encrypted", Sealed::Whole),
    (
        "revenue_integrations",
        "webhook_signing_secret_encrypted",
        Sealed::Whole,
    ),
    ("s3_sources", "access_key_id", Sealed::Whole),
    ("s3_sources", "secret_key", Sealed::Whole),
    ("s3_sources", "session_token", Sealed::Whole),
    (
        "sandbox_access_authorities",
        "ca_key_encrypted",
        Sealed::Whole,
    ),
    (
        "sandbox_access_authorities",
        "session_key_encrypted",
        Sealed::Whole,
    ),
    (
        "sandbox_access_authorities",
        "snapshot_key_encrypted",
        Sealed::Whole,
    ),
    ("secrets", "value", Sealed::Whole),
    (
        "settings",
        "data",
        Sealed::At(&[
            "$.agent_sandbox.api_key_encrypted",
            "$.agent_sandbox.providers.*.credentials_encrypted",
            "$.geo.maxmind_license_key_encrypted",
            "$.multi_node.cluster_ca_key_encrypted",
            "$.otel_ingest.s3_archive.access_key_encrypted",
            "$.otel_ingest.s3_archive.secret_key_encrypted",
        ]),
    ),
    ("stateless_cloud_link_state", "ciphertext", Sealed::Whole),
    ("stateless_control_plane", "secret_verifier", Sealed::Whole),
    ("status_monitors", "request_encrypted", Sealed::Whole),
    ("status_page_webhooks", "secret_encrypted", Sealed::Whole),
    ("template_instantiations", "secrets", Sealed::Whole),
    ("tls_acme_certificates", "private_key", Sealed::Whole),
    // An authenticator app that is not confirmed yet keeps its encrypted seed
    // behind `pending:`.
    (
        "users",
        "mfa_secret",
        Sealed::Marked(&["enc:v1:", "pending:enc:v1:"]),
    ),
    ("webhooks", "secret", Sealed::Whole),
    ("workflow_dev_requests", "request_encrypted", Sealed::Whole),
    ("workflow_dev_requests", "response_encrypted", Sealed::Whole),
    ("workflow_events", "payload_encrypted", Sealed::Whole),
    ("workflow_project_keys", "wrapped_key", Sealed::Whole),
    ("workflow_runs", "error_encrypted", Sealed::Whole),
    ("workflow_runs", "input_encrypted", Sealed::Whole),
    ("workflow_runs", "output_encrypted", Sealed::Whole),
    ("workflow_steps", "error_encrypted", Sealed::Whole),
    ("workflow_steps", "result_encrypted", Sealed::Whole),
    (
        "workspace_sessions",
        "preview_password_encrypted",
        Sealed::Whole,
    ),
];

/// Enough columns to recognise the database. The check stops there: it does
/// not read the rest only to make the message longer.
const NAMED_COLUMNS: usize = 5;

#[derive(Debug, Error)]
pub enum MissingKeyError {
    #[error(
        "The encryption key {} is missing, and the database already holds values encrypted with \
         it (in {}). No new key was created: it could not read them.\n\n\
         Put the original file back, or point TEMPS_DATA_DIR at the data directory that has it. \
         A control plane backup carries the key: restore it with `temps backup restore`.\n\n\
         If the key is lost for good, create one yourself and enter those secrets again: \
         `openssl rand -hex 32 > {}`, then `chmod 600` it.",
        path.display(),
        columns.join(", "),
        path.display()
    )]
    EncryptedValuesExist { path: PathBuf, columns: Vec<String> },

    #[error(
        "The encryption key {} is missing, and whether the database already holds values \
         encrypted with it could not be checked: {reason}",
        path.display()
    )]
    Unchecked { path: PathBuf, reason: String },

    #[error(transparent)]
    Secrets(#[from] ConfigServiceError),
}

/// Whether a start with this data directory would create the installation key.
pub fn would_create_key(data_dir: &Path) -> Result<bool, MissingKeyError> {
    Ok(installation_key_source(data_dir)?.is_none())
}

/// Fail when the key would have to be created and `database_url` already holds
/// values encrypted with another. Call it before anything creates the key. It
/// connects to the database only when there is no key.
pub async fn refuse_new_key_over_encrypted_values(
    data_dir: &Path,
    database_url: &str,
) -> Result<(), MissingKeyError> {
    refuse_without_key(data_dir, installation_key_source(data_dir)?, database_url).await
}

/// [`refuse_new_key_over_encrypted_values`] for a caller that is connected.
pub async fn refuse_new_key_over_encrypted_values_in(
    data_dir: &Path,
    db: &DatabaseConnection,
) -> Result<(), MissingKeyError> {
    if would_create_key(data_dir)? {
        refuse_if_encrypted(data_dir, db).await
    } else {
        Ok(())
    }
}

async fn refuse_without_key(
    data_dir: &Path,
    key: Option<SecretSource>,
    database_url: &str,
) -> Result<(), MissingKeyError> {
    if key.is_some() {
        return Ok(());
    }
    let db = temps_database::connect_without_migrations(database_url)
        .await
        .map_err(|error| unchecked(data_dir, error.to_string()))?;
    refuse_if_encrypted(data_dir, &db).await
}

async fn refuse_if_encrypted(
    data_dir: &Path,
    db: &DatabaseConnection,
) -> Result<(), MissingKeyError> {
    let columns = encrypted_columns_in_use(db)
        .await
        .map_err(|error| unchecked(data_dir, error.to_string()))?;
    if columns.is_empty() {
        Ok(())
    } else {
        Err(MissingKeyError::EncryptedValuesExist {
            path: data_dir.join(ENCRYPTION_KEY_FILE),
            columns,
        })
    }
}

fn unchecked(data_dir: &Path, reason: String) -> MissingKeyError {
    MissingKeyError::Unchecked {
        path: data_dir.join(ENCRYPTION_KEY_FILE),
        reason,
    }
}

/// The first [`NAMED_COLUMNS`] of [`ENCRYPTED`] that hold an encrypted value.
/// A column that this database does not have, because it is new or from an
/// older release, is not in use.
///
/// Tables are found as the queries of the server find them, through the whole
/// `search_path`: they do not have to be in its first schema.
async fn encrypted_columns_in_use(db: &impl ConnectionTrait) -> Result<Vec<String>, DbErr> {
    let mut in_use = Vec::new();
    for (table, column, sealed) in ENCRYPTED {
        let name = format!("{table}.{column}");
        let exists = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM pg_attribute \
             WHERE attrelid = to_regclass($1) AND attname = $2 AND NOT attisdropped) AS found",
            [(*table).into(), (*column).into()],
        );
        if !found(db, exists).await? {
            continue;
        }
        let used = Statement::from_string(
            DatabaseBackend::Postgres,
            format!(
                "SELECT EXISTS (SELECT 1 FROM {table} WHERE {}) AS found",
                sealed.condition(column)
            ),
        );
        if found(db, used).await? {
            in_use.push(name);
            if in_use.len() == NAMED_COLUMNS {
                break;
            }
        }
    }
    Ok(in_use)
}

async fn found(db: &impl ConnectionTrait, statement: Statement) -> Result<bool, DbErr> {
    db.query_one(statement)
        .await?
        .map_or(Ok(false), |row| row.try_get("", "found"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::installation_secrets::installation_key_source_with;
    use sea_orm::TransactionTrait;
    use temps_test_utils::TestDatabase;

    async fn migrated() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) =>
            {
                println!("Skipping: no database and no container runtime: {error:#}");
                None
            }
            Err(error) => panic!("could not migrate a test database: {error:#}"),
        }
    }

    fn key_exists(directory: &tempfile::TempDir) -> bool {
        directory.path().join(ENCRYPTION_KEY_FILE).exists()
    }

    /// The guard as a server without key settings in its environment runs it:
    /// the machine that runs the tests may have some.
    async fn guard(
        directory: &tempfile::TempDir,
        database_url: &str,
    ) -> Result<(), MissingKeyError> {
        let key = installation_key_source_with(directory.path(), |_| None)?;
        refuse_without_key(directory.path(), key, database_url).await
    }

    #[tokio::test]
    async fn a_new_key_is_refused_once_the_database_holds_an_encrypted_value() {
        let Some(database) = migrated().await else {
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        // A migrated database without data takes a first key.
        guard(&directory, &database.database_url).await.unwrap();
        // Neither an empty value nor a plain one was encrypted.
        for (config, refused) in [("", false), ("c2VhbGVk", true)] {
            database
                .execute_sql(&format!(
                    "INSERT INTO notification_providers \
                     (name, provider_type, config, enabled, created_at, updated_at) \
                     VALUES ('mail', 'email', '{config}', true, now(), now())"
                ))
                .await
                .unwrap();
            let result = guard(&directory, &database.database_url).await;
            assert_eq!(result.is_err(), refused, "{config:?}: {result:?}");
            if let Err(error) = result {
                let message = error.to_string();
                assert!(
                    message.contains("notification_providers.config")
                        && message.contains(ENCRYPTION_KEY_FILE)
                        && !message.contains(config),
                    "{message}"
                );
            }
        }
        assert!(!key_exists(&directory));
        // With the key back, or a new one put there on purpose, it starts.
        std::fs::write(directory.path().join(ENCRYPTION_KEY_FILE), "a".repeat(64)).unwrap();
        guard(&directory, &database.database_url).await.unwrap();
    }

    /// They may be all that is stored. Plain ones are from an earlier release.
    #[tokio::test]
    async fn a_new_key_is_refused_over_the_credentials_of_a_git_provider() {
        let Some(database) = migrated().await else {
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        for (config, refused) in [
            (r#"{"token": "plain"}"#, false),
            (r#"{"token": "temps-encrypted-v1:x"}"#, true),
            (
                r#"{"GitHubApp": {"app_id": 1, "private_key": "temps-encrypted-v1:x"}}"#,
                true,
            ),
        ] {
            database
                .execute_sql("DELETE FROM git_providers")
                .await
                .unwrap();
            database
                .execute_sql(&format!(
                    "INSERT INTO git_providers (name, provider_type, auth_method, auth_config, \
                     is_active, is_default, created_at, updated_at) \
                     VALUES ('g', 'github', 'pat', '{config}', true, false, now(), now())"
                ))
                .await
                .unwrap();
            let result = guard(&directory, &database.database_url).await;
            assert_eq!(result.is_err(), refused, "{config}: {result:?}");
            if let Err(error) = result {
                let message = error.to_string();
                assert!(message.contains("git_providers.auth_config"), "{message}");
            }
        }
    }

    #[tokio::test]
    async fn a_new_key_is_refused_after_the_first_start() {
        let Some(database) = migrated().await else {
            return;
        };
        let encryption =
            std::sync::Arc::new(temps_core::EncryptionService::new(&"a".repeat(64)).unwrap());
        let provider = std::sync::Arc::new(encryption.local_key_provider());
        crate::data_keys::DataKeys::new(database.connection_arc(), encryption, provider)
            .ensure_derivation_key()
            .await
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let error = guard(&directory, &database.database_url).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("encryption_data_key_wraps.wrapped_key"),
            "{error}"
        );
    }

    /// Each way a column marks its encrypted values, on a table of its own.
    #[tokio::test]
    async fn only_encrypted_values_count() {
        let Some(database) = migrated().await else {
            return;
        };
        let marked = Sealed::MarkedAt("$.env.*", "v1:");
        let (_, _, mcp) = *ENCRYPTED
            .iter()
            .find(|(table, _, _)| *table == "project_mcp_definitions")
            .unwrap();
        let (_, _, mfa_secret) = *ENCRYPTED
            .iter()
            .find(|(table, column, _)| (*table, *column) == ("users", "mfa_secret"))
            .unwrap();
        let paths = Sealed::At(&["$.one", "$.all.*.key"]);
        for (sealed, value, counts) in [
            (Sealed::Whole, "x", true),
            (Sealed::Whole, "", false),
            (Sealed::When("flag"), "x", true),
            (Sealed::When("NOT flag"), "x", false),
            (Sealed::Marked(&["enc:v1:"]), "enc:v1:x", true),
            (Sealed::Marked(&["enc:v1:"]), "plain", false),
            (mfa_secret, "enc:v1:x", true),
            (mfa_secret, "pending:enc:v1:x", true),
            (mfa_secret, "pending:plain", false),
            (mfa_secret, "plain", false),
            (paths, r#"{"one": "x"}"#, true),
            (
                paths,
                r#"{"all": {"a": {"key": null}, "b": {"key": "x"}}}"#,
                true,
            ),
            (paths, r#"{"one": "", "all": {"a": {"key": null}}}"#, false),
            (paths, r#"{"two": "x"}"#, false),
            (marked, r#"{"env": {"OLD": "plain", "NEW": "v1:x"}}"#, true),
            (
                marked,
                r#"{"env": {"OLD": "plain"}, "args": ["v1:x"]}"#,
                false,
            ),
            // A remote server has a URL, and neither environment nor headers.
            (
                mcp,
                r#"{"type": "url", "url": "temps-encrypted-v1:x"}"#,
                true,
            ),
            (mcp, r#"{"headers": {"A": "temps-encrypted-v1:x"}}"#, true),
            (
                mcp,
                r#"{"type": "url", "url": "https://example.com"}"#,
                false,
            ),
            (Sealed::MarkedAt("$", "v1:"), r#""v1:x""#, true),
            (Sealed::MarkedAt("$", "v1:"), r#"{"a": "v1:x"}"#, false),
        ] {
            let statement = Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "SELECT EXISTS (SELECT 1 FROM (SELECT '{value}'::text AS v, true AS flag) t \
                     WHERE {}) AS found",
                    sealed.condition("v")
                ),
            );
            assert_eq!(
                found(database.db.as_ref(), statement).await.unwrap(),
                counts,
                "{sealed:?} {value}"
            );
        }
    }

    /// The tables do not have to be in the first schema of the search path.
    #[tokio::test]
    async fn tables_behind_another_schema_are_found() {
        let Some(database) = migrated().await else {
            return;
        };
        let db = database.db.as_ref();
        database
            .execute_sql(
                "INSERT INTO notification_providers \
                 (name, provider_type, config, enabled, created_at, updated_at) \
                 VALUES ('mail', 'email', 'c2VhbGVk', true, now(), now())",
            )
            .await
            .unwrap();
        let transaction = db.begin().await.unwrap();
        transaction
            .execute_unprepared(
                "CREATE SCHEMA missing_key_scratch; \
                 SELECT set_config('search_path', \
                                   'missing_key_scratch,' || current_setting('search_path'), true)",
            )
            .await
            .unwrap();
        let in_use = encrypted_columns_in_use(&transaction).await.unwrap();
        transaction.rollback().await.unwrap();
        assert_eq!(in_use, ["notification_providers.config"]);
    }

    /// A renamed column would silently stop counting, and a new one would
    /// never start. A view shows the values of a table that is listed.
    #[tokio::test]
    async fn the_list_matches_the_schema() {
        let Some(database) = migrated().await else {
            return;
        };
        let db = database.db.as_ref();
        for (table, column, sealed) in ENCRYPTED {
            db.execute_unprepared(&format!(
                "SELECT 1 FROM {table} WHERE {} LIMIT 1",
                sealed.condition(column)
            ))
            .await
            .unwrap_or_else(|error| panic!("{table}.{column}: {error}"));
        }
        let named = db
            .query_all(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT table_name::text AS t, column_name::text AS c \
                 FROM information_schema.columns \
                 JOIN information_schema.tables USING (table_schema, table_name) \
                 WHERE table_schema = current_schema() AND table_type = 'BASE TABLE' \
                   AND data_type <> 'boolean' \
                   AND (column_name LIKE '%\\_encrypted' OR column_name LIKE 'encrypted\\_%')",
            ))
            .await
            .unwrap();
        assert!(!named.is_empty());
        let missing = named
            .into_iter()
            .map(|row| {
                let table: String = row.try_get("", "t").unwrap();
                let column: String = row.try_get("", "c").unwrap();
                (table, column)
            })
            .filter(|(table, column)| !ENCRYPTED.iter().any(|(t, c, _)| t == table && c == column))
            .collect::<Vec<_>>();
        assert!(missing.is_empty(), "add to ENCRYPTED: {missing:?}");
    }

    #[tokio::test]
    async fn an_unreachable_database_creates_no_key_and_is_not_asked_when_there_is_one() {
        let directory = tempfile::tempdir().unwrap();
        // Nothing listens on port 1.
        let nowhere = "postgresql://temps:not-a-secret@127.0.0.1:1/temps";
        let error = guard(&directory, nowhere).await.unwrap_err();
        assert!(
            matches!(error, MissingKeyError::Unchecked { .. }),
            "{error}"
        );
        assert!(!error.to_string().contains("not-a-secret"), "{error}");
        assert!(!key_exists(&directory));
        std::fs::write(directory.path().join(ENCRYPTION_KEY_FILE), "a".repeat(64)).unwrap();
        guard(&directory, nowhere).await.unwrap();
    }
}
