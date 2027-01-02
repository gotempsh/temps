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
//! insert the merged chunk's manifest, pending (live to no reader) → write its
//! object (named after that row, so no other pass ever shares it) → index it →
//! in one transaction, make it live and retire the originals, and only if
//! every one of them is still live. If a purge or retention tombstoned an
//! original meanwhile, the merged chunk is withdrawn instead, so compaction
//! never republishes deleted lines. If the retirement fails, the merged chunk
//! is withdrawn as well once the database confirms it did not commit; a failed
//! COMMIT is resolved by looking up its transaction's status, and while that
//! stays unknown the merged chunk is kept, since it may be the only live copy.
//! A pass that lost its compaction lock stops before retiring anything. A
//! crash, or an outcome left unknown, between inserting the manifest and
//! retiring the originals leaves the originals live and the merged chunk
//! pending: neither a duplicate nor a gap. The merged chunk's row records its
//! originals until they are retired, so the next pass over the container
//! finishes that swap before it selects anything to merge, instead of merging
//! the same lines a second time. It first reads the merged chunk back whole,
//! and withdraws it instead if an original has gone or the merged object
//! cannot serve its lines.
//!
//! **GC.** Nothing deletes an object while a reader might be mid-fetch.
//! Retention and compaction only *tombstone* manifests (`deleted_at`); this
//! service deletes the objects — and then the rows — once a tombstone is
//! older than [`GC_GRACE`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Datelike, TimeZone, Utc};
use tracing::{debug, error, info, warn};

use crate::chunk::cache::{CacheTier, ChunkCache};
use crate::chunk::format::{
    decode_block, decode_footer, decode_sources, decode_trailer, decode_v1, BlockFilter,
    ChunkEncoder, ChunkIdentity,
};
use crate::chunk::{ChunkSource, DecodedLine, MAX_COMPACTED_BYTES};
use crate::error::LogAggregatorError;
use crate::index::{IndexOutcome, LineIndexSink, NoLineIndex};
use crate::storage::traits::{
    build_storage_key_v2, chunk_id, is_merged_chunk_id, is_merged_chunk_key, MERGED_KEY_TAG,
};
use crate::storage::LogStorage;
use crate::store::manifest::{
    CompactionLease, Inserted, MergeState, MergeWithdrawal, Retirement, UnfinishedMerge,
};
use crate::store::manifest::{Manifest, ManifestRepo};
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

/// Most chunks a merged chunk's footer may name as its sources (about 100 KB
/// at 100 bytes each). Every search that reads the chunk reads its footer, so
/// a merge that would name more is split instead.
const MAX_RECORDED_SOURCES: usize = 1_000;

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
    /// Every chunk whose lines the group holds: its sources, and the chunks
    /// those were merged from. `None` once a source is a merged chunk of a
    /// release that did not record them: a partial record would be taken for
    /// the whole, so none is written.
    holds: Option<Vec<ChunkSource>>,
}

impl MergeGroup {
    fn new(identity: ChunkIdentity) -> Self {
        Self {
            identity,
            sources: Vec::new(),
            lines: Vec::new(),
            resident: 0,
            holds: Some(Vec::new()),
        }
    }

    /// Whether `chunk`, taking `resident` bytes, may join under `max_bytes`.
    fn fits(&self, chunk: &WholeChunk, resident: usize, max_bytes: usize) -> bool {
        let named = self.holds.as_ref().map_or(0, Vec::len);
        let more = 1 + chunk.recorded.as_ref().map_or(0, Vec::len);
        self.resident + resident <= max_bytes && named + more <= MAX_RECORDED_SOURCES
    }

    fn push(&mut self, m: Manifest, chunk: WholeChunk, resident: usize) {
        self.resident += resident;
        self.lines.extend(chunk.lines);
        let known = chunk.recorded.is_some() || !is_merged_chunk_key(&m.storage_key);
        match &mut self.holds {
            Some(holds) if known => {
                holds.push(ChunkSource {
                    id: chunk_id(&m.storage_key).to_string(),
                    ended_at: m.labels.ended_at,
                });
                holds.extend(chunk.recorded.into_iter().flatten());
            }
            _ => self.holds = None,
        }
        self.sources.push(m);
    }
}

