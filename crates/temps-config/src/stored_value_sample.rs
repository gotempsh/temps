// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether the server's encryption key opens values already stored, asked
//! before plain text is encrypted with it: the text is readable now and would
//! no longer be once the right key is back.

use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, FromQueryResult, Statement};
use temps_core::EncryptionService;

/// The oldest and the latest few of each kind, so that a key replaced at some
/// point shows, plus the private key of the cluster certificate authority,
/// which nearly every server has.
const ENCRYPTED_SAMPLE_SQL: &str = r#"
(SELECT 'env_vars' AS source, id, value FROM env_vars WHERE is_encrypted ORDER BY id LIMIT 5)
UNION
(SELECT 'env_vars', id, value FROM env_vars WHERE is_encrypted ORDER BY updated_at DESC, id DESC LIMIT 5)
UNION
(SELECT 'secrets', id, value FROM secrets ORDER BY id LIMIT 5)
UNION
(SELECT 'secrets', id, value FROM secrets ORDER BY updated_at DESC, id DESC LIMIT 5)
UNION
(SELECT 'project_group_env_vars', id, value FROM project_group_env_vars ORDER BY id LIMIT 5)
UNION
(SELECT 'project_group_env_vars', id, value FROM project_group_env_vars ORDER BY updated_at DESC, id DESC LIMIT 5)
UNION
(SELECT 'settings', id, data #>> '{multi_node,cluster_ca_key_encrypted}' FROM settings
 WHERE data #>> '{multi_node,cluster_ca_key_encrypted}' IS NOT NULL)
ORDER BY 1, 2
"#;

#[derive(FromQueryResult)]
struct EncryptedSample {
    source: String,
    id: i32,
    value: String,
}

/// What became of a sample of the values already encrypted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampledValues {
    pub checked: usize,
    /// Table and row id of each value the key did not open.
    pub unreadable: Vec<String>,
}

/// Try `encryption`'s key on a sample of the values already encrypted.
pub async fn try_key_on_stored_values(
    db: &impl ConnectionTrait,
    encryption: &EncryptionService,
) -> Result<SampledValues, DbErr> {
    let samples = EncryptedSample::find_by_statement(Statement::from_string(
        DatabaseBackend::Postgres,
        ENCRYPTED_SAMPLE_SQL,
    ))
    .all(db)
    .await?;
    Ok(SampledValues {
        checked: samples.len(),
        unreadable: samples
            .iter()
            .filter(|sample| encryption.decrypt_string(&sample.value).is_err())
            .map(|sample| format!("{} id {}", sample.source, sample.id))
            .collect(),
    })
}
