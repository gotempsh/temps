// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How retention and the chain agree.
//!
//! Retention deletes `PERMISSION_DENIED` rows after a fixed age and tells
//! nobody. It does not have to: a link carries the row's operation type and
//! date under its hash, so [`row_may_be_gone`] decides from the link alone
//! whether the policy explains a missing row. The two can run in any order, and
//! the previous binary's retention is understood as well.
//!
//! What is left is the size of the links themselves, which would otherwise
//! outlive a flood of denials. [`ChainService::collapse_expired`] replaces a
//! run of links whose rows expired with one sealed `expired` link naming the
//! hash before the run and the hash of its last entry, so the chain still
//! joins on both sides. Runs are only as many as the entries that stay
//! between them.

use super::encoding::{ExpiredRun, SigningKey, ENCODING_VERSION};
use super::{
    audit_chain_links, link_is_authentic, statement, ChainError, ChainService, KIND_ENTRY,
    KIND_EXPIRED,
};
use crate::services::audit_service::{
    PERMISSION_DENIED_OPERATION, PERMISSION_DENIED_RETENTION_DAYS,
};
use chrono::{DateTime, Duration, SubsecRound, Utc};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait,
    FromQueryResult, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};

/// Links examined per transaction. In the worst case each is a run of its own
/// and costs five short statements, so this bounds how long the sealer waits.
const COLLAPSE_BATCH_SIZE: i64 = 50;

/// Whether retention explains that the row behind this link does not exist.
pub(super) fn row_may_be_gone(link: &audit_chain_links::Model, now: DateTime<Utc>) -> bool {
    link.kind == KIND_ENTRY
        && link.operation_type == PERMISSION_DENIED_OPERATION
        && link.audit_date < now - Duration::days(PERMISSION_DENIED_RETENTION_DAYS)
}

#[derive(FromQueryResult)]
struct ExpiredLink {
    seq: i64,
    audit_date: DateTime<Utc>,
}

impl ChainService {
    /// Collapse the links of every row retention has removed. Returns how many
    /// entries were collapsed.
    pub async fn collapse_expired(&self) -> Result<u64, ChainError> {
        let cutoff = Utc::now() - Duration::days(PERMISSION_DENIED_RETENTION_DAYS);
        let mut next = Some((DateTime::<Utc>::UNIX_EPOCH, 0));
        let mut total = 0;
        while let Some(after) = next {
            let batch = self.collapse_batch(cutoff, after);
            let (collapsed, last) = self
                .within_deadline("collapsing expired links", batch)
                .await?;
            total += collapsed;
            next = last;
        }
        Ok(total)
    }

    /// One transaction of [`Self::collapse_expired`], over the links after
    /// `after`. Returns how many it collapsed and where to go on, if anywhere.
    async fn collapse_batch(
        &self,
        cutoff: DateTime<Utc>,
        after: (DateTime<Utc>, i64),
    ) -> Result<(u64, Option<(DateTime<Utc>, i64)>), ChainError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(ChainError::database("open a transaction to collapse links"))?;
        let key = self.lock_chain(&txn).await?.key;
        let expired = ExpiredLink::find_by_statement(statement(
            "SELECT c.seq, c.audit_date FROM audit_chain_links c \
             WHERE c.kind = 'entry' AND c.operation_type = 'PERMISSION_DENIED' \
             AND c.audit_date < $1 AND (c.audit_date, c.seq) > ($2, $3) \
             AND NOT EXISTS (SELECT 1 FROM audit_logs l WHERE l.id = c.audit_log_id) \
             ORDER BY c.audit_date, c.seq LIMIT $4",
            [
                cutoff.into(),
                after.0.into(),
                after.1.into(),
                COLLAPSE_BATCH_SIZE.into(),
            ],
        ))
        .all(&txn)
        .await
        .map_err(ChainError::database("find links of expired rows"))?;
        let mut seqs: Vec<i64> = expired.iter().map(|link| link.seq).collect();
        seqs.sort_unstable();
        let mut collapsed = 0;
        for run in contiguous_runs(&seqs) {
            collapsed += collapse_run(&txn, &key, run).await?;
        }
        txn.commit()
            .await
            .map_err(ChainError::database("commit collapsed links"))?;
        let full = expired.len() == COLLAPSE_BATCH_SIZE as usize;
        let last = expired.last().filter(|_| full);
        Ok((collapsed, last.map(|link| (link.audit_date, link.seq))))
    }
}