/// Every line of a chunk, and the chunks it was merged from if its footer
/// records them.
struct WholeChunk {
    lines: Vec<DecodedLine>,
    recorded: Option<Vec<ChunkSource>>,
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
    /// Merged chunks' objects with no manifest left unadopted for now: live
    /// chunks may hold their lines, or the container is being compacted.
    pub unadopted_merges: u64,
    /// Objects with no manifest whose every line a live merged chunk holds.
    pub held_elsewhere: u64,
    /// Objects with no manifest that hold lines a purge or retention deleted.
    /// They are neither adopted nor deleted.
    pub purged: u64,
    pub tombstoned: u64,
    pub failed: u64,
}

/// What [`CompactorService::adopt`] did with an object no manifest names.
enum Adoption {
    Adopted,
    /// A merged chunk's object, left unadopted for now.
    Deferred(UnadoptedMerge),
    /// A live merged chunk was merged from it, or from the same chunks.
    HeldElsewhere,
    /// It holds lines a purge or retention deleted.
    Purged,
}

/// `t` as a manifest row stores it: event times are kept to the nanosecond
/// in a chunk's footer, and to the microsecond (truncated) in `log_chunks`.
fn at_manifest_precision(t: DateTime<Utc>) -> DateTime<Utc> {
    chrono::DurationRound::duration_trunc(t, chrono::Duration::microseconds(1)).unwrap_or(t)
}

/// An object no manifest names, as its own footer describes it: its
/// container and the span of its lines, at manifest precision
/// ([`at_manifest_precision`]), so it compares with its sources' rows.
struct Orphan {
    container_id: String,
    started_at: DateTime<Utc>,
    ended_at: DateTime<Utc>,
    /// When the earliest chunk whose lines it may hold ended: a purge before
    /// which that chunk ended deleted some of them.
    oldest_end: DateTime<Utc>,
    /// The chunks it was merged from, if its footer records them.
    holds: Option<HashSet<String>>,
}

/// A merged chunk's object reconciliation left unadopted.
struct UnadoptedMerge {
    container_id: String,
    started_at: DateTime<Utc>,
    ended_at: DateTime<Utc>,
    /// The live chunks whose lines it holds, if its footer records what it
    /// was merged from. Their rows, not every id the footer names: a run may
    /// leave many such objects unadopted.
    holds: Option<HashSet<uuid::Uuid>>,
}

impl UnadoptedMerge {
    /// Whether this merged chunk holds `m`'s lines, as its footer says, or,
    /// if it does not, whether every line `m` can hold lies in its span. A
    /// merge reads its sources from the store it writes to, so this object
    /// is proof that the store is the one that held such a chunk.
    fn covers(&self, m: &Manifest) -> bool {
        if let Some(holds) = &self.holds {
            return holds.contains(&m.id);
        }
        self.container_id == m.labels.container_id
            && self.started_at <= m.labels.started_at
            && m.labels.ended_at <= self.ended_at
    }
}

/// What a merged chunk's footer says about the chunks it was merged from.
#[derive(Clone)]
enum Provenance {
    Recorded(Arc<HashSet<String>>),
    /// Merged by a release that did not record them.
    Unrecorded,
    /// The object is gone or cannot be decoded: it serves no lines.
    Unservable,
}

/// Footers of live merged chunks one reconciliation run keeps decoded. Many
/// objects of one container are compared with the same few.
const PROVENANCE_CACHE: usize = 32;

/// What one reconciliation run reads once, not once per object.
struct Sweep {
    /// [`ManifestRepo::purge_cutoffs`]. A cutoff only moves forward, so an
    /// object it rules out stays ruled out; one it lets through is checked
    /// again when its row is inserted ([`ManifestRepo::insert_adopted`]).
    cutoffs: HashMap<i32, DateTime<Utc>>,
    /// By manifest `seq`, at most [`PROVENANCE_CACHE`].
    provenance: HashMap<i64, Provenance>,
}

