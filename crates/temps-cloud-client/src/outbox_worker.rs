// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The background task that drains the Cloud-primary span outbox
//! (ADR-041 §3b).
//!
//! # Why this is not [`crate::flusher`]
//!
//! The flusher ships **one batch per 15-second tick**. Measured against
//! `link.rs`'s 500-span batch that is a ceiling of roughly 33 spans/second, and
//! above that the spool backlogs permanently and then discards. That is a
//! correct, deliberate cadence for a best-effort mirror running beside the
//! instance's real work — but it cannot be a primary write path.
//!
//! This worker drains **until idle** instead: it keeps claiming and shipping
//! batches for as long as there is work, and only then returns to its poll
//! interval. The precedent is already in this repository —
//! `crates/temps-otel/src/services/cloud_backfill.rs` loops `link.flush()`
//! until `FlushOutcome::Idle` for exactly this reason, and that is how the
//! backfill achieves usable throughput over the same transport.
//!
//! That single change lifts the ceiling from ~33 spans/second to roughly 500
//! spans per round trip. ADR-041 §3b is explicit that the *next* lever —
//! bounded concurrent in-flight submissions — must not be pulled until Cloud
//! confirms that `/v1/telemetry`'s idempotency and metering tolerate concurrent
//! submissions from one instance. So the drain is sequential, and the load test
//! exists to prove that is sufficient before any project can be Cloud-primary.
//!
//! # Bounded memory
//!
//! Each cycle holds at most one claimed batch (`OUTBOX_BATCH_SIZE` spans) in
//! memory. The queue's cost is disk — rows in Postgres — not RAM, however long
//! the outage lasts. That is the property the in-memory spool cannot have at
//! any size.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use temps_cloud_protocol::Unavailable;
use uuid::Uuid;

use crate::consent::ConsentReprojector;
use crate::link::{CloudLink, OutboxShipOutcome, CONSENT_READ_TIMEOUT};
use crate::outbox::{SpanOutbox, DEAD_LETTER_PAYLOAD_RETENTION, OUTBOX_BATCH_SIZE};
use crate::spool::SpooledSpan;

/// Poll interval when the queue was empty last cycle.
///
/// One second, matching `ch_fanout`'s poll interval rather than the flusher's
/// 15 seconds: a fresh span also signals
/// [`SpanOutbox::wake_handle`](crate::outbox::SpanOutbox::wake_handle), so this
/// is only the ceiling on how long an *unsignalled* change (a row inserted by
/// another process, a recovered backend) waits to be noticed.
pub const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// First backoff step after a failed shipment.
pub const BASE_BACKOFF: Duration = Duration::from_secs(5);

/// Backoff ceiling.
///
/// Shorter than the mirror flusher's 300 s on purpose. A backed-off mirror
/// costs freshness; a backed-off primary path costs queue headroom, and every
/// second spent not retrying is a second closer to the byte cap and a real gap.
pub const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Longest a shutdown may spend on its final drain.
///
/// Matches the flusher's `SHUTDOWN_FLUSH_TIMEOUT` contract — a clean shutdown
/// should not lose work it could have delivered, and must not hang the process.
/// Unlike the flusher, nothing is lost when this times out: the rows are
/// durable and the next start resumes from them.
pub const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the worker re-reads the operator's byte cap and re-syncs its
/// cached queue size against Postgres.
pub const SETTINGS_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// What one drain cycle did.
#[derive(Debug, Clone, PartialEq)]
pub enum DrainOutcome {
    /// The queue is empty. Nothing left to do this cycle.
    Idle,
    /// Not linked, or telemetry export is off. Rows are retained; the write-mode
    /// fallback resolves this, not a retry.
    NotLinked,
    /// Everything claimed this cycle shipped.
    Drained { spans: usize, batches: usize },
    /// A shipment failed. `spans` is what had already shipped before the
    /// failure, so progress is never reported as zero just because the cycle
    /// ended badly.
    Failed {
        spans: usize,
        batches: usize,
        reason: String,
    },
    /// Cloud accepted, but answered with a condition only the operator can
    /// resolve. The caller must act on this rather than log it: under
    /// Cloud-primary writes, continuing to retry into an exhausted quota
    /// converts a billing state into data loss (ADR-041 §7b).
    NeedsOperator {
        spans: usize,
        batches: usize,
        detail: Unavailable,
    },
}

impl DrainOutcome {
    /// Spans that reached Cloud this cycle.
    pub fn shipped_spans(&self) -> usize {
        match self {
            DrainOutcome::Idle | DrainOutcome::NotLinked => 0,
            DrainOutcome::Drained { spans, .. }
            | DrainOutcome::Failed { spans, .. }
            | DrainOutcome::NeedsOperator { spans, .. } => *spans,
        }
    }

    /// Whether the next cycle should back off.
    pub fn should_back_off(&self) -> bool {
        matches!(
            self,
            DrainOutcome::Failed { .. } | DrainOutcome::NeedsOperator { .. }
        )
    }
}

/// Next interval after an outcome.
///
/// Separated from the loop so the policy is testable without waiting on real
/// time — a sleeping test is a slow test and a flaky one.
pub fn next_interval(current: Duration, outcome: &DrainOutcome) -> Duration {
    match outcome {
        // Progress, or nothing to do: return to the poll rate immediately.
        // Staying backed off after a recovery would leave a queue draining
        // minutes slower than it could, and queue headroom is what stands
        // between an outage and a gap.
        DrainOutcome::Idle | DrainOutcome::Drained { .. } => IDLE_POLL_INTERVAL,
        // Not linked: there is nothing to poll for, but keep ticking so linking
        // (or re-enabling telemetry) is noticed without a restart.
        DrainOutcome::NotLinked => MAX_BACKOFF,
        DrainOutcome::Failed { .. } | DrainOutcome::NeedsOperator { .. } => {
            (current.max(BASE_BACKOFF) * 2).min(MAX_BACKOFF)
        }
    }
}

/// Roll back the attempt a claim spent on rows that were never offered to
/// Cloud. If the rollback itself fails the rows keep that attempt, and a row
/// on its last one is then claimed no more; say so loudly with the ids, since
/// nothing else will.
async fn release_unoffered(outbox: &SpanOutbox, ids: &[i64]) {
    if let Err(error) = outbox.release_claim(ids).await {
        tracing::error!(
            rows = ids.len(),
            first_id = ids.first().copied(),
            last_id = ids.last().copied(),
            %error,
            "Could not return Temps Cloud telemetry outbox rows that were claimed but never \
             sent; they keep the attempt, and a row on its last attempt will not be retried"
        );
    }
}

