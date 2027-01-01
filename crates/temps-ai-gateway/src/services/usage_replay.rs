// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Usage rows of finished requests that could not be written when the
//! request finished, kept until the database takes them.
//!
//! A reply is paid for whether or not its row is written, and the row is what
//! budgets, limits and reports read. So a row the database refused is not
//! dropped: it is queued here, with its timestamp and a unique write id fixed,
//! and a background task writes it once the database is back. A row is written
//! only under a lock on its id and if no row has that id, so one whose insert
//! committed, or still runs, though its reply was lost is not written twice
//! (`usage_row_insert` in [`crate::services::usage_service`]). While a paid row
//! of the current month waits, its
//! cost counts against the project's budget and the project's paid requests
//! are refused (see [`crate::services::budget_reservation::UnrecordedSpend`]).
//!
//! The queue is also kept in a journal file under the data directory, so the
//! rows, and the spend they hold, survive a restart: the journal is read back
//! at startup ([`crate::services::AiLimitsService::resume_unwritten_usage`]).
//! Each queued row appends one line and each row written or given up on
//! appends another; the file is rewritten with only the waiting rows when it
//! grows past a bound, and removed once none waits. Writes to it happen only
//! while the database refuses usage rows, on a thread of their own fed by a
//! bounded channel, so neither the queue's lock nor a Tokio worker ever waits
//! on the disk. When that channel is full, or a write fails, the next change
//! (or the next failed replay) rewrites the journal whole from the queue.
//!
//! A journal that cannot be read at startup is never overwritten: it is set
//! aside under another name and read again at the next startup. If it cannot
//! even be set aside, it is left as it is and this run keeps its rows in
//! memory only.
//!
//! The queue has two limits: [`MAX_WAITING_ROWS`] rows and
//! [`MAX_WAITING_BYTES`] of journal lines. The journal holds at most twice
//! those bytes: it is rewritten instead of growing past them. A row that
//! arrives with the queue full is given up on, and so is one whose own
//! content the database can never store, and one the database keeps refusing
//! while it takes others, after [`MAX_ROW_FAILURES`] passes, so one bad row
//! cannot stall the rest. Every row given up on is logged in full at `error`
//! level so it can be reconciled, counted in [`UnwrittenUsageStatus`], which
//! the AI limits page shows, and its cost stays counted against the project's
//! budget for the month, or until Temps restarts: nothing records it on disk.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{BufRead, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use chrono::{DateTime, SubsecRound, Utc};
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};
use utoipa::ToSchema;

use crate::services::budget_reservation::UnrecordedSpend;
use crate::services::usage_service::AiRequestContext;
use crate::types::PromptTokensDetails;

/// Rows kept at most. A row that arrives with the queue full is given up on
/// (logged), its cost counted against the project's budget for the month.
pub(crate) const MAX_WAITING_ROWS: usize = 4_096;
/// Bytes their journal lines take at most together. A row is a few hundred
/// bytes; only one with very long caller-supplied labels comes near this
/// before [`MAX_WAITING_ROWS`] does.
pub(crate) const MAX_WAITING_BYTES: usize = 16 * 1024 * 1024;
/// Longest journal line written or read.
const MAX_LINE_BYTES: usize = 1024 * 1024;
/// Passes in which the database refused a row while it took others, after
/// which the row is given up on.
pub(crate) const MAX_ROW_FAILURES: u32 = 5;
/// Writes failing in a row, with none succeeding, that end a pass early: the
/// database is down, not refusing one row.
pub(crate) const FAILURES_ENDING_A_PASS: usize = 3;
/// Journal lines kept before the journal is rewritten with the waiting rows.
const MAX_JOURNAL_LINES: usize = MAX_WAITING_ROWS * 4;
/// Journal bytes kept before it is rewritten likewise.
const MAX_JOURNAL_BYTES: usize = MAX_WAITING_BYTES * 2;
/// Journal changes waiting for the writer thread. Past this the journal is
/// rewritten whole once there is room, so no change is lost.
const MAX_PENDING_JOURNAL_WRITES: usize = 1_024;
/// Wait before the first replay, doubled after each failed one up to the max.
/// Tests against a real database replay sooner.
const REPLAY_FIRST_DELAY: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(5)
};
const REPLAY_MAX_DELAY: Duration = if cfg!(test) {
    Duration::from_millis(400)
} else {
    Duration::from_secs(60)
};

/// One reply's usage, as its row records it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UsageEntry {
    pub user_id: Option<i32>,
    pub provider: String,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub latency_ms: i32,
    pub status: i16,
    pub is_streaming: bool,
    pub is_byok: bool,
    pub cache: PromptTokensDetails,
    pub ai_context: AiRequestContext,
}

/// A usage row with the time it is recorded at and the id it is written
/// under, both fixed when the request finished so every write of it is the
/// same row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UsageRecord {
    /// To the microsecond, the precision the column stores.
    pub at: DateTime<Utc>,
    pub write_id: String,
    pub entry: UsageEntry,
}

impl UsageRecord {
    pub(crate) fn now(entry: UsageEntry) -> Self {
        Self {
            at: Utc::now().trunc_subsecs(6),
            write_id: uuid::Uuid::new_v4().to_string(),
            entry,
        }
    }
}

/// A waiting row as the journal keeps it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct KeptRow {
    pub record: UsageRecord,
    /// What the row was priced at when it could not be written.
    pub cost_microcents: i64,
    /// Whether that cost was counted against the project's budget. Written for
    /// an earlier release reading the journal after a rollback; a row read
    /// back is counted when its own row would be.
    pub counted: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum JournalLine {
    Kept(Box<KeptRow>),
    Done(String),
}

impl JournalLine {
    /// The line as the journal stores it, newline included.
    fn encode(&self) -> Result<Bytes, serde_json::Error> {
        let mut encoded = serde_json::to_vec(self)?;
        encoded.push(b'\n');
        Ok(encoded.into())
    }
}

struct Waiting {
    kept: KeptRow,
    /// Its journal line.
    line: Bytes,
    spend: Option<UnrecordedSpend>,
    failures: u32,
}

#[derive(Default)]
struct Queue {
    rows: VecDeque<Waiting>,
    /// Bytes of the rows' journal lines.
    bytes: usize,
    replaying: bool,
    journal_lines: usize,
    given_up: u64,
    given_up_cost_microcents: i64,
}

impl Queue {
    fn has_room_for(&self, line: &Bytes) -> bool {
        self.rows.len() < MAX_WAITING_ROWS
            && self.bytes.saturating_add(line.len()) <= MAX_WAITING_BYTES
    }

    fn push(&mut self, kept: KeptRow, line: Bytes, spend: Option<UnrecordedSpend>) {
        self.bytes = self.bytes.saturating_add(line.len());
        self.rows.push_back(Waiting {
            kept,
            line,
            spend,
            failures: 0,
        });
    }
}