/// How an object no manifest names compares with the live chunks of its
/// container ([`CompactorService::compare_with_live`]).
enum Standing {
    /// A live merged chunk holds every one of its lines.
    HeldElsewhere,
    /// It holds every line of these live chunks (none, often).
    Replaces(Vec<uuid::Uuid>),
    /// A live chunk shares lines with it and holds others.
    Conflicts,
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
    Ok(read_whole_chunk(storage, m).await?.lines)
}

/// The footer bytes of a v2 chunk and where they start.
async fn read_footer(
    storage: &dyn LogStorage,
    m: &Manifest,
) -> Result<(Vec<u8>, u64), LogAggregatorError> {
    let (Some(off), Some(len)) = (m.footer_offset, m.footer_len) else {
        return Err(LogAggregatorError::ChunkFormat {
            reason: format!("manifest {} has no footer location", m.id),
        });
    };
    let bytes = storage
        .read_chunk_range(&m.storage_key, off, Some(off + u64::from(len)))
        .await?;
    Ok((bytes, off))
}

async fn read_whole_chunk(
    storage: &dyn LogStorage,
    m: &Manifest,
) -> Result<WholeChunk, LogAggregatorError> {
    if m.format_version < 2 {
        let raw = storage.read_chunk(&m.storage_key).await?;
        return Ok(WholeChunk {
            lines: decode_v1(&raw)?,
            recorded: None,
        });
    }
    let (footer_bytes, off) = read_footer(storage, m).await?;
    let trailer = decode_trailer(&footer_bytes)?;
    let footer = decode_footer(&footer_bytes, &trailer)?;
    let recorded = decode_sources(&footer_bytes, &trailer)?;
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
    Ok(WholeChunk {
        lines: out,
        recorded,
    })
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
    /// row, so no pass swaps it in and GC removes the object after the
    /// grace period, and forget its index rows. The tombstone and the
    /// forget's queue entry commit together ([`ManifestRepo::withdraw_merge`]),
    /// so a stop before the forget runs leaves it to `ForgetSweeper`. A
    /// merged chunk another pass already swapped in is left alone: its
    /// sources are gone and it holds their lines. The withdrawal is retried
    /// a few times; if it still fails, the error is logged and returned so
    /// the pass counts the container as failed. An already tombstoned row (a
    /// purge got there first) still has its index rows forgotten. The object
    /// of a merge reconciliation adopted is kept
    /// ([`ManifestRepo::withdraw_merge`]).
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
                error!(seq, storage_key, error = %e, "could not withdraw a merged log chunk; its swap stays unfinished for a later pass");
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
    /// the merged chunk and retiring its sources). The sources stay live
    /// until then, and so does the merged chunk if an earlier release
    /// inserted it; a merge over both would write each of those lines twice.
    /// A merge whose sources are all live is swapped in once its chunk reads
    /// back whole, indexing it first if the stopped pass did not; one with a
    /// source gone (a purge, retention, or a later merge retired it) is
    /// withdrawn, since it holds lines that were deleted or are already live
    /// elsewhere, and so is one whose chunk cannot be decoded, or is gone
    /// from a store that holds its sources, since they are the only
    /// readable copy. Any other failure stops
    /// the container's pass, so nothing is merged over a duplicate.
    ///
    /// A pending merge among `merged_since` is left as it is. An object merged
    /// from it is about to be adopted: that merge did finish, after the backup
    /// this database was restored from, and its own object may be long gone.
    /// Once its sources are retired in favour of that object, the next pass
    /// withdraws it.
    async fn settle_unfinished_merges(
        &self,
        container_id: &str,
        merged_since: &HashSet<String>,
        lease: &mut CompactionLease,
    ) -> Result<CompactionReport, LogAggregatorError> {
        let mut report = CompactionReport::default();
        for merge in self.manifests.unfinished_merges(container_id).await? {
            if merge.pending && merged_since.contains(chunk_id(&merge.manifest.storage_key)) {
                continue;
            }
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
            pending: _,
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
                    // The sources are untouched and stay live.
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
                Ok(
                    None
                    | Some(MergeState {
                        withdrawn: true, ..
                    }),
                ) => {
                    "the sources stay and the merged chunk was withdrawn, though withdrawing it \
                     reported an error"
                }
                Ok(Some(MergeState {
                    withdrawn: false,
                    unfinished: true,
                })) => {
                    "the sources stay, and so does the merged chunk until a later pass finishes \
                     or withdraws it: withdrawing it failed"
                }
                Ok(Some(MergeState {
                    withdrawn: false,
                    unfinished: false,
                })) => "another pass had already retired the sources in favour of the merged chunk",
                Err(_) => {
                    "the sources stay; withdrawing the merged chunk failed, and where it stands \
                     could not be read"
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
                // chunk's index rows must go either way. Those of a merge
                // still pending stay: a later pass swaps it in with them.
                if let Ok(
                    None
                    | Some(MergeState {
                        withdrawn: true, ..
                    }),
                ) = self.manifests.merge_state(id).await
                {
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
        let mut report = self
            .settle_unfinished_merges(container_id, &HashSet::new(), lease)
            .await?;
        let chunks = self
            .manifests
            .for_container_window(container_id, start, end)
            .await?;
        if (chunks.len() as u32) < MIN_CHUNKS_TO_COMPACT {
            return Ok(report);
        }

        // Group consecutive chunks by the memory their decoded lines take,
        // measured as each chunk is read, and merge a group as soon as the
        // next chunk would take it over the cap, or over the number of chunks
        // a footer may name. Only one group's lines (and the chunk being
        // read) are ever held.
        let mut group: Option<MergeGroup> = None;
        for m in chunks {
            let chunk = read_whole_chunk(self.storage.as_ref(), &m).await?;
            let identity = identity_of(&m);
            let resident: usize = chunk
                .lines
                .iter()
                .map(|l| resident_bytes(l, &identity))
                .sum();
            if let Some(g) = group.take_if(|g| !g.fits(&chunk, resident, self.max_merge_bytes)) {
                report.add(&self.merge_group_under(g, lease).await?);
            }
            group
                .get_or_insert_with(|| MergeGroup::new(identity))
                .push(m, chunk, resident);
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
            holds,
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
        if let Some(holds) = holds {
            encoder = encoder.with_sources(holds);
        }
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
        let size = encoded.bytes.len() as u64;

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
        // a duplicate to merge again. It goes in before the object does, so
        // no stop leaves an object that no row names: such an object cannot
        // be told from one a restored database lost the row of.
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
        if let Err(e) = self.storage.write_chunk(&storage_key, &encoded.bytes).await {
            // A failed withdrawal is logged there; the write error is the one
            // reported.
            let _ = self.withdraw_replacement(id, seq, &storage_key).await;
            return Err(e);
        }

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
    /// (the file is self-describing), in place of the chunks they were merged
    /// from and never next to them, and not if they hold lines a purge or
    /// retention deleted ([`Self::adopt`]). Live manifests whose object no longer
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
                let mut sweep = match self.manifests.purge_cutoffs().await {
                    Ok(cutoffs) => Some(Sweep {
                        cutoffs,
                        provenance: HashMap::new(),
                    }),
                    Err(e) => {
                        error!(error = %e, "reconcile: could not read which logs were purged; adopting no object this run");
                        report.failed += 1;
                        None
                    }
                };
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
                if let Some(sweep) = &mut sweep {
                    for key in others {
                        let adopted = self.adopt_into(key, sweep, &mut report, &mut unadopted);
                        if let Err(e) = adopted.await {
                            // One that can never be read never becomes live.
                            others_settled &= is_unservable(&e);
                        }
                    }
                }
                if let Some(sweep) = sweep.as_mut().filter(|_| others_settled) {
                    for key in merges {
                        let _ = self
                            .adopt_into(key, sweep, &mut report, &mut unadopted)
                            .await;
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
                 chunks may hold; left unadopted for a later run"
            );
        }
        if report.purged > 0 {
            warn!(
                objects = report.purged,
                "reconcile: the log store holds chunks with no manifest whose lines a purge or \
                 retention deleted; they stay out of search, and their objects are kept"
            );
        }
        if report.adopted > 0
            || report.tombstoned > 0
            || report.failed > 0
            || report.held_elsewhere > 0
        {
            info!(
                adopted = report.adopted,
                tombstoned = report.tombstoned,
                held_elsewhere = report.held_elsewhere,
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
        sweep: &mut Sweep,
        report: &mut ReconcileReport,
        unadopted: &mut Vec<UnadoptedMerge>,
    ) -> Result<(), LogAggregatorError> {
        match self.adopt(key, sweep).await {
            Ok(Adoption::Adopted) => report.adopted += 1,
            Ok(Adoption::Deferred(merge)) => {
                report.unadopted_merges += 1;
                unadopted.push(merge);
            }
            Ok(Adoption::HeldElsewhere) => report.held_elsewhere += 1,
            Ok(Adoption::Purged) => {
                debug!(
                    storage_key = key,
                    "reconcile: object holds deleted lines; not adopted"
                );
                report.purged += 1;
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
    /// whether it did. It is never deleted here.
    ///
    /// An object that holds lines of a chunk a purge or retention deleted
    /// ([`ManifestRepo::purge_cutoffs`]) is left alone: adopted, it would
    /// bring them back. A merged chunk is judged by each chunk it holds.
    ///
    /// A merged chunk whose footer records the chunks it holds takes the place
    /// of the live ones among them ([`Self::adopt_by_sources`]).
    ///
    /// One of an earlier release does not record them. It is left alone while
    /// a live chunk of its container lies within its time span: a merge that
    /// stopped before its row committed never retired its sources, which hold
    /// every one of its lines. The span is the test: a merged chunk spans its
    /// sources' lines, so each source lies within it, and a live chunk that
    /// only overlaps it cannot be one of them. Once no live chunk lies within
    /// it (a Postgres restored from before the merge, whose sources' objects
    /// GC has deleted since), it is the only copy and is adopted.
    async fn adopt(&self, key: &str, sweep: &mut Sweep) -> Result<Adoption, LogAggregatorError> {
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
        let merged = is_merged_chunk_key(key);
        let recorded = decode_sources(footer_bytes, &trailer)?;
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
        let oldest_end = match &recorded {
            Some(holds) => holds.iter().map(|held| held.ended_at).min(),
            None => None,
        };
        let orphan = Orphan {
            container_id: l.container_id.clone(),
            started_at,
            ended_at,
            oldest_end: oldest_end.unwrap_or(if merged {
                // Which chunks it was merged from is not known: any that
                // ended before some time started before it.
                started_at
            } else {
                ended_at
            }),
            holds: recorded.map(|holds| {
                holds
                    .into_iter()
                    .map(|held| held.id)
                    .collect::<HashSet<_>>()
            }),
        };
        if sweep
            .cutoffs
            .get(&l.project_id)
            .is_some_and(|cutoff| orphan.oldest_end < *cutoff)
        {
            return Ok(Adoption::Purged);
        }
        if !merged || orphan.holds.is_some() {
            return self.adopt_by_sources(&meta, orphan, sweep).await;
        }
        if self
            .manifests
            .live_chunk_within(&l.container_id, started_at, ended_at)
            .await?
        {
            debug!(
                storage_key = key,
                container_id = l.container_id,
                "reconcile: live chunks lie within a merged chunk with no manifest; not adopted"
            );
            return self.defer(orphan).await;
        }
        self.insert_adopted(&meta, &orphan).await
    }

    /// Leave a merged chunk's object unadopted for now.
    async fn defer(&self, orphan: Orphan) -> Result<Adoption, LogAggregatorError> {
        let holds = match &orphan.holds {
            Some(holds) => Some(
                self.manifests
                    .overlapping(&orphan.container_id, orphan.started_at, orphan.ended_at)
                    .await?
                    .iter()
                    .filter(|m| holds.contains(chunk_id(&m.manifest.storage_key)))
                    .map(|m| m.manifest.id)
                    .collect(),
            ),
            None => None,
        };
        Ok(Adoption::Deferred(UnadoptedMerge {
            container_id: orphan.container_id,
            started_at: orphan.started_at,
            ended_at: orphan.ended_at,
            holds,
        }))
    }

    async fn insert_adopted(
        &self,
        meta: &ChunkMeta,
        orphan: &Orphan,
    ) -> Result<Adoption, LogAggregatorError> {
        let inserted = self
            .manifests
            .insert_adopted(meta, &[], orphan.oldest_end)
            .await?;
        if inserted.is_none() {
            return Ok(Adoption::Purged);
        }
        debug!(
            storage_key = meta.storage_key,
            lines = meta.line_count,
            "reconcile: adopted orphaned chunk"
        );
        Ok(Adoption::Adopted)
    }

    /// Adopt an object whose lines' origin is known: a merged chunk that
    /// records the chunks it holds (`object.holds`), or a chunk the writer
    /// stored, which holds only itself. What live chunks hold decides, by id,
    /// whatever their times:
    ///
    /// * a live merged chunk that holds all of it already serves its lines, and
    ///   a pending one will, or is withdrawn and this runs again;
    /// * live chunks it holds are retired in its favour, in the transaction
    ///   that makes it live, as any merge's sources are;
    /// * a live merged chunk that holds only some of it shares lines with it
    ///   and has others of its own, so neither can take the other's place.
    ///
    /// For a merged chunk this runs under the container's compaction lock,
    /// after the merges an earlier pass left unfinished are settled, so that
    /// no chunk it compares with is about to be replaced.
    async fn adopt_by_sources(
        &self,
        meta: &ChunkMeta,
        object: Orphan,
        sweep: &mut Sweep,
    ) -> Result<Adoption, LogAggregatorError> {
        if object.holds.is_none() {
            return match self.compare_with_live(meta, &object, sweep).await? {
                Standing::HeldElsewhere => Ok(Adoption::HeldElsewhere),
                Standing::Replaces(_) | Standing::Conflicts => {
                    self.insert_adopted(meta, &object).await
                }
            };
        }
        let Some(mut lease) = self
            .manifests
            .try_lock_compaction(&meta.container_id)
            .await?
        else {
            return self.defer(object).await;
        };
        let adoption = self
            .adopt_merged_under(meta, object, sweep, &mut lease)
            .await;
        lease.release().await;
        adoption
    }

    async fn adopt_merged_under(
        &self,
        meta: &ChunkMeta,
        object: Orphan,
        sweep: &mut Sweep,
        lease: &mut CompactionLease,
    ) -> Result<Adoption, LogAggregatorError> {
        let nothing = HashSet::new();
        let merged_since = object.holds.as_ref().unwrap_or(&nothing);
        self.settle_unfinished_merges(&meta.container_id, merged_since, lease)
            .await?;
        let replaced = match self.compare_with_live(meta, &object, sweep).await? {
            Standing::HeldElsewhere => return Ok(Adoption::HeldElsewhere),
            Standing::Conflicts => return self.defer(object).await,
            Standing::Replaces(replaced) => replaced,
        };
        if replaced.is_empty() {
            return self.insert_adopted(meta, &object).await;
        }
        // The merge ran before the backup this database was restored from
        // could record it: record it now, and finish it like any other.
        if self
            .manifests
            .insert_adopted(meta, &replaced, object.oldest_end)
            .await?
            .is_none()
        {
            return Ok(Adoption::Purged);
        }
        let pending = self
            .manifests
            .unfinished_merges(&meta.container_id)
            .await?
            .into_iter()
            .find(|merge| merge.manifest.storage_key == meta.storage_key);
        let Some(pending) = pending else {
            return self.defer(object).await;
        };
        let swapped = self.settle_unfinished_merge(pending, lease).await?;
        if swapped.chunks_out == 1 {
            info!(
                container_id = meta.container_id,
                storage_key = meta.storage_key,
                sources = replaced.len(),
                "reconcile: a merged chunk with no manifest took the place of its sources"
            );
            Ok(Adoption::Adopted)
        } else {
            self.defer(object).await
        }
    }

    /// Where the lines of `object`, which no manifest names, stand among the
    /// live chunks of its container.
    async fn compare_with_live(
        &self,
        meta: &ChunkMeta,
        object: &Orphan,
        sweep: &mut Sweep,
    ) -> Result<Standing, LogAggregatorError> {
        let own = chunk_id(&meta.storage_key);
        let nothing = HashSet::new();
        let holds = object.holds.as_ref().unwrap_or(&nothing);
        // The chunks the writer stored: what a line's origin comes down to.
        let mut written: HashSet<&str> = holds
            .iter()
            .map(String::as_str)
            .filter(|id| !is_merged_chunk_id(id))
            .collect();
        if object.holds.is_none() {
            written.insert(own);
        }
        let mut replaced = Vec::new();
        let mut conflicts = false;
        for live in self
            .manifests
            .overlapping(&object.container_id, object.started_at, object.ended_at)
            .await?
        {
            let m = &live.manifest;
            // A merge's sources are settled before this, so a pending merge
            // matters only to a chunk the writer stored: adopted next to one
            // that holds its lines, it would stay live once that is swapped in.
            if live.pending && object.holds.is_some() {
                continue;
            }
            if holds.contains(chunk_id(&m.storage_key)) {
                conflicts |= live.unfinished_merge;
                replaced.push(m.id);
                continue;
            }
            if !is_merged_chunk_key(&m.storage_key) {
                continue;
            }
            let theirs = match self.provenance(m, sweep).await? {
                Provenance::Recorded(theirs) => theirs,
                // Merged by a release that does not record it. This object
                // would name that one if it were a source of it, but both may
                // hold the same chunks. Within this object's span, as its
                // sources are, it is taken to, as a chunk with no record is.
                Provenance::Unrecorded => {
                    conflicts |= object.holds.is_some()
                        && object.started_at <= m.labels.started_at
                        && m.labels.ended_at <= object.ended_at;
                    continue;
                }
                Provenance::Unservable => continue,
            };
            if theirs.contains(own) || written.iter().all(|id| theirs.contains(*id)) {
                return Ok(Standing::HeldElsewhere);
            }
            if live.pending || !written.iter().any(|id| theirs.contains(*id)) {
                continue;
            }
            let covered = theirs
                .iter()
                .filter(|id| !is_merged_chunk_id(id))
                .all(|id| written.contains(id.as_str()));
            conflicts |= !covered || live.unfinished_merge;
            replaced.push(m.id);
        }
        Ok(if conflicts {
            Standing::Conflicts
        } else {
            Standing::Replaces(replaced)
        })
    }

    /// What the footer of the merged chunk `m` says it was merged from.
    async fn provenance(
        &self,
        m: &Manifest,
        sweep: &mut Sweep,
    ) -> Result<Provenance, LogAggregatorError> {
        if let Some(known) = sweep.provenance.get(&m.seq) {
            return Ok(known.clone());
        }
        let read = async {
            let (bytes, _) = read_footer(self.storage.as_ref(), m).await?;
            let trailer = decode_trailer(&bytes)?;
            decode_footer(&bytes, &trailer)?;
            decode_sources(&bytes, &trailer)
        };
        let provenance = match read.await {
            Ok(Some(sources)) => {
                let ids = sources.into_iter().map(|held| held.id).collect();
                Provenance::Recorded(Arc::new(ids))
            }
            Ok(None) => Provenance::Unrecorded,
            Err(e) if is_unservable(&e) => Provenance::Unservable,
            Err(e) => match self.storage.chunk_exists(&m.storage_key).await {
                Ok(false) => Provenance::Unservable,
                _ => return Err(e),
            },
        };
        if sweep.provenance.len() >= PROVENANCE_CACHE {
            sweep.provenance.clear();
        }
        sweep.provenance.insert(m.seq, provenance.clone());
        Ok(provenance)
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
