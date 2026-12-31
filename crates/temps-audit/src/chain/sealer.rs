// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Linking queued rows into the chain.

use super::encoding::{EntryContent, Hash, SigningKey, ENCODING_VERSION, GENESIS};
use super::{
    audit_chain_links, audit_chain_state, end_of, head, head_is_sealed, last_link, statement,
    ChainError, ChainService, StoredRow, KIND_ENTRY, STORED_ROW_COLUMNS,
};
use chrono::{DateTime, SubsecRound, Utc};
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, FromQueryResult,
    QuerySelect, Set, TransactionTrait,
};

/// Rows linked per transaction. Bounds both memory and how long the head of
/// the chain stays locked.
const SEAL_BATCH_SIZE: i64 = 500;

/// Stands in for the content of a row that was deleted before it was linked.
const UNKNOWN_CONTENT: Hash = [0; 32];

#[derive(FromQueryResult)]
struct PendingRow {
    pending_id: i32,
    /// From the queue, for a row that was deleted before it was linked: what
    /// decides whether retention explains that.
    pending_operation_type: String,
    pending_audit_date: DateTime<Utc>,
    #[sea_orm(nested)]
    row: StoredRow,
}

/// The locked chain: its state row, its key, and where the next link goes.
pub(super) struct LockedChain {
    pub(super) state: audit_chain_state::Model,
    pub(super) key: SigningKey,
    next_seq: i64,
    prev_hash: Vec<u8>,
}

impl ChainService {
    /// Link every queued row. Returns how many were linked.
    pub async fn seal_pending(&self) -> Result<u64, ChainError> {
        let mut total = 0;
        loop {
            let sealed = self
                .within_deadline("linking audit rows", self.seal_batch())
                .await?;
            total += sealed;
            if sealed < SEAL_BATCH_SIZE as u64 {
                return Ok(total);
            }
        }
    }

    /// Lock the chain for the length of `txn`. This row lock is what makes the
    /// chain single-file: every process extends or compacts it under the lock.
    pub(super) async fn lock_chain(
        &self,
        txn: &DatabaseTransaction,
    ) -> Result<LockedChain, ChainError> {
        txn.execute_unprepared(
            "SET LOCAL lock_timeout = '5s'; SET LOCAL statement_timeout = '30s'",
        )
        .await
        .map_err(ChainError::database("bound the wait for the chain's lock"))?;
        let state = audit_chain_state::Entity::find()
            .lock_exclusive()
            .one(txn)
            .await
            .map_err(ChainError::database("lock the head of the chain"))?
            .ok_or(ChainError::StateMissing)?;
        let last = last_link(txn)
            .await
            .map_err(ChainError::database("read the last link"))?;
        let Some(key) = self.existing_key(&state, last.as_ref())? else {
            return self.start_chain(txn, state).await;
        };
        let last_seq = match &last {
            Some(link) => end_of(link, &key)?,
            None => 0,
        };

        let agrees = head_is_sealed(&state, &key)?;
        if agrees && state.head_seq >= last_seq {
            // Links missing below a genuine head stay missing: the next one
            // follows the head, and verification reports the gap.
            let prev_hash = head(&state).hash.to_vec();
            return Ok(LockedChain {
                next_seq: following(state.head_seq, 1)?,
                prev_hash,
                state,
                key,
            });
        }
        // The head does not match the links or was not written by this
        // instance. Keep protecting new rows, but leave a number unused so the
        // break stays visible: a new genuine head must not paper over it.
        tracing::error!(
            head_seq = state.head_seq,
            last_link_seq = last_seq,
            "the recorded end of the audit chain was altered; verify the audit log"
        );
        Ok(LockedChain {
            next_seq: following(last_seq, 2)?,
            prev_hash: last.map_or(GENESIS.to_vec(), |link| link.hash),
            state,
            key,
        })
    }

    /// Give a chain that has no link yet its key and its first sealed head.
    ///
    /// The key is never replaced, so it is made only while the encryption key
    /// that seals it is not in doubt. Until then the rows stay queued.
    async fn start_chain(
        &self,
        txn: &DatabaseTransaction,
        state: audit_chain_state::Model,
    ) -> Result<LockedChain, ChainError> {
        if temps_config::installation_key_is_doubted(txn, &self.encryption_service)
            .await
            .map_err(ChainError::database("read whether the encryption key fits"))?
        {
            return Err(ChainError::InstallationKeyDoubted);
        }
        let mut bytes: Hash = [0; 32];
        temps_core::ecies::fill_secure_random_bytes("generating the audit chain key", &mut bytes)
            .map_err(|error| ChainError::KeyGeneration {
            reason: error.to_string(),
        })?;
        let encrypted = self
            .encryption_service
            .encrypt_string(&hex::encode(bytes))
            .map_err(|error| ChainError::KeyGeneration {
                reason: error.to_string(),
            })?;
        let key = SigningKey::new(bytes);
        let seal = key.seal_head(&head(&state))?;
        let mut active: audit_chain_state::ActiveModel = state.into();
        active.signing_key_encrypted = Set(Some(encrypted));
        active.head_seal = Set(Some(seal.to_vec()));
        active.updated_at = Set(Utc::now());
        let state = active
            .update(txn)
            .await
            .map_err(ChainError::database("store the chain's signing key"))?;
        Ok(LockedChain {
            state,
            key,
            next_seq: 1,
            prev_hash: GENESIS.to_vec(),
        })
    }

