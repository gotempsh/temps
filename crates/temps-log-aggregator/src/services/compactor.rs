// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Background compaction and garbage collection for log chunks (ADR-046
//! §8a.1, §8a.3).
//!
//! **Compaction.** The writer seals chunks for freshness (every few minutes),
//! which leaves idle containers with dozens of tiny objects per day. The
//! compactor merges one container's chunks for one completed UTC day into as
//! few objects as fit under [`MAX_COMPACTED_BYTES`], so the query planner's
//! fan-out stays proportional to containers, not to flush ticks. The swap is:
//! write the merged object (named after the manifest row this merge
//! creates, so no other pass ever shares it) → insert its manifest → index
//! it → retire the originals in one transaction, and only if every one of
//! them is still live. If a purge or retention tombstoned an original
//! meanwhile, the merged chunk is withdrawn instead, so compaction never
//! republishes deleted lines. If the retirement fails, the merged chunk is
//! withdrawn as well once the database confirms it did not commit; a failed
//! COMMIT is resolved by looking up its transaction's status, and while that
//! stays unknown the merged chunk is kept, since it may be the only live
//! copy. A pass that lost its compaction lock stops before retiring
//! anything. A crash, or an outcome left unknown, between inserting the
//! manifest and retiring the originals leaves both readable: a duplicate,
//! never a gap. The merged chunk's row records its originals until they are
//! retired, so the next pass over the container finishes that swap before it
//! selects anything to merge, instead of merging the duplicate lines a second
//! time. It first reads the merged chunk back whole, and withdraws it instead
//! if an original has gone or the merged object cannot serve its lines.
//!
//! **GC.** Nothing deletes an object while a reader might be mid-fetch.
//! Retention and compaction only *tombstone* manifests (`deleted_at`); this
//! service deletes the objects — and then the rows — once a tombstone is
//! older than [`GC_GRACE`].

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Datelike, TimeZone, Utc};
use tracing::{debug, error, info, warn};

use crate::chunk::cache::{CacheTier, ChunkCache};
use crate::chunk::format::{
    decode_block, decode_footer, decode_trailer, decode_v1, BlockFilter, ChunkEncoder,
    ChunkIdentity,
};
use crate::chunk::{DecodedLine, MAX_COMPACTED_BYTES};
use crate::error::LogAggregatorError;
use crate::index::{IndexOutcome, LineIndexSink, NoLineIndex};
use crate::storage::traits::{build_storage_key_v2, is_merged_chunk_key, MERGED_KEY_TAG};
use crate::storage::LogStorage;
use crate::store::manifest::{
    CompactionLease, Inserted, MergeState, MergeWithdrawal, Retirement, UnfinishedMerge,
};
use crate::store::manifest::{Manifest, ManifestRepo};
use crate::store::LogAccessScope;
use crate::types::{ChunkMeta, LogLevel, LogLine, LogStream};

/// A tombstoned manifest must be at least this old before its object is
/// deleted. Longer than any search budget by a wide margin.
pub const GC_GRACE: Duration = Duration::from_secs(60 * 60);

/// Attempts at tombstoning a merged chunk that could not be swapped in, and
/// the delay before the first retry (doubling after each).
const WITHDRAW_ATTEMPTS: u32 = 4;
const WITHDRAW_RETRY_DELAY: Duration = Duration::from_millis(200);

/// Containers with fewer live chunks than this in a day are left alone.
const MIN_CHUNKS_TO_COMPACT: u32 = 4;

/// Containers processed per compaction run.
const CONTAINERS_PER_RUN: u32 = 200;

/// Tombstones processed per GC run.
const GC_BATCH: u32 = 500;

/// Memory a decoded line occupies while a merge holds it: the line itself,
/// the [`LogLine`] it becomes (both exist while it is converted), its text,
/// its parsed fields and the per-line copies of the chunk's identity.
fn resident_bytes(line: &DecodedLine, identity: &ChunkIdentity) -> usize {
    std::mem::size_of::<DecodedLine>()
        + std::mem::size_of::<LogLine>()
        + line.message.len()
        + line.fields.as_ref().map_or(0, value_bytes)
        + identity.container_id.len()
        + identity.service.len()
        + identity.env.len()
        + identity.node_name.as_ref().map_or(0, String::len)
}

/// Size of a parsed JSON value, at least both its heap size and the length
/// the chunk encoder writes for it (`serde_json::to_vec`). Strings and keys
/// count at their escaped length, since a control character takes six bytes
/// once serialized; the per-value `Value` size covers the quotes, colons,
/// commas and any number's digits.
fn value_bytes(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    std::mem::size_of::<Value>()
        + match value {
            Value::Null | Value::Bool(_) | Value::Number(_) => 0,
            Value::String(s) => json_escaped_len(s),
            Value::Array(items) => items.iter().map(value_bytes).sum(),
            Value::Object(map) => map
                .iter()
                .map(|(key, item)| json_escaped_len(key) + value_bytes(item))
                .sum(),
        }
}

/// Length of `s` inside a serialized JSON string, without its quotes, as
/// `serde_json` escapes it.
fn json_escaped_len(s: &str) -> usize {
    s.bytes()
        .map(|byte| match byte {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
            0x00..=0x1f => 6,
            _ => 1,
        })
        .sum()
}

/// The identity a merged chunk is written under: its first source's labels.
fn identity_of(m: &Manifest) -> ChunkIdentity {
    ChunkIdentity {
        project_id: m.labels.project_id,
        external_service_id: m.labels.external_service_id,
        env: m.labels.env.clone(),
        service: m.labels.service.clone(),
        container_id: m.labels.container_id.clone(),
        deploy_id: m.labels.deploy_id,
        node_id: m.labels.node_id,
        node_name: m.labels.node_name.clone(),
    }
}

/// Whether reading a chunk failed in a way no retry can fix: its object is
/// not there, or its bytes do not decode. Reading a whole chunk
/// ([`read_all_lines`]) parses its footer and each line's fields as JSON, so
/// a [`LogAggregatorError::Serialization`] there comes from its bytes too.
/// Storage errors (a denied or failed request) are not: they may pass.
fn is_unservable(error: &LogAggregatorError) -> bool {
    matches!(
        error,
        LogAggregatorError::ChunkNotFound { .. }
            | LogAggregatorError::ChunkFormat { .. }
            | LogAggregatorError::DecompressionFailed { .. }
            | LogAggregatorError::Serialization(_)
    )
}

/// Consecutive chunks of one container being gathered into one merge, with
/// their decoded lines.
struct MergeGroup {
    identity: ChunkIdentity,
    sources: Vec<Manifest>,
    lines: Vec<DecodedLine>,
    resident: usize,
}

/// What a step that fails for a reason a retry may fix (an index or
/// database error, a lost compaction lock) does with a merged chunk whose
/// sources it did not retire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnFailure {
    /// A merge this pass just wrote: its sources are untouched and hold
    /// every one of its lines, so it is withdrawn, and merged again later.
    Withdraw,
    /// An unfinished merge a stopped pass left. Reconciliation keeps a
    /// source whose object is lost live for as long as this merged chunk
    /// holds its lines, so withdrawing it on a passing error would leave
    /// those lines in no live chunk, and GC would delete the last copy. It
    /// stays unfinished, and a later pass tries again.
    KeepUnfinished,
}