/// Usage of finished requests that the database has not stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct UnwrittenUsageStatus {
    /// Requests whose usage waits to be written once the database takes it.
    /// Until then a project with a monthly budget has its requests on the
    /// shared keys refused, if any of these are its own, made on a shared key
    /// this month (UTC).
    pub waiting_requests: u64,
    /// Requests kept waiting at most. Usage that arrives beyond it, or beyond
    /// the size kept on disk, is given up on.
    pub max_waiting_requests: u64,
    /// Estimated cost of the waiting requests, in microcents (1 USD =
    /// 1,000,000 microcents)
    pub waiting_cost_microcents: i64,
    /// Requests whose usage was given up on since Temps started: the queue
    /// was full, or the database refuses the row. Each is in the server log.
    pub given_up_requests: u64,
    /// Estimated cost of those, in microcents. What a project spent of it on
    /// a shared key counts against its budget until the month ends or Temps
    /// restarts.
    pub given_up_cost_microcents: i64,
    /// Whether the waiting usage is also kept on disk, so a restart does not
    /// lose it. False while a write to the disk is under way or has failed.
    pub survives_restart: bool,
}

/// A change to the journal, made by its writer thread in the order sent.
enum JournalWrite {
    Append(Bytes),
    /// Replace the journal with the rows waiting when this is carried out, or
    /// remove it when none does. A change sent later may then already be in
    /// it, which is harmless: reading a line twice changes nothing.
    Rewrite,
    /// The journal set aside by an earlier run was read and its rows are in
    /// the journal now: remove it.
    RemoveSetAside,
    /// Answer once every earlier change is made.
    #[cfg(test)]
    Flushed(SyncSender<()>),
}

/// Whether the journal holds every change made to the queue. Each change that
/// was dropped (channel full) or failed is counted, and a rewrite, which
/// writes the whole queue, makes up for those counted before it.
#[derive(Default)]
struct JournalHealth {
    /// Changes handed to the writer and not made yet.
    under_way: AtomicU64,
    lost: AtomicU64,
    /// `lost` when the last rewrite was asked for.
    rewrite_asked: AtomicU64,
    /// `lost` when the last rewrite that succeeded began.
    rewritten: AtomicU64,
}

impl JournalHealth {
    fn lost_a_change(&self) {
        self.lost.fetch_add(1, Ordering::AcqRel);
    }

    /// A change was lost since the last rewrite was asked for: the next
    /// change must ask for another.
    fn needs_rewrite(&self) -> bool {
        self.lost.load(Ordering::Acquire) > self.rewrite_asked.load(Ordering::Acquire)
    }

    /// The file holds every change: none failed since the last rewrite, and
    /// none waits for the writer.
    fn is_complete(&self) -> bool {
        self.under_way.load(Ordering::Acquire) == 0 && !self.is_behind()
    }

    /// The file lacks a change that was lost, whether or not a rewrite is on
    /// its way.
    fn is_behind(&self) -> bool {
        self.lost.load(Ordering::Acquire) > self.rewritten.load(Ordering::Acquire)
    }
}

/// The journal file and the channel to the thread that writes it.
struct Journal {
    path: PathBuf,
    writes: SyncSender<JournalWrite>,
    health: Arc<JournalHealth>,
    /// The file could be neither read nor set aside, so it is left alone.
    left_alone: AtomicBool,
}

impl Journal {
    /// Where a journal that cannot be read is moved to.
    fn set_aside_path(path: &Path) -> PathBuf {
        path.with_extension("unread.jsonl")
    }
}

/// The rows waiting to be written. See the module documentation.
pub(crate) struct WaitingUsage {
    queue: Arc<Mutex<Queue>>,
    journal: Option<Journal>,
    first_delay: Duration,
    max_delay: Duration,
}

