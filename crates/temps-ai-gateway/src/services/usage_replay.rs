// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Usage rows of finished requests that could not be written when the
//! request finished, kept until the database takes them.
//!
//! A reply is paid for whether or not its row is written, and the row is what
//! budgets, limits and reports read. So a row the database refused is not
//! dropped: it is queued here, with its timestamp and a unique write id fixed,
//! and a background task writes it once the database is back. A repeated write
//! looks the id up first, so a row whose insert committed but whose reply was
//! lost is not written twice. While a paid row of the current month waits, its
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
//! rewrites the journal whole from the queue instead.
//!
//! At most [`MAX_WAITING_ROWS`] wait; a row that arrives with the queue full
//! is given up on. A row the database keeps refusing while it takes others is
//! given up on after [`MAX_ROW_FAILURES`] passes, so one bad row cannot stall
//! the rest. Every row given up on is logged in full at `error` level so it
//! can be reconciled, and its cost stays counted for the month.

use std::collections::{HashSet, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, SubsecRound, Utc};
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use crate::services::budget_reservation::UnrecordedSpend;
use crate::services::usage_service::AiRequestContext;
use crate::types::PromptTokensDetails;

/// Rows kept at most. A row that arrives with the queue full is given up on
/// (logged), its cost counted against the project's budget for the month.
pub(crate) const MAX_WAITING_ROWS: usize = 4_096;
/// Passes in which the database refused a row while it took others, after
/// which the row is given up on.
pub(crate) const MAX_ROW_FAILURES: u32 = 5;
/// Writes failing in a row, with none succeeding, that end a pass early: the
/// database is down, not refusing one row.
pub(crate) const FAILURES_ENDING_A_PASS: usize = 3;
/// Journal lines kept before the journal is rewritten with the waiting rows.
const MAX_JOURNAL_LINES: usize = MAX_WAITING_ROWS * 4;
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
    /// Whether that cost was held against the project's budget.
    pub counted: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum JournalLine {
    Kept(Box<KeptRow>),
    Done(String),
}

struct Waiting {
    kept: KeptRow,
    spend: Option<UnrecordedSpend>,
    failures: u32,
}

#[derive(Default)]
struct Queue {
    rows: VecDeque<Waiting>,
    replaying: bool,
    journal_lines: usize,
}

/// A change to the journal, made by its writer thread in the order sent.
enum JournalWrite {
    Append(JournalLine),
    /// Replace the journal with these rows, or remove it when there are none.
    Replace(Vec<JournalLine>),
    /// Answer once every earlier change is made.
    #[cfg(test)]
    Flushed(SyncSender<()>),
}

/// The journal file and the channel to the thread that writes it.
struct Journal {
    path: PathBuf,
    writes: SyncSender<JournalWrite>,
    /// A change was dropped (channel full) or failed: the next one rewrites
    /// the journal whole.
    stale: Arc<AtomicBool>,
}

/// The rows waiting to be written. See the module documentation.
pub(crate) struct WaitingUsage {
    queue: Mutex<Queue>,
    journal: Option<Journal>,
    first_delay: Duration,
    max_delay: Duration,
}

