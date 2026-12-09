// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The background half of the spool: reads sealed segments in order and
//! writes their events through an [`ErrorEventWriter`].

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::segment;
use super::{SpoolRecord, SpoolShared, SpoolStatus};
use crate::services::error_ingestion_service::has_sdk_event_id;
use crate::services::types::CreateErrorEventData;

/// One event to write, with what the digester knows about where it came
/// from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpooledEvent {
    pub client_ip: Option<String>,
    pub event: CreateErrorEventData,
}

/// The events of one spool record, ready to store: each carries the time
/// the server accepted the record, and one without an SDK identity gets a
/// dedup key derived from the record's bytes and its position in it. A
/// segment replayed after a crash between storing and advancing the cursor
/// is then stored once, not twice. The key is a content hash rather than
/// the segment number, so two servers sharing a database never collide.
pub(super) fn spooled_events(record: SpoolRecord, frame: &[u8]) -> Vec<SpooledEvent> {
    use sha2::Digest;
    let frame_hash = hex::encode(sha2::Sha256::digest(frame));
    let received_at = record.received_at;
    let client_ip = record.client_ip;
    record
        .events
        .into_iter()
        .enumerate()
        .map(|(position, mut event)| {
            event.received_at = Some(received_at);
            if !has_sdk_event_id(&event) {
                event.dedup_key = Some(format!("spool:{frame_hash}:{position}"));
            }
            SpooledEvent {
                client_ip: client_ip.clone(),
                event,
            }
        })
        .collect()
}

/// What became of an event the writer accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    Stored,
    /// The same SDK event was already stored (a retry or a replay).
    Duplicate,
}

/// Why the writer could not store an event.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EventWriteError {
    /// The store cannot be reached. The event is retried until it can, and
    /// the attempt does not count towards the dead-letter limit.
    #[error("error event store unavailable for project {project_id}: {reason}")]
    Unavailable { project_id: i32, reason: String },
    /// The store refused this event. Retried up to `max_attempts`, then the
    /// event moves to the dead-letter area.
    #[error("error event for project {project_id} refused by the store: {reason}")]
    Rejected { project_id: i32, reason: String },
    /// The write lost a race with another one (deadlock, serialization
    /// failure). Retried with the batch after a backoff; it neither stops
    /// ingest for every project nor counts towards the dead-letter limit,
    /// up to [`CONTENDED_MAX_RETRIES`].
    #[error("error event write for project {project_id} lost a race in the store: {reason}")]
    Contended { project_id: i32, reason: String },
}

/// Retries a write that keeps losing races gets before it counts as a
/// refusal, so permanent contention cannot loop forever.
pub const CONTENDED_MAX_RETRIES: u32 = 16;

/// Passes in a row a whole batch may be refused before the refusals count
/// towards the dead-letter limit. A batch where every event is refused is
/// almost always the store (a full disk under an unknown code), not every
/// event at once; dead-lettering it would drop a burst within seconds.
pub const WHOLE_BATCH_REFUSAL_STALLS: u32 = 8;

/// Where the digester writes error events. Postgres is the one
/// implementation today; another store plugs in here without touching
/// ingest.
#[async_trait::async_trait]
pub trait ErrorEventWriter: Send + Sync {
    /// Write `events`; the results line up with the input by index.
    async fn write_batch(
        &self,
        events: &[SpooledEvent],
    ) -> Vec<Result<WriteOutcome, EventWriteError>>;

    /// Whether the store answers, probed while it is marked unavailable and
    /// nothing is waiting to be written.
    async fn is_available(&self) -> bool;
}

/// How long the digester waits between retries and polls. Tests shorten them.
#[derive(Debug, Clone)]
pub struct DigesterOptions {
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub idle_poll: Duration,
    pub disk_check_interval: Duration,
}

impl Default for DigesterOptions {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(30),
            idle_poll: Duration::from_secs(1),
            disk_check_interval: Duration::from_secs(5),
        }
    }
}