fn lock(queue: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    // Poisoned only if a thread panicked between two queue operations, each
    // of which leaves the queue whole.
    queue.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Default for WaitingUsage {
    fn default() -> Self {
        Self {
            queue: Arc::default(),
            journal: None,
            first_delay: REPLAY_FIRST_DELAY,
            max_delay: REPLAY_MAX_DELAY,
        }
    }
}

impl WaitingUsage {
    /// Rows kept in the journal at `path` as well, so they survive a restart.
    /// Its writes are made by a thread of its own, which ends once this is
    /// dropped and the writes sent before are made.
    pub(crate) fn with_journal(path: PathBuf) -> Self {
        let (writes, pending) = std::sync::mpsc::sync_channel(MAX_PENDING_JOURNAL_WRITES);
        let health = Arc::new(JournalHealth::default());
        let writer_path = path.clone();
        let writer_health = health.clone();
        let queue: Arc<Mutex<Queue>> = Arc::default();
        let writer_queue = queue.clone();
        let spawned = std::thread::Builder::new()
            .name("ai-usage-journal".to_string())
            .spawn(move || write_journal(&writer_path, pending, &writer_health, &writer_queue));
        let journal = match spawned {
            Ok(_) => Some(Journal {
                path,
                writes,
                health,
                left_alone: AtomicBool::new(false),
            }),
            Err(spawn_error) => {
                error!(
                    path = %path.display(),
                    error = %spawn_error,
                    "Could not start the writer of the journal of unwritten AI usage rows; \
                     they are kept in memory only and are lost if Temps restarts before they \
                     are written"
                );
                None
            }
        };
        Self {
            queue,
            journal,
            ..Self::default()
        }
    }

    /// Queue the rows the journal kept across a restart, `count` counting the
    /// spend of each again. Called once, at startup. Returns how many wait,
    /// and whether the caller must start a replay task.
    pub(crate) fn resume(
        &self,
        count: impl Fn(&KeptRow) -> Option<UnrecordedSpend>,
    ) -> (usize, bool) {
        let Some(journal) = &self.journal else {
            return (0, false);
        };
        let mut kept = KeptRows::new(|row, reason| {
            self.give_up(&row.record, row.cost_microcents, count(row), reason);
        });
        let set_aside = Journal::set_aside_path(&journal.path);
        let was_set_aside = set_aside.exists();
        let set_aside_read = read_or_log(&set_aside, &mut kept);
        let journal_read = read_or_log(&journal.path, &mut kept);
        if kept.settle_overflow() {
            read_or_log(&set_aside, &mut kept);
            read_or_log(&journal.path, &mut kept);
        }
        if !journal_read {
            // Rewriting the journal would destroy what could not be read.
            let moved = if was_set_aside {
                Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("{} is already set aside", set_aside.display()),
                ))
            } else {
                std::fs::rename(&journal.path, &set_aside)
            };
            match moved {
                Ok(()) => error!(
                    path = %journal.path.display(),
                    set_aside = %set_aside.display(),
                    "Set the unreadable journal of unwritten AI usage rows aside; it is read \
                     again at the next startup"
                ),
                Err(io_error) => {
                    journal.left_alone.store(true, Ordering::Release);
                    error!(
                        path = %journal.path.display(),
                        error = %io_error,
                        "Could not set the unreadable journal of unwritten AI usage rows aside; \
                         it is left as it is, and unwritten rows are kept in memory only until \
                         the next restart"
                    );
                }
            }
        }
        let rows: Vec<_> = kept
            .into_rows()
            .map(|row| {
                let spend = count(&row);
                (row, spend)
            })
            .collect();
        let resumed = rows.len();
        let start = self.restore(rows);
        // With the journal left alone its rows are in memory only, so the
        // file they came from stays.
        if was_set_aside && set_aside_read && self.writable_journal().is_some() {
            self.send(journal, JournalWrite::RemoveSetAside);
        }
        (resumed, start)
    }

    /// Wait until the writer made every change sent before.
    #[cfg(test)]
    pub(crate) fn flush_journal(&self) {
        let Some(journal) = &self.journal else {
            return;
        };
        let (done, flushed) = std::sync::mpsc::sync_channel(1);
        journal
            .writes
            .send(JournalWrite::Flushed(done))
            .expect("the journal writer runs");
        flushed.recv().expect("the journal writer answers");
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        lock(&self.queue)
    }

    pub(crate) fn status(&self) -> UnwrittenUsageStatus {
        let queue = self.lock();
        UnwrittenUsageStatus {
            waiting_requests: queue.rows.len() as u64,
            max_waiting_requests: MAX_WAITING_ROWS as u64,
            waiting_cost_microcents: queue.rows.iter().fold(0, |total: i64, waiting| {
                total.saturating_add(waiting.kept.cost_microcents.max(0))
            }),
            given_up_requests: queue.given_up,
            given_up_cost_microcents: queue.given_up_cost_microcents,
            survives_restart: self
                .writable_journal()
                .is_some_and(|journal| journal.health.is_complete()),
        }
    }

    /// The journal, unless it must be left alone.
    fn writable_journal(&self) -> Option<&Journal> {
        self.journal
            .as_ref()
            .filter(|journal| !journal.left_alone.load(Ordering::Acquire))
    }

    /// Stop trying to write `record`, priced at `cost_microcents`. Its `spend`
    /// stays counted for the month but no longer pauses the project.
    pub(crate) fn give_up(
        &self,
        record: &UsageRecord,
        cost_microcents: i64,
        spend: Option<UnrecordedSpend>,
        reason: &str,
    ) {
        {
            let mut queue = self.lock();
            queue.given_up = queue.given_up.saturating_add(1);
            queue.given_up_cost_microcents = queue
                .given_up_cost_microcents
                .saturating_add(cost_microcents.max(0));
        }
        drop(spend);
        log_given_up(record, cost_microcents, reason);
    }

    pub(crate) fn first_delay(&self) -> Duration {
        self.first_delay
    }

    pub(crate) fn next_delay(&self, delay: Duration) -> Duration {
        delay.saturating_mul(2).min(self.max_delay)
    }

    /// Queue `kept`, whose cost `spend` holds. True when no task replays the
    /// queue, so the caller must start one. With the queue full the row is
    /// given up on instead.
    pub(crate) fn push(&self, kept: KeptRow, spend: Option<UnrecordedSpend>) -> bool {
        let line = match JournalLine::Kept(Box::new(kept.clone())).encode() {
            Ok(line) if line.len() <= MAX_LINE_BYTES => line,
            Ok(line) => {
                let reason = format!(
                    "the row takes {} bytes, more than the {MAX_LINE_BYTES} kept for one",
                    line.len()
                );
                self.give_up(&kept.record, kept.cost_microcents, spend, &reason);
                return false;
            }
            Err(encode_error) => {
                let reason = format!("the row could not be encoded: {encode_error}");
                self.give_up(&kept.record, kept.cost_microcents, spend, &reason);
                return false;
            }
        };
        let mut queue = self.lock();
        if !queue.has_room_for(&line) {
            drop(queue);
            self.give_up(
                &kept.record,
                kept.cost_microcents,
                spend,
                "the queue of unwritten usage rows is full",
            );
            return false;
        }
        queue.push(kept, line.clone(), spend);
        self.append(&mut queue, line);
        let start = !queue.replaying;
        queue.replaying = true;
        start
    }

    /// Queue rows kept across a restart, each with the spend counted for it
    /// again. True when the caller must start a replay task.
    fn restore(&self, rows: Vec<(KeptRow, Option<UnrecordedSpend>)>) -> bool {
        for (kept, spend) in rows {
            // Encoded by this release, whatever wrote the line it came from.
            match JournalLine::Kept(Box::new(kept.clone())).encode() {
                Ok(line) => self.lock().push(kept, line, spend),
                Err(encode_error) => {
                    let reason = format!("the row could not be encoded: {encode_error}");
                    self.give_up(&kept.record, kept.cost_microcents, spend, &reason);
                }
            }
        }
        let mut queue = self.lock();
        self.rewrite(&mut queue);
        if queue.rows.is_empty() || queue.replaying {
            return false;
        }
        queue.replaying = true;
        true
    }

    /// The write ids of the rows waiting now, oldest first.
    pub(crate) fn waiting_ids(&self) -> Vec<String> {
        self.lock()
            .rows
            .iter()
            .map(|waiting| waiting.kept.record.write_id.clone())
            .collect()
    }

    /// The row written under `write_id`, if it still waits.
    pub(crate) fn get(&self, write_id: &str) -> Option<UsageRecord> {
        self.lock()
            .rows
            .iter()
            .find(|waiting| waiting.kept.record.write_id == write_id)
            .map(|waiting| waiting.kept.record.clone())
    }

    /// The row `write_id` was written at `cost_microcents`.
    pub(crate) fn written(&self, write_id: &str, cost_microcents: i64) {
        let Some(waiting) = self.remove(write_id) else {
            return;
        };
        let entry = &waiting.kept.record.entry;
        info!(
            project_id = ?entry.ai_context.project_id,
            request_id = ?entry.ai_context.request_id,
            provider = entry.provider,
            model = entry.model,
            cost_microcents,
            recorded_at = %waiting.kept.record.at,
            "Wrote AI usage that could not be written when the request finished"
        );
        if let Some(spend) = waiting.spend {
            spend.written(cost_microcents);
        }
    }

    /// A pass in which some rows were written but these were refused: count
    /// it against each, and give up on those refused too often.
    pub(crate) fn refused_while_others_were_written(&self, write_ids: &[String]) {
        let refused: HashSet<&str> = write_ids.iter().map(String::as_str).collect();
        let given_up: Vec<String> = {
            let mut queue = self.lock();
            queue
                .rows
                .iter_mut()
                .filter(|waiting| refused.contains(waiting.kept.record.write_id.as_str()))
                .filter_map(|waiting| {
                    waiting.failures = waiting.failures.saturating_add(1);
                    (waiting.failures >= MAX_ROW_FAILURES)
                        .then(|| waiting.kept.record.write_id.clone())
                })
                .collect()
        };
        for write_id in given_up {
            self.give_up_waiting(
                &write_id,
                "the database refused the row while it took others",
            );
        }
    }

    /// The database can never store the row `write_id`: give up on it.
    pub(crate) fn cannot_be_written(&self, write_id: &str, error: &crate::error::AiGatewayError) {
        self.give_up_waiting(
            write_id,
            &format!("the database cannot store the row: {error}"),
        );
    }

    fn give_up_waiting(&self, write_id: &str, reason: &str) {
        if let Some(waiting) = self.remove(write_id) {
            self.give_up(
                &waiting.kept.record,
                waiting.kept.cost_microcents,
                waiting.spend,
                reason,
            );
        }
    }

    /// End the replay task when no row waits. True when it ended.
    pub(crate) fn finish_if_empty(&self) -> bool {
        let mut queue = self.lock();
        if queue.rows.is_empty() {
            queue.replaying = false;
            true
        } else {
            false
        }
    }

    pub(crate) fn failed(&self, error: &crate::error::AiGatewayError, retry_in: Duration) {
        let waiting = {
            let mut queue = self.lock();
            // No change may come until the database is back, so a journal a
            // failed write left behind is repaired here as well.
            let stale = self
                .writable_journal()
                .is_some_and(|journal| journal.health.needs_rewrite());
            if stale {
                self.rewrite(&mut queue);
            }
            queue.rows.len()
        };
        warn!(
            waiting_rows = waiting,
            retry_in_secs = retry_in.as_secs(),
            error = %error,
            "Could not write waiting AI usage rows yet; retrying"
        );
    }

    fn remove(&self, write_id: &str) -> Option<Waiting> {
        let mut queue = self.lock();
        let position = queue
            .rows
            .iter()
            .position(|waiting| waiting.kept.record.write_id == write_id)?;
        let waiting = queue.rows.remove(position)?;
        queue.bytes = queue.bytes.saturating_sub(waiting.line.len());
        if queue.rows.is_empty() {
            self.rewrite(&mut queue);
        } else {
            match JournalLine::Done(write_id.to_string()).encode() {
                Ok(line) => self.append(&mut queue, line),
                // Never for a string; the whole journal says it as well.
                Err(_) => self.rewrite(&mut queue),
            }
        }
        Some(waiting)
    }

    /// Send `line`, which records a change already made to `queue`, to the
    /// journal. Never waits: see [`Self::send`].
    fn append(&self, queue: &mut Queue, line: Bytes) {
        let Some(journal) = self.writable_journal() else {
            return;
        };
        if queue.journal_lines >= MAX_JOURNAL_LINES || journal.health.needs_rewrite() {
            // The rewrite holds `queue` as it is now, this change included.
            self.rewrite(queue);
            return;
        }
        if self.send(journal, JournalWrite::Append(line)) {
            queue.journal_lines += 1;
        }
    }

    /// Replace the journal with the rows waiting, or remove it when none
    /// does.
    fn rewrite(&self, queue: &mut Queue) {
        let Some(journal) = self.writable_journal() else {
            return;
        };
        // Noted first: a change lost after this, this rewrite included, must
        // be seen by the next one.
        let lost = journal.health.lost.load(Ordering::Acquire);
        journal.health.rewrite_asked.store(lost, Ordering::Release);
        if self.send(journal, JournalWrite::Rewrite) {
            queue.journal_lines = queue.rows.len();
        }
    }

    /// Hand `write` to the writer thread without waiting. When its channel is
    /// full the write is dropped and counted as lost, so the next change
    /// rewrites the journal whole.
    fn send(&self, journal: &Journal, write: JournalWrite) -> bool {
        // Counted before it is sent, as the writer may be done with it before
        // this returns.
        journal.health.under_way.fetch_add(1, Ordering::AcqRel);
        let sent = journal.writes.try_send(write);
        if sent.is_err() {
            journal.health.lost_a_change();
            journal.health.under_way.fetch_sub(1, Ordering::AcqRel);
        }
        match sent {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                warn!(
                    path = %journal.path.display(),
                    pending = MAX_PENDING_JOURNAL_WRITES,
                    "The journal of unwritten AI usage rows is behind; it is rewritten whole \
                     with the next change"
                );
                false
            }
            Err(TrySendError::Disconnected(_)) => {
                error!(
                    path = %journal.path.display(),
                    "The writer of the journal of unwritten AI usage rows stopped; the rows \
                     are kept in memory only and are lost if Temps restarts before they are \
                     written"
                );
                false
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().rows.len()
    }
}

