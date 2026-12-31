// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::DbErr;

/// Why the audit chain could not be extended, checked or exported.
///
/// A chain that was tampered with is not an error: verification reports it as
/// a [`super::ChainProblem`].
#[derive(Debug, thiserror::Error)]
pub enum ChainError {
    #[error("Audit chain: could not {operation}: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: DbErr,
    },

    #[error(
        "Audit chain: audit_chain_state has no row, so the end of the chain is unknown; \
         the migration that creates the chain also creates that row"
    )]
    StateMissing,

    #[error(
        "Audit chain: the signing key is gone although {head_seq} entries were sealed with it"
    )]
    KeyMissing { head_seq: i64 },

    #[error(
        "Audit chain: the signing key cannot be used ({reason}); it is encrypted with this \
         instance's encryption key, so either that key changed or the stored value did"
    )]
    KeyUnusable { reason: String },

    #[error("Audit chain: gave up {activity} after {seconds} s without an answer")]
    TimedOut {
        activity: &'static str,
        seconds: u64,
    },

    #[error("Audit chain: could not generate a signing key: {reason}")]
    KeyGeneration { reason: String },

    #[error(
        "Audit chain: no signing key was made, because it is not clear that this server runs with \
         the right encryption key and once that one is back this key could not be read. Put the \
         original encryption_key file back and restart, or keep this one as the notice in the \
         console says; new audit rows stay queued until then"
    )]
    InstallationKeyDoubted,

    #[error("Audit chain: sequence number {seq} cannot be followed by another entry")]
    SequenceExhausted { seq: i64 },

    #[error("Audit chain: could not write export line {line}: {source}")]
    ExportLine {
        line: u64,
        #[source]
        source: serde_json::Error,
    },

    #[error("Invalid cursor {cursor:?}: pass the next_cursor of the previous response unchanged")]
    InvalidCursor { cursor: String },

    #[error("Already running {limit} audit log {activity}; try again when one finishes")]
    Busy {
        activity: &'static str,
        limit: usize,
    },
}

impl ChainError {
    pub(super) fn database(operation: &'static str) -> impl FnOnce(DbErr) -> Self {
        move |source| Self::Database { operation, source }
    }
}
