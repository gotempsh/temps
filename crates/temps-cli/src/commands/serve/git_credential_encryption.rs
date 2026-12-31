// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Runs the encryption of Git provider credentials still stored as plain text
//! beside the other maintenance tasks of `temps serve`.

use std::future::Future;
use std::sync::Arc;

use temps_core::{EncryptionService, HandoffGates};
use temps_git::services::provider_secrets::backfill::{
    CredentialBackfillError, GitCredentialBackfill,
};

use super::env_var_encryption::{encrypt_plain_text, startup_audit_logger, NotEncrypted};

const NAME: &str = "git provider credential encryption";

/// Encrypts the Git provider credentials that releases before this one stored
/// as plain text, in the background.
///
/// A release from before this one cannot use them afterwards, so a successor
/// leaves them alone until it is released: until then the update can still be
/// taken back.
pub(super) fn encrypt_plain_text_git_credentials(
    gates: &HandoffGates,
    db: Arc<sea_orm::DatabaseConnection>,
    encryption_service: Arc<EncryptionService>,
) -> impl Future<Output = ()> + Send + 'static {
    let backfill = Arc::new(GitCredentialBackfill::new(
        db.clone(),
        encryption_service,
        startup_audit_logger(db),
    ));
    encrypt_plain_text(gates, NAME, move |stopping| {
        let backfill = backfill.clone();
        async move {
            match backfill.run_until(&*stopping).await {
                Ok(_) => Ok(()),
                Err(error @ CredentialBackfillError::KeyNotRecorded) => {
                    Err(NotEncrypted::UntilRestart(error.to_string()))
                }
                Err(error @ CredentialBackfillError::Database { .. }) => {
                    Err(NotEncrypted::ForNow(error.to_string()))
                }
            }
        }
    })
}

#[cfg(test)]
mod tests;