/// What one pass over the sealed segments did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DrainReport {
    pub segments: u64,
    pub written: u64,
    pub duplicates: u64,
    pub dead_lettered: u64,
    /// The pass stopped because the store is unavailable; the segment it
    /// was on stays on disk and resumes from its cursor.
    pub stalled: bool,
}

/// Dead-letter bytes kept before new poison records are dropped and only
/// counted, so a systematic failure cannot fill the disk twice over.
const DEAD_LETTER_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// A record that could not be written, kept for an operator to inspect.
#[derive(Debug, Serialize)]
struct DeadLetter<'a> {
    segment: u64,
    record: usize,
    reason: &'a str,
    attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    event: Option<&'a SpooledEvent>,
    /// A frame that did not decode, as lossy UTF-8.
    #[serde(skip_serializing_if = "Option::is_none")]
    raw: Option<String>,
}

pub struct SpoolDigester {
    shared: Arc<SpoolShared>,
    writer: Option<Arc<dyn ErrorEventWriter>>,
    options: DigesterOptions,
    backoff: Duration,
    dead_letter_bytes: u64,
    /// Passes in a row that stopped on a batch refused whole.
    batch_refusals: u32,
}

enum FlushResult {
    Done,
    Stalled,
}

impl SpoolDigester {
    pub(super) fn new(shared: Arc<SpoolShared>) -> Self {
        let dead_letter_bytes = dir_bytes(&shared.dir.join(segment::DEAD_LETTER_DIR));
        let options = DigesterOptions::default();
        Self {
            backoff: options.initial_backoff,
            shared,
            writer: None,
            options,
            dead_letter_bytes,
            batch_refusals: 0,
        }
    }

    /// Set the store events are written to. Must be called before
    /// [`Self::drain_once`] or [`Self::run`].
    pub fn with_writer(mut self, writer: Arc<dyn ErrorEventWriter>) -> Self {
        self.writer = Some(writer);
        self
    }

    pub fn with_options(mut self, options: DigesterOptions) -> Self {
        self.backoff = options.initial_backoff;
        self.options = options;
        self
    }

    /// Counters and current state.
    pub fn status(&self) -> SpoolStatus {
        super::status_of(&self.shared)
    }

    /// Run forever: drain sealed segments, back off while the store is
    /// unavailable, watch free disk.
    pub async fn run(mut self) {
        let mut last_disk_check: Option<tokio::time::Instant> = None;
        loop {
            if last_disk_check
                .is_none_or(|checked| checked.elapsed() >= self.options.disk_check_interval)
            {
                self.check_disk().await;
                last_disk_check = Some(tokio::time::Instant::now());
            }
            let report = self.drain_once().await;
            if report.stalled {
                tokio::time::sleep(self.next_backoff()).await;
                continue;
            }
            if !self.shared.database_available.load(Ordering::Acquire) {
                // Nothing is waiting, so nothing would notice the store come
                // back: probe it, or ingest would refuse events forever.
                if self.probe().await {
                    continue;
                }
                tokio::time::sleep(self.next_backoff()).await;
                continue;
            }
            if report.segments == 0 {
                tokio::select! {
                    _ = self.shared.sealed.notified() => {}
                    _ = tokio::time::sleep(self.options.idle_poll) => {}
                }
            }
        }
    }

    /// Ask the store whether it is back; mark it available if so.
    pub async fn probe(&mut self) -> bool {
        let Some(writer) = self.writer.clone() else {
            return false;
        };
        if writer.is_available().await {
            self.mark_available();
            true
        } else {
            false
        }
    }

    fn next_backoff(&mut self) -> Duration {
        let current = self.backoff;
        self.backoff = (self.backoff * 2).min(self.options.max_backoff);
        current
    }

    fn mark_available(&mut self) {
        if !self.shared.database_available.swap(true, Ordering::AcqRel) {
            tracing::info!("Error event store reachable again; ingest accepts events");
        }
        self.backoff = self.options.initial_backoff;
    }