/// The rows one or more journals keep, oldest first: those queued and not
/// since written or given up on. Holds no more of them than the queue does.
/// Of a row beyond that it keeps the id alone: a later line may say it was
/// written, and may say so of others, which makes room for it. Once every line
/// is read, [`Self::settle_overflow`] and a second reading settle those left:
/// `give_up` is told of each that still does not fit.
struct KeptRows<G: FnMut(&KeptRow, &str)> {
    rows: BTreeMap<u64, (KeptRow, usize)>,
    position: HashMap<String, u64>,
    next: u64,
    bytes: usize,
    overflow: HashSet<String>,
    settling: bool,
    give_up: G,
}

impl<G: FnMut(&KeptRow, &str)> KeptRows<G> {
    fn new(give_up: G) -> Self {
        Self {
            rows: BTreeMap::new(),
            position: HashMap::new(),
            next: 0,
            bytes: 0,
            overflow: HashSet::new(),
            settling: false,
            give_up,
        }
    }

    /// Call once every line was applied. True when rows did not fit: apply
    /// every line again to settle them.
    fn settle_overflow(&mut self) -> bool {
        self.settling = true;
        !self.overflow.is_empty()
    }

    /// Apply one line, `bytes` long.
    fn apply(&mut self, line: JournalLine, bytes: usize) {
        match line {
            JournalLine::Kept(row) => {
                if self.position.contains_key(&row.record.write_id)
                    || (self.settling && !self.overflow.remove(&row.record.write_id))
                {
                    return;
                }
                if self.rows.len() >= MAX_WAITING_ROWS
                    || self.bytes.saturating_add(bytes) > MAX_WAITING_BYTES
                {
                    if self.settling {
                        (self.give_up)(&row, "the journal holds more than is kept");
                    } else {
                        self.overflow.insert(row.record.write_id);
                    }
                    return;
                }
                self.position.insert(row.record.write_id.clone(), self.next);
                self.rows.insert(self.next, (*row, bytes));
                self.next += 1;
                self.bytes = self.bytes.saturating_add(bytes);
            }
            // Every row still held or overflowing is not done.
            JournalLine::Done(_) if self.settling => {}
            JournalLine::Done(write_id) => {
                self.overflow.remove(&write_id);
                let removed = self
                    .position
                    .remove(&write_id)
                    .and_then(|position| self.rows.remove(&position));
                if let Some((_, bytes)) = removed {
                    self.bytes = self.bytes.saturating_sub(bytes);
                }
            }
        }
    }

    fn into_rows(self) -> impl Iterator<Item = KeptRow> {
        self.rows.into_values().map(|(row, _)| row)
    }
}

/// [`read_journal`], logging a failure. False when the journal is there but
/// could not be read to its end.
fn read_or_log<G: FnMut(&KeptRow, &str)>(path: &Path, kept: &mut KeptRows<G>) -> bool {
    match read_journal(path, kept) {
        Ok(()) => true,
        Err(io_error) => {
            error!(
                path = %path.display(),
                error = %io_error,
                "Could not read the journal of unwritten AI usage rows"
            );
            false
        }
    }
}

