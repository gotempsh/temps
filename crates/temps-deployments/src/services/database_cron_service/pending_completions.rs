// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Completions of `http` cron calls that the database could not take when
//! the call ended: the answer (or failure) of a call whose row is still
//! `running`, and the alarm of a failed call. Also why a claimed `job`
//! occurrence did not start, when that could not be written to its row. A
//! row left `running` skips the cron's next occurrences on every server, so
//! each sweep writes these again before it claims anything, whoever claims
//! the cron's next occurrence and whenever that is. The HTTP request itself
//! is never made again.
//!
//! The store is bounded: at most [`MAX_PENDING_COMPLETIONS`] entries, and
//! the entry of an `http` call that started longer ago than
//! [`HTTP_CALL_STALE_AFTER`] is dropped (the next claim closes its row as
//! interrupted). Every drop is logged and counted. Why a `job` occurrence
//! did not start is written however late: only this server knows it.

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Utc};
use sea_orm::{ActiveModelTrait, DatabaseConnection, DbErr};
use temps_entities::cron_executions;
use temps_monitoring::alarm_service::{AlarmError, AlarmService, FireAlarmRequest};
use tokio::time;
use tracing::{error, info, warn};

use super::job_dispatch::write_undecided;
use super::{is_transient_db_error, ALARM_DELIVERY_TIMEOUT, HTTP_CALL_STALE_AFTER};

/// Most completions kept at once. Each is one call of one cron, and a cron
/// with one is not called again until it is written (its row is still
/// `running`), so this is reached only with that many `http` crons failing
/// together.
pub(super) const MAX_PENDING_COMPLETIONS: usize = 1_000;

/// What is still to be written for one `http` call.
pub(super) struct PendingCompletion {
    pub(super) cron_id: i32,
    /// The update closing the call's `running` row.
    pub(super) execution: Option<cron_executions::ActiveModel>,
    /// The alarm of a failed call, raised under the usual cooldown.
    pub(super) alarm: Option<FireAlarmRequest>,
    /// When the call started, or the occurrence was claimed.
    pub(super) at: DateTime<Utc>,
    /// The row is a `job` occurrence's, and `execution` why it did not
    /// start: written only while the row is still undecided
    /// ([`write_undecided`]), and never given up for its age.
    pub(super) job: bool,
}

/// The completions this server could not write, by execution id.
#[derive(Default)]
pub(super) struct PendingCompletions {
    entries: Mutex<HashMap<i32, PendingCompletion>>,
    dropped: AtomicU64,
}

impl PendingCompletions {
    fn entries(&self) -> MutexGuard<'_, HashMap<i32, PendingCompletion>> {
        // Held only to insert or take entries, never across an await; a
        // panic while holding it leaves the map intact.
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keep `completion` of execution `execution_id`, merged with what is
    /// already kept for it.
    pub(super) fn keep(&self, execution_id: i32, completion: PendingCompletion) {
        let mut entries = self.entries();
        let len = entries.len();
        match entries.entry(execution_id) {
            Entry::Occupied(mut kept) => {
                let kept = kept.get_mut();
                if completion.execution.is_some() {
                    kept.execution = completion.execution;
                }
                if completion.alarm.is_some() {
                    kept.alarm = completion.alarm;
                }
            }
            Entry::Vacant(_) if len >= MAX_PENDING_COMPLETIONS => {
                drop(entries);
                self.record_drop(
                    execution_id,
                    completion.cron_id,
                    "too many completions are waiting to be written",
                );
            }
            Entry::Vacant(slot) => {
                slot.insert(completion);
            }
        }
    }

    fn record_drop(&self, execution_id: i32, cron_id: i32, why: &str) {
        let dropped_total = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
        warn!(
            cron_id,
            execution_id,
            dropped_total,
            "Dropped the unwritten completion of cron {cron_id}'s call (execution \
             {execution_id}): {why}; a row still running is closed as interrupted by the \
             cron's next claim once it is {}s old",
            HTTP_CALL_STALE_AFTER.as_secs()
        );
    }