/// Writes a project's queued Cloud-primary spans back to local storage.
///
/// The outbox holds the only copy of a Cloud-primary span. When a project may
/// no longer send queryable spans (its fidelity was lowered after a late
/// enqueue, or it is gone), its rows must not be settled against a metered
/// placeholder; the host writes them to local storage and settles them as
/// spilled instead.
#[async_trait::async_trait]
pub trait OutboxSpill: Send + Sync {
    /// Spill what is queued for `project_ids`; returns how many spans were
    /// written and settled.
    async fn spill_projects(&self, project_ids: &[i32]) -> usize;

    /// Spill exactly the pending rows `row_ids` and nothing else; returns how
    /// many spans were written and settled. For rows that may not go to the
    /// current destination while other rows of the same projects may.
    async fn spill_rows(&self, row_ids: &[i64]) -> usize;
}

/// A claim the ship path has not offered to Cloud yet.
///
/// Dropping it before [`Self::disarm`] while nothing was offered (the drain
/// was cancelled while it waited for the flush lock or read consent) returns
/// the attempt the claim spent. The release runs detached because a drop
/// cannot await; once the ship path sets `offered` the batch may have reached
/// Cloud, so the attempt is kept and the claim simply expires.
struct UnofferedClaim<'a> {
    outbox: &'a SpanOutbox,
    ids: Vec<i64>,
    offered: AtomicBool,
    armed: bool,
}

impl<'a> UnofferedClaim<'a> {
    fn new(outbox: &'a SpanOutbox, ids: Vec<i64>) -> Self {
        Self {
            outbox,
            ids,
            offered: AtomicBool::new(false),
            armed: true,
        }
    }

    fn offered(&self) -> &AtomicBool {
        &self.offered
    }

    /// The ship path returned; the caller settles the rows itself. Says
    /// whether the batch was offered to Cloud.
    fn disarm(mut self) -> bool {
        self.armed = false;
        self.offered.load(Ordering::Acquire)
    }
}

impl Drop for UnofferedClaim<'_> {
    fn drop(&mut self) {
        if self.armed && !self.offered.load(Ordering::Acquire) {
            self.outbox
                .release_claim_detached(std::mem::take(&mut self.ids));
        }
    }
}