/// Apply every line of the journal at `path` to `kept`, one at a time, so
/// reading it takes no more memory than the rows kept. A missing journal
/// keeps none; a line that cannot be read (one cut short by a crash, or longer
/// than any written) is skipped and logged.
fn read_journal<G: FnMut(&KeptRow, &str)>(
    path: &Path,
    kept: &mut KeptRows<G>,
) -> std::io::Result<()> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(io_error) if io_error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(io_error) => return Err(io_error),
    };
    let mut reader = std::io::BufReader::new(file);
    let mut line = Vec::new();
    let mut number = 0_u64;
    loop {
        line.clear();
        number += 1;
        let read = (&mut reader)
            .take(MAX_LINE_BYTES as u64)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(());
        }
        if line.last() != Some(&b'\n') && read == MAX_LINE_BYTES {
            skip_to_next_line(&mut reader)?;
            warn!(
                path = %path.display(),
                line = number,
                max_bytes = MAX_LINE_BYTES,
                "Skipped a line of the journal of unwritten AI usage rows that is too long"
            );
            continue;
        }
        if line.trim_ascii().is_empty() {
            continue;
        }
        match serde_json::from_slice::<JournalLine>(&line) {
            Ok(change) => kept.apply(change, line.len()),
            Err(parse_error) => warn!(
                path = %path.display(),
                line = number,
                error = %parse_error,
                "Skipped a line of the journal of unwritten AI usage rows that could not be read"
            ),
        }
    }
}

fn skip_to_next_line(reader: &mut impl BufRead) -> std::io::Result<()> {
    loop {
        let buffered = reader.fill_buf()?;
        if buffered.is_empty() {
            return Ok(());
        }
        match buffered.iter().position(|byte| *byte == b'\n') {
            Some(end) => {
                reader.consume(end + 1);
                return Ok(());
            }
            None => {
                let all = buffered.len();
                reader.consume(all);
            }
        }
    }
}

/// The file's size, zero when there is none.
fn journal_size(path: &Path) -> std::io::Result<u64> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len()),
        Err(io_error) if io_error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(io_error) => Err(io_error),
    }
}

/// Append `line`, newline included. An earlier append may have been cut short
/// (a full disk, a crash): the new line then starts on one of its own, so only
/// the cut one is lost.
fn append_line(path: &Path, line: &Bytes) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    if ends_mid_line(path, file.metadata()?.len())? {
        file.write_all(b"\n")?;
    }
    file.write_all(line)?;
    file.sync_data()
}

fn ends_mid_line(path: &Path, len: u64) -> std::io::Result<bool> {
    let Some(last) = len.checked_sub(1) else {
        return Ok(false);
    };
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(last))?;
    let mut byte = [0_u8; 1];
    file.read_exact(&mut byte)?;
    Ok(byte != *b"\n")
}

fn replace_journal(path: &Path, lines: &[Bytes]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let staging = path.with_extension("jsonl.tmp");
    {
        let mut file = std::io::BufWriter::new(std::fs::File::create(&staging)?);
        for line in lines {
            file.write_all(line)?;
        }
        file.flush()?;
        file.get_ref().sync_all()?;
    }
    std::fs::rename(&staging, path)
}

fn remove_if_there(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(io_error) if io_error.kind() != std::io::ErrorKind::NotFound => Err(io_error),
        _ => Ok(()),
    }
}

/// Replace the journal with the rows waiting now, or remove it when none
/// does. It makes up for the changes lost before.
fn rewrite_journal(
    path: &Path,
    health: &JournalHealth,
    queue: &Mutex<Queue>,
) -> std::io::Result<()> {
    let lost = health.lost.load(Ordering::Acquire);
    let lines: Vec<Bytes> = lock(queue)
        .rows
        .iter()
        .map(|waiting| waiting.line.clone())
        .collect();
    if lines.is_empty() {
        remove_if_there(path)?;
    } else {
        replace_journal(path, &lines)?;
    }
    health.rewritten.store(lost, Ordering::Release);
    Ok(())
}

