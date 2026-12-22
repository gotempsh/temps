// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The tamper-evident audit log (ADR-139).
//!
//! Writers insert audit rows as they always did; a trigger queues each new row
//! in the writer's transaction. One sealer links queued rows into the chain,
//! holding the row lock on `audit_chain_state`, so the chain cannot fork and no
//! writer waits for another. [`ChainService`] is the only code that writes the
//! chain; [`verify`] reads it back and [`export`] streams it out.

mod encoding;
mod error;
mod export;
mod retention;
mod sealer;
mod verify;

#[cfg(test)]
mod tests;

use chrono::{DateTime, Utc};
use encoding::{EntryContent, ExpiredRun, Hash, Head, RowContent, SigningKey, GENESIS};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, EntityTrait, FromQueryResult,
    QueryOrder, QuerySelect, Statement, TransactionTrait,
};
use std::sync::Arc;
use std::time::Duration;
use temps_core::EncryptionService;
use temps_database::DbConnection;
use temps_entities::{audit_chain_links, audit_chain_state};
use tokio::sync::{Notify, Semaphore};

pub use error::ChainError;
pub use export::EXPORT_FORMAT;
pub use verify::{
    ChainHead, ChainProblem, ChainProblemKind, ChainStatus, PendingRows, VerificationPage,
};

const KIND_ENTRY: &str = "entry";
const KIND_EXPIRED: &str = "expired";

/// How long the sealer waits without a signal before it looks for rows written
/// by another process or directly inside another service's transaction.
const SEAL_INTERVAL: Duration = Duration::from_secs(10);
/// How long it waits after a failure, so a broken database is not hammered.
const SEAL_RETRY_INTERVAL: Duration = Duration::from_secs(60);

const MAX_CONCURRENT_VERIFICATIONS: usize = 3;
const MAX_CONCURRENT_EXPORTS: usize = 2;

/// How long work on the chain may wait for the database.
#[derive(Debug, Clone, Copy)]
struct WaitLimits {
    /// One statement that reads. PostgreSQL enforces it, so the work ends there
    /// as well. Writing sets its own, in `lock_chain`.
    statement: Duration,
    /// One page of a verification, or one batch of an export, of linking or of
    /// collapsing, with its transaction. Also ends the wait for a connection and
    /// for a server that stopped answering.
    step: Duration,
}

const WAIT_LIMITS: WaitLimits = WaitLimits {
    statement: Duration::from_secs(30),
    step: Duration::from_secs(60),
};

/// Extends, checks and exports the audit chain.
pub struct ChainService {
    db: Arc<DbConnection>,
    encryption_service: Arc<EncryptionService>,
    /// Raised by the audit writer after each row it stores.
    written: Arc<Notify>,
    verifications: Arc<Semaphore>,
    exports: Arc<Semaphore>,
    wait_limits: WaitLimits,
}

impl ChainService {
    pub fn new(db: Arc<DbConnection>, encryption_service: Arc<EncryptionService>) -> Self {
        Self {
            db,
            encryption_service,
            written: Arc::new(Notify::new()),
            verifications: Arc::new(Semaphore::new(MAX_CONCURRENT_VERIFICATIONS)),
            exports: Arc::new(Semaphore::new(MAX_CONCURRENT_EXPORTS)),
            wait_limits: WAIT_LIMITS,
        }
    }

    /// The signal that wakes the sealer. Raising it never waits.
    pub fn written_signal(&self) -> Arc<Notify> {
        self.written.clone()
    }

    /// Link rows as they are written, for the life of the process. A failure is
    /// logged and retried: the rows stay queued and no audited operation sees it.
    pub async fn run_sealer(self: Arc<Self>) {
        loop {
            let wait = match self.seal_pending().await {
                Ok(0) => SEAL_INTERVAL,
                Ok(rows) => {
                    tracing::debug!(rows, "linked audit rows into the chain");
                    SEAL_INTERVAL
                }
                Err(error) => {
                    tracing::error!(
                        error = %error,
                        retry_in_secs = SEAL_RETRY_INTERVAL.as_secs(),
                        "could not link audit rows into the chain; they stay queued"
                    );
                    tokio::time::sleep(SEAL_RETRY_INTERVAL).await;
                    continue;
                }
            };
            // A signal raised while the pass ran is kept, so no row waits for
            // the interval because of when it was written.
            let _ = tokio::time::timeout(wait, self.written.notified()).await;
        }
    }

