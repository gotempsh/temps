// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Usage rows of finished requests that could not be written when the
//! request finished, kept until the database takes them.
//!
//! A reply is paid for whether or not its row is written, and the row is what
//! budgets, limits and reports read. So a row the database refused is not
//! dropped: it is queued here, with its timestamp fixed, and a background task
//! writes it once the database is back. A write is looked up before it is
//! repeated, so a row whose insert committed but whose reply was lost is not
//! written twice. While a paid row waits, its cost counts against the
//! project's budget and the project's paid requests are refused (see
//! [`crate::services::budget_reservation::UnrecordedSpend`]).
//!
//! The queue lives in this process: a restart while rows wait loses them, and
//! their cost is then missing from the month's spend. Rows wait only while the
//! database refuses writes, and every row given up on is logged in full at
//! `error` level so it can be reconciled.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, SubsecRound, Utc};
use tracing::{error, info, warn};

use crate::services::budget_reservation::UnrecordedSpend;
use crate::services::usage_service::AiRequestContext;
use crate::types::PromptTokensDetails;

/// Rows kept at most. A full queue gives up on its oldest row (logged), whose
/// cost stays counted against the project's budget for the month.
pub(crate) const MAX_WAITING_ROWS: usize = 4_096;
/// Wait before the first replay, doubled after each failed one up to the max.
const REPLAY_FIRST_DELAY: Duration = Duration::from_secs(5);
const REPLAY_MAX_DELAY: Duration = Duration::from_secs(60);

/// One reply's usage, as its row records it.
#[derive(Debug, Clone)]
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

/// A usage row with the time it is recorded at, fixed when the request
/// finished so every write of it is the same row.
#[derive(Debug, Clone)]
pub(crate) struct UsageRecord {
    /// To the microsecond, the precision the column stores, so the row
    /// written can be found again by it.
    pub at: DateTime<Utc>,
    pub entry: UsageEntry,
}

impl UsageRecord {
    pub(crate) fn now(entry: UsageEntry) -> Self {
        Self {
            at: Utc::now().trunc_subsecs(6),
            entry,
        }
    }
}

struct Waiting {
    seq: u64,
    record: UsageRecord,
    spend: Option<UnrecordedSpend>,
}

#[derive(Default)]
struct Queue {
    rows: VecDeque<Waiting>,
    next_seq: u64,
    replaying: bool,
}

/// The rows waiting to be written. See the module documentation.
pub(crate) struct WaitingUsage {
    queue: Mutex<Queue>,
    first_delay: Duration,
    max_delay: Duration,
}

impl Default for WaitingUsage {
    fn default() -> Self {
        Self {
            queue: Mutex::default(),
            first_delay: REPLAY_FIRST_DELAY,
            max_delay: REPLAY_MAX_DELAY,
        }
    }
}

/// What the replay task does next.
pub(crate) enum Next {
    /// Write this row, then report it with [`WaitingUsage::written`].
    Write(u64, Box<UsageRecord>),
    /// Nothing waits; the task ends.
    Done,
}

impl WaitingUsage {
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

    /// Queue `record`. True when no task replays the queue, so the caller
    /// must start one.
    pub(crate) fn push(&self, record: UsageRecord, spend: Option<UnrecordedSpend>) -> bool {
        let (evicted, start) = {
            let mut queue = self.lock();
            let evicted = if queue.rows.len() >= MAX_WAITING_ROWS {
                queue.rows.pop_front()
            } else {
                None
            };
            let seq = queue.next_seq;
            queue.next_seq = queue.next_seq.wrapping_add(1);
            queue.rows.push_back(Waiting { seq, record, spend });
            let start = !queue.replaying;
            queue.replaying = true;
            (evicted, start)
        };
        if let Some(evicted) = evicted {
            give_up(&evicted.record, "the queue of unwritten usage rows is full");
        }
        start
    }