#[derive(Debug, Default, Clone)]
pub struct CompactionReport {
    pub containers: u64,
    pub chunks_in: u64,
    pub chunks_out: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub failed: u64,
}

impl CompactionReport {
    /// Add one merge's chunk and byte counts to a container's totals.
    fn add(&mut self, merged: &CompactionReport) {
        self.chunks_in += merged.chunks_in;
        self.chunks_out += merged.chunks_out;
        self.bytes_in += merged.bytes_in;
        self.bytes_out += merged.bytes_out;
    }
}

#[derive(Debug, Default, Clone)]
pub struct ReconcileReport {
    pub adopted: u64,
    /// Merged chunks' objects with no manifest left unadopted, since live
    /// chunks still lie within their span.
    pub unadopted_merges: u64,
    pub tombstoned: u64,
    pub failed: u64,
}

/// What [`CompactorService::adopt`] did with an object no manifest names.
enum Adoption {
    Adopted,
    /// A merged chunk's object, left unadopted while live chunks lie within
    /// its span.
    Deferred(UnadoptedMerge),
}

/// `t` as a manifest row stores it: event times are kept to the nanosecond
/// in a chunk's footer, and to the microsecond (truncated) in `log_chunks`.
fn at_manifest_precision(t: DateTime<Utc>) -> DateTime<Utc> {
    chrono::DurationRound::duration_trunc(t, chrono::Duration::microseconds(1)).unwrap_or(t)
}

/// A merged chunk's object reconciliation left unadopted: its container and
/// the span of its lines, read from its own footer, at manifest precision
/// ([`at_manifest_precision`]), so it compares with its sources' rows.
struct UnadoptedMerge {
    container_id: String,
    started_at: DateTime<Utc>,
    ended_at: DateTime<Utc>,
}

impl UnadoptedMerge {
    /// Whether every line `m` can hold lies in this merged chunk's span. A
    /// merge reads its sources from the store it writes to, so this object
    /// is proof that the store is the one that held such a chunk.
    fn covers(&self, m: &Manifest) -> bool {
        self.container_id == m.labels.container_id
            && self.started_at <= m.labels.started_at
            && m.labels.ended_at <= self.ended_at
    }
}

#[derive(Debug, Default, Clone)]
pub struct GcReport {
    pub objects_deleted: u64,
    pub rows_deleted: u64,
    pub failed: u64,
}

pub struct CompactorService {
    manifests: Arc<ManifestRepo>,
    storage: Arc<dyn LogStorage>,
    cache: Option<ChunkCache>,
    /// ADR-047: rows of chunks this service retires are forgotten in the
    /// line index; merged chunks are indexed by the reindexer (they are
    /// inserted with `indexed_at IS NULL`).
    line_index: Arc<dyn LineIndexSink>,
    /// Most decoded-line memory one merge may hold ([`MAX_COMPACTED_BYTES`]).
    max_merge_bytes: usize,
}

/// Read every line of a chunk from `storage`, oldest first, bypassing the
/// cache (whole-object readers: compaction, reindexing).
pub(crate) async fn read_all_lines(
    storage: &dyn LogStorage,
    m: &Manifest,
) -> Result<Vec<DecodedLine>, LogAggregatorError> {
    if m.format_version < 2 {
        let raw = storage.read_chunk(&m.storage_key).await?;
        return decode_v1(&raw);
    }
    let (Some(off), Some(len)) = (m.footer_offset, m.footer_len) else {
        return Err(LogAggregatorError::ChunkFormat {
            reason: format!("manifest {} has no footer location", m.id),
        });
    };
    let footer_bytes = storage
        .read_chunk_range(&m.storage_key, off, Some(off + u64::from(len)))
        .await?;
    let trailer = decode_trailer(&footer_bytes)?;
    let footer = decode_footer(&footer_bytes, &trailer)?;
    // The body is contiguous: one read for all blocks.
    let body = storage
        .read_chunk_range(&m.storage_key, 0, Some(off))
        .await?;
    let mut out = Vec::with_capacity(m.line_count as usize);
    let unfiltered = BlockFilter::default();
    for meta in &footer.blocks {
        let s = meta.offset as usize;
        let e = s + meta.len as usize;
        let slice = body
            .get(s..e)
            .ok_or_else(|| LogAggregatorError::ChunkFormat {
                reason: format!("block range {s}..{e} outside body of {}", m.storage_key),
            })?;
        out.extend(decode_block(slice, meta, &unfiltered)?);
    }
    Ok(out)
}

/// Rebuild a [`LogLine`] from a decoded line plus its chunk's labels.
pub(crate) fn decoded_to_log_line(labels: &crate::chunk::ChunkLabels, l: DecodedLine) -> LogLine {
    LogLine {
        ts: l.ts,
        stream: l.stream,
        level: l.level,
        msg: l.message,
        fields: l.fields,
        container_id: labels.container_id.clone(),
        service: labels.service.clone(),
        env: labels.env.clone(),
        project_id: labels.project_id,
        external_service_id: labels.external_service_id,
        deploy_id: labels.deploy_id,
        node_id: labels.node_id,
        node_name: labels.node_name.clone(),
    }
}

impl CompactorService {
    pub fn new(
        manifests: Arc<ManifestRepo>,
        storage: Arc<dyn LogStorage>,
        cache: Option<ChunkCache>,
    ) -> Self {
        Self {
            manifests,
            storage,
            cache,
            line_index: Arc::new(NoLineIndex::default()),
            max_merge_bytes: MAX_COMPACTED_BYTES,
        }
    }

    /// A smaller merge cap, so tests can split groups with a few lines.
    #[cfg(test)]
    fn with_max_merge_bytes(mut self, bytes: usize) -> Self {
        self.max_merge_bytes = bytes;
        self
    }

    pub fn with_line_index(mut self, line_index: Arc<dyn LineIndexSink>) -> Self {
        self.line_index = line_index;
        self
    }

    /// Take back a merged chunk whose swap did not finish: tombstone its
    /// row, so readers stop seeing it and GC removes the object after the
    /// grace period, and forget its index rows. The tombstone and the
    /// forget's queue entry commit together ([`ManifestRepo::withdraw_merge`]),
    /// so a stop before the forget runs leaves it to `ForgetSweeper`. A
    /// merged chunk another pass already swapped in is left alone: its
    /// sources are gone and it holds their lines. The withdrawal is retried
    /// a few times; if it still fails, the error is logged and returned so
    /// the pass counts the container as failed. An already tombstoned row (a
    /// purge got there first) still has its index rows forgotten.
    async fn withdraw_replacement(
        &self,
        id: uuid::Uuid,
        seq: i64,
        storage_key: &str,
    ) -> Result<MergeWithdrawal, LogAggregatorError> {
        let retry = temps_core::retry::RetryConfig::new(WITHDRAW_ATTEMPTS)
            .with_base_delay(WITHDRAW_RETRY_DELAY)
            .with_max_delay(WITHDRAW_RETRY_DELAY * 4);
        let withdrawal = match retry.retry(|| self.manifests.withdraw_merge(id)).await {
            Ok(withdrawal) => withdrawal,
            Err(e) => {
                error!(seq, storage_key, error = %e, "could not withdraw a merged log chunk; it stays live next to its sources");
                return Err(e);
            }
        };
        match withdrawal {
            MergeWithdrawal::Withdrawn(_) => self.forget_queued(&[seq], "withdrawn").await,
            MergeWithdrawal::Finished => info!(
                seq,
                storage_key, "another pass swapped this merged log chunk in; keeping it"
            ),
            // GC removed the row; its index rows may still be there, from
            // a write that landed after an earlier forget.
            MergeWithdrawal::Missing => self.forget_in_index(&[seq], "withdrawn").await,
        }
        Ok(withdrawal)
    }

