// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Durable two-phase ingest for error events.
//!
//! The envelope handler never writes an error event to the database. It
//! appends the parsed events to an on-disk spool and answers the SDK once
//! the append is fsynced; a background digester later writes them through an
//! [`ErrorEventWriter`] in batches, with bounded concurrency.
//!
//! **Expected load.** A burst of tens of thousands of events from one broken
//! release, arriving faster than Postgres can group them. The request path
//! costs one JSON encode and one bounded channel send per envelope; fsyncs
//! are shared by every append that arrives while the previous one runs
//! (group commit), so a burst does not turn into one fsync per event.
//!
//! **Memory bound.** Appends waiting for their fsync are capped at
//! `spool_max_inflight_bytes` (32 MiB by default) plus at most
//! [`WRITER_QUEUE_RECORDS`] queued commands. The digester holds one segment
//! (at most [`MAX_SEGMENT_BYTES`] plus one record) and one batch of events.
//! Nothing grows with the length of the burst: the burst waits on disk,
//! capped at `spool_max_bytes`.
//!
//! **At saturation.** Ingest answers `503` with `Retry-After`, and counts the
//! refusal, when the in-flight budget or the writer queue is full, the spool
//! is at its disk cap, free disk is below `spool_min_free_disk_bytes`, or the
//! digester cannot reach the database. SDKs keep the event and retry; nothing
//! acknowledged is ever dropped. An event that keeps failing for a reason
//! other than an outage moves to a dead-letter directory and is counted.
//!
//! **Restart.** Every sealed or half-written segment found at startup is
//! replayed. A torn frame at the end of a segment was never acknowledged, so
//! it is dropped. A per-segment cursor keeps a restart from rewriting
//! records already written; rewrites that still happen are deduplicated by
//! the SDK event id.

mod digester;
mod postgres;
mod segment;
#[cfg(test)]
mod tests;

pub use digester::{
    DigesterOptions, DrainReport, ErrorEventWriter, EventWriteError, SpoolDigester, SpooledEvent,
    WriteOutcome,
};
pub use postgres::{enrich_error_event, PostgresErrorEventWriter};

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, Notify};

use super::types::CreateErrorEventData;

/// Commands the writer thread may have queued before ingest answers 503.
pub const WRITER_QUEUE_RECORDS: usize = 4096;
/// Size at which the writer seals its segment and starts the next one.
pub const MAX_SEGMENT_BYTES: u64 = 8 * 1024 * 1024;
/// Longest an append waits for its fsync before ingest answers 503.
const APPEND_ACK_TIMEOUT: Duration = Duration::from_secs(10);
/// Commands the writer drains into one write and one fsync.
const GROUP_COMMIT_MAX: usize = 512;

/// The spool's caps, from the `error_ingest` settings section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpoolLimits {
    pub max_spool_bytes: u64,
    pub max_inflight_bytes: usize,
    pub min_free_disk_bytes: u64,
    pub batch_events: usize,
    pub batch_max_age: Duration,
    pub concurrency: usize,
    pub max_attempts: u32,
}

impl From<&temps_config::ErrorIngestSettings> for SpoolLimits {
    fn from(settings: &temps_config::ErrorIngestSettings) -> Self {
        let settings = settings.clamped();
        Self {
            max_spool_bytes: settings.spool_max_bytes,
            max_inflight_bytes: usize::try_from(settings.spool_max_inflight_bytes)
                .unwrap_or(usize::MAX),
            min_free_disk_bytes: settings.spool_min_free_disk_bytes,
            batch_events: settings.batch_events as usize,
            batch_max_age: Duration::from_millis(settings.batch_max_age_ms),
            concurrency: settings.concurrency as usize,
            max_attempts: settings.max_attempts,
        }
    }
}

impl Default for SpoolLimits {
    fn default() -> Self {
        Self::from(&temps_config::ErrorIngestSettings::default())
    }
}

impl SpoolLimits {
    /// Seal segments at a quarter of the disk cap, so a full spool is never
    /// one undigestible segment.
    fn segment_max_bytes(&self) -> u64 {
        MAX_SEGMENT_BYTES.min((self.max_spool_bytes / 4).max(64 * 1024))
    }
}

