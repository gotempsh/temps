// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Recording experiment exposures from event ingest (ADR-126 D7).
//!
//! Load and bounds: [`ExposureRecorder::offer`] runs for every ingested
//! `flag_exposure` event. It reads the running experiments from an
//! `ArcSwap` (no lock), ignores an exposure no running experiment wants
//! without allocating, and otherwise `try_send`s one row into a channel of
//! [`CHANNEL_CAPACITY`] entries (about 1 MB at most). A full channel drops
//! the exposure and counts it against its experiment
//! ([`ExposureRecorder::dropped_for`]), as does a batch the writer fails to
//! insert, and an exposure a running experiment wanted that was stored
//! without a visitor (it cannot be attributed to anyone); that count is
//! reported in the experiment's results, so low exposure counts are
//! visible. One writer
//! drains the channel in batches of at most
//! [`BATCH_SIZE`] or every [`BATCH_MAX_AGE`], inserting first exposures per
//! visitor with `ON CONFLICT DO NOTHING`: a visitor keeps the variant they
//! saw first.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult};
use temps_core::flag_exposure::{FlagExposure, FlagExposureSink};
use tokio::sync::mpsc;
use tracing::{debug, error, warn};

use crate::common::{statement, Binds};

pub const CHANNEL_CAPACITY: usize = 10_000;
pub const BATCH_SIZE: usize = 500;
pub const BATCH_MAX_AGE: Duration = Duration::from_secs(1);

/// What the hot path needs about one running experiment.
#[derive(Debug, Clone, PartialEq)]
pub struct RunningExperiment {
    pub experiment_id: i32,
    pub variants: Vec<String>,
    pub started_at: DateTime<Utc>,
}

/// Running experiments by project, then by flag key.
pub type RunningIndex = HashMap<i32, HashMap<String, RunningExperiment>>;

#[derive(Debug, Clone, PartialEq)]
pub struct ExposureRow {
    pub experiment_id: i32,
    pub visitor_id: i32,
    pub variant: String,
    pub at: DateTime<Utc>,
}

pub struct ExposureRecorder {
    running: ArcSwap<RunningIndex>,
    /// Orders snapshots. A refresh takes a ticket before it reads, and a
    /// snapshot read before the one already published is dropped: a slow
    /// safety tick that read before an experiment started must not hide it
    /// after the start's own refresh published it.
    tickets: AtomicU64,
    /// The ticket of the published snapshot. Held only to publish one,
    /// never by ingest, which reads `running`.
    published: Mutex<u64>,
    sender: mpsc::Sender<ExposureRow>,
    accepted: AtomicU64,
    dropped: ExposureLoss,
}

/// Exposures lost since the process started: dropped on a full queue,
/// stored without a visitor, or in a batch the writer could not insert.
/// Shared by the recorder, which reports it, and the writer.
///
/// Counted in total and per experiment. The per-experiment counters sit in
/// a map that is replaced, not locked, when the running set changes; a
/// counter carries over, and the map keeps one entry for every experiment
/// that ran since the process started (a handful of integers).
#[derive(Debug, Clone)]
pub struct ExposureLoss {
    total: Arc<AtomicU64>,
    by_experiment: Arc<ArcSwap<HashMap<i32, Arc<AtomicU64>>>>,
}

impl Default for ExposureLoss {
    fn default() -> Self {
        Self {
            total: Arc::default(),
            by_experiment: Arc::new(ArcSwap::from_pointee(HashMap::new())),
        }
    }
}

impl ExposureLoss {
    /// Count `n` lost exposures of `experiment_id`; returns the new total.
    fn add(&self, experiment_id: i32, n: u64) -> u64 {
        if let Some(counter) = self.by_experiment.load().get(&experiment_id) {
            counter.fetch_add(n, Ordering::Relaxed);
        }
        self.total.fetch_add(n, Ordering::Relaxed) + n
    }