    /// Completions dropped since the server started (each drop also logs
    /// the running total).
    #[cfg(test)]
    pub(super) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries().len()
    }

    #[cfg(test)]
    pub(super) fn alarms(&self) -> usize {
        self.entries()
            .values()
            .filter(|completion| completion.alarm.is_some())
            .count()
    }

    /// Take the completions of `cron_id`, or of every cron.
    fn take(&self, cron_id: Option<i32>) -> Vec<(i32, PendingCompletion)> {
        let mut entries = self.entries();
        let ids: Vec<i32> = entries
            .iter()
            .filter(|(_, completion)| cron_id.is_none_or(|id| completion.cron_id == id))
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| entries.remove(&id).map(|completion| (id, completion)))
            .collect()
    }
}

/// Write the kept completions of `cron_id` (or of every cron): close each
/// row, then raise its alarm. What still cannot be written is kept; after a
/// transient failure the rest are kept untried, so a database that is down
/// costs one attempt per sweep.
pub(super) async fn flush(
    store: &Arc<PendingCompletions>,
    db: &DatabaseConnection,
    alarm_service: Option<&Arc<AlarmService>>,
    cron_id: Option<i32>,
) {
    let stale_before = Utc::now()
        - chrono::Duration::from_std(HTTP_CALL_STALE_AFTER).unwrap_or(chrono::Duration::MAX);
    let mut taken = store.take(cron_id).into_iter();
    while let Some((execution_id, mut completion)) = taken.next() {
        if !completion.job && completion.at <= stale_before {
            store.record_drop(
                execution_id,
                completion.cron_id,
                "its call started before the stale cutoff",
            );
            continue;
        }
        if let Some(execution) = completion.execution.take() {
            let written = if completion.job {
                write_undecided(db, execution_id, execution.clone()).await
            } else {
                execution.clone().update(db).await.map(|_| true)
            };
            match written {
                // The occurrence was recorded as interrupted meanwhile.
                Ok(false) => {}
                Ok(true) => info!(
                    cron_id = completion.cron_id,
                    execution_id,
                    "Recorded the result of a cron call that could not be written when it ended"
                ),
                // The row is gone (the cron was removed): nothing to close.
                Err(DbErr::RecordNotUpdated | DbErr::RecordNotFound(_)) => {}
                Err(e) => {
                    warn!(
                        cron_id = completion.cron_id,
                        execution_id,
                        "Still could not record the result of cron {}'s call (execution \
                         {execution_id}); trying again on the next sweep: {e}",
                        completion.cron_id
                    );
                    completion.execution = Some(execution);
                    store.keep(execution_id, completion);
                    if is_transient_db_error(&e) {
                        for (execution_id, completion) in taken.by_ref() {
                            store.keep(execution_id, completion);
                        }
                        return;
                    }
                    continue;
                }
            }
        }
        if let Some(alarm) = completion.alarm.take() {
            match alarm_service {
                Some(alarm_service) => spawn_alarm(
                    Arc::clone(alarm_service),
                    Arc::clone(store),
                    alarm,
                    completion.cron_id,
                    Some(execution_id),
                    completion.at,
                ),
                None => warn!(
                    cron_id = completion.cron_id,
                    "Cron {} failed but no alarm service is wired; the failure is only in \
                     the execution history",
                    completion.cron_id
                ),
            }
        }
    }
}