/// One acknowledged envelope's worth of error events, as stored on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpoolRecord {
    pub project_id: i32,
    /// The client address the events arrived from, resolved through the
    /// trusted-proxy rules; the digester geolocates it.
    #[serde(default)]
    pub client_ip: Option<String>,
    pub received_at: DateTime<Utc>,
    pub events: Vec<CreateErrorEventData>,
}

impl SpoolRecord {
    pub fn new(
        project_id: i32,
        client_ip: Option<String>,
        events: Vec<CreateErrorEventData>,
    ) -> Self {
        Self {
            project_id,
            client_ip,
            received_at: Utc::now(),
            events,
        }
    }

    /// Whether the digester has anything to do with this record.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

/// Why the spool refused an append. Every refusal is retryable: the SDK is
/// answered 503 with [`SpoolRejection::retry_after_secs`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SpoolRejection {
    #[error("error ingest spool for project {project_id} is refusing events: {available_bytes} bytes free on disk, below the {min_free_bytes}-byte floor")]
    DiskLow {
        project_id: i32,
        available_bytes: u64,
        min_free_bytes: u64,
    },
    #[error("error ingest spool for project {project_id} is full: {used_bytes} of {limit_bytes} bytes used, record of {record_bytes} bytes refused")]
    SpoolFull {
        project_id: i32,
        used_bytes: u64,
        limit_bytes: u64,
        record_bytes: u64,
    },
    #[error("error ingest spool for project {project_id} is saturated: appends waiting for disk exceed {limit_bytes} bytes or {WRITER_QUEUE_RECORDS} records")]
    Saturated { project_id: i32, limit_bytes: usize },
    #[error("error ingest spool writer has stopped; record for project {project_id} refused")]
    WriterStopped { project_id: i32 },
    #[error("error ingest spool could not write the record for project {project_id}: {reason}")]
    WriteFailed { project_id: i32, reason: String },
    #[error("error ingest spool did not confirm the record for project {project_id} within {timeout_ms} ms")]
    AckTimeout { project_id: i32, timeout_ms: u64 },
    #[error("error ingest spool could not encode the record for project {project_id}: {reason}")]
    Encode { project_id: i32, reason: String },
}

impl SpoolRejection {
    /// Seconds the SDK should wait before retrying.
    pub fn retry_after_secs(&self) -> u64 {
        match self {
            Self::Saturated { .. } | Self::AckTimeout { .. } => 1,
            Self::SpoolFull { .. } => 10,
            Self::WriterStopped { .. } => 30,
            Self::WriteFailed { .. } | Self::Encode { .. } => 30,
            Self::DiskLow { .. } => 60,
        }
    }

    /// Whether the refusal is the server's fault and not a capacity limit;
    /// the handler logs those as errors.
    pub fn is_fault(&self) -> bool {
        match self {
            Self::WriterStopped { .. } | Self::WriteFailed { .. } | Self::Encode { .. } => true,
            Self::DiskLow { .. }
            | Self::SpoolFull { .. }
            | Self::Saturated { .. }
            | Self::AckTimeout { .. } => false,
        }
    }
}

/// Failure to open the spool at startup.
#[derive(Debug, thiserror::Error)]
pub enum SpoolError {
    #[error("error ingest spool directory {path} could not be prepared: {source}")]
    Directory {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("error ingest spool segment {path} could not be read or removed: {source}")]
    Segment {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("error ingest spool writer thread could not start: {source}")]
    WriterThread {
        #[source]
        source: std::io::Error,
    },
}

/// Counters of the spool since the process started.
#[derive(Debug, Default)]
pub struct SpoolStats {
    pub accepted_records: AtomicU64,
    pub accepted_events: AtomicU64,
    pub rejected_saturated: AtomicU64,
    pub rejected_spool_full: AtomicU64,
    pub rejected_disk_low: AtomicU64,
    pub rejected_write_failed: AtomicU64,
    pub written_events: AtomicU64,
    pub duplicate_events: AtomicU64,
    pub retried_events: AtomicU64,
    pub dead_lettered: AtomicU64,
    pub dead_letter_dropped: AtomicU64,
    pub torn_bytes: AtomicU64,
    pub replayed_segments: AtomicU64,
    pub digested_segments: AtomicU64,
}