    /// A read-only transaction whose statements cannot run for ever. Each
    /// statement still sees the newest data.
    async fn begin_read(&self) -> Result<DatabaseTransaction, ChainError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(ChainError::database("open a transaction to read the chain"))?;
        txn.execute_unprepared(&format!(
            "SET TRANSACTION READ ONLY; SET LOCAL statement_timeout = {}",
            self.wait_limits.statement.as_millis()
        ))
        .await
        .map_err(ChainError::database("bound the time reads may take"))?;
        Ok(txn)
    }

    async fn within_deadline<T>(
        &self,
        activity: &'static str,
        step: impl std::future::Future<Output = Result<T, ChainError>>,
    ) -> Result<T, ChainError> {
        let limit = self.wait_limits.step;
        tokio::time::timeout(limit, step)
            .await
            .map_err(|_| ChainError::TimedOut {
                activity,
                seconds: limit.as_secs(),
            })?
    }

    fn signing_key(&self, encrypted: &str) -> Result<SigningKey, ChainError> {
        let encoded = self
            .encryption_service
            .decrypt_string(encrypted)
            .map_err(|error| ChainError::KeyUnusable {
                reason: error.to_string(),
            })?;
        let mut key: Hash = [0; 32];
        hex::decode_to_slice(encoded, &mut key).map_err(|_| ChainError::KeyUnusable {
            reason: "the decrypted value is not a 32-byte key".to_string(),
        })?;
        Ok(SigningKey::new(key))
    }

    /// The key of an existing chain. `None` before its first use.
    fn existing_key(
        &self,
        state: &audit_chain_state::Model,
        last: Option<&audit_chain_links::Model>,
    ) -> Result<Option<SigningKey>, ChainError> {
        let last_seq = last.map_or(0, |link| link.seq);
        match &state.signing_key_encrypted {
            Some(encrypted) => self.signing_key(encrypted).map(Some),
            None if last_seq > 0 || state.head_seq > 0 || state.head_seal.is_some() => {
                Err(ChainError::KeyMissing {
                    head_seq: last_seq.max(state.head_seq),
                })
            }
            None => Ok(None),
        }
    }
}

fn statement(sql: &str, values: impl IntoIterator<Item = sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DatabaseBackend::Postgres, sql, values)
}

async fn last_link(
    connection: &impl ConnectionTrait,
) -> Result<Option<audit_chain_links::Model>, DbErr> {
    audit_chain_links::Entity::find()
        .order_by_desc(audit_chain_links::Column::Seq)
        .limit(1)
        .one(connection)
        .await
}

/// Some consecutive audit rows.
#[derive(FromQueryResult)]
struct RowWindow {
    /// The last id among them, or `None` when there are none.
    last_id: Option<i32>,
    count: i64,
}

/// Row ids read per statement when only the ids are needed.
const WINDOW_ROWS: i64 = 10_000;

/// The next audit rows after `after`, up to and including `through`. Lets a scan
/// that may match nothing move through a log of any size in short statements.
async fn row_window(
    connection: &impl ConnectionTrait,
    after: i32,
    through: i32,
) -> Result<RowWindow, ChainError> {
    Ok(RowWindow::find_by_statement(statement(
        "SELECT max(id) AS last_id, count(*) AS count FROM \
         (SELECT id FROM audit_logs WHERE id > $1 AND id <= $2 ORDER BY id LIMIT $3) ids",
        [after.into(), through.into(), WINDOW_ROWS.into()],
    ))
    .one(connection)
    .await
    .map_err(ChainError::database("step through the audit rows"))?
    .unwrap_or(RowWindow {
        last_id: None,
        count: 0,
    }))
}

