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
//! write the merged object (named by a hash of its content) → insert its
//! manifest → index it → retire the originals in one transaction, and only
//! if every one of them is still live. If a purge or retention tombstoned an
//! original meanwhile, the merged chunk is withdrawn instead, so compaction
//! never republishes deleted lines. If the retirement fails, the merged
//! chunk is withdrawn as well once the database confirms it did not commit;
//! a failed COMMIT is resolved by looking up its transaction's status, and
//! while that stays unknown the merged chunk is kept, since it may be the
//! only live copy. A crash, or an outcome left unknown, between inserting
//! the manifest and retiring the originals leaves both readable: a
//! duplicate, never a gap. A later pass
//! over the same day re-tombstones the originals when they are merged alone
//! again (the same content gets the same key), but when the merged chunk
//! falls into their group the lines it holds are written twice.
//!
//! **GC.** Nothing deletes an object while a reader might be mid-fetch.
//! Retention and compaction only *tombstone* manifests (`deleted_at`); this
//! service deletes the objects — and then the rows — once a tombstone is
//! older than [`GC_GRACE`].

use std::collections::HashMap;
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
use crate::storage::{traits::build_storage_key_v2, LogStorage};
use crate::store::manifest::{Inserted, Retirement};
use crate::store::manifest::{Manifest, ManifestRepo};
use crate::store::LogAccessScope;
use crate::types::{ChunkMeta, LogLevel, LogLine, LogStream};
use sha2::{Digest, Sha256};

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

/// Consecutive chunks of one container being gathered into one merge, with
/// their decoded lines.
struct MergeGroup {
    identity: ChunkIdentity,
    sources: Vec<Manifest>,
    lines: Vec<DecodedLine>,
    resident: usize,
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
    pub tombstoned: u64,
    pub failed: u64,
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

    /// Take back a merged chunk this pass published but could not swap in:
    /// tombstone its row, so readers stop seeing it and GC removes the object
    /// after the grace period, and forget its index rows. The tombstone and
    /// the forget's queue entry commit together ([`ManifestRepo::withdraw`]),
    /// so a stop before the forget runs leaves it to `ForgetSweeper`. The
    /// withdrawal is retried a few times; if it still fails, the error is
    /// logged and returned so the pass counts the container as failed. An
    /// already tombstoned row (a purge got there first) still has its index
    /// rows forgotten.
    async fn withdraw_replacement(
        &self,
        id: uuid::Uuid,
        seq: i64,
        storage_key: &str,
    ) -> Result<(), LogAggregatorError> {
        let retry = temps_core::retry::RetryConfig::new(WITHDRAW_ATTEMPTS)
            .with_base_delay(WITHDRAW_RETRY_DELAY)
            .with_max_delay(WITHDRAW_RETRY_DELAY * 4);
        if let Err(e) = retry.retry(|| self.manifests.withdraw(id)).await {
            error!(seq, storage_key, error = %e, "could not withdraw a merged log chunk; it stays live next to its sources");
            return Err(e);
        }
        self.forget_queued(&[seq], "withdrawn").await;
        Ok(())
    }