    async fn seal_batch(&self) -> Result<u64, ChainError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(ChainError::database("open a transaction to link rows"))?;
        let LockedChain {
            state,
            key,
            mut next_seq,
            mut prev_hash,
        } = self.lock_chain(&txn).await?;
        let rows = PendingRow::find_by_statement(statement(
            &format!(
                "SELECT p.audit_log_id AS pending_id, p.operation_type AS pending_operation_type, \
                 p.audit_date AS pending_audit_date, {STORED_ROW_COLUMNS} \
                 FROM (SELECT * FROM audit_chain_pending \
                       ORDER BY audit_log_id LIMIT $1) p \
                 LEFT JOIN audit_logs l ON l.id = p.audit_log_id \
                 LEFT JOIN ip_geolocations ip ON ip.id = l.ip_address_id \
                 ORDER BY p.audit_log_id"
            ),
            [SEAL_BATCH_SIZE.into()],
        ))
        .all(&txn)
        .await
        .map_err(ChainError::database("read the rows waiting to be linked"))?;
        if rows.is_empty() {
            // Commits the key of a chain that was just started.
            txn.commit()
                .await
                .map_err(ChainError::database("finish a pass without rows"))?;
            return Ok(0);
        }

        // PostgreSQL keeps microseconds; hash the value it will give back.
        let sealed_at = Utc::now().trunc_subsecs(6);
        let mut links = Vec::with_capacity(rows.len());
        let mut head_seq = state.head_seq;
        for pending in &rows {
            let row = &pending.row;
            let content_hash = row.content_hash(row.row_user_id).unwrap_or(UNKNOWN_CONTENT);
            let entry = EntryContent {
                seq: next_seq,
                prev_hash: &prev_hash,
                audit_log_id: pending.pending_id,
                user_id: row.row_user_id,
                operation_type: row
                    .row_operation_type
                    .as_deref()
                    .unwrap_or(&pending.pending_operation_type),
                audit_date: row.row_audit_date.unwrap_or(pending.pending_audit_date),
                content_hash: &content_hash,
                sealed_at,
            };
            let hash = entry.hash();
            links.push(audit_chain_links::ActiveModel {
                seq: Set(entry.seq),
                last_seq: Set(entry.seq),
                kind: Set(KIND_ENTRY.to_string()),
                version: Set(ENCODING_VERSION),
                audit_log_id: Set(Some(entry.audit_log_id)),
                user_id: Set(entry.user_id),
                operation_type: Set(entry.operation_type.to_string()),
                audit_date: Set(entry.audit_date),
                content_hash: Set(Some(content_hash.to_vec())),
                prev_hash: Set(entry.prev_hash.to_vec()),
                hash: Set(hash.to_vec()),
                seal: Set(key.seal_entry(&hash)?.to_vec()),
                sealed_at: Set(sealed_at),
            });
            head_seq = next_seq;
            next_seq = following(next_seq, 1)?;
            prev_hash = hash.to_vec();
        }
        audit_chain_links::Entity::insert_many(links)
            .exec_without_returning(&txn)
            .await
            .map_err(ChainError::database("store the new links"))?;
        let ids: Vec<i32> = rows.iter().map(|row| row.pending_id).collect();
        txn.execute(statement(
            "DELETE FROM audit_chain_pending WHERE audit_log_id = ANY($1)",
            [ids.into()],
        ))
        .await
        .map_err(ChainError::database("take linked rows off the queue"))?;

        let mut state = state;
        state.head_seq = head_seq;
        state.head_hash = Some(prev_hash);
        let seal = key.seal_head(&head(&state))?;
        audit_chain_state::ActiveModel {
            singleton: Set(true),
            head_seq: Set(state.head_seq),
            head_hash: Set(state.head_hash),
            head_seal: Set(Some(seal.to_vec())),
            updated_at: Set(sealed_at),
            ..Default::default()
        }
        .update(&txn)
        .await
        .map_err(ChainError::database("move the head of the chain"))?;
        txn.commit()
            .await
            .map_err(ChainError::database("commit the new links"))?;
        Ok(rows.len() as u64)
    }
}

fn following(seq: i64, step: i64) -> Result<i64, ChainError> {
    seq.checked_add(step)
        .ok_or(ChainError::SequenceExhausted { seq })
}