    /// Finish, or take back, every merge of `container_id` that a pass left
    /// unfinished (a restart, or a lost compaction lock, between inserting
    /// the merged chunk and retiring its sources). Both stay live until
    /// then; a merge over them would write each of those lines twice. A
    /// merge whose sources are all live is swapped in once its chunk reads
    /// back whole, indexing it first if the stopped pass did not; one with a
    /// source gone (a purge, retention, or a later merge retired it) is
    /// withdrawn, since it holds lines that were deleted or are already live
    /// elsewhere, and so is one whose chunk cannot be decoded, or is gone
    /// from a store that holds its sources, since they are the only
    /// readable copy. Any other failure stops
    /// the container's pass, so nothing is merged over a duplicate.
    async fn settle_unfinished_merges(
        &self,
        container_id: &str,
        lease: &mut CompactionLease,
    ) -> Result<CompactionReport, LogAggregatorError> {
        let mut report = CompactionReport::default();
        for merge in self.manifests.unfinished_merges(container_id).await? {
            report.add(&self.settle_unfinished_merge(merge, lease).await?);
        }
        Ok(report)
    }

    async fn settle_unfinished_merge(
        &self,
        merge: UnfinishedMerge,
        lease: &mut CompactionLease,
    ) -> Result<CompactionReport, LogAggregatorError> {
        let UnfinishedMerge {
            manifest: m,
            mut sources,
            indexed,
        } = merge;
        sources.sort_unstable();
        sources.dedup();
        let live = self.manifests.live_among(&sources).await?;
        if live.len() != sources.len() {
            warn!(
                container_id = m.labels.container_id,
                seq = m.seq,
                storage_key = m.storage_key,
                sources = sources.len(),
                live = live.len(),
                "an unfinished merge lost a source; withdrawing the merged chunk"
            );
            self.withdraw_replacement(m.id, m.seq, &m.storage_key)
                .await?;
            return Ok(CompactionReport::default());
        }
        // Once the sources are retired the merged chunk is the only copy of
        // their lines, and GC deletes theirs: read it back whole first, as
        // the merge read its sources, whether or not the index has its rows
        // (an index mark says nothing about the object).
        let source_keys: Vec<&str> = live.iter().map(|(_, _, key)| key.as_str()).collect();
        let Some(decoded) = self.read_back_replacement(&m, &source_keys).await? else {
            self.withdraw_replacement(m.id, m.seq, &m.storage_key)
                .await?;
            return Ok(CompactionReport::default());
        };
        info!(
            container_id = m.labels.container_id,
            seq = m.seq,
            storage_key = m.storage_key,
            sources = sources.len(),
            "finishing a merge a stopped compaction pass left unfinished"
        );
        if indexed {
            drop(decoded);
        } else {
            let lines: Vec<LogLine> = decoded
                .into_iter()
                .map(|l| decoded_to_log_line(&m.labels, l))
                .collect();
            if !self
                .index_replacement(
                    m.id,
                    m.seq,
                    &m.storage_key,
                    &m.labels,
                    lines,
                    OnFailure::KeepUnfinished,
                )
                .await?
            {
                return Ok(CompactionReport::default());
            }
        }
        let seqs: Vec<i64> = live.iter().map(|(_, seq, _)| *seq).collect();
        let retired = self
            .finish_swap(
                &m.labels.container_id,
                m.id,
                m.seq,
                &m.storage_key,
                &sources,
                &seqs,
                lease,
                OnFailure::KeepUnfinished,
            )
            .await?;
        Ok(if retired {
            CompactionReport {
                chunks_in: sources.len() as u64,
                chunks_out: 1,
                ..CompactionReport::default()
            }
        } else {
            CompactionReport::default()
        })
    }

    /// Read an unfinished merge's chunk back whole before its swap is
    /// finished. `None` when it can never serve its lines (its object
    /// cannot be decoded, holds a different number of lines than its row
    /// says, or is gone from a store that still holds one of its sources'
    /// objects, `source_keys`), so the merge is withdrawn and its healthy
    /// sources stay. A store that holds none of them answers "not found"
    /// for every key, as a missing bucket or a storage setting pointing
    /// elsewhere does: withdrawing on that word would let GC delete what
    /// may be the only copy of a lost source's lines once the setting is
    /// fixed. That, and any other read error, is returned: nothing is
    /// retired or withdrawn, and the next pass reads it again.
    async fn read_back_replacement(
        &self,
        m: &Manifest,
        source_keys: &[&str],
    ) -> Result<Option<Vec<DecodedLine>>, LogAggregatorError> {
        let error = match self.read_all(m).await {
            Ok(lines) if i64::try_from(lines.len()).ok() == Some(i64::from(m.line_count)) => {
                return Ok(Some(lines));
            }
            Ok(lines) => {
                warn!(
                    container_id = m.labels.container_id,
                    seq = m.seq,
                    storage_key = m.storage_key,
                    decoded = lines.len(),
                    expected = m.line_count,
                    "an unfinished merge's chunk holds a different number of lines than its \
                     manifest; withdrawing it and keeping its sources"
                );
                return Ok(None);
            }
            Err(e) => e,
        };
        let undecodable =
            is_unservable(&error) && !matches!(error, LogAggregatorError::ChunkNotFound { .. });
        // A range read of a missing object fails as an I/O or storage
        // error, not as `ChunkNotFound`, so a failure that is not a decode
        // error asks the store whether the object is still there.
        let missing = !undecodable
            && (matches!(error, LogAggregatorError::ChunkNotFound { .. })
                || matches!(self.storage.chunk_exists(&m.storage_key).await, Ok(false)));
        if undecodable || (missing && self.store_holds_any(source_keys).await) {
            warn!(
                container_id = m.labels.container_id,
                seq = m.seq,
                storage_key = m.storage_key,
                error = %error,
                "an unfinished merge's chunk cannot be read back; withdrawing it and keeping its \
                 sources"
            );
            return Ok(None);
        }
        if missing {
            error!(
                container_id = m.labels.container_id,
                seq = m.seq,
                storage_key = m.storage_key,
                sources = source_keys.len(),
                error = %error,
                "the log store holds neither an unfinished merge's chunk nor any of its sources; \
                 keeping them all, since the store may not be the one that held them. Check the \
                 log storage settings"
            );
            return Err(error);
        }
        warn!(
            container_id = m.labels.container_id,
            seq = m.seq,
            storage_key = m.storage_key,
            error = %error,
            "could not read back an unfinished merge's chunk; keeping it and its sources until a \
             later pass can"
        );
        Err(error)
    }