    /// Every experiment's lost exposures.
    pub fn get(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// One experiment's lost exposures.
    pub fn of(&self, experiment_id: i32) -> u64 {
        self.by_experiment
            .load()
            .get(&experiment_id)
            .map_or(0, |counter| counter.load(Ordering::Relaxed))
    }

    /// Give each of `experiments` a counter, keeping the ones it has.
    fn track(&self, experiments: impl Iterator<Item = i32>) {
        let current = self.by_experiment.load();
        let mut missing = experiments
            .filter(|id| !current.contains_key(id))
            .peekable();
        if missing.peek().is_none() {
            return;
        }
        let mut next = HashMap::clone(&current);
        for id in missing {
            next.insert(id, Arc::default());
        }
        self.by_experiment.store(Arc::new(next));
    }
}

#[derive(Debug, FromQueryResult)]
struct RunningRow {
    experiment_id: i32,
    project_id: i32,
    flag_key: String,
    variants: Vec<String>,
    started_at: DateTime<Utc>,
}

impl ExposureRecorder {
    /// A recorder and the receiving end its writer drains.
    pub fn new() -> (Self, mpsc::Receiver<ExposureRow>) {
        let (sender, receiver) = mpsc::channel(CHANNEL_CAPACITY);
        (
            Self {
                running: ArcSwap::from_pointee(RunningIndex::new()),
                tickets: AtomicU64::new(0),
                published: Mutex::new(0),
                sender,
                accepted: AtomicU64::new(0),
                dropped: ExposureLoss::default(),
            },
            receiver,
        )
    }

    /// Exposures queued since the process started.
    pub fn accepted(&self) -> u64 {
        self.accepted.load(Ordering::Relaxed)
    }

    /// Exposures lost since the process started: dropped on a full queue,
    /// stored without a visitor, or in a batch that failed to insert.
    pub fn dropped(&self) -> u64 {
        self.dropped.get()
    }

    /// The exposures of one experiment this process lost.
    pub fn dropped_for(&self, experiment_id: i32) -> u64 {
        self.dropped.of(experiment_id)
    }

    /// The loss counter for the writer to add failed batches to.
    pub fn loss(&self) -> ExposureLoss {
        self.dropped.clone()
    }

    /// Publish `index` as the newest snapshot.
    pub fn replace(&self, index: RunningIndex) {
        let ticket = self.ticket();
        self.publish(ticket, index);
    }

