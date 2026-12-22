// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Errors from applying migrations and post-migration maintenance.

use crate::lock_capacity::LockSlotsExhausted;
use temps_core::ServiceError;
use thiserror::Error;

/// Why applying migrations or running post-migration maintenance failed.
///
/// [`Self::LockSlotsExhausted`] is kept apart because its fix is on the
/// PostgreSQL server (a setting and a restart), not in Temps or the data.
#[derive(Debug, Error)]
pub enum SchemaError {
    #[error("Failed to validate access vault constraint '{constraint}' on '{table}': {reason}")]
    VaultConstraint {
        constraint: &'static str,
        table: &'static str,
        reason: String,
    },
    #[error("Failed to {operation} access vault index '{index}': {reason}")]
    VaultIndex {
        index: &'static str,
        operation: &'static str,
        reason: String,
    },
    #[error(
        "Failed to settle which existing deployment tokens are injected into deployments: {source}"
    )]
    InjectedTokenBackfill {
        #[source]
        source: sea_orm::DbErr,
    },
    #[error("Failed to attribute pre-migration audit events to their access vaults: {source}")]
    VaultAuditBackfill {
        #[source]
        source: sea_orm::DbErr,
    },
    #[error(
        "Failed to copy the access data that predates the access data model foundation: {source}"
    )]
    AccessFoundationBackfill {
        #[source]
        source: sea_orm::DbErr,
    },
    #[error(
        "Failed to fill the consumer reference of existing access sessions and grants: {source}"
    )]
    AccessConsumerBackfill {
        #[source]
        source: sea_orm::DbErr,
    },
    #[error(
        "Failed to add the consumer and revision foreign keys of access sessions and grants \
         (access_grants, access_sessions): {source}"
    )]
    AccessReferenceForeignKeys {
        #[source]
        source: sea_orm::DbErr,
    },
    #[error(
        "Failed to {operation} while checking the references of access sessions and grants \
         (access_grants, access_sessions): {source}"
    )]
    AccessReferenceCheck {
        operation: &'static str,
        #[source]
        source: sea_orm::DbErr,
    },
    #[error(
        "Cannot validate the revision references of access grants and sessions: these name a \
         service or bundle version that has no recorded revision, which the previous schema \
         allowed (a version newer than the service's or bundle's current one, or zero) and \
         which cannot be enforced: grants {grants:?}, sessions {sessions:?} (at most {listed} of \
         each are listed). For each, set its version to a recorded one only when the original \
         approval names that revision; otherwise delete the record and ask for fresh consent if \
         the access is still needed. Then restart Temps or run `temps migrate` to finish the \
         upgrade",
        listed = temps_migrations::UNRECORDED_LISTED
    )]
    AccessUnrecordedReferences {
        grants: Vec<String>,
        sessions: Vec<String>,
    },
    #[error(transparent)]
    LockSlotsExhausted(Box<LockSlotsExhausted>),

    #[error(transparent)]
    Service(#[from] ServiceError),
}

impl From<LockSlotsExhausted> for SchemaError {
    /// Box the lock exhaustion, which is large next to the other variant.
    fn from(error: LockSlotsExhausted) -> Self {
        Self::LockSlotsExhausted(Box::new(error))
    }
}

impl From<SchemaError> for ServiceError {
    /// For callers that report a [`ServiceError`]: a lock exhaustion becomes
    /// [`ServiceError::Configuration`] with the full advice as its message.
    fn from(error: SchemaError) -> Self {
        match error {
            error @ (SchemaError::VaultIndex { .. }
            | SchemaError::VaultConstraint { .. }
            | SchemaError::InjectedTokenBackfill { .. }
            | SchemaError::VaultAuditBackfill { .. }
            | SchemaError::AccessFoundationBackfill { .. }
            | SchemaError::AccessConsumerBackfill { .. }
            | SchemaError::AccessReferenceForeignKeys { .. }
            | SchemaError::AccessReferenceCheck { .. }
            | SchemaError::AccessUnrecordedReferences { .. }) => {
                ServiceError::Database(error.to_string())
            }
            // A server setting the operator has to change.
            SchemaError::LockSlotsExhausted(error) => ServiceError::Configuration {
                message: error.to_string(),
            },
            SchemaError::Service(error) => error,
        }
    }
}

/// Result of a migration or maintenance operation.
pub type SchemaResult<T> = Result<T, SchemaError>;