    /// Whether the store answers that it holds one of `keys`' objects.
    async fn store_holds_any(&self, keys: &[&str]) -> bool {
        for key in keys {
            if matches!(self.storage.chunk_exists(key).await, Ok(true)) {
                return true;
            }
        }
        false
    }

    /// Hand a merged chunk's lines to the line index before its sources may
    /// leave it, or every line of their window vanishes from facets,
    /// histograms and attribute search until the reindexer catches up.
    /// Returns whether the swap may go on. If the index rejects the rows,
    /// the merged chunk is withdrawn and the error returned, leaving the
    /// sources, and their index rows, as they were. It is withdrawn, not
    /// deleted: an error does not prove the index holds none of its rows (a
    /// write that committed and lost its reply, or the reindexer indexing it
    /// first), so its forget is queued in the same transaction as its
    /// tombstone, and GC removes the row and the object after the grace
    /// period. Its key is its own, so the tombstone stands in no later
    /// merge's way. With [`OnFailure::KeepUnfinished`] (an unfinished merge
    /// being finished) nothing is withdrawn: the error is returned and the
    /// merge stays unfinished for a later pass.
    async fn index_replacement(
        &self,
        id: uuid::Uuid,
        seq: i64,
        storage_key: &str,
        labels: &crate::chunk::ChunkLabels,
        lines: Vec<LogLine>,
        on_failure: OnFailure,
    ) -> Result<bool, LogAggregatorError> {
        let segments = [Arc::new(lines)];
        match self.line_index.index_chunk(seq, labels, &segments).await {
            Ok(IndexOutcome::Indexed) => {
                if let Err(e) = self.manifests.mark_indexed(seq).await {
                    // The sources are untouched; without this the merged
                    // chunk and its sources would both stay live.
                    self.settle_unretired(
                        Retirement::NotApplied(e),
                        id,
                        seq,
                        storage_key,
                        on_failure,
                    )
                    .await?;
                    return Ok(false);
                }
                Ok(true)
            }
            Ok(IndexOutcome::Skipped) => Ok(true),
            // A purge tombstoned the merged chunk before it was indexed. It
            // covers the sources' window, so retiring them is refused and
            // the merged chunk is settled as withdrawn.
            Ok(IndexOutcome::Withdrawn) => Ok(true),
            Err(e) if on_failure == OnFailure::KeepUnfinished => {
                warn!(seq, storage_key, error = %e, "line index rejected an unfinished merge's chunk; keeping it and its sources until a later pass");
                Err(e)
            }
            Err(e) => {
                warn!(seq, storage_key, error = %e, "line index rejected compacted chunk; keeping sources");
                // A failed withdrawal is logged there; the index error is
                // the one reported.
                let _ = self.withdraw_replacement(id, seq, storage_key).await;
                Err(e)
            }
        }
    }