    /// A ticket to take before reading the running experiments.
    pub(crate) fn ticket(&self) -> u64 {
        self.tickets.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Publish `index`, read under `ticket`, unless a snapshot read later
    /// is already published. Returns whether it was.
    pub(crate) fn publish(&self, ticket: u64, index: RunningIndex) -> bool {
        let mut published = self
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if ticket < *published {
            debug!(
                ticket,
                published = *published,
                "Dropped a running-experiment snapshot read before the published one"
            );
            return false;
        }
        *published = ticket;
        self.dropped.track(
            index
                .values()
                .flat_map(|flags| flags.values().map(|e| e.experiment_id)),
        );
        self.running.store(Arc::new(index));
        true
    }

    /// Reload the running experiments. Called after every experiment write
    /// and on every safety-check tick, so a missed refresh heals in minutes.
    pub async fn refresh(&self, db: &DatabaseConnection) -> Result<usize, DbErr> {
        let ticket = self.ticket();
        let rows = RunningRow::find_by_statement(statement(
            "SELECT x.id AS experiment_id, x.project_id, f.key AS flag_key, x.variants, \
                    x.started_at \
             FROM experiments x JOIN feature_flags f ON f.id = x.flag_id \
             WHERE x.status = 'running' AND x.started_at IS NOT NULL",
            Binds::default(),
        ))
        .all(db)
        .await?;
        let count = rows.len();
        let mut index = RunningIndex::new();
        for row in rows {
            index.entry(row.project_id).or_default().insert(
                row.flag_key,
                RunningExperiment {
                    experiment_id: row.experiment_id,
                    variants: row.variants,
                    started_at: row.started_at,
                },
            );
        }
        if self.publish(ticket, index) {
            debug!(running = count, "Refreshed running experiments");
        }
        Ok(count)
    }
}

impl FlagExposureSink for ExposureRecorder {
    fn offer(&self, exposure: FlagExposure<'_>) {
        let index = self.running.load();
        let Some(experiment) = index
            .get(&exposure.project_id)
            .and_then(|flags| flags.get(exposure.flag_key))
        else {
            return;
        };
        if exposure.at < experiment.started_at
            || !experiment.variants.iter().any(|v| v == exposure.variant)
        {
            return;
        }
        let Some(visitor_id) = exposure.visitor_id else {
            // Wanted by a running experiment but attributable to nobody.
            let dropped = self.dropped.add(experiment.experiment_id, 1);
            if dropped % 1_000 == 1 {
                warn!(
                    dropped,
                    experiment_id = experiment.experiment_id,
                    "Experiment exposure stored without a visitor; counting it as lost"
                );
            }
            return;
        };
        let row = ExposureRow {
            experiment_id: experiment.experiment_id,
            visitor_id,
            variant: exposure.variant.to_string(),
            at: exposure.at,
        };
        match self.sender.try_send(row) {
            Ok(()) => {
                self.accepted.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                let dropped = self.dropped.add(experiment.experiment_id, 1);
                // One line per thousand drops, not one per drop.
                if dropped % 1_000 == 1 {
                    warn!(
                        dropped,
                        capacity = CHANNEL_CAPACITY,
                        "Experiment exposure queue full; dropping exposures"
                    );
                }
            }
        }
    }
}

/// Insert a batch, keeping each visitor's earliest exposure: across batches
/// too, so an exposure delayed into a later batch (or written by another
/// server) replaces a later one already stored, with its variant. A row lands
/// when its time is before the experiment's end (the earlier of its planned
/// end and its stop), so the last batch queued before a stop still lands
/// after it. Rows for a draft, a visitor since deleted, or a time at or
/// after the end (which the safety checker may reach a few minutes late)
/// are skipped.
/// Each row locks its experiment row (`FOR SHARE`) while it inserts: a
/// start that fails and returns its experiment to a draft either waits for
/// this insert and then deletes what it wrote, or runs first, so this
/// insert finds a draft and writes nothing.
///
/// Each row also locks its visitor (`FOR KEY SHARE`): a person deletion
/// removing it meanwhile is waited for and the row is then skipped, instead
/// of the foreign key failing the whole batch.
///
/// Rows are taken in `(experiment, visitor)` order. A conflicting row is
/// locked even when the time check leaves it as it is, so two writers
/// taking overlapping visitors in different orders (by time, say) could
/// each hold one the other waits for, and Postgres would abort one batch.
pub async fn write_batch(db: &DatabaseConnection, batch: &[ExposureRow]) -> Result<u64, DbErr> {
    if batch.is_empty() {
        return Ok(0);
    }
    let batch = earliest_per_visitor(batch);
    let mut b = Binds::default();
    let ids = b.push(batch.iter().map(|r| r.experiment_id).collect::<Vec<_>>());
    let visitors = b.push(batch.iter().map(|r| r.visitor_id).collect::<Vec<_>>());
    let variants = b.push(batch.iter().map(|r| r.variant.clone()).collect::<Vec<_>>());
    let at = b.push(batch.iter().map(|r| r.at).collect::<Vec<_>>());
    let result = db
        .execute(statement(
            format!(
                "INSERT INTO experiment_exposures (experiment_id, visitor_id, variant, exposed_at) \
                 SELECT u.experiment_id, u.visitor_id, u.variant, u.exposed_at \
                 FROM unnest({ids}::int[], {visitors}::int[], {variants}::text[], {at}::timestamptz[]) \
                      AS u(experiment_id, visitor_id, variant, exposed_at) \
                 JOIN experiments x ON x.id = u.experiment_id \
                      AND x.status IN ('running', 'stopping', 'stopped', 'completed') \
                      AND (LEAST(x.ends_at, x.stopped_at) IS NULL \
                           OR u.exposed_at < LEAST(x.ends_at, x.stopped_at)) \
                 JOIN visitor v ON v.id = u.visitor_id AND v.project_id = x.project_id \
                 ORDER BY u.experiment_id, u.visitor_id \
                 FOR SHARE OF x FOR KEY SHARE OF v \
                 ON CONFLICT (experiment_id, visitor_id) DO UPDATE \
                     SET variant = EXCLUDED.variant, exposed_at = EXCLUDED.exposed_at \
                     WHERE EXCLUDED.exposed_at < experiment_exposures.exposed_at"
            ),
            b,
        ))
        .await?;
    Ok(result.rows_affected())
}

/// One row per experiment and visitor, the earliest; ties keep the first
/// queued. `ON CONFLICT DO UPDATE` may touch a row once per statement, so a
/// visitor seen twice in one batch must arrive as one row.
fn earliest_per_visitor(batch: &[ExposureRow]) -> Vec<&ExposureRow> {
    let mut earliest: HashMap<(i32, i32), &ExposureRow> = HashMap::with_capacity(batch.len());
    for row in batch {
        earliest
            .entry((row.experiment_id, row.visitor_id))
            .and_modify(|kept| {
                if row.at < kept.at {
                    *kept = row;
                }
            })
            .or_insert(row);
    }
    earliest.into_values().collect()
}

/// Attempts at a batch Postgres aborts to break a deadlock or a
/// serialization conflict, before it is counted as lost.
const WRITE_ATTEMPTS: u32 = 3;

/// [`write_batch`], again after a short pause when Postgres aborted it to
/// break a deadlock or serialization conflict (with another writer, a
/// failed start's cleanup or a person deletion): the batch was rolled back
/// whole, so writing it again is safe. Any other error is returned at once.
pub(crate) async fn write_batch_retrying(
    db: &DatabaseConnection,
    batch: &[ExposureRow],
) -> Result<u64, DbErr> {
    let mut attempt = 1;
    loop {
        match write_batch(db, batch).await {
            Err(e) if attempt < WRITE_ATTEMPTS && is_transaction_abort(&e) => {
                warn!(
                    attempt,
                    rows = batch.len(),
                    error = %e,
                    "Experiment exposure batch aborted by the database; writing it again"
                );
                tokio::time::sleep(Duration::from_millis(50 * u64::from(attempt))).await;
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// A deadlock (`40P01`) or serialization failure (`40001`): Postgres rolled
/// the statement back to let another one through.
fn is_transaction_abort(error: &DbErr) -> bool {
    use sea_orm::{sqlx::Error as SqlxError, RuntimeErr};
    match error {
        DbErr::Exec(RuntimeErr::SqlxError(SqlxError::Database(error)))
        | DbErr::Query(RuntimeErr::SqlxError(SqlxError::Database(error))) => {
            matches!(error.code().as_deref(), Some("40P01" | "40001"))
        }
        _ => false,
    }
}

/// Drain `receiver` into the database until every sender is gone. A batch
/// that fails to insert is lost and counted in `loss`.
pub async fn run_writer(
    db: Arc<DatabaseConnection>,
    mut receiver: mpsc::Receiver<ExposureRow>,
    loss: ExposureLoss,
) {
    let mut batch = Vec::with_capacity(BATCH_SIZE);
    while let Some(first) = receiver.recv().await {
        batch.push(first);
        let deadline = tokio::time::Instant::now() + BATCH_MAX_AGE;
        while batch.len() < BATCH_SIZE {
            match tokio::time::timeout_at(deadline, receiver.recv()).await {
                Ok(Some(row)) => batch.push(row),
                Ok(None) | Err(_) => break,
            }
        }
        match write_batch_retrying(db.as_ref(), &batch).await {
            Ok(inserted) => debug!(
                received = batch.len(),
                inserted, "Wrote experiment exposures"
            ),
            Err(e) => {
                let mut per_experiment: HashMap<i32, u64> = HashMap::new();
                for row in &batch {
                    *per_experiment.entry(row.experiment_id).or_default() += 1;
                }
                let lost = per_experiment
                    .into_iter()
                    .map(|(experiment_id, n)| loss.add(experiment_id, n))
                    .max()
                    .unwrap_or_else(|| loss.get());
                error!(
                    rows = batch.len(),
                    lost_total = lost,
                    error = %e,
                    "Failed to write experiment exposures; this batch is lost and counted as dropped"
                )
            }
        }
        batch.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_keeps_each_visitors_earliest_exposure() {
        let at = Utc::now();
        let row = |experiment_id, visitor_id, variant: &str, seconds| ExposureRow {
            experiment_id,
            visitor_id,
            variant: variant.into(),
            at: at + chrono::Duration::seconds(seconds),
        };
        let batch = [
            row(1, 7, "test", 30),
            row(1, 7, "control", 10),
            row(1, 7, "test", 20),
            row(1, 8, "test", 5),
            // The same visitor in another experiment is another row.
            row(2, 7, "test", 40),
        ];
        let mut kept: Vec<_> = earliest_per_visitor(&batch)
            .into_iter()
            .map(|r| (r.experiment_id, r.visitor_id, r.variant.as_str(), r.at))
            .collect();
        kept.sort_by_key(|&(e, v, _, _)| (e, v));
        assert_eq!(
            kept,
            vec![
                (1, 7, "control", at + chrono::Duration::seconds(10)),
                (1, 8, "test", at + chrono::Duration::seconds(5)),
                (2, 7, "test", at + chrono::Duration::seconds(40)),
            ]
        );
    }

    fn exposure<'a>(project_id: i32, flag_key: &'a str, variant: &'a str) -> FlagExposure<'a> {
        FlagExposure {
            project_id,
            visitor_id: Some(7),
            flag_key,
            variant,
            at: Utc::now(),
        }
    }

    fn running(recorder: &ExposureRecorder) {
        recorder.replace(RunningIndex::from([(
            1,
            HashMap::from([(
                "checkout".to_string(),
                RunningExperiment {
                    experiment_id: 9,
                    variants: vec!["control".into(), "test".into()],
                    started_at: Utc::now() - chrono::Duration::hours(1),
                },
            )]),
        )]));
    }

    #[test]
    fn a_snapshot_read_before_a_start_does_not_hide_the_started_experiment() {
        let (recorder, mut receiver) = ExposureRecorder::new();
        // A safety tick takes its ticket and reads: nothing is running yet.
        let tick = recorder.ticket();
        // The experiment starts, and its own refresh publishes it.
        running(&recorder);
        // The tick finishes late, with what it read before the start.
        assert!(
            !recorder.publish(tick, RunningIndex::new()),
            "stale snapshot"
        );
        recorder.offer(exposure(1, "checkout", "test"));
        assert_eq!(receiver.try_recv().expect("recorded").experiment_id, 9);
        // A later refresh still publishes, including one that ends it.
        let later = recorder.ticket();
        assert!(recorder.publish(later, RunningIndex::new()));
        recorder.offer(exposure(1, "checkout", "test"));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn only_a_running_experiments_declared_variants_are_queued() {
        let (recorder, mut receiver) = ExposureRecorder::new();
        running(&recorder);
        recorder.offer(exposure(1, "checkout", "test"));
        recorder.offer(exposure(1, "checkout", "unknown"));
        recorder.offer(exposure(1, "other-flag", "test"));
        recorder.offer(exposure(2, "checkout", "test"));
        recorder.offer(FlagExposure {
            at: Utc::now() - chrono::Duration::days(1),
            ..exposure(1, "checkout", "control")
        });
        let row = receiver.try_recv().expect("one row");
        assert_eq!((row.experiment_id, row.visitor_id), (9, 7));
        assert_eq!(row.variant, "test");
        assert!(receiver.try_recv().is_err());
        assert_eq!((recorder.accepted(), recorder.dropped()), (1, 0));
    }

    #[tokio::test]
    async fn a_batch_that_fails_to_insert_is_counted_as_dropped() {
        let (recorder, receiver) = ExposureRecorder::new();
        running(&recorder);
        for _ in 0..3 {
            recorder.offer(exposure(1, "checkout", "control"));
        }
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_exec_errors([DbErr::Custom("connection reset".into())])
            .into_connection();
        let loss = recorder.loss();
        // The writer stops once every sender is gone.
        drop(recorder);
        run_writer(Arc::new(db), receiver, loss.clone()).await;
        assert_eq!((loss.get(), loss.of(9)), (3, 3));
    }

    #[test]
    fn a_loss_is_counted_against_its_own_experiment() {
        let (recorder, _receiver) = ExposureRecorder::new();
        let started_at = Utc::now() - chrono::Duration::hours(1);
        let experiment = |experiment_id| RunningExperiment {
            experiment_id,
            variants: vec!["control".into(), "test".into()],
            started_at,
        };
        recorder.replace(RunningIndex::from([(
            1,
            HashMap::from([
                ("checkout".to_string(), experiment(9)),
                ("pricing".to_string(), experiment(10)),
            ]),
        )]));
        recorder.offer(FlagExposure {
            visitor_id: None,
            ..exposure(1, "checkout", "test")
        });
        assert_eq!(
            (recorder.dropped_for(9), recorder.dropped_for(10)),
            (1, 0),
            "only the experiment that lost it"
        );
        // A refresh that ends experiment 10 keeps experiment 9's count.
        recorder.replace(RunningIndex::from([(
            1,
            HashMap::from([("checkout".to_string(), experiment(9))]),
        )]));
        assert_eq!(recorder.dropped_for(9), 1);
        assert_eq!(recorder.dropped(), 1);
    }

    #[test]
    fn an_exposure_without_a_visitor_is_counted_as_lost_only_when_wanted() {
        let (recorder, mut receiver) = ExposureRecorder::new();
        running(&recorder);
        let anonymous = |flag_key, variant| FlagExposure {
            visitor_id: None,
            ..exposure(1, flag_key, variant)
        };
        recorder.offer(anonymous("checkout", "test"));
        // Not wanted by any running experiment: ignored, not lost.
        recorder.offer(anonymous("other-flag", "test"));
        recorder.offer(anonymous("checkout", "unknown"));
        assert!(receiver.try_recv().is_err());
        assert_eq!((recorder.accepted(), recorder.dropped()), (0, 1));
    }

    #[test]
    fn a_full_queue_drops_and_counts_instead_of_blocking() {
        let (recorder, _receiver) = ExposureRecorder::new();
        running(&recorder);
        for _ in 0..CHANNEL_CAPACITY + 25 {
            recorder.offer(exposure(1, "checkout", "control"));
        }
        assert_eq!(recorder.accepted(), CHANNEL_CAPACITY as u64);
        assert_eq!(recorder.dropped(), 25);
    }
}