    /// Finish a merge whose sources were not retired. The replacement is
    /// withdrawn whenever the sources are known to be untouched by this
    /// pass, whichever pass stored it (one stored by an earlier, interrupted
    /// pass is a copy of these same sources), whether a source had already gone (a purge or retention got
    /// there first: the replacement holds deleted lines) or the transaction
    /// did not commit (the replacement is a duplicate, or holds lines a
    /// purge removed meanwhile). Withdrawing also forgets its index rows,
    /// even when a purge already tombstoned it. When the commit's outcome
    /// is unknown the replacement stays: if the sources were retired it is
    /// the only live copy of their lines.
    ///
    /// This holds only while no other pass merges the same sources at the
    /// same time; [`Self::compact_window`] takes a per-container lock for
    /// that.
    async fn settle_unretired(
        &self,
        retirement: Retirement,
        id: uuid::Uuid,
        seq: i64,
        storage_key: &str,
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
        match self.line_index.forget_chunks(seqs).await {
            Ok(()) => {
                if let Err(e) = self.manifests.resolve_forgets(seqs).await {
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
            let lease = match self.manifests.try_lock_compaction(&container_id).await {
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
            let compacted = self.compact_container(&container_id, start, end).await;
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
    ) -> Result<CompactionReport, LogAggregatorError> {
        let chunks = self
            .manifests
            .for_container_window(container_id, start, end)
            .await?;
        let mut report = CompactionReport::default();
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
                report.add(&self.merge_group(g).await?);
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
            report.add(&self.merge_group(g).await?);
        }
        Ok(report)
    }

    /// Read every line of a chunk, oldest first.
    async fn read_all(&self, m: &Manifest) -> Result<Vec<DecodedLine>, LogAggregatorError> {
        read_all_lines(self.storage.as_ref(), m).await
    }

    /// Merge one group into a single chunk. A group of one chunk is left as
    /// it is: there is nothing to merge it with.
    async fn merge_group(&self, group: MergeGroup) -> Result<CompactionReport, LogAggregatorError> {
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

        // Name the merged object by its content, as the writer names its
        // chunks. Two different merges can start at the same instant (a
        // second pass over a day already compacted starts its first merge
        // where an existing compacted chunk starts), and a key built from the
        // first timestamp alone would overwrite that chunk's object and then
        // retire its manifest as a source. A retry of the same merge still
        // lands on the same key.
        let content_hash = hex::encode(Sha256::digest(&encoded.bytes));
        let storage_key = build_storage_key_v2(
            identity.project_id,
            identity.external_service_id,
            &identity.env,
            &identity.service,
            labels.started_at,
            &identity.container_id,
            Some(&format!("c-{content_hash}")),
        );
        if let Some(source) = run.iter().find(|m| m.storage_key == storage_key) {
            // The merge reproduced one of its own sources byte for byte, so
            // the others added nothing. Writing it and retiring the sources
            // would retire the only manifest of that object.
            warn!(
                container_id = identity.container_id,
                seq = source.seq,
                storage_key,
                "compacted chunk equals one of its sources; leaving the group as it is"
            );
            return Ok(CompactionReport::default());
        }
        // A tombstoned row under this key is an earlier pass's withdrawal of
        // this exact merge, and GC deletes the object behind it (the object
        // first, then the row). Writing the object again could land between
        // those two deletes, leaving the next insert a live row with no
        // object; so stop before writing anything. Once GC has removed the
        // row it has already deleted the object, and a later pass publishes
        // afresh.
        if let Some(Inserted::Existing {
            seq, live: false, ..
        }) = self.manifests.stored_under(&storage_key).await?
        {
            warn!(
                container_id = identity.container_id,
                seq,
                storage_key,
                "compacted chunk's key belongs to a tombstoned manifest awaiting GC; keeping sources"
            );
            return Ok(CompactionReport::default());
        }
        let size = self
            .storage
            .write_chunk(&storage_key, &encoded.bytes)
            .await?;

        let trailer = &encoded.trailer;
        let meta = ChunkMeta {
            id: uuid::Uuid::new_v4(),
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
        // The insert absorbs a conflict on the storage key and reports the
        // row already there. That row holds this exact content (the key is
        // its hash), but the sources may only be retired for a live one: a
        // tombstoned row would hide the merged chunk, and its object is due
        // for deletion.
        // `row_id` is the row now standing for this content: the one just
        // inserted, or the one an earlier pass stored under the same key.
        let (row_id, seq, created) = match self.manifests.insert_reporting(&meta).await? {
            Inserted::Created(seq) => (meta.id, seq, true),
            Inserted::Existing {
                id,
                seq,
                live: true,
            } => (id, seq, false),
            Inserted::Existing {
                seq, live: false, ..
            } => {
                warn!(
                    container_id = identity.container_id,
                    seq,
                    storage_key,
                    "compacted chunk's key belongs to a tombstoned manifest; keeping sources"
                );
                return Ok(CompactionReport::default());
            }
        };

        // The index must cover the replacement before the sources leave it,
        // or every line of this window vanishes from facets, histograms and
        // attribute search until the reindexer catches up. If the index
        // rejects the rows, abandon this run atomically and leave the
        // sources — and their index rows — exactly as they were for the
        // next pass. The replacement is removed outright (row, then
        // object), not tombstoned: its storage key is deterministic, and a
        // tombstoned row under that key would absorb the retry's insert
        // via `ON CONFLICT DO NOTHING` and hide the merged chunk forever.
        // Only a replacement this pass created is removed: a row that was
        // already there, and its object, belong to an earlier pass.
        let segments = [Arc::new(log_lines)];
        match self.line_index.index_chunk(seq, labels, &segments).await {
            Ok(IndexOutcome::Indexed) => {
                if let Err(e) = self.manifests.mark_indexed(seq).await {
                    // The sources are untouched; without this the merged
                    // chunk and its sources would both stay live.
                    drop(segments);
                    return self
                        .settle_unretired(Retirement::NotApplied(e), row_id, seq, &storage_key)
                        .await;
                }
            }
            Ok(IndexOutcome::Skipped) => {}
            // A purge tombstoned the merged chunk before it was indexed. It
            // covers the sources' window, so retiring them is refused below
            // and the merged chunk is settled as withdrawn.
            Ok(IndexOutcome::Withdrawn) => {}
            Err(e) => {
                warn!(seq, storage_key, error = %e, "line index rejected compacted chunk; keeping sources");
                if !created {
                    return Err(e);
                }
                self.manifests.mark_deleted(&[meta.id]).await?;
                self.manifests.hard_delete(&[meta.id]).await?;
                if let Err(del) = self.storage.delete_chunk(&storage_key).await {
                    // Reconcile treats a manifest-less object as an orphan
                    // and removes it later.
                    warn!(storage_key, error = %del, "could not remove abandoned compacted object");
                }
                return Err(e);
            }
        }
        drop(segments);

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

        // Retire the sources in one transaction, and only if every one of
        // them is still live. A purge or retention that tombstoned a source
        // while this merge ran means the replacement holds lines that were
        // deleted: withdraw it rather than publish them again.
        let ids: Vec<uuid::Uuid> = run.iter().map(|m| m.id).collect();
        let retirement = self.manifests.retire_if_all_live(&ids).await;
        if !matches!(retirement, Retirement::Retired) {
            return self
                .settle_unretired(retirement, row_id, seq, &storage_key)
                .await;
        }
        let seqs: Vec<i64> = run.iter().map(|m| m.seq).collect();
        self.forget_in_index(&seqs, "compacted").await;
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
    /// (the file is self-describing). Live manifests whose object no longer
    /// exists are tombstoned so searches skip them instead of failing.
    pub async fn reconcile_once(&self) -> ReconcileReport {
        let mut report = ReconcileReport::default();

        // Pass 1: bucket → manifests.
        match self.storage.list_chunks("logs/").await {
            Ok(keys) => {
                // v1 objects have no footer to adopt from and are skipped by
                // their `.ndjson.zst` suffix; anything else ending in `.zst`
                // is a v2 candidate (the trailer magic is checked on adopt).
                let suffix = format!(".{}", crate::chunk::V2_EXTENSION);
                let v2: Vec<String> = keys
                    .into_iter()
                    .filter(|k| k.ends_with(&suffix) && !k.ends_with(crate::chunk::V1_SUFFIX))
                    .collect();
                for batch in v2.chunks(500) {
                    let known = match self.manifests.known_storage_keys(batch).await {
                        Ok(k) => k,
                        Err(e) => {
                            error!(error = %e, "reconcile: manifest lookup failed");
                            report.failed += 1;
                            continue;
                        }
                    };
                    for key in batch.iter().filter(|k| !known.contains(*k)) {
                        match self.adopt(key).await {
                            Ok(()) => report.adopted += 1,
                            Err(e) => {
                                warn!(storage_key = key, error = %e, "reconcile: could not adopt object");
                                report.failed += 1;
                            }
                        }
                    }
                }
            }
            Err(e) => {
                error!(error = %e, "reconcile: bucket listing failed");
                report.failed += 1;
            }
        }

        // Pass 2: manifests → bucket.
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
            let mut missing = Vec::new();
            let mut missing_seqs = Vec::new();
            for m in &page {
                after = after.max(m.seq);
                match self.storage.chunk_exists(&m.storage_key).await {
                    Ok(true) => {}
                    Ok(false) => {
                        missing.push(m.id);
                        missing_seqs.push(m.seq);
                    }
                    Err(e) => {
                        warn!(storage_key = m.storage_key, error = %e, "reconcile: exists check failed");
                        report.failed += 1;
                    }
                }
            }
            if !missing.is_empty() {
                match self.manifests.mark_deleted(&missing).await {
                    Ok(n) => {
                        report.tombstoned += n;
                        self.forget_in_index(&missing_seqs, "object missing").await;
                    }
                    Err(e) => {
                        error!(error = %e, "reconcile: tombstoning missing objects failed");
                        report.failed += 1;
                    }
                }
            }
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

    /// Insert a manifest for an object from its footer alone.
    async fn adopt(&self, key: &str) -> Result<(), LogAggregatorError> {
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
        self.manifests.insert(&meta).await?;
        debug!(
            storage_key = key,
            lines = l.line_count,
            "reconcile: adopted orphaned chunk"
        );
        Ok(())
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
