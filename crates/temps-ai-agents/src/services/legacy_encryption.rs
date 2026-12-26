// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the two start-up runs that encrypt configuration saved as plain text
//! have in common. Such a run only ever replaces plain text: a value that is
//! encrypted and does not open is reported and left exactly as it is, because
//! the key that opens it may come back.

use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr, EntityTrait,
    QuerySelect, Statement, TransactionTrait,
};
use temps_config::KeyEvidence;
use temps_core::EncryptionService;
use temps_entities::project_mcp_definitions;

use super::definition_service::ENCRYPTED_VALUE_PREFIX;
use crate::error::AgentError;

/// How long to wait for a row someone is editing before leaving it for the
/// next start.
const ROW_LOCK_TIMEOUT: &str = "10s";

/// Why a stored value cannot be used. Completes "the value ...".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unreadable {
    DoesNotOpen,
    EncryptedTwice,
    NoMarker,
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::DoesNotOpen => {
                "does not open with the server's encryption key: it was encrypted with another \
                 key, or is damaged"
            }
            Self::EncryptedTwice => {
                "was encrypted a second time by an earlier release that started with another key"
            }
            Self::NoMarker => "is encrypted, but not marked as such",
        })
    }
}

/// What one run did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LegacyEncryptionSummary {
    /// Rows whose plain text is now encrypted.
    pub encrypted: u64,
    /// Encrypted values that do not open. They are unchanged.
    pub unreadable: u64,
    /// Rows left as they were because of an error. The next start tries again.
    pub failed: u64,
}

/// Whether a value without a marker is an encrypted one all the same.
pub(crate) fn is_sealed_without_marker(encryption: &EncryptionService, value: &str) -> bool {
    has_data_key_form(value) || encryption.decrypt_string(value).is_ok()
}

/// Whether a value has the form of one sealed with a data key (`tk1:...`),
/// whole or damaged.
fn has_data_key_form(value: &str) -> bool {
    !matches!(EncryptionService::data_key_of(value), Ok(None))
}

/// Say which stored value cannot be used, never what it is.
pub(crate) fn report_unreadable(table: &'static str, id: i32, field: &str, reason: Unreadable) {
    tracing::error!(
        table,
        id,
        field,
        "A stored value {reason}. It is unchanged, and what uses it is unavailable until the \
         server starts with the key it was encrypted with or the value is entered again"
    );
}

/// What the encrypted values of the MCP definitions say about the key. The
/// installation's own check does not read their addresses, and leaves out what
/// has no marker.
#[derive(Debug, Default)]
struct McpValues {
    opens: bool,
    does_not_open: bool,
}

impl McpValues {
    /// Reads every value there is, also in a definition that is not valid.
    async fn read(
        db: &impl ConnectionTrait,
        encryption: &EncryptionService,
    ) -> Result<Self, DbErr> {
        let configs: Vec<serde_json::Value> = project_mcp_definitions::Entity::find()
            .select_only()
            .column(project_mcp_definitions::Column::Config)
            .into_tuple()
            .all(db)
            .await?;
        let mut found = Self::default();
        for config in &configs {
            let sections = ["env", "headers"]
                .into_iter()
                .filter_map(|name| config.get(name)?.as_object())
                .flat_map(|section| section.values());
            for value in config.get("url").into_iter().chain(sections) {
                if let Some(value) = value.as_str() {
                    found.count(encryption, value);
                }
            }
        }
        Ok(found)
    }

    fn count(&mut self, encryption: &EncryptionService, value: &str) {
        let marked = value.strip_prefix(ENCRYPTED_VALUE_PREFIX);
        if encryption.decrypt_string(marked.unwrap_or(value)).is_ok() {
            self.opens = true;
        } else if marked.is_some() || has_data_key_form(value) {
            self.does_not_open = true;
        }
    }
}