/// A snapshot of the spool for the status endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub struct SpoolStatus {
    /// Bytes of acknowledged events waiting on disk for the digester.
    pub spool_bytes: u64,
    /// Disk cap of the spool, in bytes.
    pub spool_max_bytes: u64,
    /// Bytes of appends waiting for their fsync.
    pub inflight_bytes: u64,
    /// Whether the digester can reach the database. While it cannot, the
    /// events already in the spool wait there and are stored once it is
    /// back; new SDK requests are refused with 503 (and retried) unless
    /// their DSN key was checked moments before, since checking one reads
    /// the database.
    pub database_available: bool,
    /// Whether free disk is below the configured floor. Ingest answers 503
    /// while it is.
    pub disk_low: bool,
    pub accepted_records: u64,
    pub accepted_events: u64,
    pub rejected_saturated: u64,
    pub rejected_spool_full: u64,
    pub rejected_disk_low: u64,
    pub rejected_write_failed: u64,
    pub written_events: u64,
    pub duplicate_events: u64,
    pub retried_events: u64,
    pub dead_lettered: u64,
    pub dead_letter_dropped: u64,
    pub torn_bytes: u64,
    pub replayed_segments: u64,
    pub digested_segments: u64,
}

/// State shared by the handle, the writer thread and the digester.
pub(crate) struct SpoolShared {
    pub(crate) dir: PathBuf,
    pub(crate) limits: SpoolLimits,
    pub(crate) bytes_on_disk: AtomicU64,
    /// Disk bytes of appends accepted but not yet acknowledged, reserved
    /// against `max_spool_bytes` so concurrent appends cannot all fit into
    /// the same remaining space.
    pub(crate) reserved_disk_bytes: AtomicU64,
    pub(crate) inflight_bytes: AtomicUsize,
    pub(crate) database_available: AtomicBool,
    pub(crate) disk_low: AtomicBool,
    pub(crate) available_disk_bytes: AtomicU64,
    pub(crate) stats: SpoolStats,
    /// Woken when a segment is sealed.
    pub(crate) sealed: Notify,
    /// Every record appended so far is in a segment numbered below this.
    pub(crate) appended_below: AtomicU64,
    /// Every segment numbered below this has been digested.
    pub(crate) digested_below: AtomicU64,
}

enum WriterCommand {
    Append {
        payload: Vec<u8>,
        ack: oneshot::Sender<Result<(), String>>,
        /// The append's memory and disk reservations. They travel with the
        /// queued record, so an append that times out or is cancelled while
        /// the record waits for the writer still holds its share of the caps
        /// until the writer has handled it.
        reservation: Reservation,
    },
    Seal {
        ack: oneshot::Sender<()>,
    },
}

/// The ingest side of the spool: cheap to clone, held by the handlers.
#[derive(Clone)]
pub struct ErrorSpool {
    shared: Arc<SpoolShared>,
    sender: SyncSender<WriterCommand>,
}

/// An append's share of the in-flight memory budget and of the spool's disk
/// cap, returned when it is dropped: by the writer once it has handled the
/// record, or by `append` when the record never reached the writer's queue.
/// On success the writer has already counted the bytes in `bytes_on_disk`,
/// so for that moment they count twice: the caps err on the side of
/// refusing, never of passing.
struct Reservation {
    shared: Arc<SpoolShared>,
    memory: usize,
    disk: u64,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.shared
            .inflight_bytes
            .fetch_sub(self.memory, Ordering::AcqRel);
        self.shared
            .reserved_disk_bytes
            .fetch_sub(self.disk, Ordering::AcqRel);
    }
}

