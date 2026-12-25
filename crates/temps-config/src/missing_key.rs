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

use crate::{installation_key_source, ConfigServiceError, ENCRYPTION_KEY_FILE};

/// Columns whose values are encrypted with the installation key, and which of
/// their values are. An installation in use has at least one of these; the list
/// does not need to be complete.
const ENCRYPTED: &[(&str, &str, &str)] = &[
    ("ai_provider_keys", "api_key_encrypted", "<> ''"),
    ("deployment_tokens", "encrypted_token", "<> ''"),
    ("dns_providers", "credentials", "<> ''"),
    ("domains", "private_key", "<> ''"),
    // Plain in the rows that do not say otherwise.
    ("env_vars", "value", "<> '' AND is_encrypted"),
    ("external_services", "config", "<> ''"),
    ("git_provider_connections", "access_token", "<> ''"),
    ("nodes", "token_encrypted", "<> ''"),
    ("notification_providers", "config", "<> ''"),
    ("oidc_providers", "client_secret_encrypted", "<> ''"),
    ("projects", "generic_webhook_token", "<> ''"),
    ("projects", "github_webhook_signing_token", "<> ''"),
    ("s3_sources", "secret_key", "<> ''"),
    ("secrets", "value", "<> ''"),
    // Without the marker it was written before the column was encrypted.
    ("users", "mfa_secret", "LIKE 'enc:v1:%'"),
];

#[derive(Debug, Error)]
pub enum MissingKeyError {
    #[error(
        "The encryption key {} is missing, and the database already holds values encrypted with \
         it ({}). No new key was created: it could not read them.\n\n\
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
    if !would_create_key(data_dir)? {
        return Ok(());
    }
    let path = data_dir.join(ENCRYPTION_KEY_FILE);
    let unchecked = |reason: String| MissingKeyError::Unchecked {
        path: path.clone(),
        reason,
    };
    let db = temps_database::connect_without_migrations(database_url)
        .await
        .map_err(|error| unchecked(error.to_string()))?;
    let columns = encrypted_columns_in_use(&db)
        .await
        .map_err(|error| unchecked(error.to_string()))?;
    if columns.is_empty() {
        Ok(())
    } else {
        Err(MissingKeyError::EncryptedValuesExist { path, columns })
    }
}

/// The columns of [`ENCRYPTED`] that hold an encrypted value. One that this
/// database does not have, because it is new or from an older release, is not
/// in use.
async fn encrypted_columns_in_use(db: &DatabaseConnection) -> Result<Vec<String>, DbErr> {
    let mut in_use = Vec::new();
    for (table, column, encrypted) in ENCRYPTED {
        let exists = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = $1 AND column_name = $2) \
             AS found",
            [(*table).into(), (*column).into()],
        );
        if !found(db, exists).await? {
            continue;
        }
        let used = Statement::from_string(
            DatabaseBackend::Postgres,
            format!("SELECT EXISTS (SELECT 1 FROM {table} WHERE {column} {encrypted}) AS found"),
        );
        if found(db, used).await? {
            in_use.push(format!("{table}.{column}"));
        }
    }
    Ok(in_use)
}

async fn found(db: &DatabaseConnection, statement: Statement) -> Result<bool, DbErr> {
    db.query_one(statement)
        .await?
        .map_or(Ok(false), |row| row.try_get("", "found"))
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[tokio::test]
    async fn a_new_key_is_refused_once_the_database_holds_an_encrypted_value() {
        let Some(database) = migrated().await else {
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        // A migrated database without data takes a first key.
        refuse_new_key_over_encrypted_values(directory.path(), &database.database_url)
            .await
            .unwrap();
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
            let result =
                refuse_new_key_over_encrypted_values(directory.path(), &database.database_url)
                    .await;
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
        refuse_new_key_over_encrypted_values(directory.path(), &database.database_url)
            .await
            .unwrap();
    }

    /// A renamed column would silently stop counting.
    #[tokio::test]
    async fn every_listed_column_exists() {
        let Some(database) = migrated().await else {
            return;
        };
        for (table, column, encrypted) in ENCRYPTED {
            database
                .execute_sql(&format!(
                    "SELECT 1 FROM {table} WHERE {column} {encrypted} LIMIT 1"
                ))
                .await
                .unwrap_or_else(|error| panic!("{table}.{column}: {error:#}"));
        }
    }

    #[tokio::test]
    async fn an_unreachable_database_creates_no_key_and_is_not_asked_when_there_is_one() {
        let directory = tempfile::tempdir().unwrap();
        // Nothing listens on port 1.
        let nowhere = "postgresql://temps:not-a-secret@127.0.0.1:1/temps";
        let error = refuse_new_key_over_encrypted_values(directory.path(), nowhere)
            .await
            .unwrap_err();
        assert!(
            matches!(error, MissingKeyError::Unchecked { .. }),
            "{error}"
        );
        assert!(!error.to_string().contains("not-a-secret"), "{error}");
        assert!(!key_exists(&directory));
        std::fs::write(directory.path().join(ENCRYPTION_KEY_FILE), "a".repeat(64)).unwrap();
        refuse_new_key_over_encrypted_values(directory.path(), nowhere)
            .await
            .unwrap();
    }
}