    /// The oldest waiting row, or [`Next::Done`] (and the replay task ends)
    /// when none waits.
    pub(crate) fn next(&self) -> Next {
        let mut queue = self.lock();
        match queue.rows.front() {
            Some(waiting) => Next::Write(waiting.seq, Box::new(waiting.record.clone())),
            None => {
                queue.replaying = false;
                Next::Done
            }
        }
    }

    /// Row `seq` was written at `cost_microcents`.
    pub(crate) fn written(&self, seq: u64, cost_microcents: i64) {
        let done = {
            let mut queue = self.lock();
            // The row may have been given up on while it was written, when
            // the queue filled up; its cost then stays counted.
            if queue.rows.front().map(|waiting| waiting.seq) == Some(seq) {
                queue.rows.pop_front()
            } else {
                None
            }
        };
        if let Some(waiting) = done {
            let entry = &waiting.record.entry;
            info!(
                project_id = ?entry.ai_context.project_id,
                request_id = ?entry.ai_context.request_id,
                provider = entry.provider,
                model = entry.model,
                cost_microcents = cost_microcents,
                recorded_at = %waiting.record.at,
                "Wrote AI usage that could not be written when the request finished"
            );
            if let Some(spend) = waiting.spend {
                spend.written(cost_microcents);
            }
        }
    }

    /// The replay of the oldest row failed.
    pub(crate) fn failed(&self, error: &crate::error::AiGatewayError, retry_in: Duration) {
        let waiting = self.lock().rows.len();
        warn!(
            waiting_rows = waiting,
            retry_in_secs = retry_in.as_secs(),
            error = %error,
            "Could not write waiting AI usage rows yet; retrying"
        );
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().rows.len()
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

    fn record(model: &str) -> UsageRecord {
        UsageRecord::now(UsageEntry {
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
            ai_context: AiRequestContext::default(),
        })
    }

    #[test]
    fn rows_are_replayed_oldest_first_and_the_task_ends_when_none_wait() {
        let waiting = WaitingUsage::default();
        assert!(waiting.push(record("first"), None), "no task replays yet");
        assert!(!waiting.push(record("second"), None), "one task is enough");
        let Next::Write(seq, row) = waiting.next() else {
            panic!("two rows wait");
        };
        assert_eq!(row.entry.model, "first");
        waiting.written(seq, 1);
        let Next::Write(seq, row) = waiting.next() else {
            panic!("one row waits");
        };
        assert_eq!(row.entry.model, "second");
        waiting.written(seq, 1);
        assert!(matches!(waiting.next(), Next::Done));
        assert!(waiting.push(record("third"), None), "the task ended");
    }

    #[test]
    fn a_full_queue_gives_up_its_oldest_row_but_keeps_its_cost_counted() {
        let ledger = Arc::new(SpendLedger::default());
        ledger.finish_read(1, 0, 0);
        let waiting = WaitingUsage::default();
        let spend = ledger.reserve(1, 1_000, 10).unwrap().keep_unrecorded(100);
        waiting.push(record("oldest"), Some(spend));
        let Next::Write(oldest, _) = waiting.next() else {
            panic!("a row waits");
        };
        for _ in 1..MAX_WAITING_ROWS {
            waiting.push(record("later"), None);
        }
        assert_eq!(
            ledger.reserve(1, 1_000, 10).unwrap_err(),
            Refused::Unrecorded { awaiting_rows: 1 }
        );
        waiting.push(record("one too many"), None);
        assert_eq!(waiting.len(), MAX_WAITING_ROWS);
        // The oldest row no longer pauses the project, and its cost stays.
        assert_eq!(ledger.unrecorded_of(1), 100);
        assert!(ledger.reserve(1, 1_000, 10).is_ok());
        // A write of it that finishes after it was given up on changes nothing.
        waiting.written(oldest, 100);
        assert_eq!(waiting.len(), MAX_WAITING_ROWS);
        assert_eq!(ledger.unrecorded_of(1), 100);
    }
}
