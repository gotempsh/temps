// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The secrets inside `git_providers.auth_config`, encrypted one by one.
//!
//! The document keeps its shape, so what is not a secret (the App id, a client
//! id, a username) can still be read without the encryption key. A secret is
//! stored behind [`ENCRYPTED_PREFIX`]. Two older forms are still read:
//!
//! - plain text, as releases before this one saved it ([`backfill`] encrypts
//!   it);
//! - an encrypted value without the prefix, as `temps setup` saved the token.

use serde_json::Value;
use temps_core::{EncryptionError, EncryptionService};
use thiserror::Error;

pub mod backfill;

/// Marks an encrypted value. No credential of a Git provider starts with it.
pub const ENCRYPTED_PREFIX: &str = "temps-encrypted-v1:";

/// The secrets of every `AuthMethod`. `temps_core::stored_encryption` lists the
/// same ones; a test compares the two.
pub const SECRET_FIELDS: &[&str] = &[
    "app_secret",
    "client_secret",
    "password",
    "private_key",
    "token",
    "webhook_secret",
];

/// Why a secret could not be encrypted or read. Never carries its value.
#[derive(Debug, Error)]
pub enum ProviderSecretError {
    #[error("could not encrypt '{field}': {source}")]
    Encrypt {
        field: &'static str,
        #[source]
        source: EncryptionError,
    },
    #[error("the encrypted '{field}' does not read back as the original")]
    ReadBackDiffers { field: &'static str },
    #[error(
        "the stored '{field}' does not open with the server's encryption key: {source}. Enter it \
         again, or start the server with the key it was encrypted with"
    )]
    Unreadable {
        field: &'static str,
        #[source]
        source: EncryptionError,
    },
}

/// `config` with every secret encrypted, for storing what somebody entered. A
/// value that already looks encrypted is encrypted like any other: it is what
/// was entered.
pub fn seal(encryption: &EncryptionService, config: &Value) -> Result<Value, ProviderSecretError> {
    map_secrets(config, |field, value| seal_value(encryption, field, value))
}

/// `config` with every secret readable. An error when one was encrypted with
/// another key, or is damaged.
pub fn open(encryption: &EncryptionService, config: &Value) -> Result<Value, ProviderSecretError> {
    map_secrets(config, |field, value| open_value(encryption, field, value))
}

/// Like [`open`], with an empty string for each secret that does not open, and
/// the names of those.
pub fn open_readable(encryption: &EncryptionService, config: &Value) -> (Value, Vec<&'static str>) {
    let mut unreadable = Vec::new();
    let mut opened = config.clone();
    for_each_secret(&mut opened, |field, value| {
        *value = open_value(encryption, field, value).unwrap_or_else(|_| {
            unreadable.push(field);
            String::new()
        });
    });
    (opened, unreadable)
}

fn seal_value(
    encryption: &EncryptionService,
    field: &'static str,
    value: &str,
) -> Result<String, ProviderSecretError> {
    encryption
        .encrypt_string(value)
        .map(|sealed| format!("{ENCRYPTED_PREFIX}{sealed}"))
        .map_err(|source| ProviderSecretError::Encrypt { field, source })
}

fn open_value(
    encryption: &EncryptionService,
    field: &'static str,
    value: &str,
) -> Result<String, ProviderSecretError> {
    match value.strip_prefix(ENCRYPTED_PREFIX) {
        Some(sealed) => encryption
            .decrypt_string(sealed)
            .map_err(|source| ProviderSecretError::Unreadable { field, source }),
        // Saved by an earlier release: encrypted without the prefix, or plain.
        None => Ok(encryption
            .decrypt_string(value)
            .unwrap_or_else(|_| value.to_string())),
    }
}

fn map_secrets(
    config: &Value,
    mut change: impl FnMut(&'static str, &str) -> Result<String, ProviderSecretError>,
) -> Result<Value, ProviderSecretError> {
    let mut changed = config.clone();
    let mut failed = None;
    for_each_secret(&mut changed, |field, value| match change(field, value) {
        Ok(new) => *value = new,
        Err(error) => {
            failed.get_or_insert(error);
        }
    });
    failed.map_or(Ok(changed), Err)
}

/// Visit the secrets of a document: `{"token": ...}`, or the tagged form
/// `{"PersonalAccessToken": {"token": ...}}` of older rows. An empty string is
/// a placeholder and not a secret.
fn for_each_secret(config: &mut Value, mut visit: impl FnMut(&'static str, &mut String)) {
    let Some(root) = config.as_object_mut() else {
        return;
    };
    let mut visit_fields = |object: &mut serde_json::Map<String, Value>| {
        for field in SECRET_FIELDS {
            if let Some(Value::String(value)) = object.get_mut(*field) {
                if !value.is_empty() {
                    visit(field, value);
                }
            }
        }
    };
    visit_fields(root);
    root.values_mut()
        .filter_map(Value::as_object_mut)
        .for_each(visit_fields);
}

#[cfg(test)]
mod tests;
