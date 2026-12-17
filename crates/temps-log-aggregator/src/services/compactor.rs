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
    /// after the grace period, and forget its index rows. The tombstone is
    /// retried a few times; if it still fails, the error is logged and
    /// returned so the pass counts the container as failed. An already
    /// tombstoned row (a purge got there first) still has its index rows
    /// forgotten.
    async fn withdraw_replacement(
        &self,
        id: uuid::Uuid,
        seq: i64,
        storage_key: &str,
    ) -> Result<(), LogAggregatorError> {
        let ids = [id];
        let retry = temps_core::retry::RetryConfig::new(WITHDRAW_ATTEMPTS)
            .with_base_delay(WITHDRAW_RETRY_DELAY)
            .with_max_delay(WITHDRAW_RETRY_DELAY * 4);
        if let Err(e) = retry.retry(|| self.manifests.mark_deleted(&ids)).await {
            error!(seq, storage_key, error = %e, "could not withdraw a merged log chunk; it stays live next to its sources");
            return Err(e);
        }
        self.forget_in_index(&[seq], "withdrawn").await;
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
            match self.compact_container(&container_id, start, end).await {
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
mod tests {
    use super::*;
    use crate::chunk::cache::ChunkCache;
    use crate::chunk::ChunkLabels;
    use crate::index::IndexOutcome;
    use crate::types::LogLevel;
    use sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};
    use std::collections::HashSet;
    use std::sync::Mutex;
    use temps_test_containers::TestContainerExt;
    use testcontainers::{
        core::WaitFor, runners::AsyncRunner, ContainerAsync, GenericImage, ImageExt,
    };

    /// Records what the compactor tells the index, in order, and can be
    /// told to reject the next `index_chunk`.
    #[derive(Default)]
    struct RecordingSink {
        events: Mutex<Vec<String>>,
        reject: Mutex<bool>,
    }

    #[async_trait::async_trait]
    impl LineIndexSink for RecordingSink {
        async fn index_chunk(
            &self,
            seq: i64,
            _labels: &ChunkLabels,
            segments: &[Arc<Vec<LogLine>>],
        ) -> Result<IndexOutcome, LogAggregatorError> {
            if *self.reject.lock().unwrap() {
                return Err(LogAggregatorError::LineIndex {
                    reason: "test rejection".into(),
                });
            }
            let lines: usize = segments.iter().map(|s| s.len()).sum();
            self.events
                .lock()
                .unwrap()
                .push(format!("index {seq} ({lines} lines)"));
            Ok(IndexOutcome::Indexed)
        }

        async fn forget_chunks(&self, seqs: &[i64]) -> Result<(), LogAggregatorError> {
            let mut sorted = seqs.to_vec();
            sorted.sort_unstable();
            self.events
                .lock()
                .unwrap()
                .push(format!("forget {sorted:?}"));
            Ok(())
        }
    }

    fn line(container: &str, ts: DateTime<Utc>, i: usize) -> LogLine {
        LogLine {
            ts,
            stream: LogStream::Stdout,
            level: if i.is_multiple_of(10) {
                LogLevel::Error
            } else {
                LogLevel::Info
            },
            msg: format!("line {i}"),
            fields: Some(serde_json::json!({"n": i})),
            container_id: container.to_string(),
            service: "svc".into(),
            env: "prod".into(),
            project_id: 7,
            external_service_id: None,
            deploy_id: Some(1),
            node_id: None,
            node_name: None,
        }
    }

    /// Compaction must hand the merged chunk to the index — and have it
    /// accepted — before the sources are forgotten, so analytics never lose
    /// the window; and when the index rejects the merged chunk, nothing
    /// changes for the sources.
    #[tokio::test]
    #[serial_test::serial]
    async fn compaction_indexes_replacement_before_forgetting_sources() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Docker/DB not available, skipping test");
                return;
            }
        };
        let tmp = tempfile::tempdir().unwrap();
        let storage: Arc<dyn LogStorage> =
            Arc::new(crate::storage::FilesystemStorage::new(tmp.path().join("objects")).unwrap());
        let manifests = Arc::new(ManifestRepo::new(db.connection_arc()));
        let cache = ChunkCache::open(Some(tmp.path().join("cache")), 8 * 1024 * 1024)
            .await
            .unwrap();
        let sink = Arc::new(RecordingSink::default());
        let writer = crate::services::ChunkWriterService::open_with_index(
            storage.clone(),
            manifests.clone(),
            Some(tmp.path().join("wal")),
            Some(cache.clone()),
            sink.clone(),
        )
        .await
        .unwrap();

        // Six small sealed chunks of one container inside yesterday's window.
        let container = "compact-me-000000000001";
        let (start, end) = CompactorService::previous_day(Utc::now());
        let mut ts = start + chrono::Duration::hours(1);
        let mut n = 0usize;
        for _ in 0..6 {
            for _ in 0..50 {
                ts += chrono::Duration::milliseconds(3);
                n += 1;
                writer.write_line(line(container, ts, n)).await.unwrap();
            }
            writer.flush_all().await;
        }
        let sources = manifests
            .for_container_window(container, start, end)
            .await
            .unwrap();
        assert_eq!(sources.len(), 6);
        let source_seqs: Vec<i64> = sources.iter().map(|m| m.seq).collect();
        let (live, indexed) = manifests.index_coverage().await.unwrap();
        assert_eq!((live, indexed), (6, 6), "writer indexed every seal");
        sink.events.lock().unwrap().clear();

        let compactor =
            CompactorService::new(manifests.clone(), storage.clone(), Some(cache.clone()))
                .with_line_index(sink.clone());

        // 1. Rejection: atomic no-op for the sources.
        *sink.reject.lock().unwrap() = true;
        let report = compactor.compact_window(start, end).await;
        assert_eq!(report.failed, 1, "{report:?}");
        assert_eq!(report.chunks_out, 0);
        let after = manifests
            .for_container_window(container, start, end)
            .await
            .unwrap();
        assert_eq!(
            after.iter().map(|m| m.seq).collect::<Vec<_>>(),
            source_seqs,
            "sources stay live when the index rejects the merged chunk"
        );
        assert!(
            sink.events.lock().unwrap().is_empty(),
            "nothing forgotten on rejection: {:?}",
            sink.events.lock().unwrap()
        );
        let (live, indexed) = manifests.index_coverage().await.unwrap();
        assert_eq!((live, indexed), (6, 6), "the abandoned replacement is gone");

        // A search result's key from a source chunk, taken before compaction.
        let store = crate::store::chunk_store::ChunkStore::new(
            ManifestRepo::new(db.connection_arc()),
            storage.clone(),
            cache.clone(),
            writer.clone(),
        );
        let scope = crate::store::LogAccessScope::All;
        let mut q = crate::store::LogQuery::for_scope(scope.clone());
        q.start_time = start;
        q.end_time = end;
        q.limit = 10;
        q.text = Some("line 123".into());
        let page = crate::store::LogLineStore::search(&store, &q)
            .await
            .unwrap();
        let stale_key = page.lines[0].key();
        assert_eq!(page.lines[0].message, "line 123");
        assert!(stale_key.chunk_position().is_some());

        // 2. Success: index the replacement, then forget the sources.
        *sink.reject.lock().unwrap() = false;
        let report = compactor.compact_window(start, end).await;
        assert_eq!(
            (report.chunks_in, report.chunks_out, report.failed),
            (6, 1, 0)
        );
        let merged = manifests
            .for_container_window(container, start, end)
            .await
            .unwrap();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].line_count, 300);
        let events = sink.events.lock().unwrap().clone();
        let mut sorted_sources = source_seqs.clone();
        sorted_sources.sort_unstable();
        assert_eq!(
            events,
            vec![
                format!("index {} (300 lines)", merged[0].seq),
                format!("forget {sorted_sources:?}"),
            ],
            "replacement indexed strictly before sources are forgotten"
        );
        let (live, indexed) = manifests.index_coverage().await.unwrap();
        assert_eq!((live, indexed), (1, 1), "merged chunk is marked indexed");

        // 3. The pre-compaction key still resolves: its chunk is gone, so
        //    context relocates the line by (container, timestamp).
        let ctx = crate::store::LogLineStore::context(&store, &scope, &stale_key, 2, 2)
            .await
            .unwrap();
        let messages: Vec<&str> = ctx.iter().map(|l| l.message.as_str()).collect();
        assert_eq!(
            messages,
            ["line 121", "line 122", "line 123", "line 124", "line 125"],
            "context around a compacted-away line id"
        );
        assert_eq!(ctx[2].timestamp, stale_key.timestamp);
        assert!(
            ctx[2].key().chunk_position().map(|(s, _)| s) == Some(merged[0].seq),
            "relocated into the merged chunk"
        );
    }

    /// The cap also bounds the merged chunk's uncompressed size, so a line's
    /// fields must count at least what the encoder writes for them. Control
    /// characters serialize to six bytes each; counting their decoded length
    /// let fields that expand on serialization exceed the cap.
    #[test]
    fn value_bytes_covers_the_serialized_length_of_fields() {
        let control = "\u{1}".repeat(256);
        let cases = [
            serde_json::json!({ "attr": control }),
            serde_json::json!({ "quote\"key": "back\\slash \"quoted\"\n\t\r" }),
            serde_json::json!({ "n": -1.797_693_134_862_315_7e308, "i": i64::MIN, "b": true }),
            serde_json::json!([null, "\u{0}\u{8}\u{c}\u{1f}", ["nested", { "k": "ü✓" }]]),
            serde_json::json!(""),
        ];
        for value in cases {
            let serialized = serde_json::to_vec(&value).unwrap().len();
            assert!(
                value_bytes(&value) >= serialized,
                "value_bytes {} < serialized {serialized} for {value}",
                value_bytes(&value)
            );
        }
        assert_eq!(json_escaped_len(&control), 256 * 6);
        assert_eq!(json_escaped_len("plain ü"), "plain ü".len());
    }

    /// A day of repetitive container logs compresses far better than the
    /// old fixed ratio assumed, so grouping by compressed size merged far
    /// more decoded lines at once than the cap allows. Groups are measured
    /// on the decoded lines: no merge holds more than the cap, and every
    /// line survives the split.
    #[tokio::test]
    #[serial_test::serial]
    async fn compaction_caps_each_merge_by_decoded_size_not_compressed_size() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping compaction cap test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("compaction cap test database setup failed: {error}"),
        };
        let tmp = tempfile::tempdir().unwrap();
        let storage: Arc<dyn LogStorage> =
            Arc::new(crate::storage::FilesystemStorage::new(tmp.path().join("objects")).unwrap());
        let manifests = Arc::new(ManifestRepo::new(db.connection_arc()));
        let writer = crate::services::ChunkWriterService::open_with_index(
            storage.clone(),
            manifests.clone(),
            Some(tmp.path().join("wal")),
            None,
            Arc::new(NoLineIndex::default()),
        )
        .await
        .unwrap();

        // Six sealed chunks of one container, 50 long and nearly identical
        // lines each: tiny once compressed, large once decoded.
        let container = "compact-big-000000000002";
        let (start, end) = CompactorService::previous_day(Utc::now());
        let mut ts = start + chrono::Duration::hours(2);
        let mut n = 0usize;
        for _ in 0..6 {
            for _ in 0..50 {
                ts += chrono::Duration::milliseconds(3);
                n += 1;
                let mut l = line(container, ts, n);
                l.msg = format!("{} request {n} done", "GET /api/items ".repeat(120));
                writer.write_line(l).await.unwrap();
            }
            writer.flush_all().await;
        }
        let sources = manifests
            .for_container_window(container, start, end)
            .await
            .unwrap();
        assert_eq!(sources.len(), 6);

        // The cap fits two chunks' decoded lines but not three.
        let compactor = CompactorService::new(manifests.clone(), storage.clone(), None);
        let mut per_chunk = Vec::new();
        for m in &sources {
            let identity = identity_of(m);
            let lines = compactor.read_all(m).await.unwrap();
            per_chunk.push(
                lines
                    .iter()
                    .map(|l| resident_bytes(l, &identity))
                    .sum::<usize>(),
            );
        }
        let largest = *per_chunk.iter().max().unwrap();
        let cap = 2 * largest + largest / 2;
        let compressed: usize = sources
            .iter()
            .map(|m| m.compressed_size_bytes as usize)
            .sum();
        assert!(
            compressed * 10 < cap,
            "the old estimate ({} bytes) would have merged all six chunks under a cap of {cap}",
            compressed * 10
        );

        let report = compactor
            .with_max_merge_bytes(cap)
            .compact_window(start, end)
            .await;
        assert_eq!(
            (report.chunks_in, report.chunks_out, report.failed),
            (6, 3, 0),
            "{report:?}"
        );
        let merged = manifests
            .for_container_window(container, start, end)
            .await
            .unwrap();
        assert_eq!(
            merged.iter().map(|m| m.line_count).collect::<Vec<_>>(),
            [100, 100, 100],
            "three merges of two chunks each, no line lost"
        );
    }

    /// A second pass over a day already compacted (a restart the same UTC
    /// day runs the daily pass again) can merge the first pass's chunks. The
    /// new merge starts where the first of them starts, so a key built from
    /// the first timestamp alone overwrote that chunk's object, the insert
    /// returned its existing row, and retiring the sources retired the only
    /// manifest left: every line of the day disappeared.
    #[tokio::test]
    #[serial_test::serial]
    async fn compacting_an_already_compacted_day_again_keeps_every_line() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping second compaction pass test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("second compaction pass test database setup failed: {error}"),
        };
        let tmp = tempfile::tempdir().unwrap();
        let storage: Arc<dyn LogStorage> =
            Arc::new(crate::storage::FilesystemStorage::new(tmp.path().join("objects")).unwrap());
        let manifests = Arc::new(ManifestRepo::new(db.connection_arc()));
        let writer = crate::services::ChunkWriterService::open_with_index(
            storage.clone(),
            manifests.clone(),
            Some(tmp.path().join("wal")),
            None,
            Arc::new(NoLineIndex::default()),
        )
        .await
        .unwrap();

        let container = "compact-twice-0000000003";
        let (start, end) = CompactorService::previous_day(Utc::now());
        let mut ts = start + chrono::Duration::hours(3);
        let mut n = 0usize;
        for _ in 0..8 {
            for _ in 0..50 {
                ts += chrono::Duration::milliseconds(3);
                n += 1;
                writer.write_line(line(container, ts, n)).await.unwrap();
            }
            writer.flush_all().await;
        }
        let sources = manifests
            .for_container_window(container, start, end)
            .await
            .unwrap();
        assert_eq!(sources.len(), 8);

        // First pass: a cap that fits two chunks, so four merged chunks.
        let compactor = CompactorService::new(manifests.clone(), storage.clone(), None);
        let mut largest = 0;
        for m in &sources {
            let identity = identity_of(m);
            let resident: usize = compactor
                .read_all(m)
                .await
                .unwrap()
                .iter()
                .map(|l| resident_bytes(l, &identity))
                .sum();
            largest = largest.max(resident);
        }
        let first = CompactorService::new(manifests.clone(), storage.clone(), None)
            .with_max_merge_bytes(2 * largest + largest / 2)
            .compact_window(start, end)
            .await;
        assert_eq!(
            (first.chunks_in, first.chunks_out, first.failed),
            (8, 4, 0),
            "{first:?}"
        );

        // Second pass over the same day with room for all of them.
        let second = CompactorService::new(manifests.clone(), storage.clone(), None)
            .with_max_merge_bytes(usize::MAX / 2)
            .compact_window(start, end)
            .await;
        assert_eq!(
            (second.chunks_in, second.chunks_out, second.failed),
            (4, 1, 0),
            "{second:?}"
        );

        let live = manifests
            .for_container_window(container, start, end)
            .await
            .unwrap();
        assert_eq!(
            live.iter().map(|m| m.line_count).sum::<u32>(),
            400,
            "every line still has a live manifest: {live:?}"
        );
        let mut readable = 0;
        for m in &live {
            readable += compactor.read_all(m).await.unwrap().len();
        }
        assert_eq!(
            readable, 400,
            "every live manifest's object holds its lines"
        );
    }

    /// Four sealed chunks of 50 lines for one container in yesterday's
    /// window, with what a test needs to merge them by hand.
    struct SwapFixture {
        db: temps_test_utils::TestDatabase,
        _tmp: tempfile::TempDir,
        storage: Arc<dyn LogStorage>,
        manifests: Arc<ManifestRepo>,
        sources: Vec<Manifest>,
        /// The UTC day the sources were written into.
        window: (DateTime<Utc>, DateTime<Utc>),
    }

    impl SwapFixture {
        async fn new(container: &str) -> Option<Self> {
            let db = match temps_test_utils::TestDatabase::with_migrations().await {
                Ok(db) => db,
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
                {
                    eprintln!("Skipping compaction swap test: Docker unavailable: {error}");
                    return None;
                }
                Err(error) => panic!("compaction swap test database setup failed: {error}"),
            };
            let tmp = tempfile::tempdir().unwrap();
            let storage: Arc<dyn LogStorage> = Arc::new(
                crate::storage::FilesystemStorage::new(tmp.path().join("objects")).unwrap(),
            );
            let manifests = Arc::new(ManifestRepo::new(db.connection_arc()));
            let writer = crate::services::ChunkWriterService::open_with_index(
                storage.clone(),
                manifests.clone(),
                Some(tmp.path().join("wal")),
                None,
                Arc::new(NoLineIndex::default()),
            )
            .await
            .unwrap();
            let (start, end) = CompactorService::previous_day(Utc::now());
            let mut ts = start + chrono::Duration::hours(4);
            let mut n = 0usize;
            for _ in 0..4 {
                for _ in 0..50 {
                    ts += chrono::Duration::milliseconds(3);
                    n += 1;
                    writer.write_line(line(container, ts, n)).await.unwrap();
                }
                writer.flush_all().await;
            }
            let sources = manifests
                .for_container_window(container, start, end)
                .await
                .unwrap();
            assert_eq!(sources.len(), 4);
            Some(Self {
                db,
                _tmp: tmp,
                storage,
                manifests,
                sources,
                window: (start, end),
            })
        }

        fn compactor(&self) -> CompactorService {
            CompactorService::new(self.manifests.clone(), self.storage.clone(), None)
        }

        async fn group(&self) -> MergeGroup {
            let compactor = self.compactor();
            let mut lines = Vec::new();
            for m in &self.sources {
                lines.extend(compactor.read_all(m).await.unwrap());
            }
            MergeGroup {
                identity: identity_of(&self.sources[0]),
                sources: self.sources.clone(),
                lines,
                resident: 0,
            }
        }

        /// Set `deleted_at` on `ids` (`live == false`) or clear it.
        async fn set_live(&self, ids: &[uuid::Uuid], live: bool) {
            let sql = if live {
                "UPDATE log_chunks SET deleted_at = NULL WHERE id = ANY($1::uuid[])"
            } else {
                "UPDATE log_chunks SET deleted_at = now() WHERE id = ANY($1::uuid[])"
            };
            self.db
                .connection_arc()
                .execute(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    sql,
                    [sea_orm::Value::from(ids.to_vec())],
                ))
                .await
                .unwrap();
        }

        /// Live manifests in the window the sources were written to (not
        /// recomputed, so a test running across UTC midnight still looks at
        /// the same day).
        async fn live(&self) -> Vec<Manifest> {
            let (start, end) = self.window;
            self.manifests
                .for_container_window(&self.sources[0].labels.container_id, start, end)
                .await
                .unwrap()
        }

        fn source_ids(&self) -> Vec<uuid::Uuid> {
            self.sources.iter().map(|m| m.id).collect()
        }

        /// Merge the sources once, then make them live again: the state a
        /// pass leaves when it stops between inserting the merged chunk and
        /// retiring its sources. Returns the merged chunk's manifest.
        async fn interrupted_swap(&self) -> Manifest {
            let report = self
                .compactor()
                .merge_group(self.group().await)
                .await
                .unwrap();
            assert_eq!(report.chunks_out, 1, "{report:?}");
            let merged = self.live().await;
            assert_eq!(merged.len(), 1, "the sources were retired: {merged:?}");
            self.set_live(&self.source_ids(), true).await;
            merged.into_iter().next().unwrap()
        }
    }

    /// Tombstones one chunk (as a purge would) when asked to index, which
    /// is after the merged chunk is inserted and before the sources retire.
    struct PurgingSink {
        manifests: Arc<ManifestRepo>,
        victim: uuid::Uuid,
        forgotten: Mutex<Vec<i64>>,
    }

    #[async_trait::async_trait]
    impl LineIndexSink for PurgingSink {
        async fn index_chunk(
            &self,
            _seq: i64,
            _labels: &ChunkLabels,
            _segments: &[Arc<Vec<LogLine>>],
        ) -> Result<IndexOutcome, LogAggregatorError> {
            self.manifests.mark_deleted(&[self.victim]).await?;
            Ok(IndexOutcome::Indexed)
        }

        async fn forget_chunks(&self, seqs: &[i64]) -> Result<(), LogAggregatorError> {
            self.forgotten.lock().unwrap().extend_from_slice(seqs);
            Ok(())
        }
    }

    /// A purge that tombstones a source while it is being merged must stay
    /// done: the merged chunk, which still holds the purged lines, is
    /// withdrawn instead of replacing its sources.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_source_purged_during_the_merge_withdraws_the_merged_chunk() {
        let Some(fx) = SwapFixture::new("swap-purged-00000000004").await else {
            return;
        };
        let victim = fx.sources[0].id;
        let sink = Arc::new(PurgingSink {
            manifests: fx.manifests.clone(),
            victim,
            forgotten: Mutex::new(Vec::new()),
        });
        let report = fx
            .compactor()
            .with_line_index(sink.clone())
            .merge_group(fx.group().await)
            .await
            .unwrap();
        assert_eq!(report.chunks_out, 0, "{report:?}");

        let live = fx.live().await;
        let live_ids: HashSet<uuid::Uuid> = live.iter().map(|m| m.id).collect();
        let expected: HashSet<uuid::Uuid> = fx.sources[1..].iter().map(|m| m.id).collect();
        assert_eq!(
            live_ids, expected,
            "only the sources the purge left are live; the merged chunk is not: {live:?}"
        );
        assert_eq!(live.iter().map(|m| m.line_count).sum::<u32>(), 150);
        let forgotten = sink.forgotten.lock().unwrap().clone();
        assert_eq!(
            forgotten.len(),
            1,
            "the merged chunk's index rows are forgotten"
        );
        assert!(
            fx.sources.iter().all(|m| !forgotten.contains(&m.seq)),
            "the surviving sources keep their index rows: {forgotten:?}"
        );
    }

    /// A pass that stopped before retiring its sources leaves the merged
    /// chunk live. Merging the same sources again lands on its key, and
    /// completes the swap without a second copy.
    #[tokio::test]
    #[serial_test::serial]
    async fn merging_again_completes_an_interrupted_swap() {
        let Some(fx) = SwapFixture::new("swap-resume-00000000005").await else {
            return;
        };
        let merged = fx.interrupted_swap().await;
        let report = fx.compactor().merge_group(fx.group().await).await.unwrap();
        assert_eq!(report.chunks_out, 1, "{report:?}");
        let live = fx.live().await;
        assert_eq!(
            live.iter().map(|m| m.id).collect::<Vec<_>>(),
            [merged.id],
            "only the merged chunk from the first pass is live"
        );
    }

    /// When the index rejects a merged chunk that an earlier pass already
    /// stored, that chunk is not this pass's to remove: its row and object
    /// stay, and so do the sources.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_index_rejection_leaves_an_earlier_merged_chunk_in_place() {
        let Some(fx) = SwapFixture::new("swap-reject-00000000006").await else {
            return;
        };
        let merged = fx.interrupted_swap().await;
        let sink = Arc::new(RecordingSink::default());
        *sink.reject.lock().unwrap() = true;
        let result = fx
            .compactor()
            .with_line_index(sink)
            .merge_group(fx.group().await)
            .await;
        assert!(result.is_err(), "the index rejection is reported");

        assert!(
            fx.storage.chunk_exists(&merged.storage_key).await.unwrap(),
            "the earlier pass's object is kept"
        );
        let live_ids: HashSet<uuid::Uuid> = fx.live().await.iter().map(|m| m.id).collect();
        let mut expected: HashSet<uuid::Uuid> = fx.source_ids().into_iter().collect();
        expected.insert(merged.id);
        assert_eq!(live_ids, expected, "nothing was retired or removed");
    }

    /// Purges every chunk of the fixture's project (the merged chunk
    /// included) when asked to index, which is after the merged chunk is
    /// inserted and before the sources retire.
    struct PurgeAllSink {
        manifests: Arc<ManifestRepo>,
        forgotten: Mutex<Vec<i64>>,
    }

    #[async_trait::async_trait]
    impl LineIndexSink for PurgeAllSink {
        async fn index_chunk(
            &self,
            _seq: i64,
            _labels: &ChunkLabels,
            _segments: &[Arc<Vec<LogLine>>],
        ) -> Result<IndexOutcome, LogAggregatorError> {
            self.manifests
                .purge_project(7, Utc::now() + chrono::Duration::days(1))
                .await?;
            Ok(IndexOutcome::Indexed)
        }

        async fn forget_chunks(&self, seqs: &[i64]) -> Result<(), LogAggregatorError> {
            self.forgotten.lock().unwrap().extend_from_slice(seqs);
            Ok(())
        }
    }

    /// A purge that takes the merged chunk too leaves nothing to tombstone
    /// when the merge withdraws it, but the rows the merge indexed after the
    /// purge's own forget must still be forgotten, or the purged lines stay
    /// in histograms and attribute search.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_purge_of_the_merged_chunk_still_forgets_its_index_rows() {
        let Some(fx) = SwapFixture::new("swap-purge-all-000000009").await else {
            return;
        };
        let sink = Arc::new(PurgeAllSink {
            manifests: fx.manifests.clone(),
            forgotten: Mutex::new(Vec::new()),
        });
        let report = fx
            .compactor()
            .with_line_index(sink.clone())
            .merge_group(fx.group().await)
            .await
            .unwrap();
        assert_eq!(report.chunks_out, 0, "{report:?}");
        assert!(fx.live().await.is_empty(), "everything was purged");
        let forgotten = sink.forgotten.lock().unwrap().clone();
        assert_eq!(
            forgotten.len(),
            1,
            "the merged chunk is forgotten: {forgotten:?}"
        );
        assert!(
            fx.sources.iter().all(|m| !forgotten.contains(&m.seq)),
            "only the merged chunk: {forgotten:?}"
        );
    }

    /// When a failed commit's outcome cannot be established, the merged
    /// chunk stays whatever the sources look like: a commit still being
    /// resolved shows them live now and retires them a moment later, and
    /// withdrawing the merged chunk then would leave no live copy.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_retirement_in_doubt_keeps_the_merged_chunk() {
        let Some(fx) = SwapFixture::new("swap-in-doubt-0000000010").await else {
            return;
        };
        let sink = Arc::new(RecordingSink::default());
        let compactor = fx.compactor().with_line_index(sink.clone());
        // The merged chunk and its sources are all live: what a commit still
        // in progress looks like from another connection.
        let merged = fx.interrupted_swap().await;
        sink.events.lock().unwrap().clear();
        let result = compactor
            .settle_unretired(
                Retirement::InDoubt(LogAggregatorError::Validation {
                    message: "test: commit reply lost".into(),
                }),
                merged.id,
                merged.seq,
                &merged.storage_key,
            )
            .await;
        assert!(result.is_err(), "the failure is reported");
        let live_ids: HashSet<uuid::Uuid> = fx.live().await.iter().map(|m| m.id).collect();
        assert!(live_ids.contains(&merged.id), "the merged chunk is kept");
        assert!(
            sink.events.lock().unwrap().is_empty(),
            "nothing is forgotten in the index"
        );

        // A purge took the merged chunk before the commit failed: it stays
        // tombstoned, and the rows this pass indexed for it are forgotten.
        fx.set_live(&[merged.id], false).await;
        let _ = compactor
            .settle_unretired(
                Retirement::InDoubt(LogAggregatorError::Validation {
                    message: "test: commit reply lost".into(),
                }),
                merged.id,
                merged.seq,
                &merged.storage_key,
            )
            .await;
        assert_eq!(
            *sink.events.lock().unwrap(),
            [format!("forget [{}]", merged.seq)],
            "a tombstoned merged chunk's index rows are forgotten"
        );
    }

    /// A retirement known not to have committed changed nothing, so the
    /// merged chunk is withdrawn even when a purge took some of its sources
    /// meanwhile: it holds their deleted lines, and the sources still live
    /// hold the rest.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_retirement_that_did_not_commit_withdraws_the_merged_chunk() {
        let Some(fx) = SwapFixture::new("swap-not-applied-0000011").await else {
            return;
        };
        let sink = Arc::new(RecordingSink::default());
        let compactor = fx.compactor().with_line_index(sink.clone());
        let merged = fx.interrupted_swap().await;
        fx.set_live(&[fx.sources[0].id], false).await;
        sink.events.lock().unwrap().clear();
        let result = compactor
            .settle_unretired(
                Retirement::NotApplied(LogAggregatorError::Validation {
                    message: "test: update failed".into(),
                }),
                merged.id,
                merged.seq,
                &merged.storage_key,
            )
            .await;
        assert!(result.is_err(), "the failure is reported");
        let live_ids: HashSet<uuid::Uuid> = fx.live().await.iter().map(|m| m.id).collect();
        assert_eq!(
            live_ids,
            fx.sources[1..].iter().map(|m| m.id).collect::<HashSet<_>>(),
            "only the sources the purge left are live"
        );
        assert_eq!(
            *sink.events.lock().unwrap(),
            [format!("forget [{}]", merged.seq)],
            "the withdrawn chunk's index rows are forgotten"
        );
    }

    /// A failed commit is resolved by its transaction id: the status of a
    /// committed and of a rolled-back transaction are told apart.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_transaction_status_tells_committed_from_aborted() {
        use sea_orm::TransactionTrait;
        let Some(fx) = SwapFixture::new("swap-txid-status-0000012").await else {
            return;
        };
        let conn = fx.db.connection_arc();
        let xid_of = |row: Option<sea_orm::QueryResult>| -> i64 {
            row.unwrap().try_get::<i64>("", "xid").unwrap()
        };
        let select_xid =
            || Statement::from_string(DbBackend::Postgres, "SELECT txid_current() AS xid");

        let txn = conn.begin().await.unwrap();
        let committed = xid_of(txn.query_one(select_xid()).await.unwrap());
        txn.commit().await.unwrap();
        let txn = conn.begin().await.unwrap();
        let aborted = xid_of(txn.query_one(select_xid()).await.unwrap());
        txn.rollback().await.unwrap();

        assert_eq!(
            fx.manifests
                .transaction_status(committed)
                .await
                .unwrap()
                .as_deref(),
            Some("committed")
        );
        assert_eq!(
            fx.manifests
                .transaction_status(aborted)
                .await
                .unwrap()
                .as_deref(),
            Some("aborted")
        );

        // A COMMIT that reported an error is settled by that status: a
        // swap of the two would withdraw the only live copy of retired
        // sources, or leave a duplicate beside live ones.
        let lost_reply = || {
            LogAggregatorError::Database(sea_orm::DbErr::Custom(
                "connection closed during COMMIT".to_string(),
            ))
        };
        assert!(matches!(
            fx.manifests.resolve_commit(committed, lost_reply()).await,
            Retirement::Retired
        ));
        assert!(matches!(
            fx.manifests.resolve_commit(aborted, lost_reply()).await,
            Retirement::NotApplied(_)
        ));
    }

    /// An earlier, interrupted pass left its merged chunk live. When a purge
    /// takes one of the sources while they are merged again, that chunk
    /// holds the purged lines too, and is withdrawn like one this pass made.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_refused_retirement_withdraws_an_earlier_merged_chunk() {
        let Some(fx) = SwapFixture::new("swap-refused-old-0000013").await else {
            return;
        };
        let merged = fx.interrupted_swap().await;
        let sink = Arc::new(PurgingSink {
            manifests: fx.manifests.clone(),
            victim: fx.sources[0].id,
            forgotten: Mutex::new(Vec::new()),
        });
        let report = fx
            .compactor()
            .with_line_index(sink.clone())
            .merge_group(fx.group().await)
            .await
            .unwrap();
        assert_eq!(report.chunks_out, 0, "{report:?}");
        let live_ids: HashSet<uuid::Uuid> = fx.live().await.iter().map(|m| m.id).collect();
        assert_eq!(
            live_ids,
            fx.sources[1..].iter().map(|m| m.id).collect::<HashSet<_>>(),
            "the earlier merged chunk is withdrawn; the sources the purge left stay"
        );
        assert_eq!(*sink.forgotten.lock().unwrap(), [merged.seq]);
    }

    /// Breaks the next `mark_indexed` (by renaming the column it writes)
    /// once the merged chunk is indexed.
    struct BreakMarkIndexedSink {
        db: Arc<DatabaseConnection>,
        forgotten: Mutex<Vec<i64>>,
    }

    impl BreakMarkIndexedSink {
        async fn rename(&self, from: &str, to: &str) {
            self.db
                .execute(Statement::from_string(
                    DbBackend::Postgres,
                    format!("ALTER TABLE log_chunks RENAME COLUMN {from} TO {to}"),
                ))
                .await
                .unwrap();
        }
    }

    #[async_trait::async_trait]
    impl LineIndexSink for BreakMarkIndexedSink {
        async fn index_chunk(
            &self,
            _seq: i64,
            _labels: &ChunkLabels,
            _segments: &[Arc<Vec<LogLine>>],
        ) -> Result<IndexOutcome, LogAggregatorError> {
            self.rename("indexed_at", "indexed_at_broken").await;
            Ok(IndexOutcome::Indexed)
        }

        async fn forget_chunks(&self, seqs: &[i64]) -> Result<(), LogAggregatorError> {
            self.forgotten.lock().unwrap().extend_from_slice(seqs);
            Ok(())
        }
    }

    /// A database error recording that the merged chunk was indexed comes
    /// before the sources are touched; the merged chunk is withdrawn so the
    /// lines are not left live twice.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_mark_indexed_withdraws_the_merged_chunk() {
        let Some(fx) = SwapFixture::new("swap-mark-indexed-000014").await else {
            return;
        };
        let sink = Arc::new(BreakMarkIndexedSink {
            db: fx.db.connection_arc(),
            forgotten: Mutex::new(Vec::new()),
        });
        let result = fx
            .compactor()
            .with_line_index(sink.clone())
            .merge_group(fx.group().await)
            .await;
        sink.rename("indexed_at_broken", "indexed_at").await;
        assert!(result.is_err(), "the failure is reported");
        let live_ids: HashSet<uuid::Uuid> = fx.live().await.iter().map(|m| m.id).collect();
        assert_eq!(
            live_ids,
            fx.source_ids().into_iter().collect::<HashSet<_>>(),
            "only the sources are live"
        );
        assert_eq!(
            sink.forgotten.lock().unwrap().len(),
            1,
            "the merged chunk's index rows are forgotten"
        );
    }

    /// A merged chunk whose row was tombstoned can no longer stand in for
    /// its sources: merging them again must keep them, not retire them in
    /// favour of a row nobody reads.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_tombstoned_merged_chunk_does_not_retire_its_sources() {
        let Some(fx) = SwapFixture::new("swap-tomb-0000000000007").await else {
            return;
        };
        let merged = fx.interrupted_swap().await;
        fx.set_live(&[merged.id], false).await;
        let report = fx.compactor().merge_group(fx.group().await).await.unwrap();
        assert_eq!(report.chunks_out, 0, "{report:?}");
        let live_ids: HashSet<uuid::Uuid> = fx.live().await.iter().map(|m| m.id).collect();
        assert_eq!(
            live_ids,
            fx.source_ids().into_iter().collect::<HashSet<_>>(),
            "every source is still live"
        );
    }

    /// While GC is deleting a withdrawn merged chunk (object first, then
    /// row), merging the same sources again must not write that object
    /// back: once the row is gone the next insert would publish a live row
    /// whose object GC just deleted.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_merge_whose_key_awaits_gc_writes_nothing() {
        let Some(fx) = SwapFixture::new("swap-gc-key-00000000015").await else {
            return;
        };
        let merged = fx.interrupted_swap().await;
        fx.set_live(&[merged.id], false).await;
        // GC has deleted the object and not yet the row.
        fx.storage.delete_chunk(&merged.storage_key).await.unwrap();
        let report = fx.compactor().merge_group(fx.group().await).await.unwrap();
        assert_eq!(report.chunks_out, 0, "{report:?}");
        assert!(
            !fx.storage.chunk_exists(&merged.storage_key).await.unwrap(),
            "the object under a tombstoned key is not written again"
        );
        let live_ids: HashSet<uuid::Uuid> = fx.live().await.iter().map(|m| m.id).collect();
        assert_eq!(
            live_ids,
            fx.source_ids().into_iter().collect::<HashSet<_>>(),
            "every source is still live"
        );
    }

    /// Retiring the sources queues their index forget in the same
    /// transaction, so a retirement whose COMMIT reply is lost still leaves
    /// the forget sweeper their rows; a refused one queues nothing.
    #[tokio::test]
    #[serial_test::serial]
    async fn retiring_sources_queues_their_index_forget_with_the_tombstones() {
        let Some(fx) = SwapFixture::new("swap-retire-queue-00016").await else {
            return;
        };
        fx.set_live(&[fx.sources[0].id], false).await;
        assert!(matches!(
            fx.manifests.retire_if_all_live(&fx.source_ids()).await,
            Retirement::Refused
        ));
        assert!(
            fx.manifests.pending_forgets(100).await.unwrap().is_empty(),
            "a refused retirement queues nothing"
        );

        fx.set_live(&[fx.sources[0].id], true).await;
        assert!(matches!(
            fx.manifests.retire_if_all_live(&fx.source_ids()).await,
            Retirement::Retired
        ));
        let queued: HashSet<i64> = fx
            .manifests
            .pending_forgets(100)
            .await
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(
            queued,
            fx.sources.iter().map(|m| m.seq).collect::<HashSet<_>>()
        );
    }

    /// Tombstones a source while the merge is indexed, as [`PurgingSink`]
    /// does, and makes the database refuse to tombstone the merged chunk.
    struct PurgeAndBlockWithdrawalSink {
        manifests: Arc<ManifestRepo>,
        db: Arc<DatabaseConnection>,
        victim: uuid::Uuid,
    }

    #[async_trait::async_trait]
    impl LineIndexSink for PurgeAndBlockWithdrawalSink {
        async fn index_chunk(
            &self,
            seq: i64,
            _labels: &ChunkLabels,
            _segments: &[Arc<Vec<LogLine>>],
        ) -> Result<IndexOutcome, LogAggregatorError> {
            self.manifests.mark_deleted(&[self.victim]).await?;
            self.db
                .execute(Statement::from_string(
                    DbBackend::Postgres,
                    "CREATE OR REPLACE FUNCTION block_withdrawal() RETURNS trigger \
                     LANGUAGE plpgsql AS $$ BEGIN \
                     RAISE EXCEPTION 'tombstoning chunk % is blocked', OLD.seq; END $$",
                ))
                .await?;
            self.db
                .execute(Statement::from_string(
                    DbBackend::Postgres,
                    format!(
                        "CREATE TRIGGER block_withdrawal BEFORE UPDATE ON log_chunks \
                         FOR EACH ROW WHEN (OLD.seq = {seq} AND NEW.deleted_at IS NOT NULL) \
                         EXECUTE FUNCTION block_withdrawal()"
                    ),
                ))
                .await?;
            Ok(IndexOutcome::Indexed)
        }

        async fn forget_chunks(&self, _seqs: &[i64]) -> Result<(), LogAggregatorError> {
            Ok(())
        }
    }

    /// A purge took a source mid-merge, so the merged chunk holds purged
    /// lines and must be withdrawn. When that withdrawal cannot be made the
    /// merge reports a failure instead of a clean skip.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_withdrawal_that_fails_after_a_refused_retirement_is_reported() {
        let Some(fx) = SwapFixture::new("swap-withdraw-fail-0017").await else {
            return;
        };
        let sink = Arc::new(PurgeAndBlockWithdrawalSink {
            manifests: fx.manifests.clone(),
            db: fx.db.connection_arc(),
            victim: fx.sources[0].id,
        });
        let result = fx
            .compactor()
            .with_line_index(sink)
            .merge_group(fx.group().await)
            .await;
        assert!(result.is_err(), "{result:?}");
    }

    #[derive(Default)]
    struct RecordingGcStorage {
        delete_calls: Mutex<Vec<String>>,
        failed_keys: HashSet<String>,
    }

    impl RecordingGcStorage {
        fn failing(keys: &[&str]) -> Self {
            Self {
                delete_calls: Mutex::new(Vec::new()),
                failed_keys: keys.iter().map(|key| (*key).to_string()).collect(),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.delete_calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl LogStorage for RecordingGcStorage {
        async fn write_chunk(&self, _key: &str, _data: &[u8]) -> Result<u64, LogAggregatorError> {
            panic!("gc test must not write objects")
        }

        async fn read_chunk(&self, _key: &str) -> Result<Vec<u8>, LogAggregatorError> {
            panic!("gc test must not read objects")
        }

        async fn read_chunk_range(
            &self,
            _key: &str,
            _start: u64,
            _end: Option<u64>,
        ) -> Result<Vec<u8>, LogAggregatorError> {
            panic!("gc test must not range-read objects")
        }

        async fn list_chunks(&self, _prefix: &str) -> Result<Vec<String>, LogAggregatorError> {
            panic!("gc test must not list objects")
        }

        async fn delete_chunk(&self, key: &str) -> Result<(), LogAggregatorError> {
            self.delete_calls.lock().unwrap().push(key.to_string());
            if self.failed_keys.contains(key) {
                return Err(LogAggregatorError::StorageConfiguration {
                    message: format!("injected delete failure for {key}"),
                });
            }
            Ok(())
        }

        async fn chunk_exists(&self, _key: &str) -> Result<bool, LogAggregatorError> {
            panic!("gc test must not check object existence")
        }
    }

    async fn gc_test_database() -> Option<(ContainerAsync<GenericImage>, Arc<DatabaseConnection>)> {
        let container = match GenericImage::new("postgres", "17-alpine")
            .with_wait_for(WaitFor::message_on_stderr(
                "database system is ready to accept connections",
            ))
            .with_env_var("POSTGRES_PASSWORD", "gc-test")
            .with_startup_timeout(Duration::from_secs(120))
            .with_test_labels()
            .start()
            .await
        {
            Ok(container) => container,
            Err(error) => {
                let message = error.to_string().to_lowercase();
                if message.contains("socket")
                    || message.contains("connection refused")
                    || message.contains("permission denied")
                    || message.contains("docker host")
                    || message.contains("daemon")
                {
                    eprintln!("Skipping compactor GC test: Docker unavailable: {error}");
                    return None;
                }
                panic!("compactor GC database startup failed: {error}");
            }
        };
        let port = container
            .get_host_port_ipv4(5432)
            .await
            .expect("Postgres port");
        let db = Arc::new(
            Database::connect(format!(
                "postgres://postgres:gc-test@127.0.0.1:{port}/postgres"
            ))
            .await
            .expect("connect to isolated compactor GC database"),
        );
        db.execute_unprepared(
            "CREATE TABLE log_chunks (\
                 id UUID PRIMARY KEY, \
                 storage_key TEXT NOT NULL, \
                 deleted_at TIMESTAMPTZ NULL\
             )",
        )
        .await
        .expect("create minimal log_chunks table");
        Some((container, db))
    }

    async fn remaining_gc_ids(db: &DatabaseConnection) -> Vec<uuid::Uuid> {
        let rows = db
            .query_all(Statement::from_string(
                DbBackend::Postgres,
                "SELECT id FROM log_chunks ORDER BY id",
            ))
            .await
            .expect("query remaining GC manifests");
        rows.into_iter()
            .map(|row| row.try_get("", "id").expect("remaining manifest UUID"))
            .collect()
    }

    #[tokio::test]
    async fn test_gc_once_groups_duplicate_keys_and_isolates_object_failures() {
        let Some((_container, db)) = gc_test_database().await else {
            return;
        };
        db.execute_unprepared(
            "INSERT INTO log_chunks (id, storage_key, deleted_at) VALUES \
             ('30000000-0000-0000-0000-000000000001', 'logs/gc/shared.zst', now() - interval '2 hours'), \
             ('30000000-0000-0000-0000-000000000002', 'logs/gc/shared.zst', now() - interval '3 hours'), \
             ('30000000-0000-0000-0000-000000000003', 'logs/gc/distinct.zst', now() - interval '4 hours')",
        )
        .await
        .expect("seed successful GC groups");
        let storage = Arc::new(RecordingGcStorage::default());
        let service = CompactorService::new(
            Arc::new(ManifestRepo::new(db.clone())),
            storage.clone(),
            None,
        );
        let report = service.gc_once().await;
        assert_eq!(
            (report.objects_deleted, report.rows_deleted, report.failed),
            (2, 3, 0),
            "two objects can own three manifests"
        );
        let mut calls = storage.calls();
        calls.sort();
        assert_eq!(calls, ["logs/gc/distinct.zst", "logs/gc/shared.zst"]);
        assert!(remaining_gc_ids(&db).await.is_empty());

        let failed_a = uuid::Uuid::from_u128(0x40000000000000000000000000000001);
        let failed_b = uuid::Uuid::from_u128(0x40000000000000000000000000000002);
        let protected_old = uuid::Uuid::from_u128(0x40000000000000000000000000000004);
        let protected_live = uuid::Uuid::from_u128(0x40000000000000000000000000000005);
        let protected_young = uuid::Uuid::from_u128(0x40000000000000000000000000000006);
        db.execute_unprepared(&format!(
            "INSERT INTO log_chunks (id, storage_key, deleted_at) VALUES \
             ('{failed_a}', 'logs/gc/fail.zst', now() - interval '2 hours'), \
             ('{failed_b}', 'logs/gc/fail.zst', now() - interval '3 hours'), \
             ('40000000-0000-0000-0000-000000000003', 'logs/gc/success.zst', now() - interval '4 hours'), \
             ('{protected_old}', 'logs/gc/live-protected.zst', now() - interval '5 hours'), \
             ('{protected_live}', 'logs/gc/live-protected.zst', NULL), \
             ('{protected_young}', 'logs/gc/young.zst', now() - interval '30 minutes')"
        ))
        .await
        .expect("seed failed and protected GC manifests");

        let storage = Arc::new(RecordingGcStorage::failing(&["logs/gc/fail.zst"]));
        let service = CompactorService::new(
            Arc::new(ManifestRepo::new(db.clone())),
            storage.clone(),
            None,
        );
        let report = service.gc_once().await;
        assert_eq!(
            (report.objects_deleted, report.rows_deleted, report.failed),
            (1, 1, 1),
            "failure is counted per object and its whole group is retained"
        );
        let mut calls = storage.calls();
        calls.sort();
        assert_eq!(
            calls,
            ["logs/gc/fail.zst", "logs/gc/success.zst"],
            "protected live/grace keys are never offered to storage"
        );
        assert_eq!(
            remaining_gc_ids(&db).await,
            vec![
                failed_a,
                failed_b,
                protected_old,
                protected_live,
                protected_young
            ]
        );
    }
}