/// Drain the outbox until it is empty, a shipment fails, or `max_batches` have
/// been shipped.
///
/// `max_batches` bounds one cycle so a very deep queue cannot monopolise the
/// task forever and starve the shutdown signal. It is a fairness bound, not a
/// throughput bound: the loop re-enters immediately on the next tick because
/// [`next_interval`] returns the poll rate after progress.
pub async fn drain_until_idle(
    link: &CloudLink,
    outbox: &SpanOutbox,
    consent: &dyn ConsentReprojector,
    spill: &dyn OutboxSpill,
    max_batches: usize,
) -> DrainOutcome {
    let mut shipped_spans = 0usize;
    let mut shipped_batches = 0usize;

    for _ in 0..max_batches {
        // ADR-040 §10: a row was projected under the consent in force when it
        // was enqueued. Each project's *current* consent is applied before it
        // leaves, so a key removed or a fidelity lowered since then is not
        // sent; the ship path applies it. It is also read once here, before
        // the claim, so a consent store that cannot be answered leaves every
        // row exactly as it was instead of claiming and releasing a batch on
        // every retry.
        let upcoming = match outbox.next_claim_project_ids(OUTBOX_BATCH_SIZE).await {
            Ok(upcoming) => upcoming,
            Err(error) => {
                return DrainOutcome::Failed {
                    spans: shipped_spans,
                    batches: shipped_batches,
                    reason: error.to_string(),
                }
            }
        };
        if !upcoming.is_empty() {
            // Bounded like the read under the lock: a stalled policy query
            // must not hold the worker loop where it cannot see shutdown.
            let failure = match tokio::time::timeout(
                CONSENT_READ_TIMEOUT,
                consent.current_consent(&upcoming),
            )
            .await
            {
                Ok(Ok(_)) => None,
                Ok(Err(error)) => Some(error.to_string()),
                Err(_) => Some(format!(
                    "the current Temps Cloud telemetry consent of projects {upcoming:?} could \
                     not be read within {} s, so no queued spans were claimed this cycle",
                    CONSENT_READ_TIMEOUT.as_secs()
                )),
            };
            if let Some(reason) = failure {
                return DrainOutcome::Failed {
                    spans: shipped_spans,
                    batches: shipped_batches,
                    reason,
                };
            }
        }

        let claimed = match outbox.claim(OUTBOX_BATCH_SIZE).await {
            Ok(claimed) => claimed,
            Err(error) => {
                return DrainOutcome::Failed {
                    spans: shipped_spans,
                    batches: shipped_batches,
                    reason: error.to_string(),
                }
            }
        };

        if claimed.is_empty() {
            return if shipped_batches == 0 {
                DrainOutcome::Idle
            } else {
                DrainOutcome::Drained {
                    spans: shipped_spans,
                    batches: shipped_batches,
                }
            };
        }

        let ids: Vec<i64> = claimed.iter().map(|row| row.id).collect();
        let count = claimed.len();
        let batch: Vec<SpooledSpan> = claimed
            .into_iter()
            .map(|row| SpooledSpan {
                project_id: Some(row.project_id),
                span: row.span,
            })
            .collect();

        // The read above only gates the claim. The consent that decides what
        // leaves is read again by the ship path once it holds the link's
        // flush lock, so an allowlist changed while this batch waited behind a
        // mirror or scoped flush is the one applied. Until the ship path says
        // it offered the batch, cancelling this drain (shutdown, a dropped
        // task) gives the attempt back instead of leaving it spent on rows
        // that never left.
        let guard = UnofferedClaim::new(outbox, ids.clone());
        // A fresh submission id per attempt-group. The rows themselves are the
        // durable record and the retry unit, so there is no cross-restart id to
        // preserve the way `flush`'s `pending_submission` has to.
        let shipped = link
            .ship_outbox_batch(Uuid::new_v4(), batch, consent, guard.offered())
            .await;
        let offered = guard.disarm();
        match shipped {
            OutboxShipOutcome::Shipped { spans, warning } => {
                if let Err(error) = outbox.mark_delivered(&ids).await {
                    // Cloud has the spans; we could not record that. Retrying is
                    // safe — `/v1/telemetry` is idempotent per submission id and
                    // Cloud dedupes — so leave the rows pending rather than
                    // guessing.
                    tracing::warn!(
                        rows = ids.len(),
                        %error,
                        "Temps Cloud accepted a telemetry batch but the acknowledgement could \
                         not be recorded; the rows will be retried"
                    );
                    return DrainOutcome::Failed {
                        spans: shipped_spans,
                        batches: shipped_batches,
                        reason: error.to_string(),
                    };
                }
                shipped_spans += spans;
                shipped_batches += 1;

                if let Some(detail) = warning {
                    // Accepted, but degraded. Stop the cycle and hand the
                    // condition up: continuing to drain into an exhausted quota
                    // is how a billing state becomes data loss.
                    return DrainOutcome::NeedsOperator {
                        spans: shipped_spans,
                        batches: shipped_batches,
                        detail,
                    };
                }
            }
            OutboxShipOutcome::Retained { reason, .. } => {
                let _ = outbox.record_attempt_failure(&ids, &reason).await;
                return DrainOutcome::Failed {
                    spans: shipped_spans,
                    batches: shipped_batches,
                    reason,
                };
            }
            OutboxShipOutcome::Blocked { reason, .. } => {
                let _ = outbox.record_attempt_failure(&ids, &reason).await;
                return DrainOutcome::Failed {
                    spans: shipped_spans,
                    batches: shipped_batches,
                    reason,
                };
            }
            OutboxShipOutcome::ConsentUnavailable { reason, .. } => {
                // Nothing was offered: the consent that would decide what
                // leaves could not be read. The rows keep their attempt.
                release_unoffered(outbox, &ids).await;
                return DrainOutcome::Failed {
                    spans: shipped_spans,
                    batches: shipped_batches,
                    reason,
                };
            }
            OutboxShipOutcome::NotQueryable { project_ids, .. } => {
                // Nothing was offered. Give the attempt back, then move these
                // projects' queued spans to local storage, where they are kept
                // rather than replaced by a metered placeholder in Cloud.
                release_unoffered(outbox, &ids).await;
                let spilled = spill.spill_projects(&project_ids).await;
                if spilled == 0 {
                    return DrainOutcome::Failed {
                        spans: shipped_spans,
                        batches: shipped_batches,
                        reason: format!(
                            "queued spans of projects {project_ids:?} may no longer be sent to \
                             Temps Cloud as queryable data and could not be written back to \
                             local storage; they stay queued"
                        ),
                    };
                }
                tracing::info!(
                    ?project_ids,
                    spilled,
                    "Wrote queued Cloud-primary spans of projects that may no longer send \
                     queryable spans back to local storage"
                );
                continue;
            }
            OutboxShipOutcome::DestinationChanged { stale_rows, .. } => {
                // Queued under a credential the link no longer holds. Nothing
                // was offered and the attempt goes back. Exactly those rows are
                // written to local storage; the batch's other rows were queued
                // under the current credential and are claimed again next.
                release_unoffered(outbox, &ids).await;
                let stale_ids: Vec<i64> = stale_rows
                    .iter()
                    .filter_map(|position| ids.get(*position).copied())
                    .collect();
                let spilled = spill.spill_rows(&stale_ids).await;
                if spilled == 0 {
                    return DrainOutcome::Failed {
                        spans: shipped_spans,
                        batches: shipped_batches,
                        reason: format!(
                            "{} queued span(s) were queued for a Temps Cloud credential this \
                             instance no longer holds and could not be written back to local \
                             storage; they stay queued and are not sent under the current one",
                            stale_ids.len()
                        ),
                    };
                }
                tracing::warn!(
                    rows = stale_ids.len(),
                    spilled,
                    "Wrote Cloud-primary spans queued under a Temps Cloud credential this \
                     instance no longer holds back to local storage instead of sending them \
                     under the current one"
                );
                continue;
            }
            OutboxShipOutcome::NotLinked if offered => {
                // Export was switched off, or the link changed, after the
                // request started: Cloud may hold the batch. That attempt
                // counts like any other one that got no acknowledgement.
                let _ = outbox
                    .record_attempt_failure(
                        &ids,
                        "Temps Cloud telemetry export stopped while the batch was in flight; \
                         Cloud may have received it",
                    )
                    .await;
                return DrainOutcome::NotLinked;
            }
            OutboxShipOutcome::NotLinked => {
                // Roll the attempt back: an unlinked instance did not *fail* to
                // deliver, it was never asked to. Counting these would burn the
                // retry budget of every queued span during a disconnect and
                // dead-letter the queue for a reason that has nothing to do
                // with the spans.
                release_unoffered(outbox, &ids).await;
                return DrainOutcome::NotLinked;
            }
            OutboxShipOutcome::Idle => {
                release_unoffered(outbox, &ids).await;
                return DrainOutcome::Idle;
            }
        }

        // Defensive: an ack that reports fewer spans than were claimed is still
        // an ack for the batch, and the rows are already settled. Nothing to do
        // here beyond keeping the loop honest about what it counted.
        debug_assert!(count > 0);
    }

    DrainOutcome::Drained {
        spans: shipped_spans,
        batches: shipped_batches,
    }
}

/// Batches shipped per cycle before the loop yields to its select.
///
/// 40 × 500 = 20,000 spans, which at the load test's sustained rate is several
/// minutes of backlog per cycle — deep enough that a recovering instance
/// catches up quickly, bounded enough that a shutdown signal is never more than
/// one batch's round trip away from being seen.
const MAX_BATCHES_PER_CYCLE: usize = 40;