/// Make the journal changes `writes` carries, in order, until every sender
/// is dropped. A failed change is counted as lost in `health`, so the queue
/// rewrites the journal whole with its next change.
fn write_journal(
    path: &Path,
    writes: Receiver<JournalWrite>,
    health: &JournalHealth,
    queue: &Mutex<Queue>,
) {
    for write in writes {
        let written = match write {
            JournalWrite::Append(line) => match journal_size(path) {
                // The size is the file's own: after a rewrite it may hold
                // changes sent before the rewrite was made, and holds them
                // again once those are appended. The queue has this change
                // already, and is at most half the limit.
                Ok(size) if size + line.len() as u64 > MAX_JOURNAL_BYTES as u64 => {
                    rewrite_journal(path, health, queue)
                }
                Ok(_) => append_line(path, &line),
                Err(io_error) => Err(io_error),
            },
            JournalWrite::Rewrite => rewrite_journal(path, health, queue),
            // Only once its rows are safely in the journal: a rewrite that
            // failed may have been asked for again, but not made yet. Left
            // here, it is read again at the next startup.
            JournalWrite::RemoveSetAside if health.is_behind() => Ok(()),
            JournalWrite::RemoveSetAside => remove_if_there(&Journal::set_aside_path(path)),
            #[cfg(test)]
            JournalWrite::Flushed(done) => {
                let _ = done.send(());
                // Not one of the changes counted as under way.
                continue;
            }
        };
        if let Err(io_error) = written {
            health.lost_a_change();
            error!(
                path = %path.display(),
                error = %io_error,
                "Could not update the journal of unwritten AI usage rows; it is rewritten \
                 whole with the next change, and until then a restart may lose or replay a row"
            );
        }
        // After a failure was counted, so the file never looks complete in
        // between.
        health.under_way.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Log, in full, a row no longer kept, so it can be reconciled by hand.
fn log_given_up(record: &UsageRecord, cost_microcents: i64, reason: &str) {
    let entry = &record.entry;
    error!(
        project_id = ?entry.ai_context.project_id,
        token_id = ?entry.ai_context.token_id,
        user_id = ?entry.user_id,
        request_id = ?entry.ai_context.request_id,
        provider = entry.provider,
        model = entry.model,
        input_tokens = entry.input_tokens,
        output_tokens = entry.output_tokens,
        cache_read_tokens = entry.cache.cached_tokens,
        cache_write_tokens = entry.cache.cache_write_tokens,
        cost_microcents,
        status = entry.status,
        is_byok = entry.is_byok,
        recorded_at = %record.at,
        write_id = record.write_id,
        reason,
        "Gave up on writing an AI usage row; its cost stays counted against the project's \
         budget until the month ends or Temps restarts"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::budget_reservation::{Refused, SpendLedger};
    use std::sync::Arc;

    fn kept(model: &str) -> KeptRow {
        KeptRow {
            record: UsageRecord::now(UsageEntry {
                user_id: None,
                provider: "anthropic".to_string(),
                model: model.to_string(),
                input_tokens: 10,
                output_tokens: 5,
                latency_ms: 1,
                status: 200,
                is_streaming: false,
                is_byok: false,
                cache: PromptTokensDetails::default(),
                ai_context: AiRequestContext {
                    project_id: Some(1),
                    ..AiRequestContext::default()
                },
            }),
            cost_microcents: 100,
            counted: true,
        }
    }

    fn id(row: &KeptRow) -> String {
        row.record.write_id.clone()
    }

    fn ids(rows: &[KeptRow]) -> Vec<String> {
        rows.iter().map(id).collect()
    }

    /// The rows the journal at `path` keeps.
    fn journaled(path: &Path) -> Vec<KeptRow> {
        let mut rows = KeptRows::new(|_, reason| panic!("gave up on a row: {reason}"));
        read_journal(path, &mut rows).unwrap();
        rows.into_rows().collect()
    }

    /// A row whose journal line takes about `bytes`.
    fn kept_of_size(bytes: usize) -> KeptRow {
        let mut row = kept("large");
        row.record.entry.ai_context.tags = vec!["x".repeat(bytes)];
        row
    }

    #[test]
    fn every_row_gets_its_own_write_id() {
        assert_ne!(id(&kept("a")), id(&kept("a")));
    }

    #[test]
    fn rows_are_replayed_oldest_first_and_the_task_ends_when_none_wait() {
        let waiting = WaitingUsage::default();
        let (first, second) = (kept("first"), kept("second"));
        assert!(waiting.push(first.clone(), None), "no task replays yet");
        assert!(!waiting.push(second.clone(), None), "one task is enough");
        assert_eq!(waiting.waiting_ids(), vec![id(&first), id(&second)]);
        waiting.written(&id(&first), 1);
        assert!(!waiting.finish_if_empty());
        waiting.written(&id(&second), 1);
        assert!(waiting.finish_if_empty());
        assert!(waiting.push(kept("third"), None), "the task ended");
    }

    #[test]
    fn a_full_queue_gives_up_the_row_that_arrives_and_keeps_its_cost_counted() {
        let ledger = Arc::new(SpendLedger::default());
        ledger.finish_read(1, 0, 0);
        let waiting = WaitingUsage::default();
        let oldest = kept("oldest");
        let spend = ledger.reserve(1, 1_000, 10).unwrap().keep_unrecorded(100);
        waiting.push(oldest.clone(), Some(spend));
        for _ in 1..MAX_WAITING_ROWS {
            waiting.push(kept("later"), None);
        }
        let late = ledger.reserve(2, 1_000, 10).unwrap().keep_unrecorded(70);
        waiting.push(kept("one too many"), Some(late));
        assert_eq!(waiting.len(), MAX_WAITING_ROWS);
        let status = waiting.status();
        assert_eq!(status.waiting_requests, MAX_WAITING_ROWS as u64);
        assert_eq!(status.max_waiting_requests, MAX_WAITING_ROWS as u64);
        assert_eq!(
            (status.given_up_requests, status.given_up_cost_microcents),
            (1, 100)
        );
        // The late row's cost stays counted, but no longer pauses project 2.
        assert_eq!(ledger.unrecorded_of(2), 70);
        assert!(ledger.reserve(2, 1_000, 10).is_ok());
        // The oldest row still waits and pauses project 1 until written, once.
        assert_eq!(
            ledger.reserve(1, 1_000, 10).unwrap_err(),
            Refused::Unrecorded { awaiting_rows: 1 }
        );
        waiting.written(&id(&oldest), 100);
        waiting.written(&id(&oldest), 100);
        assert_eq!(ledger.unrecorded_of(1), 0);
        assert_eq!(ledger.spend_of(1).2, 100, "counted once");
    }

    #[test]
    fn a_row_refused_while_others_are_written_is_given_up_on_after_some_passes() {
        let waiting = WaitingUsage::default();
        let (bad, good) = (kept("bad"), kept("good"));
        waiting.push(bad.clone(), None);
        waiting.push(good.clone(), None);
        for _ in 1..MAX_ROW_FAILURES {
            waiting.refused_while_others_were_written(&[id(&bad)]);
        }
        assert!(waiting.get(&id(&bad)).is_some(), "not given up on yet");
        waiting.refused_while_others_were_written(&[id(&bad)]);
        assert!(waiting.get(&id(&bad)).is_none());
        assert_eq!(waiting.waiting_ids(), vec![id(&good)]);
    }

    #[test]
    fn the_journal_keeps_the_waiting_rows_across_a_restart_and_is_removed_once_none_wait() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ai-gateway").join("unwritten-usage.jsonl");
        let (first, second, third) = (kept("first"), kept("second"), kept("third"));
        {
            let waiting = WaitingUsage::with_journal(path.clone());
            waiting.push(first.clone(), None);
            waiting.push(second.clone(), None);
            waiting.push(third.clone(), None);
            waiting.written(&id(&second), 1);
            waiting.flush_journal();
        }
        // A crash cut the last line short.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(br#"{"kept":{"rec"#).unwrap();

        let back = journaled(&path);
        assert_eq!(
            back.iter().map(id).collect::<Vec<_>>(),
            vec![id(&first), id(&third)]
        );
        assert_eq!(back[0].record.at, first.record.at);
        assert_eq!(back[0].cost_microcents, 100);

        let waiting = WaitingUsage::with_journal(path.clone());
        assert_eq!(waiting.resume(|_| None), (2, true));
        waiting.flush_journal();
        let compacted = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            compacted.lines().count(),
            2,
            "rewritten with the waiting rows"
        );
        waiting.written(&id(&first), 1);
        waiting.written(&id(&third), 1);
        waiting.flush_journal();
        assert!(!path.exists(), "removed once none waits");
    }

    /// Queuing a row never waits on the disk: here the journal is a FIFO
    /// nobody reads, whose opening blocks until someone does.
    #[cfg(unix)]
    #[test]
    fn queuing_a_row_does_not_wait_for_the_journal_to_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unwritten-usage.jsonl");
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(made.success());
        let waiting = Arc::new(WaitingUsage::with_journal(path.clone()));
        let row = kept("blocked disk");

        let (queued, returned) = std::sync::mpsc::channel();
        let pusher = waiting.clone();
        let pushed = row.clone();
        std::thread::spawn(move || {
            pusher.push(pushed, None);
            let _ = queued.send(());
        });
        returned
            .recv_timeout(Duration::from_secs(5))
            .expect("push returned while the journal write was blocked");
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting.waiting_ids(), vec![id(&row)]);
        assert!(
            !waiting.status().survives_restart,
            "the row is not on the disk yet"
        );

        // Once the disk takes it, the row reaches the journal.
        let line =
            std::io::BufRead::lines(std::io::BufReader::new(std::fs::File::open(&path).unwrap()))
                .next()
                .unwrap()
                .unwrap();
        match serde_json::from_str::<JournalLine>(&line).unwrap() {
            JournalLine::Kept(back) => assert_eq!(back.record.write_id, id(&row)),
            JournalLine::Done(_) => panic!("expected the queued row, got {line}"),
        }
    }

    /// A change the writer could not make is not lost: the next one rewrites
    /// the journal with every waiting row.
    #[test]
    fn a_journal_write_that_failed_is_repaired_by_the_next_change() {
        let dir = tempfile::tempdir().unwrap();
        // The journal's directory is a file at first, so writes fail.
        let parent = dir.path().join("ai-gateway");
        std::fs::write(&parent, b"not a directory").unwrap();
        let path = parent.join("unwritten-usage.jsonl");
        let waiting = WaitingUsage::with_journal(path.clone());
        let (first, second) = (kept("first"), kept("second"));
        waiting.push(first.clone(), None);
        waiting.flush_journal();
        assert!(!path.exists());
        assert!(
            !waiting.status().survives_restart,
            "a restart now would lose the row"
        );

        // A repair that fails as well leaves it so, asked for or made.
        let refused = crate::error::AiGatewayError::Internal {
            message: "refused".to_string(),
        };
        waiting.failed(&refused, Duration::ZERO);
        waiting.flush_journal();
        assert!(!waiting.status().survives_restart);

        std::fs::remove_file(&parent).unwrap();
        waiting.push(second.clone(), None);
        waiting.flush_journal();
        assert_eq!(ids(&journaled(&path)), vec![id(&first), id(&second)]);
        assert!(waiting.status().survives_restart);
    }

    /// No row may come until the database is back, so a pass that fails
    /// repairs the journal too.
    #[test]
    fn a_journal_write_that_failed_is_repaired_by_the_next_failed_pass() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("ai-gateway");
        std::fs::write(&parent, b"not a directory").unwrap();
        let path = parent.join("unwritten-usage.jsonl");
        let waiting = WaitingUsage::with_journal(path.clone());
        let row = kept("only");
        waiting.push(row.clone(), None);
        waiting.flush_journal();
        std::fs::remove_file(&parent).unwrap();
        let refused = crate::error::AiGatewayError::Internal {
            message: "refused".to_string(),
        };
        waiting.failed(&refused, Duration::ZERO);
        waiting.flush_journal();
        assert_eq!(ids(&journaled(&path)), vec![id(&row)]);
        assert!(waiting.status().survives_restart);
    }

    /// The journal set aside goes only once its rows are in the journal, not
    /// when a rewrite that will put them there is merely asked for.
    #[test]
    fn a_journal_set_aside_stays_while_the_rewrite_that_replaces_it_has_not_succeeded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unwritten-usage.jsonl");
        let set_aside = Journal::set_aside_path(&path);
        std::fs::write(&set_aside, b"rows").unwrap();
        let health = JournalHealth::default();
        let (writes, pending) = std::sync::mpsc::sync_channel(4);
        // The startup rewrite failed and another was asked for, but is behind
        // the removal.
        health.lost_a_change();
        health.rewrite_asked.store(1, Ordering::Release);
        assert!(!health.needs_rewrite());
        writes.send(JournalWrite::RemoveSetAside).unwrap();
        writes.send(JournalWrite::Rewrite).unwrap();
        drop(writes);
        write_journal(&path, pending, &health, &Mutex::new(Queue::default()));
        assert!(set_aside.exists());
        assert!(!health.is_behind(), "the rewrite made up for it");

        let (writes, pending) = std::sync::mpsc::sync_channel(4);
        writes.send(JournalWrite::RemoveSetAside).unwrap();
        drop(writes);
        write_journal(&path, pending, &health, &Mutex::new(Queue::default()));
        assert!(!set_aside.exists());
    }

    #[test]
    fn rows_too_large_to_keep_are_given_up_on_and_reported() {
        let waiting = WaitingUsage::default();
        waiting.push(kept_of_size(MAX_LINE_BYTES), None);
        assert_eq!(waiting.len(), 0, "one row may not take a line that long");

        let row_bytes = MAX_LINE_BYTES - 4_096;
        let fit = MAX_WAITING_BYTES / row_bytes;
        for _ in 0..fit + 3 {
            waiting.push(kept_of_size(row_bytes), None);
        }
        assert_eq!(waiting.len(), fit, "bounded by size well before the count");
        let status = waiting.status();
        assert_eq!(status.given_up_requests, 4);
        assert_eq!(status.given_up_cost_microcents, 400);
        assert_eq!(status.waiting_cost_microcents, 100 * fit as i64);

        // Writing one makes room for another.
        let first = waiting.waiting_ids().remove(0);
        waiting.written(&first, 100);
        waiting.push(kept_of_size(row_bytes), None);
        assert_eq!(waiting.len(), fit);
        assert_eq!(waiting.status().given_up_requests, 4);
    }

    /// The journal itself stays within its limit however many rows come and
    /// go while another waits.
    #[test]
    fn the_journal_is_rewritten_before_it_outgrows_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unwritten-usage.jsonl");
        let waiting = WaitingUsage::with_journal(path.clone());
        let first = kept("waits throughout");
        waiting.push(first.clone(), None);
        let row_bytes = MAX_LINE_BYTES - 4_096;
        for _ in 0..(MAX_JOURNAL_BYTES / row_bytes) + 4 {
            let row = kept_of_size(row_bytes);
            waiting.push(row.clone(), None);
            waiting.written(&id(&row), 100);
        }
        waiting.flush_journal();
        let size = std::fs::metadata(&path).unwrap().len() as usize;
        assert!(
            size <= MAX_JOURNAL_BYTES,
            "the journal grew to {size} bytes"
        );
        assert_eq!(ids(&journaled(&path)), vec![id(&first)]);
    }

    /// A writer that fell behind rewrites the journal with rows whose own
    /// appends are still to come. Those repeat them, within the limit.
    #[test]
    fn appends_a_rewrite_already_holds_do_not_outgrow_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unwritten-usage.jsonl");
        let row_bytes = MAX_LINE_BYTES - 4_096;
        let mut queue = Queue::default();
        let (writes, pending) = std::sync::mpsc::sync_channel(MAX_PENDING_JOURNAL_WRITES);
        writes.send(JournalWrite::Rewrite).unwrap();
        let mut waiting = Vec::new();
        // As many rows as fit, and twice as many again that came and went.
        for position in 0..3 * (MAX_WAITING_BYTES / row_bytes) {
            let row = kept_of_size(row_bytes);
            let line = JournalLine::Kept(Box::new(row.clone())).encode().unwrap();
            writes.send(JournalWrite::Append(line.clone())).unwrap();
            if position % 3 == 0 {
                waiting.push(id(&row));
                queue.push(row, line, None);
            } else {
                let done = JournalLine::Done(id(&row)).encode().unwrap();
                writes.send(JournalWrite::Append(done)).unwrap();
            }
        }
        drop(writes);
        let health = JournalHealth::default();
        write_journal(&path, pending, &health, &Mutex::new(queue));
        let size = std::fs::metadata(&path).unwrap().len() as usize;
        assert!(
            size <= MAX_JOURNAL_BYTES,
            "the journal grew to {size} bytes"
        );
        assert_eq!(ids(&journaled(&path)), waiting);
        assert!(!health.is_behind());
    }

    /// An append cut short loses its own row only, not the next one's.
    #[test]
    fn a_row_appended_after_a_partial_line_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unwritten-usage.jsonl");
        let waiting = WaitingUsage::with_journal(path.clone());
        let (first, second) = (kept("first"), kept("second"));
        waiting.push(first.clone(), None);
        waiting.flush_journal();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(br#"{"kept":{"record":{"at":"#).unwrap();
        waiting.push(second.clone(), None);
        waiting.flush_journal();
        assert_eq!(ids(&journaled(&path)), vec![id(&first), id(&second)]);
    }

    #[test]
    fn lines_that_cannot_be_read_do_not_take_the_others_with_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unwritten-usage.jsonl");
        let (first, second) = (kept("first"), kept("second"));
        let line = |row: &KeptRow| {
            JournalLine::Kept(Box::new(row.clone()))
                .encode()
                .unwrap()
                .to_vec()
        };
        let mut contents = line(&first);
        contents.extend_from_slice(b"\xff\xfe not text\n");
        contents.extend(std::iter::repeat_n(b'x', MAX_LINE_BYTES * 2 + 5));
        contents.push(b'\n');
        contents.extend(line(&second));
        std::fs::write(&path, contents).unwrap();
        assert_eq!(ids(&journaled(&path)), vec![id(&first), id(&second)]);
    }

    /// A journal that holds more rows than the queue (nothing Temps writes)
    /// is read without holding them all, and the cost of the rest counts.
    #[test]
    fn a_journal_with_too_many_rows_is_read_up_to_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unwritten-usage.jsonl");
        let mut contents = Vec::new();
        for _ in 0..MAX_WAITING_ROWS + 2 {
            let line = JournalLine::Kept(Box::new(kept("row"))).encode().unwrap();
            contents.extend_from_slice(&line);
        }
        std::fs::write(&path, contents).unwrap();
        let ledger = Arc::new(SpendLedger::default());
        let waiting = WaitingUsage::with_journal(path);
        let (resumed, _) =
            waiting.resume(|row| Some(ledger.unrecorded(1, row.cost_microcents, row.record.at)));
        assert_eq!(resumed, MAX_WAITING_ROWS);
        assert_eq!(waiting.status().given_up_requests, 2);
        assert_eq!(
            ledger.unrecorded_of(1),
            100 * (MAX_WAITING_ROWS as i64 + 2),
            "the cost of every row counts"
        );
        assert_eq!(ledger.awaiting_rows_of(1), MAX_WAITING_ROWS);
    }

    /// An earlier release limited the journal by rows alone, so one it wrote
    /// may hold more bytes than are kept, most of them of rows since written.
    /// Those are not given up on, and the rows that still wait are all kept.
    #[test]
    fn rows_written_since_do_not_count_against_the_limit_when_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unwritten-usage.jsonl");
        let row_bytes = MAX_LINE_BYTES - 4_096;
        let rows: Vec<KeptRow> = (0..MAX_WAITING_BYTES / row_bytes + 4)
            .map(|_| kept_of_size(row_bytes))
            .collect();
        let mut contents = Vec::new();
        for row in &rows {
            let line = JournalLine::Kept(Box::new(row.clone())).encode().unwrap();
            contents.extend_from_slice(&line);
        }
        // All written since but the first and the last, which did not fit.
        let (first, last) = (&rows[0], &rows[rows.len() - 1]);
        for row in &rows[1..rows.len() - 1] {
            contents.extend_from_slice(&JournalLine::Done(id(row)).encode().unwrap());
        }
        std::fs::write(&path, contents).unwrap();
        let ledger = Arc::new(SpendLedger::default());
        let waiting = WaitingUsage::with_journal(path);
        let (resumed, _) =
            waiting.resume(|row| Some(ledger.unrecorded(1, row.cost_microcents, row.record.at)));
        assert_eq!(resumed, 2);
        assert_eq!(waiting.waiting_ids(), vec![id(first), id(last)]);
        assert_eq!(waiting.status().given_up_requests, 0);
        assert_eq!(ledger.unrecorded_of(1), 200, "only what is not written");
    }

    /// A directory in the journal's place cannot be read, whoever runs the
    /// test.
    fn unreadable(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
        std::fs::write(path.join("evidence"), b"kept").unwrap();
    }

    #[test]
    fn a_journal_that_cannot_be_read_is_set_aside_not_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unwritten-usage.jsonl");
        unreadable(&path);
        let waiting = WaitingUsage::with_journal(path.clone());
        assert_eq!(waiting.resume(|_| None), (0, false));
        waiting.flush_journal();
        let set_aside = Journal::set_aside_path(&path);
        assert_eq!(std::fs::read(set_aside.join("evidence")).unwrap(), b"kept");

        // New rows are journaled meanwhile.
        assert!(waiting.status().survives_restart);
        let row = kept("new");
        waiting.push(row.clone(), None);
        waiting.flush_journal();
        assert_eq!(ids(&journaled(&path)), vec![id(&row)]);
    }

    #[test]
    fn a_journal_set_aside_is_read_at_the_next_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unwritten-usage.jsonl");
        let set_aside = Journal::set_aside_path(&path);
        let (old, both, new) = (kept("old"), kept("in both"), kept("new"));
        for (file, rows) in [(&set_aside, [&old, &both]), (&path, [&both, &new])] {
            let waiting = WaitingUsage::with_journal(file.clone());
            for row in rows {
                waiting.push(row.clone(), None);
            }
            waiting.flush_journal();
        }
        let waiting = WaitingUsage::with_journal(path.clone());
        assert_eq!(waiting.resume(|_| None), (3, true));
        waiting.flush_journal();
        assert_eq!(
            ids(&journaled(&path)),
            vec![id(&old), id(&both), id(&new)],
            "every row once"
        );
        assert!(!set_aside.exists(), "its rows are in the journal now");
    }

    #[test]
    fn with_a_journal_set_aside_already_an_unreadable_one_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unwritten-usage.jsonl");
        let set_aside = Journal::set_aside_path(&path);
        let old = kept("old");
        {
            let waiting = WaitingUsage::with_journal(set_aside.clone());
            waiting.push(old.clone(), None);
            waiting.flush_journal();
        }
        unreadable(&path);
        let waiting = WaitingUsage::with_journal(path.clone());
        assert_eq!(waiting.resume(|_| None), (1, true));
        waiting.push(kept("new"), None);
        waiting.written(&id(&old), 1);
        waiting.flush_journal();
        assert!(!waiting.status().survives_restart, "and it is reported");
        assert_eq!(std::fs::read(path.join("evidence")).unwrap(), b"kept");
        assert_eq!(ids(&journaled(&set_aside)), vec![id(&old)]);
    }
}