    fn mark_unavailable(&self, reason: &str) {
        if self.shared.database_available.swap(false, Ordering::AcqRel) {
            tracing::warn!(%reason, "Error event store unavailable; ingest answers 503 until it is back");
        }
    }

    async fn check_disk(&self) {
        let dir = self.shared.dir.clone();
        let available = tokio::task::spawn_blocking(move || {
            temps_config::disk_status::disk_for_path(&dir).map(|disk| disk.available_bytes)
        })
        .await
        .ok()
        .flatten();
        if let Some(available) = available {
            self.shared
                .available_disk_bytes
                .store(available, Ordering::Relaxed);
            let low = disk_is_low(available, self.shared.limits.min_free_disk_bytes);
            if self.shared.disk_low.swap(low, Ordering::AcqRel) != low {
                if low {
                    tracing::warn!(
                        available_bytes = available,
                        min_free_bytes = self.shared.limits.min_free_disk_bytes,
                        "Free disk below the error spool floor; ingest answers 503"
                    );
                } else {
                    tracing::info!(
                        available_bytes = available,
                        "Free disk back above the error spool floor"
                    );
                }
            }
        }
    }

    /// Write every sealed segment on disk now, oldest first.
    pub async fn drain_once(&mut self) -> DrainReport {
        let mut report = DrainReport::default();
        let dir = self.shared.dir.clone();
        let segments = match segment::list_segments(&dir) {
            Ok(segments) => segments,
            Err(error) => {
                tracing::error!(spool_dir = %dir.display(), %error, "Could not list error spool segments");
                return report;
            }
        };
        for (seq, suffix, path) in segments {
            if suffix != segment::SEALED_SUFFIX {
                continue;
            }
            match self.digest_segment(seq, &path, &mut report).await {
                FlushResult::Done => report.segments += 1,
                FlushResult::Stalled => {
                    report.stalled = true;
                    break;
                }
            }
        }
        report
    }