/// Reads the operator's byte cap from wherever the host keeps its settings.
///
/// A trait rather than a direct `ConfigService` dependency because
/// `temps-cloud-client` deliberately does not depend on `temps-config` — the
/// crate is meant to stay readable as "exactly what leaves the machine". The
/// host wires the real implementation at startup.
#[async_trait::async_trait]
pub trait OutboxCapSource: Send + Sync {
    /// Current cap in bytes, from the singleton `settings` row.
    ///
    /// Returning `None` means the setting could not be read; the worker keeps
    /// the cap it already has rather than falling back to a default, because
    /// silently widening or narrowing a data-loss boundary on a transient
    /// database blip is worse than being briefly stale.
    async fn outbox_max_bytes(&self) -> Option<u64>;
}

/// Notified of every drain outcome.
///
/// The worker itself knows nothing about projects or write modes — it moves
/// rows. ADR-041 §7b's decision, that a sustained refusal must close the `cloud`
/// interval and resume local writes rather than retrying until the queue
/// overflows, belongs to whoever owns those concepts. This is how that owner
/// hears about it, rather than the worker growing a dependency on the write
/// mode or the caller having to poll for a condition it can only infer.
#[async_trait::async_trait]
pub trait DrainObserver: Send + Sync {
    async fn on_outcome(&self, outcome: &DrainOutcome);
}

/// Run until cancelled. Spawn this once at instance startup, beside the mirror
/// flusher — the two serve different projects and neither replaces the other.
pub async fn run(
    link: Arc<CloudLink>,
    outbox: Arc<SpanOutbox>,
    consent: Arc<dyn ConsentReprojector>,
    spill: Arc<dyn OutboxSpill>,
    cap_source: Option<Arc<dyn OutboxCapSource>>,
    observer: Option<Arc<dyn DrainObserver>>,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) {
    let wake = outbox.wake_handle();
    let mut interval = IDLE_POLL_INTERVAL;
    let mut settings_refresh = tokio::time::interval(SETTINGS_REFRESH_INTERVAL);
    settings_refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Re-read the true queue size before accepting anything: a restart starts
    // with a zeroed cache, and without this the first enqueue would happily
    // double the queue past its cap.
    if let Err(error) = outbox.resync().await {
        tracing::warn!(
            %error,
            "Could not read the Temps Cloud telemetry outbox size at startup; \
             the byte cap will be enforced from the next successful resync"
        );
    }

    tracing::info!(
        max_bytes = outbox.max_bytes(),
        batch_size = OUTBOX_BATCH_SIZE,
        "Cloud-primary telemetry outbox worker starting"
    );

    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = wake.notified() => {}
            _ = settings_refresh.tick() => {
                refresh_settings(&outbox, cap_source.as_ref()).await;
                continue;
            }
            _ = cancel.changed() => {
                if *cancel.borrow() {
                    // Bounded final drain. Nothing is lost if it times out —
                    // the rows are durable, which is the entire point.
                    match tokio::time::timeout(
                        SHUTDOWN_DRAIN_TIMEOUT,
                        drain_until_idle(&link, &outbox, consent.as_ref(), spill.as_ref(), MAX_BATCHES_PER_CYCLE),
                    )
                    .await
                    {
                        Ok(outcome) => tracing::info!(
                            shipped = outcome.shipped_spans(),
                            "Cloud-primary telemetry outbox drained during shutdown"
                        ),
                        Err(_) => tracing::info!(
                            timeout_secs = SHUTDOWN_DRAIN_TIMEOUT.as_secs(),
                            "Shutdown drain of the Cloud-primary telemetry outbox timed out; \
                             queued spans are durable and will ship after restart"
                        ),
                    }
                    tracing::info!("Cloud-primary telemetry outbox worker stopped");
                    return;
                }
            }
        }

        // ADR-041 §7c: a feature-switch change queues an async fallback that
        // `set_feature_switches` (which is synchronous, and called from the
        // settings path) cannot run itself. Run it before draining, so the
        // drain sees the post-fallback queue.
        link.run_pending_telemetry_fallback().await;

        let outcome = drain_until_idle(
            &link,
            &outbox,
            consent.as_ref(),
            spill.as_ref(),
            MAX_BATCHES_PER_CYCLE,
        )
        .await;
        interval = next_interval(interval, &outcome);

        // Before logging, so the write-mode owner reacts to a quota refusal in
        // the same cycle it happened rather than one interval later.
        if let Some(observer) = observer.as_ref() {
            observer.on_outcome(&outcome).await;
        }

        match &outcome {
            DrainOutcome::Drained { spans, batches } => {
                tracing::debug!(spans, batches, "shipped queued telemetry to Temps Cloud");
            }
            DrainOutcome::Failed {
                spans,
                batches,
                reason,
            } => {
                tracing::warn!(
                    shipped_spans = spans,
                    shipped_batches = batches,
                    reason,
                    retry_in_secs = interval.as_secs(),
                    "Cloud-primary telemetry shipment failed; spans remain queued"
                );
            }
            DrainOutcome::NeedsOperator { detail, .. } => {
                tracing::error!(
                    detail = ?detail,
                    "Temps Cloud accepted telemetry but needs operator action; \
                     Cloud-primary projects may be falling back to local storage"
                );
            }
            DrainOutcome::Idle | DrainOutcome::NotLinked => {}
        }

        // Cheap: one `DELETE` against a partial index, and only when there is
        // something to remove. Keeping it in the same loop avoids a second task
        // and a second set of timers for a table this small.
        if matches!(outcome, DrainOutcome::Idle) {
            if let Err(error) = outbox.sweep_settled().await {
                tracing::warn!(%error, "Temps Cloud telemetry outbox sweep failed");
            }
            // A dead letter is kept as evidence; the span it carried is not kept
            // forever. Nulling the payload past its age bound leaves the row —
            // and therefore the operator's "N deliveries failed, here is why" —
            // intact.
            match outbox.redact_expired_dead_letters().await {
                Ok(0) => {}
                Ok(rows) => tracing::info!(
                    rows,
                    retention_days = DEAD_LETTER_PAYLOAD_RETENTION.as_secs() / 86_400,
                    "Removed the span content of dead-lettered Temps Cloud telemetry rows past \
                     their retention; the failure record itself is kept"
                ),
                Err(error) => tracing::warn!(
                    %error,
                    "Could not redact expired Temps Cloud telemetry dead letters"
                ),
            }
            // Rows whose project has been deleted are never claimed, so without
            // this they would sit in the queue consuming the operator's byte cap
            // for as long as the instance runs.
            match outbox.purge_orphaned().await {
                Ok(0) => {}
                Ok(rows) => tracing::info!(
                    rows,
                    "Removed queued Temps Cloud telemetry rows whose project no longer exists"
                ),
                Err(error) => tracing::warn!(
                    %error,
                    "Could not purge orphaned Temps Cloud telemetry outbox rows"
                ),
            }
            if let Err(error) = outbox.resync().await {
                tracing::warn!(%error, "Temps Cloud telemetry outbox resync failed");
            }
        }
    }
}