impl Default for WaitingUsage {
    fn default() -> Self {
        Self {
            queue: Mutex::default(),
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
        let stale = Arc::new(AtomicBool::new(false));
        let writer_path = path.clone();
        let writer_stale = stale.clone();
        let spawned = std::thread::Builder::new()
            .name("ai-usage-journal".to_string())
            .spawn(move || write_journal(&writer_path, pending, &writer_stale));
        let journal = match spawned {
            Ok(_) => Some(Journal {
                path,
                writes,
                stale,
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
            journal,
            ..Self::default()
        }
    }

    /// The rows the journal kept, as [`read_journal`] reads them. Read once,
    /// at startup, before anything is written to it.
    pub(crate) fn kept_in_journal(&self) -> Vec<KeptRow> {
        self.journal
            .as_ref()
            .map(|journal| read_journal(&journal.path))
            .unwrap_or_default()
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
        // Poisoned only if a thread panicked between two queue operations,
        // each of which leaves the queue whole.
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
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
        let mut queue = self.lock();
        if queue.rows.len() >= MAX_WAITING_ROWS {
            drop(queue);
            give_up(&kept.record, "the queue of unwritten usage rows is full");
            return false;
        }
        let line = JournalLine::Kept(Box::new(kept.clone()));
        queue.rows.push_back(Waiting {
            kept,
            spend,
            failures: 0,
        });
        self.append(&mut queue, line);
        let start = !queue.replaying;
        queue.replaying = true;
        start
    }

    /// Queue the rows the journal kept across a restart, each with the spend
    /// counted for it again. True when the caller must start a replay task.
    pub(crate) fn restore(&self, rows: Vec<(KeptRow, Option<UnrecordedSpend>)>) -> bool {
        let mut queue = self.lock();
        for (kept, spend) in rows {
            queue.rows.push_back(Waiting {
                kept,
                spend,
                failures: 0,
            });
        }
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
            if let Some(waiting) = self.remove(&write_id) {
                give_up(
                    &waiting.kept.record,
                    "the database refused the row while it took others",
                );
            }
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
        let waiting = self.lock().rows.len();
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
        let waiting = queue.rows.remove(position);
        if queue.rows.is_empty() || queue.journal_lines >= MAX_JOURNAL_LINES {
            self.rewrite(&mut queue);
        } else {
            self.append(&mut queue, JournalLine::Done(write_id.to_string()));
        }
        waiting
    }

    /// Send `line`, which records a change already made to `queue`, to the
    /// journal. Never waits: see [`Self::send`].
    fn append(&self, queue: &mut Queue, line: JournalLine) {
        let Some(journal) = &self.journal else {
            return;
        };
        if queue.journal_lines >= MAX_JOURNAL_LINES || journal.stale.load(Ordering::Acquire) {
            // The rewrite holds `queue` as it is now, this change included.
            self.rewrite(queue);
            return;
        }
        if Self::send(journal, JournalWrite::Append(line)) {
            queue.journal_lines += 1;
        }
    }

    /// Replace the journal with the rows waiting now, or remove it when none
    /// does.
    fn rewrite(&self, queue: &mut Queue) {
        let Some(journal) = &self.journal else {
            return;
        };
        let lines = queue
            .rows
            .iter()
            .map(|waiting| JournalLine::Kept(Box::new(waiting.kept.clone())))
            .collect();
        // Cleared first: a failure the writer reports after this applies to
        // this rewrite and must be seen by the next change.
        journal.stale.store(false, Ordering::Release);
        if Self::send(journal, JournalWrite::Replace(lines)) {
            queue.journal_lines = queue.rows.len();
        }
    }

    /// Hand `write` to the writer thread without waiting. When its channel is
    /// full the write is dropped and the journal marked stale, so the next
    /// change rewrites it whole.
    fn send(journal: &Journal, write: JournalWrite) -> bool {
        match journal.writes.try_send(write) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                journal.stale.store(true, Ordering::Release);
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

/// The rows a journal at `path` keeps, oldest first: those queued and not
/// since written or given up on. A missing journal keeps none; a line that
/// cannot be read (one cut short by a crash) is skipped and logged.
pub(crate) fn read_journal(path: &Path) -> Vec<KeptRow> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(io_error) if io_error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(io_error) => {
            error!(
                path = %path.display(),
                error = %io_error,
                "Could not read the journal of unwritten AI usage rows; they stay in the file \
                 and are not written"
            );
            return Vec::new();
        }
    };
    let mut kept: Vec<KeptRow> = Vec::new();
    for (number, line) in contents.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<JournalLine>(line) {
            Ok(JournalLine::Kept(row)) => {
                if !kept
                    .iter()
                    .any(|other| other.record.write_id == row.record.write_id)
                {
                    kept.push(*row);
                }
            }
            Ok(JournalLine::Done(write_id)) => {
                kept.retain(|row| row.record.write_id != write_id);
            }
            Err(parse_error) => warn!(
                path = %path.display(),
                line = number + 1,
                error = %parse_error,
                "Skipped a line of the journal of unwritten AI usage rows that could not be read"
            ),
        }
    }
    if kept.len() > MAX_WAITING_ROWS {
        for row in kept.drain(MAX_WAITING_ROWS..) {
            give_up(&row.record, "the journal holds more rows than are kept");
        }
    }
    kept
}

fn append_line(path: &Path, line: &JournalLine) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut encoded = serde_json::to_vec(line)?;
    encoded.push(b'\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(&encoded)?;
    file.sync_data()
}

fn replace_journal(path: &Path, lines: impl Iterator<Item = JournalLine>) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let staging = path.with_extension("jsonl.tmp");
    {
        let mut file = std::fs::File::create(&staging)?;
        for line in lines {
            let mut encoded = serde_json::to_vec(&line)?;
            encoded.push(b'\n');
            file.write_all(&encoded)?;
        }
        file.sync_all()?;
    }
    std::fs::rename(&staging, path)
}

/// Make the journal changes `writes` carries, in order, until every sender
/// is dropped. A failed change marks the journal `stale`, so the queue
/// rewrites it whole with its next change.
fn write_journal(path: &Path, writes: Receiver<JournalWrite>, stale: &AtomicBool) {
    for write in writes {
        let written = match write {
            JournalWrite::Append(line) => append_line(path, &line),
            JournalWrite::Replace(lines) if lines.is_empty() => match std::fs::remove_file(path) {
                Err(io_error) if io_error.kind() != std::io::ErrorKind::NotFound => Err(io_error),
                _ => Ok(()),
            },
            JournalWrite::Replace(lines) => replace_journal(path, lines.into_iter()),
            #[cfg(test)]
            JournalWrite::Flushed(done) => {
                let _ = done.send(());
                Ok(())
            }
        };
        if let Err(io_error) = written {
            stale.store(true, Ordering::Release);
            error!(
                path = %path.display(),
                error = %io_error,
                "Could not update the journal of unwritten AI usage rows; it is rewritten whole \
                 with the next change, and until then a restart may lose or replay a row"
            );
        }
    }
}

/// Log, in full, a row no longer kept, so it can be reconciled by hand.
fn give_up(record: &UsageRecord, reason: &str) {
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
        status = entry.status,
        is_byok = entry.is_byok,
        recorded_at = %record.at,
        write_id = record.write_id,
        reason,
        "Gave up on writing an AI usage row; its cost stays counted against the project's \
         budget this month"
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

        let back = read_journal(&path);
        assert_eq!(
            back.iter().map(id).collect::<Vec<_>>(),
            vec![id(&first), id(&third)]
        );
        assert_eq!(back[0].record.at, first.record.at);
        assert_eq!(back[0].cost_microcents, 100);

        let waiting = WaitingUsage::with_journal(path.clone());
        assert!(waiting.restore(back.into_iter().map(|row| (row, None)).collect()));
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

        std::fs::remove_file(&parent).unwrap();
        waiting.push(second.clone(), None);
        waiting.flush_journal();
        assert_eq!(
            read_journal(&path).iter().map(id).collect::<Vec<_>>(),
            vec![id(&first), id(&second)]
        );
    }
}