    async fn digest_segment(
        &mut self,
        seq: u64,
        path: &Path,
        report: &mut DrainReport,
    ) -> FlushResult {
        let contents = match segment::read_segment(path) {
            Ok(contents) => contents,
            Err(error) => {
                tracing::error!(segment = seq, %error, "Could not read an error spool segment; retrying later");
                return FlushResult::Stalled;
            }
        };
        if contents.torn_bytes > 0 {
            tracing::warn!(
                segment = seq,
                torn_bytes = contents.torn_bytes,
                "Error spool segment ends in a torn record; it was never acknowledged and is dropped"
            );
            self.shared
                .stats
                .torn_bytes
                .fetch_add(contents.torn_bytes, Ordering::Relaxed);
        }
        let cursor_path = cursor_path(&self.shared.dir, seq);
        let start = read_cursor(&cursor_path);
        let batch_limit = self.shared.limits.batch_events.max(1);
        let mut pending: Vec<SpooledEvent> = Vec::new();
        let mut pending_from = start;
        for (index, frame) in contents.frames.iter().enumerate().skip(start) {
            match serde_json::from_slice::<SpoolRecord>(frame) {
                Ok(record) => {
                    pending.extend(spooled_events(record, frame));
                }
                Err(error) => {
                    let raw = String::from_utf8_lossy(frame).into_owned();
                    self.dead_letter(seq, index, &error.to_string(), 1, None, Some(raw));
                    report.dead_lettered += 1;
                }
            }
            if pending.len() >= batch_limit {
                let batch = std::mem::take(&mut pending);
                if let FlushResult::Stalled = self.flush(seq, pending_from, batch, report).await {
                    return FlushResult::Stalled;
                }
                pending_from = index + 1;
                write_cursor(&cursor_path, pending_from);
            }
        }
        if !pending.is_empty() {
            if let FlushResult::Stalled = self.flush(seq, pending_from, pending, report).await {
                return FlushResult::Stalled;
            }
        }
        let size = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
        // The cursor goes first. A crash between the two deletes then leaves
        // a segment without a cursor, replayed in full and deduplicated,
        // never a cursor that would make a later segment skip records.
        if let Err(error) = std::fs::remove_file(&cursor_path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::error!(segment = seq, %error, "Could not remove a digested error spool segment's cursor");
                return FlushResult::Stalled;
            }
        }
        if let Err(error) = std::fs::remove_file(path) {
            tracing::error!(segment = seq, %error, "Could not remove a digested error spool segment");
            return FlushResult::Stalled;
        }
        self.shared.bytes_on_disk.fetch_sub(
            size.min(self.shared.bytes_on_disk.load(Ordering::Acquire)),
            Ordering::AcqRel,
        );
        self.shared
            .stats
            .digested_segments
            .fetch_add(1, Ordering::Relaxed);
        // Segments are digested oldest first, and a stalled one stops the
        // pass: every segment below this one is gone too.
        self.shared
            .digested_below
            .fetch_max(seq + 1, Ordering::AcqRel);
        FlushResult::Done
    }

    /// Write `events`, retrying refusals up to `max_attempts` and stopping
    /// the pass on an outage.
    async fn flush(
        &mut self,
        seq: u64,
        record: usize,
        events: Vec<SpooledEvent>,
        report: &mut DrainReport,
    ) -> FlushResult {
        let Some(writer) = self.writer.clone() else {
            tracing::error!("Error spool digester has no writer; events stay on disk");
            return FlushResult::Stalled;
        };
        let shared = self.shared.clone();
        let stats = &shared.stats;
        let max_attempts = self.shared.limits.max_attempts.max(1);
        let mut attempts_of = vec![(0_u32, 0_u32); events.len()];
        let mut events = events;
        let mut first_round = true;
        let mut contention_backoff = self.options.initial_backoff;
        while !events.is_empty() {
            let mut retry = Vec::new();
            let mut unavailable: Option<String> = None;
            let mut contended = false;
            let results = writer.write_batch(&events).await;
            if first_round && events.len() > 1 {
                let refused_whole = results.len() == events.len()
                    && results
                        .iter()
                        .all(|result| matches!(result, Err(EventWriteError::Rejected { .. })));
                if refused_whole && self.batch_refusals < WHOLE_BATCH_REFUSAL_STALLS {
                    self.batch_refusals += 1;
                    let reason = results
                        .iter()
                        .find_map(|result| match result {
                            Err(error) => Some(error.to_string()),
                            Ok(_) => None,
                        })
                        .unwrap_or_default();
                    tracing::warn!(
                        segment = seq,
                        record,
                        events = events.len(),
                        stalls = self.batch_refusals,
                        %reason,
                        "Every event of an error spool batch was refused; treating it as a store problem and retrying later"
                    );
                    return FlushResult::Stalled;
                }
            }
            first_round = false;
            let mut results = results.into_iter();
            for (event, (attempts, races)) in events.into_iter().zip(attempts_of) {
                match results.next() {
                    Some(Ok(WriteOutcome::Stored)) => {
                        self.batch_refusals = 0;
                        report.written += 1;
                        stats.written_events.fetch_add(1, Ordering::Relaxed);
                    }
                    Some(Ok(WriteOutcome::Duplicate)) => {
                        self.batch_refusals = 0;
                        report.duplicates += 1;
                        stats.duplicate_events.fetch_add(1, Ordering::Relaxed);
                    }
                    Some(Err(EventWriteError::Unavailable { reason, .. })) => {
                        unavailable = Some(reason);
                        retry.push((event, (attempts, races)));
                    }
                    Some(Err(EventWriteError::Contended { reason, .. }))
                        if races < CONTENDED_MAX_RETRIES =>
                    {
                        tracing::debug!(segment = seq, record, %reason, "Error event write lost a race; retrying");
                        contended = true;
                        stats.retried_events.fetch_add(1, Ordering::Relaxed);
                        retry.push((event, (attempts, races + 1)));
                    }
                    Some(Err(
                        EventWriteError::Rejected { reason, .. }
                        | EventWriteError::Contended { reason, .. },
                    )) => {
                        let attempts = attempts + 1;
                        if attempts >= max_attempts {
                            self.dead_letter(seq, record, &reason, attempts, Some(&event), None);
                            report.dead_lettered += 1;
                        } else {
                            stats.retried_events.fetch_add(1, Ordering::Relaxed);
                            retry.push((event, (attempts, races)));
                        }
                    }
                    None => {
                        // A writer that answered fewer results than events:
                        // retry the rest rather than lose them.
                        retry.push((event, (attempts, races)));
                    }
                }
            }
            if let Some(reason) = unavailable {
                self.mark_unavailable(&reason);
                return FlushResult::Stalled;
            }
            if !retry.is_empty() {
                let wait = if contended {
                    let wait = contention_backoff;
                    contention_backoff = (contention_backoff * 2).min(self.options.max_backoff);
                    wait
                } else {
                    self.options.initial_backoff
                };
                tokio::time::sleep(wait).await;
            }
            (events, attempts_of) = retry.into_iter().unzip();
        }
        self.mark_available();
        FlushResult::Done
    }

    fn dead_letter(
        &mut self,
        seq: u64,
        record: usize,
        reason: &str,
        attempts: u32,
        event: Option<&SpooledEvent>,
        raw: Option<String>,
    ) {
        let stats = &self.shared.stats;
        tracing::error!(segment = seq, record, attempts, %reason, "Error event moved to the dead-letter area");
        let letter = DeadLetter {
            segment: seq,
            record,
            reason,
            attempts,
            event,
            raw,
        };
        let Ok(bytes) = serde_json::to_vec_pretty(&letter) else {
            stats.dead_letter_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if self.dead_letter_bytes + bytes.len() as u64 > DEAD_LETTER_MAX_BYTES {
            stats.dead_letter_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let event_id = event
            .and_then(|event| event.event.raw_sentry_event.as_ref())
            .and_then(|raw| raw.get("event_id"))
            .and_then(|id| id.as_str())
            .filter(|id| id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
            .map(|id| format!("-{id}"))
            .unwrap_or_default();
        let name = format!(
            "{seq:016}-{record:06}{event_id}-{}.json",
            stats.dead_lettered.load(Ordering::Relaxed)
        );
        let path = self.shared.dir.join(segment::DEAD_LETTER_DIR).join(name);
        match segment::write_private(&path, &bytes) {
            Ok(()) => {
                self.dead_letter_bytes += bytes.len() as u64;
                stats.dead_lettered.fetch_add(1, Ordering::Relaxed);
            }
            Err(error) => {
                tracing::error!(path = %path.display(), %error, "Could not write a dead-letter record");
                stats.dead_letter_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Whether `available` free bytes are below the floor.
pub(super) fn disk_is_low(available: u64, min_free: u64) -> bool {
    available < min_free
}

pub(super) fn cursor_path(dir: &Path, seq: u64) -> std::path::PathBuf {
    dir.join(format!("{seq:016}.{}", segment::CURSOR_SUFFIX))
}

/// The index of the first record of segment `seq` not yet written.
fn read_cursor(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

/// Record progress through a segment. Losing it only means records are
/// rewritten after a restart, which the store deduplicates, so a failure is
/// logged and not fatal.
fn write_cursor(path: &Path, next: usize) {
    if let Err(error) = segment::write_private(path, next.to_string().as_bytes()) {
        tracing::warn!(path = %path.display(), %error, "Could not record error spool progress");
    }
}

fn dir_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|entry| entry.metadata().ok())
                .map(|meta| meta.len())
                .sum()
        })
        .unwrap_or(0)
}