async fn refresh_settings(outbox: &SpanOutbox, cap_source: Option<&Arc<dyn OutboxCapSource>>) {
    let Some(source) = cap_source else {
        return;
    };
    if let Some(max_bytes) = source.outbox_max_bytes().await {
        if max_bytes != outbox.max_bytes() {
            tracing::info!(
                previous_bytes = outbox.max_bytes(),
                max_bytes,
                "Temps Cloud telemetry outbox cap changed"
            );
            outbox.set_max_bytes(max_bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spills nothing, as a host with no local store would.
    struct NoSpill;

    #[async_trait::async_trait]
    impl OutboxSpill for NoSpill {
        async fn spill_projects(&self, _project_ids: &[i32]) -> usize {
            0
        }
        async fn spill_rows(&self, _row_ids: &[i64]) -> usize {
            0
        }
    }

    /// Records which projects and rows it was asked to spill and reports
    /// `spilled`.
    struct RecordingSpill {
        asked: std::sync::Mutex<Vec<i32>>,
        asked_rows: std::sync::Mutex<Vec<i64>>,
        spilled: usize,
    }

    impl RecordingSpill {
        fn reporting(spilled: usize) -> Self {
            Self {
                asked: Default::default(),
                asked_rows: Default::default(),
                spilled,
            }
        }
    }

    #[async_trait::async_trait]
    impl OutboxSpill for RecordingSpill {
        async fn spill_projects(&self, project_ids: &[i32]) -> usize {
            self.asked
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend_from_slice(project_ids);
            self.spilled
        }
        async fn spill_rows(&self, row_ids: &[i64]) -> usize {
            self.asked_rows
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend_from_slice(row_ids);
            self.spilled
        }
    }

    /// Refuses every batch, as when the project rows cannot be read.
    struct UnreadableConsent;

    #[async_trait::async_trait]
    impl ConsentReprojector for UnreadableConsent {
        async fn current_consent(
            &self,
            project_ids: &[i32],
        ) -> Result<crate::consent::AttributeConsent, crate::consent::ConsentLookupError> {
            Err(crate::consent::ConsentLookupError {
                project_ids: project_ids.to_vec(),
                reason: "connection reset".to_string(),
            })
        }
    }

    /// Answers every project as allowed only the metered shape.
    struct MeteredOnlyConsent;

    #[async_trait::async_trait]
    impl ConsentReprojector for MeteredOnlyConsent {
        async fn current_consent(
            &self,
            project_ids: &[i32],
        ) -> Result<crate::consent::AttributeConsent, crate::consent::ConsentLookupError> {
            Ok(crate::consent::AttributeConsent::new(
                project_ids
                    .iter()
                    .map(|id| (*id, crate::consent::ProjectConsent::MeteredOnly))
                    .collect(),
            ))
        }
    }

    fn peeked(project_id: i32) -> std::collections::BTreeMap<&'static str, sea_orm::Value> {
        std::collections::BTreeMap::from([("project_id", project_id.into())])
    }

    /// The project pseudonym under [`linked_link`]'s credential, which is the
    /// one an enqueue made through that link would have recorded.
    fn current_project_ref(project_id: i32) -> String {
        let directory = tempfile::tempdir().expect("temp dir");
        linked_link(directory.path())
            .pseudonymize_telemetry_id("project", &project_id.to_string())
            .expect("pseudonymise under the test credential")
    }

    /// One claimed row of `project_id` holding a span as the queryable
    /// projection captured it under the link's current credential.
    fn claimed_row(project_id: i32) -> std::collections::BTreeMap<&'static str, sea_orm::Value> {
        claimed_row_with_ref(project_id, current_project_ref(project_id))
    }

    fn claimed_row_with_ref(
        project_id: i32,
        project_ref: String,
    ) -> std::collections::BTreeMap<&'static str, sea_orm::Value> {
        claimed_row_numbered(11, project_id, project_ref)
    }

    fn claimed_row_numbered(
        id: i64,
        project_id: i32,
        project_ref: String,
    ) -> std::collections::BTreeMap<&'static str, sea_orm::Value> {
        let payload = serde_json::to_string(&temps_cloud_protocol::SpanRecord {
            trace_id: "4bf92f3577b34da6a3ce929d0e0e4736".into(),
            span_id: "00f067aa0ba902b7".into(),
            name: "GET /orders/{id}".into(),
            attributes: [("url.path".to_string(), "/orders/42".to_string())].into(),
            project_ref,
            ..Default::default()
        })
        .expect("serialize span");
        std::collections::BTreeMap::from([
            ("id", id.into()),
            ("project_id", project_id.into()),
            ("payload_bytes", (payload.len() as i32).into()),
            ("payload", payload.into()),
            ("enqueued_at", chrono::Utc::now().into()),
        ])
    }

    fn transaction_log(db: Arc<sea_orm::DatabaseConnection>) -> String {
        format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("sole test database owner")
                .into_transaction_log()
        )
    }

    #[tokio::test]
    async fn a_batch_whose_consent_cannot_be_read_is_not_claimed() {
        // The consent is read before the claim, so an unreadable one leaves
        // every row as it was: no attempt spent, and nothing whose rollback
        // could itself fail and strand a row on its last attempt.
        use sea_orm::{DatabaseBackend, MockDatabase};
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![peeked(7)]])
                .into_connection(),
        );
        let outbox = SpanOutbox::new(db.clone(), 1_000_000);
        let directory = tempfile::tempdir().expect("temp dir");
        let link = CloudLink::load(directory.path().to_path_buf(), "test");

        match drain_until_idle(&link, &outbox, &UnreadableConsent, &NoSpill, 1).await {
            DrainOutcome::Failed { spans, reason, .. } => {
                assert_eq!(spans, 0);
                assert!(
                    reason.contains("consent") && reason.contains('7'),
                    "{reason}"
                );
            }
            other => panic!("expected a failed drain, got {other:?}"),
        }
        drop(outbox);
        let log = transaction_log(db);
        assert!(
            !log.contains("attempts = attempts + 1"),
            "nothing may be claimed on a consent that could not be read: {log}"
        );
    }

    /// Answers the pre-claim read with an allowlist, then behaves as `later`
    /// for the read the ship path makes once it holds the flush lock.
    struct AnswersOnce {
        calls: std::sync::atomic::AtomicUsize,
        later: Later,
    }

    enum Later {
        Fails,
        /// Signals `entered`, then never answers, like a stalled query.
        Stalls(Arc<tokio::sync::Notify>),
    }

    #[async_trait::async_trait]
    impl ConsentReprojector for AnswersOnce {
        async fn current_consent(
            &self,
            project_ids: &[i32],
        ) -> Result<crate::consent::AttributeConsent, crate::consent::ConsentLookupError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(crate::consent::AttributeConsent::new(
                    project_ids
                        .iter()
                        .map(|id| {
                            (
                                *id,
                                crate::consent::ProjectConsent::Queryable {
                                    allowed_keys: ["url.path".to_string()].into(),
                                },
                            )
                        })
                        .collect(),
                ));
            }
            match &self.later {
                Later::Fails => Err(crate::consent::ConsentLookupError {
                    project_ids: project_ids.to_vec(),
                    reason: "connection reset".to_string(),
                }),
                Later::Stalls(entered) => {
                    entered.notify_one();
                    std::future::pending().await
                }
            }
        }
    }

    /// A link that is enrolled with telemetry export on, pointed at a host
    /// these tests never reach: each one stops before the request.
    fn linked_link(directory: &std::path::Path) -> CloudLink {
        let mut state = crate::EnrollmentState::new("https://cloud.test/");
        state.token = Some("instance-token".to_string());
        state.tenant_id = Some(Uuid::new_v4());
        state
            .save(&directory.join("cloud-link/state.json"))
            .expect("persist enrollment state");
        let link = CloudLink::load(directory.to_path_buf(), "test");
        link.set_feature_switches(crate::CloudFeatureSwitches {
            telemetry: true,
            ..Default::default()
        })
        .expect("enable telemetry export");
        link
    }

    fn claim_then_release() -> Arc<sea_orm::DatabaseConnection> {
        use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
        Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![peeked(7)], vec![claimed_row(7)]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        )
    }

    #[tokio::test]
    async fn a_claimed_batch_whose_consent_cannot_be_read_under_the_lock_is_released() {
        // The read that decides what leaves happens once the ship path holds
        // the flush lock, after the claim. When it fails the claim is rolled
        // back rather than counted.
        let db = claim_then_release();
        let outbox = SpanOutbox::new(db.clone(), 1_000_000);
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_link(directory.path());
        let consent = AnswersOnce {
            calls: Default::default(),
            later: Later::Fails,
        };

        match drain_until_idle(&link, &outbox, &consent, &NoSpill, 1).await {
            DrainOutcome::Failed { spans, reason, .. } => {
                assert_eq!(spans, 0);
                assert!(reason.contains("connection reset"), "{reason}");
            }
            other => panic!("expected a failed drain, got {other:?}"),
        }
        drop(outbox);
        let log = transaction_log(db);
        assert!(
            log.contains("GREATEST(attempts - 1, 0)"),
            "the claim is released without spending an attempt: {log}"
        );
    }

    #[tokio::test]
    async fn a_drain_cancelled_before_its_batch_is_offered_gives_the_attempt_back() {
        // Shutdown can cancel the drain while the ship path waits for the
        // flush lock or reads consent. Nothing was offered, so the claim's
        // attempt is returned instead of left spent on rows that never left.
        let db = claim_then_release();
        let outbox = Arc::new(SpanOutbox::new(db.clone(), 1_000_000));
        let directory = tempfile::tempdir().expect("temp dir");
        let link = Arc::new(linked_link(directory.path()));
        let entered = Arc::new(tokio::sync::Notify::new());
        let consent = Arc::new(AnswersOnce {
            calls: Default::default(),
            later: Later::Stalls(entered.clone()),
        });

        let drain = tokio::spawn({
            let (link, outbox, consent) = (link.clone(), outbox.clone(), consent.clone());
            async move { drain_until_idle(&link, &outbox, consent.as_ref(), &NoSpill, 1).await }
        });
        tokio::time::timeout(Duration::from_secs(30), entered.notified())
            .await
            .expect("the ship path must reach the consent read");
        drain.abort();
        assert!(drain
            .await
            .expect_err("the drain was aborted")
            .is_cancelled());
        drop(outbox);

        // The release runs detached from the cancelled drain; wait for it to
        // give up its handle on the database.
        let mut db = db;
        let mut released = None;
        for _ in 0..5_000 {
            match Arc::try_unwrap(db) {
                Ok(connection) => {
                    released = Some(connection);
                    break;
                }
                Err(shared) => {
                    db = shared;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        }
        let log = format!(
            "{:?}",
            released
                .expect("the detached release must finish")
                .into_transaction_log()
        );
        assert!(
            log.contains("GREATEST(attempts - 1, 0)"),
            "a cancelled drain gives the claim's attempt back: {log}"
        );
    }

    /// Never answers, like a policy query stuck on a lock.
    struct StalledConsent;

    #[async_trait::async_trait]
    impl ConsentReprojector for StalledConsent {
        async fn current_consent(
            &self,
            _project_ids: &[i32],
        ) -> Result<crate::consent::AttributeConsent, crate::consent::ConsentLookupError> {
            std::future::pending().await
        }
    }

    /// Answers every project as queryable with `url.path` allowed.
    struct QueryableConsent;

    #[async_trait::async_trait]
    impl ConsentReprojector for QueryableConsent {
        async fn current_consent(
            &self,
            project_ids: &[i32],
        ) -> Result<crate::consent::AttributeConsent, crate::consent::ConsentLookupError> {
            Ok(crate::consent::AttributeConsent::new(
                project_ids
                    .iter()
                    .map(|id| {
                        (
                            *id,
                            crate::consent::ProjectConsent::Queryable {
                                allowed_keys: ["url.path".to_string()].into(),
                            },
                        )
                    })
                    .collect(),
            ))
        }
    }

    #[tokio::test]
    async fn a_stalled_consent_read_before_the_claim_gives_up_without_claiming() {
        // The worker loop awaits the drain outside its shutdown select, so a
        // policy query that never returns must not hold it there.
        use sea_orm::{DatabaseBackend, MockDatabase};
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![peeked(7)]])
                .into_connection(),
        );
        let outbox = SpanOutbox::new(db.clone(), 1_000_000);
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_link(directory.path());

        let outcome = tokio::time::timeout(
            CONSENT_READ_TIMEOUT * 10,
            drain_until_idle(&link, &outbox, &StalledConsent, &NoSpill, 1),
        )
        .await
        .expect("the pre-claim consent read must be bounded");
        match outcome {
            DrainOutcome::Failed { spans, reason, .. } => {
                assert_eq!(spans, 0);
                assert!(reason.contains("could not be read within"), "{reason}");
            }
            other => panic!("expected a failed drain, got {other:?}"),
        }
        drop(outbox);
        let log = transaction_log(db);
        assert!(
            !log.contains("attempts = attempts + 1"),
            "nothing may be claimed on a consent read that timed out: {log}"
        );
    }

    /// A Cloud stub whose telemetry endpoint signals `uploading` and never
    /// answers, so a test can act while a batch is in flight.
    async fn link_with_stalled_upload(
        directory: &std::path::Path,
        uploading: Arc<tokio::sync::Notify>,
    ) -> Option<CloudLink> {
        use axum::routing::post;
        let app = axum::Router::new()
            .route(
                "/v1/enroll",
                post(|| async {
                    axum::Json(serde_json::json!({
                        "tenant_id": Uuid::new_v4(),
                        "instance_token": "inst_outbox_worker_test"
                    }))
                }),
            )
            .route(
                "/v1/telemetry",
                post(move || {
                    let uploading = uploading.clone();
                    async move {
                        uploading.notify_one();
                        std::future::pending::<()>().await;
                    }
                }),
            );
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipping outbox worker network test: sandbox denied TCP bind");
                return None;
            }
            Err(error) => panic!("test server must bind: {error}"),
        };
        let address = listener.local_addr().expect("test server has an address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let link =
            CloudLink::load_for_loopback_development(directory.to_path_buf(), "outbox-worker-test");
        link.configure(
            crate::BackendUrl::loopback_development(&format!("http://{address}"))
                .expect("stub backend URL must be accepted"),
        )
        .expect("test link must be configured");
        link.enroll("outbox-code")
            .await
            .expect("test link must enroll");
        link.set_feature_switches(crate::CloudFeatureSwitches {
            telemetry: true,
            ..Default::default()
        })
        .expect("enable telemetry export");
        Some(link)
    }

    #[tokio::test]
    async fn a_batch_interrupted_after_it_was_offered_keeps_its_attempt() {
        // Switching export off while the request is in flight returns
        // NotLinked, but Cloud may already hold the batch: the attempt is
        // recorded, not given back.
        use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
        let directory = tempfile::tempdir().expect("temp dir");
        let uploading = Arc::new(tokio::sync::Notify::new());
        let Some(link) = link_with_stalled_upload(directory.path(), uploading.clone()).await else {
            return;
        };
        let link = Arc::new(link);
        // Enqueued under this link's own credential.
        let project_ref = link
            .pseudonymize_telemetry_id("project", "7")
            .expect("pseudonymise under the test credential");
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![peeked(7)], vec![claimed_row_with_ref(7, project_ref)]])
                .append_exec_results([
                    MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                    MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 0,
                    },
                ])
                .into_connection(),
        );
        let outbox = Arc::new(SpanOutbox::new(db.clone(), 1_000_000));

        let drain = tokio::spawn({
            let (link, outbox) = (link.clone(), outbox.clone());
            async move { drain_until_idle(&link, &outbox, &QueryableConsent, &NoSpill, 1).await }
        });
        tokio::time::timeout(Duration::from_secs(30), uploading.notified())
            .await
            .expect("the batch must reach Cloud");
        link.set_feature_switches(crate::CloudFeatureSwitches::default())
            .expect("disable telemetry export");

        let outcome = tokio::time::timeout(Duration::from_secs(30), drain)
            .await
            .expect("revocation must interrupt the upload")
            .expect("the drain must not panic");
        assert_eq!(outcome, DrainOutcome::NotLinked);
        drop(outbox);
        let log = transaction_log(db);
        assert!(
            !log.contains("GREATEST(attempts - 1, 0)"),
            "an offered batch keeps its attempt: {log}"
        );
        assert!(
            log.contains("may have received it"),
            "the interrupted attempt is recorded: {log}"
        );
    }

    #[tokio::test]
    async fn a_batch_whose_project_may_no_longer_send_queryable_spans_is_spilled_not_sent() {
        // A late Cloud-primary enqueue committed after the project was moved
        // to local storage and lowered to metered. Its row holds the only copy
        // of the span: it goes back to local storage, and no metered
        // placeholder is sent in its place.
        let db = claim_then_release();
        let outbox = SpanOutbox::new(db.clone(), 1_000_000);
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_link(directory.path());
        let spill = RecordingSpill::reporting(1);

        let outcome = drain_until_idle(&link, &outbox, &MeteredOnlyConsent, &spill, 1).await;
        assert_eq!(
            outcome,
            DrainOutcome::Drained {
                spans: 0,
                batches: 0
            },
            "nothing was sent to Cloud"
        );
        assert_eq!(*spill.asked.lock().expect("spill record"), vec![7]);
        drop(outbox);
        let log = transaction_log(db);
        assert!(
            log.contains("GREATEST(attempts - 1, 0)"),
            "the claim gives its attempt back before the spill: {log}"
        );
    }

    #[tokio::test]
    async fn only_rows_queued_under_a_previous_credential_are_spilled_from_a_mixed_batch() {
        // Row 11 was enqueued under a credential the link no longer holds (it
        // was left queued at a disconnect, or the credential was renewed);
        // row 12, of the same project, under the current one. The attempt
        // goes back, row 11 alone is written to local storage, and row 12 is
        // left queued for the current destination rather than spilled along
        // with its project.
        use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([
                    vec![peeked(7)],
                    vec![
                        claimed_row_numbered(
                            11,
                            7,
                            "pseudonym-under-the-previous-credential".to_string(),
                        ),
                        claimed_row_numbered(12, 7, current_project_ref(7)),
                    ],
                ])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 2,
                }])
                .into_connection(),
        );
        let outbox = SpanOutbox::new(db.clone(), 1_000_000);
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_link(directory.path());
        let spill = RecordingSpill::reporting(1);

        let outcome = drain_until_idle(&link, &outbox, &QueryableConsent, &spill, 1).await;

        assert_eq!(
            outcome,
            DrainOutcome::Drained {
                spans: 0,
                batches: 0
            },
            "nothing was sent to Cloud"
        );
        assert_eq!(
            *spill.asked_rows.lock().expect("spill record"),
            vec![11],
            "only the row queued under the previous credential is spilled"
        );
        assert!(
            spill.asked.lock().expect("spill record").is_empty(),
            "the project's rows queued under the current credential are not spilled with it"
        );
        drop(outbox);
        assert!(
            transaction_log(db).contains("GREATEST(attempts - 1, 0)"),
            "the claim gives its attempt back before the spill"
        );
    }

    #[tokio::test]
    async fn a_not_queryable_batch_that_cannot_be_spilled_stays_queued_and_backs_off() {
        let db = claim_then_release();
        let outbox = SpanOutbox::new(db.clone(), 1_000_000);
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_link(directory.path());

        match drain_until_idle(&link, &outbox, &MeteredOnlyConsent, &NoSpill, 1).await {
            DrainOutcome::Failed { spans, reason, .. } => {
                assert_eq!(spans, 0);
                assert!(reason.contains("local storage"), "{reason}");
            }
            other => panic!("expected a failed drain, got {other:?}"),
        }
        drop(outbox);
        assert!(transaction_log(db).contains("GREATEST(attempts - 1, 0)"));
    }

    #[tokio::test]
    async fn a_batch_claimed_while_the_instance_is_unlinked_goes_back_unsent() {
        // An unlinked instance cannot send, nor pseudonymise a span that may
        // leave only in the metered shape: the rows go back unsent with their
        // attempt returned, never with real ids.
        let db = claim_then_release();
        let outbox = SpanOutbox::new(db.clone(), 1_000_000);
        let directory = tempfile::tempdir().expect("temp dir");
        let link = CloudLink::load(directory.path().to_path_buf(), "test");

        assert_eq!(
            drain_until_idle(&link, &outbox, &MeteredOnlyConsent, &NoSpill, 1).await,
            DrainOutcome::NotLinked
        );
        drop(outbox);
        assert!(transaction_log(db).contains("GREATEST(attempts - 1, 0)"));
    }

    #[test]
    fn progress_returns_to_the_poll_rate_immediately() {
        // Queue headroom is what stands between an outage and a real gap, so a
        // recovered backend must not keep draining on a backed-off schedule.
        assert_eq!(
            next_interval(
                MAX_BACKOFF,
                &DrainOutcome::Drained {
                    spans: 500,
                    batches: 1
                }
            ),
            IDLE_POLL_INTERVAL
        );
        assert_eq!(
            next_interval(MAX_BACKOFF, &DrainOutcome::Idle),
            IDLE_POLL_INTERVAL
        );
    }

    #[test]
    fn a_failure_backs_off_and_is_capped() {
        let failed = DrainOutcome::Failed {
            spans: 0,
            batches: 0,
            reason: "unreachable".into(),
        };
        let mut interval = next_interval(IDLE_POLL_INTERVAL, &failed);
        assert_eq!(interval, BASE_BACKOFF * 2);
        for _ in 0..20 {
            interval = next_interval(interval, &failed);
        }
        assert_eq!(interval, MAX_BACKOFF, "backoff must be bounded");
    }

    #[test]
    fn the_primary_path_backs_off_faster_than_the_mirror() {
        // The mirror can afford 300 s because local storage still has
        // everything. The primary path cannot: every second not retrying is a
        // second closer to the cap.
        assert!(
            MAX_BACKOFF < crate::flusher::MAX_INTERVAL,
            "a primary write path must not idle as long as a best-effort mirror"
        );
    }

    #[test]
    fn an_unlinked_instance_still_ticks() {
        // Slowly — but it must tick, or re-linking would need a restart before
        // the queue moved.
        let interval = next_interval(IDLE_POLL_INTERVAL, &DrainOutcome::NotLinked);
        assert_eq!(interval, MAX_BACKOFF);
        assert!(interval < Duration::from_secs(3600));
    }

    #[test]
    fn partial_progress_before_a_failure_is_still_reported() {
        // "The cycle ended badly" and "nothing shipped" are different facts,
        // and collapsing them would make a recovering queue look stuck.
        let outcome = DrainOutcome::Failed {
            spans: 1_500,
            batches: 3,
            reason: "unreachable".into(),
        };
        assert_eq!(outcome.shipped_spans(), 1_500);
        assert!(outcome.should_back_off());
    }

    #[test]
    fn idle_and_not_linked_report_no_progress_and_are_distinguishable() {
        assert_eq!(DrainOutcome::Idle.shipped_spans(), 0);
        assert_eq!(DrainOutcome::NotLinked.shipped_spans(), 0);
        assert!(!DrainOutcome::Idle.should_back_off());
        assert!(!DrainOutcome::NotLinked.should_back_off());
        assert_ne!(DrainOutcome::Idle, DrainOutcome::NotLinked);
    }

    #[test]
    fn a_degraded_acceptance_backs_off_and_keeps_its_progress() {
        let outcome = DrainOutcome::NeedsOperator {
            spans: 500,
            batches: 1,
            detail: Unavailable::NotEnrolled,
        };
        assert_eq!(outcome.shipped_spans(), 500);
        assert!(outcome.should_back_off());
    }

    #[test]
    fn one_cycle_is_bounded_so_shutdown_is_never_starved() {
        // Both halves are compile-time facts: a cycle that claims nothing would
        // never drain, and one too shallow to hold a recovering instance's
        // backlog turns a Cloud outage into a permanently growing queue.
        const _: () = assert!(MAX_BATCHES_PER_CYCLE > 0);
        const _: () = assert!(
            MAX_BATCHES_PER_CYCLE * OUTBOX_BATCH_SIZE as usize >= 10_000,
            "a cycle must be deep enough for a recovering instance to catch up"
        );
    }
}