    /// Retire `sources` in favour of the merged chunk `id`, unless the
    /// compaction lock was lost or a source is no longer live, in which case
    /// the merged chunk is taken back instead (on a lost lock or a retirement
    /// that did not commit, only with [`OnFailure::Withdraw`]). Returns
    /// whether the sources were retired.
    #[allow(
        clippy::too_many_arguments,
        reason = "the merged chunk's id, seq and key and its sources' ids and seqs are all used"
    )]
    async fn finish_swap(
        &self,
        container_id: &str,
        id: uuid::Uuid,
        seq: i64,
        storage_key: &str,
        sources: &[uuid::Uuid],
        source_seqs: &[i64],
        lease: &mut CompactionLease,
        on_failure: OnFailure,
    ) -> Result<bool, LogAggregatorError> {
        // A pass that lost its lock may overlap another one over the same
        // sources by now: stop before retiring anything, and take back the
        // merged chunk, unless the other pass has already swapped it in. An
        // unfinished merge being finished is left to the pass that holds the
        // lock now.
        if !lease.still_held().await {
            warn!(
                container_id,
                seq, storage_key, "compaction lock lost before retiring the sources; keeping them"
            );
            let outcome = match on_failure {
                OnFailure::Withdraw => self.lock_lost_outcome(id, seq, storage_key).await,
                OnFailure::KeepUnfinished => {
                    "the sources stay, and so does the merged chunk, its swap unfinished, for \
                     the pass that holds the lock now"
                }
            };
            return Err(LogAggregatorError::CompactionLockLost {
                container_id: container_id.to_string(),
                seq,
                outcome,
            });
        }
        // Retire the sources in one transaction, and only if every one of
        // them is still live. A purge or retention that tombstoned a source
        // while this merge ran means the replacement holds lines that were
        // deleted: withdraw it rather than publish them again.
        let retirement = self.manifests.retire_if_all_live(Some(id), sources).await;
        if !matches!(retirement, Retirement::Retired) {
            self.settle_unretired(retirement, id, seq, storage_key, on_failure)
                .await?;
            return Ok(false);
        }
        self.forget_in_index(source_seqs, "compacted").await;
        Ok(true)
    }

    /// What became of a merge whose pass lost its compaction lock, once it
    /// tried to take the merged chunk back. A withdrawal that reports an
    /// error may still have committed (its reply lost), so the row is read
    /// again before the error says the merged chunk is still live.
    async fn lock_lost_outcome(&self, id: uuid::Uuid, seq: i64, storage_key: &str) -> &'static str {
        match self.withdraw_replacement(id, seq, storage_key).await {
            Ok(MergeWithdrawal::Withdrawn(_) | MergeWithdrawal::Missing) => {
                "the sources stay and the merged chunk was withdrawn"
            }
            Ok(MergeWithdrawal::Finished) => {
                "another pass had already retired the sources in favour of the merged chunk"
            }
            Err(_) => match self.manifests.merge_state(id).await {
                Ok(None | Some(MergeState { live: false, .. })) => {
                    "the sources stay and the merged chunk is no longer live, though withdrawing \
                     it reported an error"
                }
                Ok(Some(MergeState {
                    live: true,
                    unfinished: true,
                })) => {
                    "the sources stay, and so does the merged chunk until a later pass finishes \
                     or withdraws it: withdrawing it failed"
                }
                Ok(Some(MergeState {
                    live: true,
                    unfinished: false,
                })) => "another pass had already retired the sources in favour of the merged chunk",
                Err(_) => {
                    "the sources stay; withdrawing the merged chunk failed, and whether it is \
                     still live could not be read"
                }
            },
        }
    }

    /// Finish a merge whose sources were not retired. The replacement is
    /// the row this pass created, under a key named after that row, so no
    /// other pass can have retired its sources in favour of it: not a pass
    /// of an older release that takes no compaction lock, and not one whose
    /// lock connection was lost. It is withdrawn whenever the sources are
    /// known to be untouched by this pass, whether a source had already gone
    /// (a purge, retention or another pass's retirement got there first:
    /// the replacement holds deleted lines, or duplicates that pass's
    /// merged chunk) or the transaction did not commit (the replacement is
    /// a duplicate, or holds lines a purge removed meanwhile). Withdrawing
    /// also forgets its index rows, even when a purge already tombstoned it.
    /// When the commit's outcome is unknown the replacement stays: if the
    /// sources were retired it is the only live copy of their lines. A
    /// transaction that did not commit leaves an unfinished merge being
    /// finished ([`OnFailure::KeepUnfinished`]) as it was, for a later pass.
    async fn settle_unretired(
        &self,
        retirement: Retirement,
        id: uuid::Uuid,
        seq: i64,
        storage_key: &str,
        on_failure: OnFailure,
    ) -> Result<CompactionReport, LogAggregatorError> {
        match retirement {
            Retirement::Retired => Ok(CompactionReport::default()),
            Retirement::Refused => {
                warn!(
                    seq,
                    storage_key,
                    "a source chunk was deleted while it was being merged; withdrawing the merged chunk"
                );
                self.withdraw_replacement(id, seq, storage_key).await?;
                Ok(CompactionReport::default())
            }
            Retirement::NotApplied(e) if on_failure == OnFailure::KeepUnfinished => {
                warn!(
                    seq,
                    storage_key,
                    error = %e,
                    "could not retire an unfinished merge's sources; keeping it unfinished until a later pass"
                );
                Err(e)
            }
            Retirement::NotApplied(e) => {
                // A failed withdrawal is logged there; the error that stopped
                // the swap is the one reported.
                let _ = self.withdraw_replacement(id, seq, storage_key).await;
                Err(e)
            }
            Retirement::InDoubt(e) => {
                error!(
                    seq,
                    storage_key,
                    error = %e,
                    "could not tell whether a merged log chunk's sources were retired; keeping the merged chunk"
                );
                // A purge may have tombstoned the merged chunk after its own
                // forget ran and before this pass indexed it; a tombstoned
                // chunk's index rows must go either way.
                if let Ok(None) = self.manifests.by_seq(&LogAccessScope::All, seq).await {
                    self.forget_in_index(&[seq], "withdrawn").await;
                }
                Err(e)
            }
        }
    }

    /// Forget retired chunks in the line index. Never fatal to compaction —
    /// but never just logged and dropped either: `seqs` is durably enqueued
    /// in `log_line_forget_backlog` *before* the immediate attempt, so a
    /// failure (or a crash between the two) leaves `ForgetSweeper` something
    /// to retry until the index actually confirms the rows are gone (ADR-047
    /// §8a; see the "Backend Switch Skips Reindexing" / "Failed Tombstones
    /// Preserve Deleted Rows" review findings this replaced).
    async fn forget_in_index(&self, seqs: &[i64], why: &str) {
        if seqs.is_empty() {
            return;
        }
        if let Err(e) = self.manifests.enqueue_forget(seqs).await {
            warn!(chunks = seqs.len(), why, error = %e, "could not durably queue chunks for line index forget");
        }
        self.forget_queued(seqs, why).await;
    }

    /// The immediate attempt at forgetting `seqs`, already queued in
    /// `log_line_forget_backlog`: resolves the queue entries when the index
    /// confirms, records the failure for `ForgetSweeper` otherwise.
    async fn forget_queued(&self, seqs: &[i64], why: &str) {
        if seqs.is_empty() {
            return;
        }
        let attempted_from = self.manifests.forget_clock().await;
        match self.line_index.forget_chunks(seqs).await {
            Ok(()) => {
                let resolved = match attempted_from {
                    Ok(at) => self.manifests.resolve_forgets(seqs, at).await,
                    Err(e) => Err(e),
                };
                if let Err(e) = resolved {
                    warn!(chunks = seqs.len(), why, error = %e, "line index forget succeeded but the backlog entry could not be cleared");
                }
            }
            Err(e) => {
                warn!(chunks = seqs.len(), why, error = %e, "line index forget failed; queued for the forget sweeper to retry");
                if let Err(record_err) = self
                    .manifests
                    .record_forget_failure(seqs, &e.to_string())
                    .await
                {
                    warn!(chunks = seqs.len(), why, error = %record_err, "could not record the failed forget attempt");
                }
            }
        }
    }

    /// The most recent *completed* UTC day: `[00:00 yesterday, 00:00 today)`.
    fn previous_day(now: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
        let today = Utc
            .with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0)
            .single()
            .unwrap_or(now);
        (today - chrono::Duration::days(1), today)
    }

    /// Compact every fragmented container for the previous UTC day.
    pub async fn run_once(&self) -> CompactionReport {
        let (start, end) = Self::previous_day(Utc::now());
        self.compact_window(start, end).await
    }

    /// Compact every fragmented container whose chunks end inside `[start, end)`.
    pub async fn compact_window(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> CompactionReport {
        let mut report = CompactionReport::default();
        let containers = match self
            .manifests
            .fragmented_containers(start, end, MIN_CHUNKS_TO_COMPACT, CONTAINERS_PER_RUN)
            .await
        {
            Ok(c) => c,
            Err(e) => {
                error!(error = %e, "compactor: could not list fragmented containers");
                report.failed += 1;
                return report;
            }
        };
        for container_id in containers {
            // One pass per container at a time, across processes too (two
            // servers on one database during a replacement).
            let mut lease = match self.manifests.try_lock_compaction(&container_id).await {
                Ok(Some(lease)) => lease,
                Ok(None) => {
                    info!(
                        container_id,
                        "compactor: another process is compacting this container; skipped"
                    );
                    continue;
                }
                Err(e) => {
                    warn!(container_id, error = %e, "compactor: could not lock container for compaction");
                    report.failed += 1;
                    continue;
                }
            };
            let compacted = self
                .compact_container(&container_id, start, end, &mut lease)
                .await;
            lease.release().await;
            match compacted {
                Ok(r) => {
                    report.containers += 1;
                    report.chunks_in += r.chunks_in;
                    report.chunks_out += r.chunks_out;
                    report.bytes_in += r.bytes_in;
                    report.bytes_out += r.bytes_out;
                }
                Err(e) => {
                    warn!(container_id, error = %e, "compactor: container skipped");
                    report.failed += 1;
                }
            }
        }
        if report.chunks_in > 0 {
            info!(
                containers = report.containers,
                chunks_in = report.chunks_in,
                chunks_out = report.chunks_out,
                bytes_in = report.bytes_in,
                bytes_out = report.bytes_out,
                failed = report.failed,
                "log chunk compaction completed"
            );
        }
        report
    }

    async fn compact_container(
        &self,
        container_id: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        lease: &mut CompactionLease,
    ) -> Result<CompactionReport, LogAggregatorError> {
        // Settle what a stopped pass left first, so no merged chunk is
        // merged again together with its own sources.
        let mut report = self.settle_unfinished_merges(container_id, lease).await?;
        let chunks = self
            .manifests
            .for_container_window(container_id, start, end)
            .await?;
        if (chunks.len() as u32) < MIN_CHUNKS_TO_COMPACT {
            return Ok(report);
        }

        // Group consecutive chunks by the memory their decoded lines take,
        // measured as each chunk is read, and merge a group as soon as the
        // next chunk would take it over the cap. Only one group's lines (and
        // the chunk being read) are ever held.
        let mut group: Option<MergeGroup> = None;
        for m in chunks {
            let lines = self.read_all(&m).await?;
            let identity = identity_of(&m);
            let resident: usize = lines.iter().map(|l| resident_bytes(l, &identity)).sum();
            if let Some(g) = group.take_if(|g| g.resident + resident > self.max_merge_bytes) {
                report.add(&self.merge_group_under(g, lease).await?);
            }
            let g = group.get_or_insert_with(|| MergeGroup {
                identity,
                sources: Vec::new(),
                lines: Vec::new(),
                resident: 0,
            });
            g.resident += resident;
            g.lines.extend(lines);
            g.sources.push(m);
        }
        if let Some(g) = group {
            report.add(&self.merge_group_under(g, lease).await?);
        }
        Ok(report)
    }

    /// Read every line of a chunk, oldest first.
    async fn read_all(&self, m: &Manifest) -> Result<Vec<DecodedLine>, LogAggregatorError> {
        read_all_lines(self.storage.as_ref(), m).await
    }

    /// [`Self::merge_group_under`] without a compaction lock, for tests that
    /// drive one merge directly.
    #[cfg(test)]
    async fn merge_group(&self, group: MergeGroup) -> Result<CompactionReport, LogAggregatorError> {
        let mut lease = CompactionLease::unlocked(&group.identity.container_id);
        self.merge_group_under(group, &mut lease).await
    }

    /// Merge one group into a single chunk, under `lease`. A group of one
    /// chunk is left as it is: there is nothing to merge it with.
    async fn merge_group_under(
        &self,
        group: MergeGroup,
        lease: &mut CompactionLease,
    ) -> Result<CompactionReport, LogAggregatorError> {
        let MergeGroup {
            identity,
            sources: run,
            mut lines,
            ..
        } = group;
        if run.len() < 2 || lines.is_empty() {
            return Ok(CompactionReport::default());
        }
        let bytes_in: u64 = run.iter().map(|m| u64::from(m.compressed_size_bytes)).sum();
        // Chunks of one container are already ordered; a stable sort only
        // repairs boundary overlap from out-of-order event times.
        lines.sort_by_key(|l| l.ts);

        let log_lines: Vec<LogLine> = lines
            .into_iter()
            .map(|l| LogLine {
                ts: l.ts,
                stream: l.stream,
                level: l.level,
                msg: l.message,
                fields: l.fields,
                container_id: identity.container_id.clone(),
                service: identity.service.clone(),
                env: identity.env.clone(),
                project_id: identity.project_id,
                external_service_id: identity.external_service_id,
                deploy_id: identity.deploy_id,
                node_id: identity.node_id,
                node_name: identity.node_name.clone(),
            })
            .collect();
        let mut encoder = ChunkEncoder::new(identity.clone());
        for l in &log_lines {
            encoder.push(l)?;
        }
        let encoded = encoder.finish(true)?;
        let labels = &encoded.footer.labels;

        // Name the merged object after the manifest row this merge creates,
        // so it belongs to this pass alone. Merged chunks used to be named by
        // a hash of their content, and two passes over the same sources (a
        // server of an older release next to this one, which takes no
        // compaction lock, or a pass whose lock connection was lost) then
        // shared one row: one retired the sources in favour of it, and the
        // other, refused, withdrew it, leaving no live copy of the lines. A
        // unique key also means a merge never lands on a tombstoned row that
        // GC is deleting, or on one of its own sources.
        let id = uuid::Uuid::new_v4();
        let storage_key = build_storage_key_v2(
            identity.project_id,
            identity.external_service_id,
            &identity.env,
            &identity.service,
            labels.started_at,
            &identity.container_id,
            Some(&format!("{MERGED_KEY_TAG}-{}", id.simple())),
        );
        let size = self
            .storage
            .write_chunk(&storage_key, &encoded.bytes)
            .await?;

        let trailer = &encoded.trailer;
        let meta = ChunkMeta {
            id,
            project_id: identity.project_id,
            external_service_id: identity.external_service_id,
            env: identity.env.clone(),
            service: identity.service.clone(),
            container_id: identity.container_id.clone(),
            deploy_id: identity.deploy_id,
            node_id: identity.node_id,
            node_name: identity.node_name.clone(),
            started_at: labels.started_at,
            ended_at: labels.ended_at,
            storage_key: storage_key.clone(),
            line_count: labels.line_count as i32,
            compressed_size_bytes: size as i32,
            has_errors: labels.level_mask
                & (crate::chunk::level_bit(LogLevel::Warn)
                    | crate::chunk::level_bit(LogLevel::Error))
                != 0,
            line_offsets: vec![],
            format_version: crate::chunk::FORMAT_VERSION,
            level_mask: labels.level_mask,
            level_counts: labels.level_counts.to_vec(),
            footer_offset: Some(trailer.footer_offset()),
            footer_len: Some(trailer.footer_len() as u32),
            bloom_len: trailer.bloom_len,
        };
        // The key is new, so the insert creates the row. A row already under
        // it is not this pass's: nothing is retired or withdrawn for it. The
        // row records the sources until they are retired, so a pass that
        // stops before then leaves the next one a swap to finish rather than
        // a duplicate to merge again.
        let ids: Vec<uuid::Uuid> = run.iter().map(|m| m.id).collect();
        let seq = match self.manifests.insert_merged(&meta, &ids).await? {
            Inserted::Created(seq) => seq,
            Inserted::Existing { seq, live, .. } => {
                warn!(
                    container_id = identity.container_id,
                    seq,
                    live,
                    storage_key,
                    "compacted chunk's new key already has a manifest; keeping sources"
                );
                return Ok(CompactionReport::default());
            }
        };

        if !self
            .index_replacement(
                id,
                seq,
                &storage_key,
                labels,
                log_lines,
                OnFailure::Withdraw,
            )
            .await?
        {
            return Ok(CompactionReport::default());
        }

        if let Some(cache) = &self.cache {
            let off = trailer.footer_offset();
            let len = trailer.footer_len();
            let footer = encoded.bytes[off as usize..(off + len) as usize].to_vec();
            let tier = if trailer.bloom_len > 16 * 1024 {
                CacheTier::Bloom
            } else {
                CacheTier::Index
            };
            cache
                .put(
                    &storage_key,
                    off,
                    off + len,
                    bytes::Bytes::from(footer),
                    tier,
                )
                .await;
        }

        let seqs: Vec<i64> = run.iter().map(|m| m.seq).collect();
        if !self
            .finish_swap(
                &identity.container_id,
                id,
                seq,
                &storage_key,
                &ids,
                &seqs,
                lease,
                OnFailure::Withdraw,
            )
            .await?
        {
            return Ok(CompactionReport::default());
        }
        debug!(
            container_id = identity.container_id,
            merged = run.len(),
            lines = labels.line_count,
            storage_key,
            "compacted log chunks"
        );
        Ok(CompactionReport {
            containers: 0,
            chunks_in: run.len() as u64,
            chunks_out: 1,
            bytes_in,
            bytes_out: size,
            failed: 0,
        })
    }

    /// Reconcile manifests with the bucket, in both directions (ADR-046
    /// §8a.3). Objects without a manifest — a crash between PUT and commit,
    /// or a restored/older Postgres — are re-adopted from their own footer
    /// (the file is self-describing). A merged chunk's object is adopted
    /// only once no live chunk of its container lies within its time span
    /// ([`Self::adopt`]). Live manifests whose object no longer
    /// exists are tombstoned so searches skip them instead of failing, but
    /// only when the store's listing worked and holds an older live chunk,
    /// or a merged chunk's unadopted object that covers it.
    pub async fn reconcile_once(&self) -> ReconcileReport {
        let mut report = ReconcileReport::default();
        let mut unadopted: Vec<UnadoptedMerge> = Vec::new();

        // Pass 1: bucket → manifests.
        let listed = match self.storage.list_chunks("logs/").await {
            Ok(keys) => {
                // v1 objects have no footer to adopt from and are skipped by
                // their `.ndjson.zst` suffix; anything else ending in `.zst`
                // is a v2 candidate (the trailer magic is checked on adopt).
                let suffix = format!(".{}", crate::chunk::V2_EXTENSION);
                let v2: Vec<String> = keys
                    .iter()
                    .filter(|k| k.ends_with(&suffix) && !k.ends_with(crate::chunk::V1_SUFFIX))
                    .cloned()
                    .collect();
                let listed: std::collections::HashSet<String> = keys.into_iter().collect();
                // Every other object is adopted before any merged chunk's,
                // whatever order the store lists them in: a merged chunk
                // decides by the live chunks within its span, and a source
                // of it that has no row yet (a Postgres restored from before
                // the source was sealed, within GC's grace period after the
                // merge) must be live by then, or both would be adopted and
                // every line served twice. While any such object may still
                // become live (a lookup or a read that a retry may fix), no
                // merged chunk is adopted this run.
                let mut orphans = Vec::new();
                let mut others_settled = true;
                for batch in v2.chunks(500) {
                    match self.manifests.known_storage_keys(batch).await {
                        Ok(known) => orphans.extend(batch.iter().filter(|k| !known.contains(*k))),
                        Err(e) => {
                            error!(error = %e, "reconcile: manifest lookup failed");
                            report.failed += 1;
                            others_settled = false;
                        }
                    }
                }
                let (merges, others): (Vec<&String>, Vec<&String>) =
                    orphans.into_iter().partition(|k| is_merged_chunk_key(k));
                for key in others {
                    if let Err(e) = self.adopt_into(key, &mut report, &mut unadopted).await {
                        // One that can never be read never becomes live.
                        others_settled &= is_unservable(&e);
                    }
                }
                if others_settled {
                    for key in merges {
                        let _ = self.adopt_into(key, &mut report, &mut unadopted).await;
                    }
                } else if !merges.is_empty() {
                    warn!(
                        objects = merges.len(),
                        "reconcile: merged chunks with no manifest are left for the next run, \
                         since other objects with no manifest could not be adopted yet"
                    );
                    report.failed += 1;
                }
                Some(listed)
            }
            Err(e) => {
                error!(error = %e, "reconcile: bucket listing failed");
                report.failed += 1;
                None
            }
        };

        // Pass 2: manifests → bucket. A store answers "not found" for every
        // object it never held: a missing or misnamed bucket, or a storage
        // setting pointing somewhere else, which may already hold chunks
        // written since. Tombstoning on that word would hide every older
        // chunk and let GC delete the real objects once the setting is
        // fixed. So nothing is checked unless the listing worked, and a
        // chunk counts as missing only when the listing holds an older live
        // chunk, proof that this store is the one that held them. Pages
        // come oldest first, so that proof carries over to later pages. A
        // merged chunk's object left unadopted is that proof for the chunks
        // whose span it covers: a Postgres restored from before a merge,
        // whose sources' objects GC has deleted since, may hold no older
        // live chunk, and those sources would otherwise stay live, keeping
        // the merged chunk that holds their lines from being adopted.
        let mut vouched = false;
        let mut unvouched = 0u64;
        let mut after = 0i64;
        loop {
            let page = match self.manifests.live_after_seq(after, 500).await {
                Ok(p) => p,
                Err(e) => {
                    error!(error = %e, "reconcile: manifest page failed");
                    report.failed += 1;
                    break;
                }
            };
            if page.is_empty() {
                break;
            }
            let Some(listed) = &listed else {
                error!(
                    "reconcile: the log store could not be listed while chunks are live; \
                     tombstoning none of them. Check the log storage settings"
                );
                report.failed += 1;
                break;
            };
            let mut missing: BTreeMap<&str, Vec<(uuid::Uuid, i64)>> = BTreeMap::new();
            for m in &page {
                after = after.max(m.seq);
                if listed.contains(&m.storage_key) {
                    vouched = true;
                    continue;
                }
                if !vouched && !unadopted.iter().any(|merge| merge.covers(m)) {
                    unvouched += 1;
                    continue;
                }
                // Written since the listing, or really gone: ask.
                match self.storage.chunk_exists(&m.storage_key).await {
                    Ok(true) => {}
                    Ok(false) => missing
                        .entry(m.labels.container_id.as_str())
                        .or_default()
                        .push((m.id, m.seq)),
                    Err(e) => {
                        warn!(storage_key = m.storage_key, error = %e, "reconcile: exists check failed");
                        report.failed += 1;
                    }
                }
            }
            for (container_id, chunks) in missing {
                self.tombstone_missing(container_id, chunks, &mut report)
                    .await;
            }
        }
        if unvouched > 0 {
            error!(
                chunks = unvouched,
                "reconcile: live chunks are missing from the log store's listing, which holds \
                 no older live chunk; tombstoning none of them, since the store may not be the \
                 one that held them. Check the log storage settings"
            );
            report.failed += 1;
        }
        if report.unadopted_merges > 0 {
            warn!(
                objects = report.unadopted_merges,
                "reconcile: the log store holds merged chunks with no manifest whose lines live \
                 chunks still hold, from merges that stopped before recording them; left \
                 unadopted until those chunks are gone"
            );
        }
        if report.adopted > 0 || report.tombstoned > 0 || report.failed > 0 {
            info!(
                adopted = report.adopted,
                tombstoned = report.tombstoned,
                failed = report.failed,
                "log chunk reconcile completed"
            );
        }
        report
    }

    /// [`Self::adopt`] the object `key`, counting the outcome in `report` and
    /// recording a merged chunk left unadopted in `unadopted`. A failure is
    /// logged and counted, and returned.
    async fn adopt_into(
        &self,
        key: &str,
        report: &mut ReconcileReport,
        unadopted: &mut Vec<UnadoptedMerge>,
    ) -> Result<(), LogAggregatorError> {
        match self.adopt(key).await {
            Ok(Adoption::Adopted) => report.adopted += 1,
            Ok(Adoption::Deferred(merge)) => {
                report.unadopted_merges += 1;
                unadopted.push(merge);
            }
            Err(e) => {
                warn!(storage_key = key, error = %e, "reconcile: could not adopt object");
                report.failed += 1;
                return Err(e);
            }
        }
        Ok(())
    }

    /// Tombstone `chunks` of `container_id`, whose objects are missing, and
    /// forget their index rows. Under the container's compaction lock, taken
    /// from the compaction pass itself: a pass that read a source just
    /// before its object went missing may be about to record its merge, and
    /// the merged chunk then holds the only copy of that source's lines.
    /// While a pass holds the lock nothing is tombstoned; the next run checks
    /// again. A source of an unfinished merge whose object is gone still has
    /// its lines in the merged chunk: tombstoning it would make the next
    /// compaction pass withdraw that chunk as one that lost a source to a
    /// purge, deleting the only copy left. It stays live for that pass to
    /// finish the swap, which retires it.
    async fn tombstone_missing(
        &self,
        container_id: &str,
        chunks: Vec<(uuid::Uuid, i64)>,
        report: &mut ReconcileReport,
    ) {
        let lease = match self.manifests.try_lock_compaction(container_id).await {
            Ok(Some(lease)) => lease,
            Ok(None) => {
                info!(
                    container_id,
                    chunks = chunks.len(),
                    "reconcile: a compaction pass holds this container; its missing objects are \
                     checked again next run"
                );
                return;
            }
            Err(e) => {
                warn!(container_id, chunks = chunks.len(), error = %e, "reconcile: could not lock the container to tombstone its missing objects");
                report.failed += 1;
                return;
            }
        };
        let ids: Vec<uuid::Uuid> = chunks.iter().map(|(id, _)| *id).collect();
        let merging = match self.manifests.unfinished_merge_sources_among(&ids).await {
            Ok(merging) => merging,
            Err(e) => {
                error!(container_id, error = %e, "reconcile: could not tell missing objects from unfinished merges' sources; tombstoning none");
                report.failed += 1;
                lease.release().await;
                return;
            }
        };
        if !merging.is_empty() {
            info!(
                container_id,
                chunks = merging.len(),
                "reconcile: objects of unfinished merges' sources are missing; left for \
                 compaction to finish those merges"
            );
        }
        let (gone, gone_seqs): (Vec<uuid::Uuid>, Vec<i64>) = chunks
            .into_iter()
            .filter(|(id, _)| !merging.contains(id))
            .unzip();
        if !gone.is_empty() {
            match self.manifests.mark_deleted(&gone).await {
                Ok(n) => {
                    report.tombstoned += n;
                    self.forget_in_index(&gone_seqs, "object missing").await;
                }
                Err(e) => {
                    error!(container_id, error = %e, "reconcile: tombstoning missing objects failed");
                    report.failed += 1;
                }
            }
        }
        lease.release().await;
    }

    /// Insert a manifest for an object from its footer alone, and say
    /// whether it did. A merged chunk's object with no row is left alone
    /// while a live chunk of its container lies within its time span: a
    /// merge that stopped before its row committed (or is committing it
    /// right now) never retired its sources, which hold every one of its
    /// lines, and adopted, it would serve each line twice, and the next
    /// compaction would store them twice. Its row alone records those
    /// sources, so the span is the test: a merged chunk spans its sources'
    /// lines, so each source lies within it. A live chunk that only overlaps
    /// it cannot be one of them: with late events two merges over different
    /// sources overlap, and once one of them is adopted after a restore the
    /// other must be too. Once no live chunk lies within it (a Postgres
    /// restored from before the merge, whose sources' objects GC has deleted
    /// since), it is the only copy and is adopted. It is never deleted here.
    async fn adopt(&self, key: &str) -> Result<Adoption, LogAggregatorError> {
        // Adoption is rare, so reading the whole object is fine.
        let bytes = self.storage.read_chunk(key).await?;
        let total = bytes.len();
        if total < crate::chunk::TRAILER_LEN {
            return Err(LogAggregatorError::ChunkFormat {
                reason: format!("{key}: shorter than a trailer"),
            });
        }
        let trailer = decode_trailer(&bytes[total - crate::chunk::TRAILER_LEN..])?;
        let off = trailer.footer_offset() as usize;
        let len = trailer.footer_len() as usize;
        let footer_bytes =
            bytes
                .get(off..off + len)
                .ok_or_else(|| LogAggregatorError::ChunkFormat {
                    reason: format!("{key}: footer range outside object"),
                })?;
        let footer = decode_footer(footer_bytes, &trailer)?;
        let l = &footer.labels;
        let meta = ChunkMeta {
            id: uuid::Uuid::new_v4(),
            project_id: l.project_id,
            external_service_id: l.external_service_id,
            env: l.env.clone(),
            service: l.service.clone(),
            container_id: l.container_id.clone(),
            deploy_id: l.deploy_id,
            node_id: l.node_id,
            node_name: l.node_name.clone(),
            started_at: l.started_at,
            ended_at: l.ended_at,
            storage_key: key.to_string(),
            line_count: l.line_count as i32,
            compressed_size_bytes: total as i32,
            has_errors: l.level_mask
                & (crate::chunk::level_bit(LogLevel::Warn)
                    | crate::chunk::level_bit(LogLevel::Error))
                != 0,
            line_offsets: vec![],
            format_version: trailer.version,
            level_mask: l.level_mask,
            level_counts: l.level_counts.to_vec(),
            footer_offset: Some(trailer.footer_offset()),
            footer_len: Some(trailer.footer_len() as u32),
            bloom_len: trailer.bloom_len,
        };
        // Compared with rows, so at their precision: a source's row starts
        // at its first line's microsecond, its footer and this one's at the
        // nanosecond.
        let started_at = at_manifest_precision(l.started_at);
        let ended_at = at_manifest_precision(l.ended_at);
        if is_merged_chunk_key(key)
            && self
                .manifests
                .live_chunk_within(&l.container_id, started_at, ended_at)
                .await?
        {
            debug!(
                storage_key = key,
                container_id = l.container_id,
                "reconcile: live chunks lie within a merged chunk with no manifest; not adopted"
            );
            return Ok(Adoption::Deferred(UnadoptedMerge {
                container_id: l.container_id.clone(),
                started_at,
                ended_at,
            }));
        }
        self.manifests.insert(&meta).await?;
        debug!(
            storage_key = key,
            lines = l.line_count,
            "reconcile: adopted orphaned chunk"
        );
        Ok(Adoption::Adopted)
    }

    /// Delete objects (then rows) of manifests tombstoned before `now - GC_GRACE`.
    pub async fn gc_once(&self) -> GcReport {
        let cutoff = Utc::now() - chrono::Duration::from_std(GC_GRACE).unwrap_or_default();
        let mut report = GcReport::default();
        let rows = match self.manifests.tombstoned_before(cutoff, GC_BATCH).await {
            Ok(r) => r,
            Err(e) => {
                error!(error = %e, "log chunk gc: could not list tombstones");
                report.failed += 1;
                return report;
            }
        };
        let mut objects: HashMap<String, Vec<uuid::Uuid>> = HashMap::with_capacity(rows.len());
        for (id, key) in rows {
            objects.entry(key).or_default().push(id);
        }

        let mut done = Vec::new();
        for (key, ids) in objects {
            match self.storage.delete_chunk(&key).await {
                Ok(()) => {
                    report.objects_deleted += 1;
                    done.extend(ids);
                }
                Err(e) => {
                    warn!(storage_key = key, error = %e, "log chunk gc: object delete failed");
                    report.failed += 1;
                }
            }
        }
        if !done.is_empty() {
            match self.manifests.hard_delete(&done).await {
                Ok(n) => report.rows_deleted += n,
                Err(e) => {
                    error!(error = %e, "log chunk gc: row delete failed");
                    report.failed += 1;
                }
            }
        }
        if report.objects_deleted > 0 || report.failed > 0 {
            info!(
                objects = report.objects_deleted,
                rows = report.rows_deleted,
                failed = report.failed,
                "log chunk gc completed"
            );
        }
        report
    }
}

// Keep `LogStream` referenced for readers of this module: the encoder copies
// it through from decoded lines unchanged.
const _: Option<LogStream> = None;

#[cfg(test)]
mod tests;