fn head(state: &audit_chain_state::Model) -> Head<'_> {
    Head {
        seq: state.head_seq,
        hash: state.head_hash.as_deref().unwrap_or(&GENESIS),
        predates_max_id: state.predates_max_id,
        started_at: state.started_at,
    }
}

fn head_is_sealed(state: &audit_chain_state::Model, key: &SigningKey) -> Result<bool, ChainError> {
    key.accepts_head(&head(state), state.head_seal.as_deref().unwrap_or_default())
}

fn expired_run(link: &audit_chain_links::Model) -> ExpiredRun<'_> {
    ExpiredRun {
        seq: link.seq,
        last_seq: link.last_seq,
        operation_type: &link.operation_type,
        audit_date: link.audit_date,
        prev_hash: &link.prev_hash,
        hash: &link.hash,
        sealed_at: link.sealed_at,
    }
}

/// Whether a link is exactly what the sealer wrote: its hash follows from its
/// own fields and its seal from this instance's key.
fn link_is_authentic(
    link: &audit_chain_links::Model,
    key: &SigningKey,
) -> Result<bool, ChainError> {
    if link.version != encoding::ENCODING_VERSION {
        return Ok(false);
    }
    match (link.kind.as_str(), link.audit_log_id, &link.content_hash) {
        (KIND_ENTRY, Some(audit_log_id), Some(content_hash)) if link.last_seq == link.seq => {
            let hash = EntryContent {
                seq: link.seq,
                prev_hash: &link.prev_hash,
                audit_log_id,
                user_id: link.user_id,
                operation_type: &link.operation_type,
                audit_date: link.audit_date,
                content_hash,
                sealed_at: link.sealed_at,
            }
            .hash();
            Ok(hash.as_slice() == link.hash && key.accepts_entry(&hash, &link.seal)?)
        }
        (KIND_EXPIRED, None, None) => key.accepts_expired(&expired_run(link), &link.seal),
        _ => Ok(false),
    }
}

/// The last position a link covers. What an altered link claims is not believed:
/// it covers its own position and nothing else.
fn end_of(link: &audit_chain_links::Model, key: &SigningKey) -> Result<i64, ChainError> {
    Ok(if link_is_authentic(link, key)? {
        link.last_seq
    } else {
        link.seq
    })
}

/// An audit row as the chain reads it. Absent when the row was deleted.
#[derive(Debug, Clone, FromQueryResult)]
struct StoredRow {
    row_id: Option<i32>,
    row_user_id: Option<i32>,
    row_operation_type: Option<String>,
    row_user_agent: Option<String>,
    row_ip_address: Option<String>,
    row_audit_date: Option<DateTime<Utc>>,
    row_created_at: Option<DateTime<Utc>>,
    row_data_sha256: Option<Vec<u8>>,
}

/// The columns of [`StoredRow`], for `audit_logs l` and `ip_geolocations ip`.
/// The payload is hashed by the database, so its size never matters here.
const STORED_ROW_COLUMNS: &str = "l.id AS row_id, l.user_id AS row_user_id, \
 l.operation_type AS row_operation_type, l.user_agent AS row_user_agent, \
 ip.ip_address AS row_ip_address, l.audit_date AS row_audit_date, \
 l.created_at AS row_created_at, \
 pg_catalog.sha256(convert_to(l.data, 'UTF8')) AS row_data_sha256";

impl StoredRow {
    /// Hash the row as if `user_id` were its actor.
    fn content_hash(&self, user_id: Option<i32>) -> Option<Hash> {
        Some(
            RowContent {
                id: self.row_id?,
                operation_type: self.row_operation_type.as_deref()?,
                user_id,
                user_agent: self.row_user_agent.as_deref()?,
                ip_address: self.row_ip_address.as_deref(),
                audit_date: self.row_audit_date?,
                created_at: self.row_created_at?,
                data_sha256: self.row_data_sha256.as_deref()?,
            }
            .hash(),
        )
    }
}