impl ErrorSpool {
    /// Open (or create) the spool in `dir`, replay what a previous run left
    /// and start the writer thread. The digester is returned separately so
    /// the caller decides where it runs.
    pub fn open(
        dir: impl Into<PathBuf>,
        limits: SpoolLimits,
    ) -> Result<(Self, SpoolDigester), SpoolError> {
        let dir = dir.into();
        for path in [dir.clone(), dir.join(segment::DEAD_LETTER_DIR)] {
            segment::make_private_dir(&path)
                .map_err(|source| SpoolError::Directory { path, source })?;
        }
        let segments = segment::list_segments(&dir).map_err(|source| SpoolError::Directory {
            path: dir.clone(),
            source,
        })?;
        let orphans =
            segment::remove_orphan_cursors(&dir).map_err(|source| SpoolError::Directory {
                path: dir.clone(),
                source,
            })?;
        if orphans > 0 {
            tracing::warn!(
                spool_dir = %dir.display(),
                cursors = orphans,
                "Removed error spool cursors left without their segment by a crash"
            );
        }
        // Numbers are never reused, even once the spool is empty: an old
        // cursor or dead letter never names a new segment.
        let mut next_seq = segment::highest_used_seq(&dir)
            .map_err(|source| SpoolError::Directory {
                path: dir.clone(),
                source,
            })?
            .saturating_add(1);
        let mut replayed = 0_u64;
        for (seq, suffix, path) in &segments {
            next_seq = next_seq.max(seq + 1);
            // A segment the previous process was still appending to holds
            // acknowledged events: seal it so the digester replays it.
            if suffix == segment::OPEN_SUFFIX {
                segment::seal(&dir, *seq).map_err(|source| SpoolError::Segment {
                    path: path.clone(),
                    source,
                })?;
            }
            replayed += 1;
        }
        let bytes_on_disk =
            segment::segment_bytes(&dir).map_err(|source| SpoolError::Directory {
                path: dir.clone(),
                source,
            })?;
        if replayed > 0 {
            tracing::info!(
                spool_dir = %dir.display(),
                segments = replayed,
                bytes = bytes_on_disk,
                "Replaying error events acknowledged before the last shutdown"
            );
        }
        let shared = Arc::new(SpoolShared {
            dir: dir.clone(),
            limits,
            bytes_on_disk: AtomicU64::new(bytes_on_disk),
            reserved_disk_bytes: AtomicU64::new(0),
            inflight_bytes: AtomicUsize::new(0),
            database_available: AtomicBool::new(true),
            disk_low: AtomicBool::new(false),
            available_disk_bytes: AtomicU64::new(u64::MAX),
            stats: SpoolStats::default(),
            sealed: Notify::new(),
            appended_below: AtomicU64::new(next_seq),
            digested_below: AtomicU64::new(
                segments
                    .iter()
                    .map(|(seq, _, _)| *seq)
                    .min()
                    .unwrap_or(next_seq),
            ),
        });
        shared
            .stats
            .replayed_segments
            .store(replayed, Ordering::Relaxed);
        let (sender, receiver) = std::sync::mpsc::sync_channel(WRITER_QUEUE_RECORDS);
        let writer_shared = shared.clone();
        std::thread::Builder::new()
            .name("error-spool-writer".into())
            .spawn(move || run_writer(writer_shared, receiver, next_seq))
            .map_err(|source| SpoolError::WriterThread { source })?;
        let digester = SpoolDigester::new(shared.clone());
        Ok((Self { shared, sender }, digester))
    }