/// Split sorted sequence numbers wherever one is skipped.
fn contiguous_runs(seqs: &[i64]) -> impl Iterator<Item = &[i64]> {
    seqs.chunk_by(|previous, next| previous + 1 == *next)
}

/// Replace one run of entries, and any `expired` link touching it, with a
/// single `expired` link. A run holding a link that was altered is left alone:
/// collapsing it would destroy the evidence.
async fn collapse_run(
    txn: &DatabaseTransaction,
    key: &SigningKey,
    run: &[i64],
) -> Result<u64, ChainError> {
    let (Some(&first), Some(&last)) = (run.first(), run.last()) else {
        return Ok(0);
    };
    let read = || ChainError::database("read the links around an expired run");
    let mut links = audit_chain_links::Entity::find()
        .filter(audit_chain_links::Column::Seq.between(first, last))
        .order_by_asc(audit_chain_links::Column::Seq)
        .all(txn)
        .await
        .map_err(read())?;
    let before = audit_chain_links::Entity::find()
        .filter(audit_chain_links::Column::Seq.lt(first))
        .order_by_desc(audit_chain_links::Column::Seq)
        .limit(1)
        .one(txn)
        .await
        .map_err(read())?;
    let after = audit_chain_links::Entity::find()
        .filter(audit_chain_links::Column::Seq.gt(last))
        .order_by_asc(audit_chain_links::Column::Seq)
        .limit(1)
        .one(txn)
        .await
        .map_err(read())?;
    let collapsed = links.len() as u64;
    if let Some(before) = before.filter(|link| link.kind == KIND_EXPIRED) {
        links.insert(0, before);
    }
    links.extend(after.filter(|link| link.kind == KIND_EXPIRED));

    for link in &links {
        if !link_is_authentic(link, key)? {
            tracing::error!(
                seq = link.seq,
                "an audit chain link of an expired row was altered; keeping it as evidence"
            );
            return Ok(0);
        }
    }
    let joined = links
        .windows(2)
        .all(|pair| pair[0].last_seq + 1 == pair[1].seq && pair[0].hash == pair[1].prev_hash);
    let (Some(oldest), Some(newest)) = (links.first(), links.last()) else {
        return Ok(0);
    };
    if !joined {
        tracing::error!(
            first_seq = oldest.seq,
            last_seq = newest.last_seq,
            "audit chain links of expired rows do not follow each other; keeping them as evidence"
        );
        return Ok(0);
    }

    let sealed_at = Utc::now().trunc_subsecs(6);
    let span = ExpiredRun {
        seq: oldest.seq,
        last_seq: newest.last_seq,
        operation_type: PERMISSION_DENIED_OPERATION,
        audit_date: links
            .iter()
            .map(|link| link.audit_date)
            .max()
            .unwrap_or(newest.audit_date),
        prev_hash: &oldest.prev_hash,
        hash: &newest.hash,
        sealed_at,
    };
    let replacement = audit_chain_links::ActiveModel {
        seq: Set(span.seq),
        last_seq: Set(span.last_seq),
        kind: Set(KIND_EXPIRED.to_string()),
        version: Set(ENCODING_VERSION),
        audit_log_id: Set(None),
        user_id: Set(None),
        operation_type: Set(span.operation_type.to_string()),
        audit_date: Set(span.audit_date),
        content_hash: Set(None),
        prev_hash: Set(span.prev_hash.to_vec()),
        hash: Set(span.hash.to_vec()),
        seal: Set(key.seal_expired(&span)?.to_vec()),
        sealed_at: Set(sealed_at),
    };
    txn.execute(statement(
        "DELETE FROM audit_chain_links WHERE seq BETWEEN $1 AND $2",
        [span.seq.into(), newest.seq.into()],
    ))
    .await
    .map_err(ChainError::database("remove the links of an expired run"))?;
    audit_chain_links::Entity::insert(replacement)
        .exec_without_returning(txn)
        .await
        .map_err(ChainError::database("store the link of an expired run"))?;
    Ok(collapsed)
}
