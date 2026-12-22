// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `BackupJobProcessor`: consumes backup-related `Job` messages from the
//! shared `temps_core::JobQueue` and dispatches engine work to the
//! [`crate::execution::BackupExecutor`].
//!
//! ## Flow
//!
//! 1. HTTP handler / cron / "Run now" inserts a pending `backups` row, then
//!    publishes [`Job::BackupRequested`] via the shared queue. The HTTP
//!    request returns immediately — it never waits for engine work.
//! 2. This processor's `run()` loop subscribes to the queue and matches on
//!    backup-related variants. Other variants are ignored (the queue is
//!    workspace-wide; deployments, certs, etc. share the same channel).
//! 3. On [`Job::BackupRequested`] it calls
//!    [`BackupExecutor::spawn`](crate::execution::BackupExecutor::spawn). The executor
//!    owns the concurrency semaphore + cancel-token map + DB writes.
//! 4. On [`Job::BackupCancelRequested`] it calls
//!    [`BackupExecutor::cancel`](crate::execution::BackupExecutor::cancel).
//! 5. Completion events ([`Job::BackupCompleted`] / [`Job::BackupFailed`])
//!    are published by the executor when an engine terminates; this
//!    processor does not react to them (they exist for downstream
//!    consumers — SSE, webhooks, audit log).
//!
//! ## Why a separate consumer vs. calling `executor.spawn` directly
//!
//! Decoupling the trigger surface from execution lets future producers
//! publish from anywhere (the CLI, a webhook handler, a sidecar) without
//! holding a direct reference to the executor. The trait-based
//! [`temps_core::JobQueue`] also makes the queue backend swappable
//! (currently in-memory tokio broadcast; could be Redis Streams, Postgres
//! LISTEN, etc. without touching engine code).

use std::sync::Arc;

use temps_core::{Job, JobReceiver};
use tracing::{debug, error, info, warn};

use crate::execution::executor::{BackupExecutor, SpawnError, SpawnParams};

/// Errors returned by [`BackupJobProcessor::run`]. The processor's loop is
/// usually run inside a `tokio::spawn` and the only way it exits is the
/// channel closing (e.g. shutdown).
#[derive(Debug, thiserror::Error)]
pub enum BackupJobProcessorError {
    #[error("Job channel closed; processor exiting")]
    ChannelClosed,
}

/// Backup-side queue consumer. Cheap to clone — internal state is
/// `Arc<BackupExecutor>` (itself cheap to clone).
#[derive(Clone)]
pub struct BackupJobProcessor {
    executor: Arc<BackupExecutor>,
}

impl BackupJobProcessor {
    pub fn new(executor: Arc<BackupExecutor>) -> Self {
        Self { executor }
    }

    /// Run the receive-and-dispatch loop. Returns when the queue channel
    /// closes (shutdown) or on an unrecoverable internal error.
    pub async fn run(
        self,
        mut receiver: Box<dyn JobReceiver>,
    ) -> Result<(), BackupJobProcessorError> {
        info!("BackupJobProcessor: starting consumer loop");
        loop {
            let job = match receiver.recv().await {
                Ok(j) => j,
                Err(temps_core::QueueError::ChannelClosed) => {
                    info!("BackupJobProcessor: channel closed, exiting");
                    return Err(BackupJobProcessorError::ChannelClosed);
                }
                Err(e) => {
                    // Broadcast lag / other transient errors: log and keep
                    // going. The next recv() will return the next available
                    // job.
                    warn!("BackupJobProcessor: receive error (continuing): {}", e);
                    continue;
                }
            };

            self.handle_job(job).await;
        }
    }