    /// Append `record` and wait until it is on disk. `Ok` means the events
    /// survive a crash; the caller may acknowledge them.
    pub async fn append(&self, record: &SpoolRecord) -> Result<(), SpoolRejection> {
        let shared = self.shared.as_ref();
        let project_id = record.project_id;
        let stats = &shared.stats;
        if shared.disk_low.load(Ordering::Acquire) {
            stats.rejected_disk_low.fetch_add(1, Ordering::Relaxed);
            return Err(SpoolRejection::DiskLow {
                project_id,
                available_bytes: shared.available_disk_bytes.load(Ordering::Relaxed),
                min_free_bytes: shared.limits.min_free_disk_bytes,
            });
        }
        let payload = serde_json::to_vec(record).map_err(|error| SpoolRejection::Encode {
            project_id,
            reason: error.to_string(),
        })?;
        let record_bytes = payload.len() as u64 + segment::FRAME_HEADER_BYTES;
        // Reserve the record's disk bytes in one atomic step against what
        // is on disk plus what other appends have reserved, so a burst of
        // concurrent appends cannot all pass against the same free space.
        let limit_bytes = shared.limits.max_spool_bytes;
        let mut used_bytes = 0;
        if shared
            .reserved_disk_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |reserved| {
                used_bytes = shared
                    .bytes_on_disk
                    .load(Ordering::Acquire)
                    .saturating_add(reserved);
                (used_bytes.saturating_add(record_bytes) <= limit_bytes)
                    .then_some(reserved + record_bytes)
            })
            .is_err()
        {
            stats.rejected_spool_full.fetch_add(1, Ordering::Relaxed);
            return Err(SpoolRejection::SpoolFull {
                project_id,
                used_bytes,
                limit_bytes,
                record_bytes,
            });
        }
        let mut reservation = Reservation {
            shared: self.shared.clone(),
            memory: 0,
            disk: record_bytes,
        };
        // Reserve the bytes only if they fit, in one atomic step, so a
        // refused append never makes a concurrent one look over the budget.
        let reserve = payload.len();
        let budget = shared.limits.max_inflight_bytes;
        let saturated = || {
            stats.rejected_saturated.fetch_add(1, Ordering::Relaxed);
            SpoolRejection::Saturated {
                project_id,
                limit_bytes: budget,
            }
        };
        if shared
            .inflight_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |inflight| {
                let next = inflight.checked_add(reserve)?;
                (next <= budget).then_some(next)
            })
            .is_err()
        {
            return Err(saturated());
        }
        reservation.memory = reserve;
        let (ack, acked) = oneshot::channel();
        match self.sender.try_send(WriterCommand::Append {
            payload,
            ack,
            reservation,
        }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => return Err(saturated()),
            Err(TrySendError::Disconnected(_)) => {
                stats.rejected_write_failed.fetch_add(1, Ordering::Relaxed);
                return Err(SpoolRejection::WriterStopped { project_id });
            }
        }
        match tokio::time::timeout(APPEND_ACK_TIMEOUT, acked).await {
            Ok(Ok(Ok(()))) => {
                stats.accepted_records.fetch_add(1, Ordering::Relaxed);
                stats
                    .accepted_events
                    .fetch_add(record.events.len() as u64, Ordering::Relaxed);
                Ok(())
            }
            Ok(Ok(Err(reason))) => {
                stats.rejected_write_failed.fetch_add(1, Ordering::Relaxed);
                Err(SpoolRejection::WriteFailed { project_id, reason })
            }
            Ok(Err(_)) => {
                stats.rejected_write_failed.fetch_add(1, Ordering::Relaxed);
                Err(SpoolRejection::WriterStopped { project_id })
            }
            Err(_) => {
                stats.rejected_write_failed.fetch_add(1, Ordering::Relaxed);
                Err(SpoolRejection::AckTimeout {
                    project_id,
                    timeout_ms: APPEND_ACK_TIMEOUT.as_millis() as u64,
                })
            }
        }
    }

    /// Seal the segment being written so the digester can read it now
    /// instead of after `batch_max_age`. Used by shutdown and tests.
    pub async fn seal(&self) {
        let (ack, sealed) = oneshot::channel();
        // A full queue seals by age anyway; a stopped writer has nothing open.
        if self.sender.try_send(WriterCommand::Seal { ack }).is_ok() {
            let _ = sealed.await;
        }
    }

    /// The spool directory.
    pub fn dir(&self) -> &Path {
        &self.shared.dir
    }

    /// Counters and current state, for the status endpoint.
    pub fn status(&self) -> SpoolStatus {
        status_of(&self.shared)
    }

    /// A mark past every event acknowledged so far: once
    /// [`Self::digested`] says so for it, each of those events is stored
    /// or dead-lettered.
    pub fn appended_mark(&self) -> u64 {
        self.shared.appended_below.load(Ordering::Acquire)
    }

    /// Whether every event acknowledged before `mark` was taken has been
    /// through the digester.
    pub fn digested(&self, mark: u64) -> bool {
        self.shared.digested_below.load(Ordering::Acquire) >= mark
    }
}

pub(crate) fn status_of(shared: &SpoolShared) -> SpoolStatus {
    let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
    let stats = &shared.stats;
    SpoolStatus {
        spool_bytes: shared.bytes_on_disk.load(Ordering::Relaxed),
        spool_max_bytes: shared.limits.max_spool_bytes,
        inflight_bytes: shared.inflight_bytes.load(Ordering::Relaxed) as u64,
        database_available: shared.database_available.load(Ordering::Relaxed),
        disk_low: shared.disk_low.load(Ordering::Relaxed),
        accepted_records: read(&stats.accepted_records),
        accepted_events: read(&stats.accepted_events),
        rejected_saturated: read(&stats.rejected_saturated),
        rejected_spool_full: read(&stats.rejected_spool_full),
        rejected_disk_low: read(&stats.rejected_disk_low),
        rejected_write_failed: read(&stats.rejected_write_failed),
        written_events: read(&stats.written_events),
        duplicate_events: read(&stats.duplicate_events),
        retried_events: read(&stats.retried_events),
        dead_lettered: read(&stats.dead_lettered),
        dead_letter_dropped: read(&stats.dead_letter_dropped),
        torn_bytes: read(&stats.torn_bytes),
        replayed_segments: read(&stats.replayed_segments),
        digested_segments: read(&stats.digested_segments),
    }
}