/// Whether the key opens at least one stored value. Without one there is no
/// telling whether it is the right key.
pub(crate) async fn opens_a_stored_value(
    db: &impl ConnectionTrait,
    encryption: &EncryptionService,
) -> Result<bool, DbErr> {
    Ok(McpValues::read(db, encryption).await?.opens
        || temps_config::try_installation_key(db, encryption).await? == KeyEvidence::Opens)
}

/// Refuse to encrypt anything with a key that does not open what is already
/// encrypted: the text is readable now and would no longer be once the right
/// key is back.
pub(crate) async fn check_key(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    what: &'static str,
) -> Result<(), AgentError> {
    let refused = |reason: String| AgentError::EncryptionError {
        message: format!(
            "{what} saved as plain text was left as it is: {reason}. Encrypting with this key \
             could make readable values unreadable. Start the server with the encryption key \
             the stored values were saved with"
        ),
    };
    let sample = temps_config::try_key_on_stored_values(db, encryption).await?;
    if !sample.unreadable.is_empty() {
        return Err(refused(format!(
            "the server's encryption key does not open {} of {} encrypted values it was tried \
             on ({})",
            sample.unreadable.len(),
            sample.checked,
            sample.unreadable.join(", ")
        )));
    }
    let mcp_values = McpValues::read(db, encryption).await?;
    if mcp_values.opens {
        return Ok(());
    }
    match temps_config::try_installation_key(db, encryption).await? {
        KeyEvidence::NothingStored if mcp_values.does_not_open => Err(refused(
            "the server's encryption key opens none of the encrypted values stored, which are \
             those of MCP servers"
                .to_string(),
        )),
        KeyEvidence::Opens | KeyEvidence::NothingStored => Ok(()),
        KeyEvidence::OpensNone { columns } => Err(refused(format!(
            "the server's encryption key opens none of the encrypted values stored, such as \
             those in {}",
            columns.join(", ")
        ))),
        KeyEvidence::CannotTell => Err(refused(
            "the stored values do not show whether the server's encryption key is the right one"
                .to_string(),
        )),
    }
}

/// A transaction that waits only so long for a row someone is editing.
pub(crate) async fn begin(db: &DatabaseConnection) -> Result<DatabaseTransaction, DbErr> {
    let txn = db.begin().await?;
    txn.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT set_config('lock_timeout', $1, true)",
        [ROW_LOCK_TIMEOUT.into()],
    ))
    .await?;
    Ok(txn)
}

/// Count the outcome of one row. `Err` when the run cannot go on: without a
/// database every remaining row would fail too.
pub(crate) fn count_row(
    summary: &mut LegacyEncryptionSummary,
    table: &'static str,
    id: i32,
    outcome: Result<bool, AgentError>,
) -> Result<(), AgentError> {
    match outcome {
        Ok(true) => summary.encrypted += 1,
        // Someone else encrypted or deleted it meanwhile.
        Ok(false) => {}
        Err(AgentError::Database(error @ (DbErr::ConnectionAcquire(_) | DbErr::Conn(_)))) => {
            return Err(AgentError::Database(error));
        }
        Err(error) => {
            summary.failed += 1;
            tracing::error!(
                table,
                id,
                %error,
                "Could not encrypt a value saved as plain text; it is unchanged and the next \
                 start tries again"
            );
        }
    }
    Ok(())
}

/// Log what a run did. It never keeps the console from starting: what it could
/// not encrypt stays as it was.
pub(crate) fn report_run(what: &'static str, outcome: Result<LegacyEncryptionSummary, AgentError>) {
    match outcome {
        Ok(LegacyEncryptionSummary {
            encrypted: 0,
            unreadable: 0,
            failed: 0,
        }) => {}
        Ok(LegacyEncryptionSummary {
            encrypted,
            unreadable,
            failed,
        }) => tracing::info!(
            encrypted,
            unreadable,
            failed,
            "Encrypted {what} saved as plain text by an earlier release"
        ),
        Err(error) => tracing::error!(%error, "Could not encrypt {what} saved as plain text"),
    }
}