/// Raise the alarm of cron `cron_id`'s failed call off the caller's task:
/// delivery waits on notification providers, and the scheduler must not.
/// When the alarm cannot be stored (the database failed in its cooldown
/// check or insert), it is kept with execution `execution_id`'s completion
/// and raised again on the next sweep.
pub(super) fn spawn_alarm(
    alarm_service: Arc<AlarmService>,
    store: Arc<PendingCompletions>,
    request: FireAlarmRequest,
    cron_id: i32,
    execution_id: Option<i32>,
    at: DateTime<Utc>,
) {
    let project_id = request.project_id;
    tokio::spawn(async move {
        match time::timeout(
            ALARM_DELIVERY_TIMEOUT,
            alarm_service.fire_alarm(request.clone()),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(alarm_err @ AlarmError::Database { .. })) if execution_id.is_some() => {
                error!(
                    cron_id,
                    "Failed to raise alarm for failed cron {} in project {:?}; raising it again \
                     on the next sweep: {}",
                    cron_id,
                    project_id,
                    alarm_err
                );
                if let Some(execution_id) = execution_id {
                    store.keep(
                        execution_id,
                        PendingCompletion {
                            cron_id,
                            execution: None,
                            alarm: Some(request),
                            at,
                            job: false,
                        },
                    );
                }
            }
            Ok(Err(alarm_err)) => error!(
                "Failed to raise alarm for failed cron {} in project {:?}: {}",
                cron_id, project_id, alarm_err
            ),
            Err(_) => error!(
                "Raising the alarm for failed cron {} in project {:?} did not finish within \
                 {}s; notification delivery may be stalled",
                cron_id,
                project_id,
                ALARM_DELIVERY_TIMEOUT.as_secs()
            ),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};

    fn completion(at: DateTime<Utc>) -> PendingCompletion {
        PendingCompletion {
            cron_id: 9,
            execution: Some(cron_executions::ActiveModel {
                id: sea_orm::ActiveValue::Unchanged(1),
                ..Default::default()
            }),
            alarm: None,
            at,
            job: false,
        }
    }

    /// The store never holds more than its bound, a completion merged into
    /// one already kept is not a new entry, and a completion whose call is
    /// past the stale cutoff is dropped without touching the database.
    /// Every drop is counted.
    #[tokio::test]
    async fn kept_completions_are_bounded_and_every_drop_is_counted() {
        let store = Arc::new(PendingCompletions::default());
        let now = Utc::now();
        for execution_id in 0..MAX_PENDING_COMPLETIONS as i32 {
            store.keep(execution_id, completion(now));
        }
        store.keep(MAX_PENDING_COMPLETIONS as i32, completion(now));
        assert_eq!(store.len(), MAX_PENDING_COMPLETIONS);
        assert_eq!(store.dropped(), 1);
        store.keep(0, completion(now));
        assert_eq!(store.len(), MAX_PENDING_COMPLETIONS);
        assert_eq!(store.dropped(), 1, "merged, not dropped");

        let store = Arc::new(PendingCompletions::default());
        let stale = now
            - chrono::Duration::from_std(HTTP_CALL_STALE_AFTER).expect("duration")
            - chrono::Duration::minutes(1);
        store.keep(1, completion(stale));
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        flush(&store, db.as_ref(), None, None).await;
        assert_eq!(store.len(), 0);
        assert_eq!(store.dropped(), 1);
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("db still has owners"))
            .into_transaction_log();
        assert!(log.is_empty(), "nothing written: {log:?}");
    }

    /// Why a `job` occurrence did not start is known to this server only.
    /// It is written however long the database took to take it, and only to
    /// a row that is still undecided.
    #[tokio::test]
    async fn why_a_job_did_not_start_is_written_however_late() {
        let store = Arc::new(PendingCompletions::default());
        let long_ago = Utc::now()
            - chrono::Duration::from_std(HTTP_CALL_STALE_AFTER).expect("duration")
            - chrono::Duration::hours(3);
        let mut skipped = completion(long_ago);
        skipped.job = true;
        skipped.execution = Some(cron_executions::ActiveModel {
            state: sea_orm::Set(Some(cron_executions::STATE_SKIPPED.to_string())),
            ..Default::default()
        });
        store.keep(1, skipped);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );

        flush(&store, db.as_ref(), None, None).await;

        assert_eq!(store.len(), 0);
        assert_eq!(store.dropped(), 0, "written, not given up");
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("db still has owners"))
            .into_transaction_log();
        let [written] = log.as_slice() else {
            panic!("one write: {log:?}");
        };
        // As the log prints it, with the quotes of its identifiers escaped.
        let written = format!("{written:?}");
        assert!(
            written.contains(r#"UPDATE \"cron_executions\" SET \"state\""#)
                && written.contains(r#"\"workload_id\" IS NULL"#),
            "{written}"
        );
    }
}