/// The segment the writer is appending to.
struct ActiveSegment {
    seq: u64,
    file: std::fs::File,
    bytes: u64,
    opened_at: Instant,
}

/// The writer thread: group-commits appends, seals segments by size and age.
/// Blocking file I/O lives here so it never stalls an async worker.
fn run_writer(shared: Arc<SpoolShared>, receiver: Receiver<WriterCommand>, mut next_seq: u64) {
    let seal_age = shared.limits.batch_max_age;
    let segment_max = shared.limits.segment_max_bytes();
    let mut active: Option<ActiveSegment> = None;
    let mut pending = PendingSeals::default();
    loop {
        let mut wait = match &active {
            Some(segment) => seal_age.saturating_sub(segment.opened_at.elapsed()),
            None => Duration::from_secs(3600),
        };
        if !pending.is_empty() {
            wait = wait.min(SEAL_RETRY_INTERVAL);
        }
        let first = match receiver.recv_timeout(wait) {
            Ok(command) => command,
            Err(RecvTimeoutError::Timeout) => {
                // Sealing the active segment retries the pending ones first.
                seal_active(&shared, &mut active, &mut pending);
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => {
                seal_active(&shared, &mut active, &mut pending);
                return;
            }
        };
        let mut commands = vec![first];
        while commands.len() < GROUP_COMMIT_MAX {
            match receiver.try_recv() {
                Ok(command) => commands.push(command),
                Err(_) => break,
            }
        }
        let mut acks = Vec::with_capacity(commands.len());
        let mut held = Vec::with_capacity(commands.len());
        let mut seal_acks = Vec::new();
        let mut failure: Option<String> = None;
        for command in commands {
            match command {
                WriterCommand::Seal { ack } => seal_acks.push(ack),
                WriterCommand::Append {
                    payload,
                    ack,
                    reservation,
                } => {
                    // Returned once this group's acks are sent.
                    held.push(reservation);
                    if let Some(reason) = &failure {
                        let _ = ack.send(Err(reason.clone()));
                        continue;
                    }
                    if active.is_none() {
                        // The directory is synced before the first append is
                        // acknowledged, so a host crash cannot lose the new
                        // segment's entry with acknowledged events in it.
                        let opened = segment::write_high_water(&shared.dir, next_seq)
                            .and_then(|()| segment::open_for_append(&shared.dir, next_seq))
                            .and_then(|file| segment::sync_dir(&shared.dir).map(|()| file));
                        match opened {
                            Ok(file) => {
                                active = Some(ActiveSegment {
                                    seq: next_seq,
                                    file,
                                    bytes: 0,
                                    opened_at: Instant::now(),
                                });
                                next_seq += 1;
                                // Before the first append to it is acknowledged.
                                shared.appended_below.store(next_seq, Ordering::Release);
                            }
                            Err(error) => {
                                let reason = format!(
                                    "could not open spool segment {next_seq} in {}: {error}",
                                    shared.dir.display()
                                );
                                let _ = ack.send(Err(reason.clone()));
                                failure = Some(reason);
                                continue;
                            }
                        }
                    }
                    let Some(segment) = active.as_mut() else {
                        continue;
                    };
                    match segment::write_frame(&mut segment.file, &payload) {
                        Ok(written) => {
                            segment.bytes += written;
                            shared.bytes_on_disk.fetch_add(written, Ordering::AcqRel);
                            acks.push(ack);
                        }
                        Err(error) => {
                            let reason = format!(
                                "could not append to spool segment {}: {error}",
                                segment.seq
                            );
                            let _ = ack.send(Err(reason.clone()));
                            failure = Some(reason);
                        }
                    }
                }
            }
        }
        // One fsync for every append of the group.
        if let Some(segment) = active.as_mut() {
            if failure.is_none() && !acks.is_empty() {
                if let Err(error) = segment.file.sync_data() {
                    failure = Some(format!(
                        "could not fsync spool segment {}: {error}",
                        segment.seq
                    ));
                }
            }
        }
        match &failure {
            None => {
                for ack in acks {
                    let _ = ack.send(Ok(()));
                }
            }
            Some(reason) => {
                tracing::error!(spool_dir = %shared.dir.display(), %reason, "Error ingest spool write failed; the SDK is told to retry");
                for ack in acks {
                    let _ = ack.send(Err(reason.clone()));
                }
            }
        }
        // A failed write may leave a torn frame: start a new segment so
        // later records never sit behind it. Age is checked here too: under
        // a queue that is never empty the receive above never times out.
        let due = active.as_ref().is_some_and(|segment| {
            segment_due(
                segment.bytes,
                segment.opened_at.elapsed(),
                segment_max,
                seal_age,
            )
        });
        if failure.is_some() || due || !seal_acks.is_empty() || !pending.is_empty() {
            seal_active(&shared, &mut active, &mut pending);
        }
        for ack in seal_acks {
            let _ = ack.send(());
        }
        drop(held);
    }
}

/// Whether a segment of `bytes`, open for `age`, is sealed now: when it is
/// full, or old enough that its events must reach the digester.
fn segment_due(bytes: u64, age: Duration, segment_max: u64, seal_age: Duration) -> bool {
    bytes >= segment_max || age >= seal_age
}

/// How often the writer retries a segment it could not seal.
const SEAL_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Segments closed for appends but not yet renamed to sealed, oldest first.
/// A seal that fails (a full disk refuses the rename) stays here and is
/// retried, so the events in it, already acknowledged, reach the digester
/// once the cause clears instead of waiting for the next restart.
#[derive(Default)]
struct PendingSeals {
    seqs: std::collections::VecDeque<u64>,
    /// Set while sealing fails, so the error is logged once, not per retry.
    failing_since: Option<Instant>,
}

impl PendingSeals {
    fn is_empty(&self) -> bool {
        self.seqs.is_empty()
    }
}

/// Close the active segment for appends and seal it, after every segment
/// still waiting to be sealed.
fn seal_active(
    shared: &SpoolShared,
    active: &mut Option<ActiveSegment>,
    pending: &mut PendingSeals,
) {
    if let Some(segment) = active.take() {
        drop(segment.file);
        pending.seqs.push_back(segment.seq);
    }
    seal_pending(&shared.dir, &shared.sealed, pending);
}

/// Seal the pending segments in order, stopping at the first that fails so
/// a later segment never reaches the digester before an earlier one.
fn seal_pending(dir: &Path, sealed: &Notify, pending: &mut PendingSeals) {
    while let Some(&seq) = pending.seqs.front() {
        match seal_segment(dir, seq) {
            Ok(()) => {
                pending.seqs.pop_front();
                sealed.notify_one();
            }
            Err(error) => {
                if pending.failing_since.is_none() {
                    tracing::error!(
                        spool_dir = %dir.display(),
                        segment = seq,
                        waiting = pending.seqs.len(),
                        %error,
                        "Could not seal an error spool segment; retrying every second"
                    );
                    pending.failing_since = Some(Instant::now());
                }
                return;
            }
        }
    }
    if let Some(since) = pending.failing_since.take() {
        tracing::info!(
            spool_dir = %dir.display(),
            failed_for_ms = since.elapsed().as_millis() as u64,
            "Error spool segments sealed again"
        );
    }
}

/// Seal one segment. Once the open file is gone the rename went through:
/// its directory sync may have failed, and the digester may already have
/// stored and removed the sealed file, so the segment counts as sealed
/// either way and never holds back the ones after it.
fn seal_segment(dir: &Path, seq: u64) -> std::io::Result<()> {
    match segment::seal(dir, seq) {
        Ok(()) => Ok(()),
        Err(error) if !segment::segment_path(dir, seq, segment::OPEN_SUFFIX).exists() => {
            tracing::warn!(
                spool_dir = %dir.display(),
                segment = seq,
                %error,
                "An error spool segment was renamed already (its directory sync failed, or it has been stored since); counting it as sealed"
            );
            Ok(())
        }
        Err(error) => Err(error),
    }
}