    async fn handle_job(&self, job: Job) {
        match job {
            Job::BackupRequested(req) => {
                debug!(
                    backup_id = req.backup_id,
                    engine = %req.engine,
                    "BackupJobProcessor: dispatching BackupRequested",
                );
                let params = SpawnParams {
                    backup_id: req.backup_id,
                    engine: req.engine.clone(),
                    params: req.params,
                    max_runtime_secs: req.max_runtime_secs,
                };
                match self.executor.spawn(params).await {
                    Ok(()) => {}
                    Err(SpawnError::AlreadyInFlight { backup_id }) => {
                        // Same-process double-fire. Not an error — log and
                        // ignore so a duplicate publish doesn't fail the
                        // queue loop.
                        debug!(
                            backup_id,
                            "BackupJobProcessor: BackupRequested for already-in-flight task; ignoring",
                        );
                    }
                    Err(SpawnError::UnknownEngine { engine, registered }) => {
                        error!(
                            backup_id = req.backup_id,
                            engine = %engine,
                            registered = %registered,
                            "BackupJobProcessor: BackupRequested for unknown engine; executor already \
                             flipped row to failed",
                        );
                    }
                    Err(SpawnError::EngineUnavailableHere {
                        backup_id,
                        engine,
                        reason,
                    }) => {
                        // There is no remote backup dispatcher. The executor
                        // records a terminal failure with the missing capability.
                        warn!(
                            backup_id,
                            engine = %engine,
                            reason = %reason,
                            "BackupJobProcessor: failed BackupRequested because the engine is \
                             unavailable on this process",
                        );
                    }
                    Err(SpawnError::Refused { backup_id, reason }) => {
                        warn!(
                            backup_id,
                            reason = %reason,
                            "BackupJobProcessor: recorded a backup that could not run as failed",
                        );
                    }
                    Err(SpawnError::Database(e)) => {
                        error!(
                            backup_id = req.backup_id,
                            error = %e,
                            "BackupJobProcessor: spawn failed at DB layer",
                        );
                    }
                }
            }

            Job::BackupCancelRequested(req) => {
                debug!(
                    backup_id = req.backup_id,
                    "BackupJobProcessor: dispatching BackupCancelRequested",
                );
                let signalled = self.executor.cancel(req.backup_id).await;
                if !signalled {
                    debug!(
                        backup_id = req.backup_id,
                        "BackupJobProcessor: cancel ignored — no in-process task for this backup",
                    );
                }
            }

            // Completion events are published by the executor; the
            // processor does not consume its own output. Downstream
            // consumers (notifier adapter, SSE bridge, webhooks) can
            // subscribe separately.
            Job::BackupCompleted(_) | Job::BackupFailed(_) => {}

            // Workspace-wide queue: ignore every non-backup variant.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Value};
    use temps_core::{BackupCancelRequestedJob, BackupRequestedJob, QueueError};

    use super::*;
    use crate::execution::{
        BackupContext, BackupEngine, BackupError, BackupExecutorBuilder, BackupOutcome,
    };

    /// Hands out a fixed script of receive results, then reports the
    /// channel as closed.
    struct ScriptedReceiver(VecDeque<Result<Job, QueueError>>);

    #[async_trait]
    impl JobReceiver for ScriptedReceiver {
        async fn recv(&mut self) -> Result<Job, QueueError> {
            self.0.pop_front().unwrap_or(Err(QueueError::ChannelClosed))
        }
    }

    /// Runs until it is cancelled, counting its runs.
    #[derive(Default)]
    struct UntilCancelledEngine(AtomicUsize);

    #[async_trait]
    impl BackupEngine for UntilCancelledEngine {
        fn engine(&self) -> &'static str {
            "until_cancelled"
        }

        async fn run(&self, ctx: &BackupContext) -> Result<BackupOutcome, BackupError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            ctx.cancel.cancelled().await;
            Err(BackupError::Cancelled)
        }
    }

    fn requested(backup_id: i32) -> Job {
        Job::BackupRequested(BackupRequestedJob {
            backup_id,
            engine: "until_cancelled".to_string(),
            params: serde_json::json!({}),
            max_runtime_secs: 3600,
        })
    }

    /// The slot is taken for as long as the first backup runs, which can be
    /// hours. Handling a job is what the loop awaits between reads, so it must
    /// return: the second request queues and the cancel behind it is handled
    /// now, not when the slot frees.
    #[tokio::test]
    async fn the_consumer_loop_keeps_reading_while_every_slot_is_busy() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results((0..6).map(|_| MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }))
                .into_connection(),
        );
        let engine = Arc::new(UntilCancelledEngine::default());
        let executor = Arc::new(
            BackupExecutorBuilder::new(db)
                .with_max_concurrent(1)
                .register_engine(engine.clone())
                .build(),
        );
        let processor = BackupJobProcessor::new(Arc::clone(&executor));

        processor.handle_job(requested(1)).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while engine.0.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the first backup takes the only slot");

        tokio::time::timeout(Duration::from_secs(5), async {
            processor.handle_job(requested(2)).await;
            processor
                .handle_job(Job::BackupCancelRequested(BackupCancelRequestedJob {
                    backup_id: 2,
                }))
                .await;
        })
        .await
        .expect("the loop must not wait for a slot");

        // The first backup still holds the slot, so the second can only have
        // been stopped by its cancel. Free the slot and confirm it never runs.
        assert!(
            executor.cancel(1).await,
            "the first backup is still running"
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while executor.cancel(1).await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the first backup ends");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(engine.0.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn run_dispatches_backup_jobs_until_the_channel_closes() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[BTreeMap::from([("id", Value::from(12))])]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let executor = Arc::new(BackupExecutorBuilder::new(Arc::clone(&db)).build());
        let receiver = ScriptedReceiver(VecDeque::from([
            // A transient receive error is skipped, not fatal.
            Err(QueueError::ReceiveError("lagged by 3 messages".to_string())),
            // No in-process task for this backup: ignored without a write.
            Ok(Job::BackupCancelRequested(BackupCancelRequestedJob {
                backup_id: 11,
            })),
            // An unknown engine reaches the executor, which fails the row.
            Ok(Job::BackupRequested(BackupRequestedJob {
                backup_id: 12,
                engine: "not_an_engine".to_string(),
                params: serde_json::json!({}),
                max_runtime_secs: 3600,
            })),
        ]));

        let result = BackupJobProcessor::new(Arc::clone(&executor))
            .run(Box::new(receiver))
            .await;

        assert!(
            matches!(result, Err(BackupJobProcessorError::ChannelClosed)),
            "{result:?}"
        );
        drop(executor);
        let log = Arc::try_unwrap(db)
            .expect("executor should release the mock database")
            .into_transaction_log();
        assert_eq!(log.len(), 1, "only the unknown engine writes: {log:?}");
        let statement = &log[0].statements()[0];
        assert!(
            statement.sql.contains("state         = 'failed'"),
            "{}",
            statement.sql
        );
    }
}
