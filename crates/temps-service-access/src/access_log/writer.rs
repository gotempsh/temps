// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! From the data plane's audit batcher to `vault_access_events`.
//!
//! **Load.** One event per request through the credential proxy, at most two
//! for a brokered one (`proxy.inject`, `proxy.response`): tens to a few
//! hundred a second on a busy control plane.
//!
//! **Saturation.** [`AccessLogShipper::ship`] runs on the data plane's
//! batcher. It converts the batch and `try_send`s it into a bounded channel;
//! it never waits and always returns `Ok`, because an error would make the
//! batcher retry, fill its own queue, and stop the proxy injecting
//! credentials. A full channel drops the batch, counts it, and logs once;
//! the next write adds an `access_log.dropped` row with the count, so the
//! log shows the gap.
//!
//! **Memory.** At most [`CHANNEL_BATCHES`] batches of the data plane's 128
//! events (~512 bytes each once converted) wait in the channel, about 4 MB,
//! plus one buffer of up to [`MAX_ROWS_PER_INSERT`] rows. Alarm work goes
//! through its own channel of [`ALARM_QUEUE`] actions, so a slow
//! notification never holds up writing.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, OnceLock,
};
use std::time::Duration;

use chrono::Utc;
use sea_orm::{DatabaseConnection, EntityTrait};
use temps_entities::sandboxes;
use temps_service_access_runtime::{AuditEvent, AuditShipper, DataPlaneError};
use tokio::{sync::mpsc, task::JoinHandle};

use super::{
    alerts::{AlarmSink, AlertAction, AlertWindow, FireVaultAlarm, SandboxRef, VaultAlarm},
    event::AccessEvent,
    resolve::GrantCache,
    store::{gap_marker, insert_rows, StoredEvent},
};

pub const CHANNEL_BATCHES: usize = 64;
pub const MAX_ROWS_PER_INSERT: usize = 500;
/// Longest an event waits in the writer's buffer before it is written.
pub const MAX_BUFFER_AGE: Duration = Duration::from_secs(1);
pub const ALARM_QUEUE: usize = 64;
const INSERT_ATTEMPTS: u32 = 3;
const ALARM_DEADLINE: Duration = Duration::from_secs(15);

/// Events the log has lost and not yet reported with a gap row, and the
/// running total for the process.
#[derive(Default)]
pub struct DropCounter {
    unreported: AtomicU64,
    total: AtomicU64,
}

impl DropCounter {
    /// Returns whether this starts a new gap (nothing was unreported).
    fn add(&self, count: u64) -> bool {
        self.total.fetch_add(count, Ordering::Relaxed);
        self.unreported.fetch_add(count, Ordering::Relaxed) == 0
    }

    fn take_unreported(&self) -> u64 {
        self.unreported.swap(0, Ordering::Relaxed)
    }

    /// Events dropped since the process started.
    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
impl DropCounter {
    pub(super) fn add_for_tests(&self, count: u64) {
        self.add(count);
    }
}

/// The data plane's audit sink on the control plane.
pub struct AccessLogShipper {
    tx: mpsc::Sender<Vec<AccessEvent>>,
    dropped: Arc<DropCounter>,
}

impl AccessLogShipper {
    pub fn dropped(&self) -> &DropCounter {
        &self.dropped
    }

    #[cfg(test)]
    pub(super) fn for_tests(tx: mpsc::Sender<Vec<AccessEvent>>, dropped: Arc<DropCounter>) -> Self {
        Self { tx, dropped }
    }
}

#[async_trait::async_trait]
impl AuditShipper for AccessLogShipper {
    async fn ship(&self, events: &[AuditEvent]) -> Result<(), DataPlaneError> {
        if events.is_empty() {
            return Ok(());
        }
        let batch: Vec<AccessEvent> = events.iter().map(AccessEvent::from_audit).collect();
        if let Err(error) = self.tx.try_send(batch) {
            let (lost, reason) = match error {
                mpsc::error::TrySendError::Full(batch) => (batch.len(), "the writer is behind"),
                mpsc::error::TrySendError::Closed(batch) => (batch.len(), "the writer stopped"),
            };
            if self.dropped.add(lost as u64) {
                tracing::warn!(
                    events = lost,
                    reason,
                    dropped_total = self.dropped.total(),
                    "Vault access log dropped a batch of proxy audit events; a gap row will \
                     record how many"
                );
            }
        }
        Ok(())
    }
}

/// The writer's tasks, owned for the life of the process.
#[derive(Default)]
pub struct AccessLogRuntime {
    started: OnceLock<(Arc<AccessLogShipper>, Vec<JoinHandle<()>>)>,
}

impl AccessLogRuntime {
    /// Starts the writer once and returns its shipper; later calls return
    /// the same shipper.
    pub fn start(
        &self,
        db: Arc<DatabaseConnection>,
        alarms: Arc<dyn AlarmSink>,
    ) -> Arc<AccessLogShipper> {
        let (shipper, _) = self.started.get_or_init(|| spawn(db, alarms));
        Arc::clone(shipper)
    }
}

impl Drop for AccessLogRuntime {
    fn drop(&mut self) {
        if let Some((_, tasks)) = self.started.get_mut() {
            for task in tasks {
                task.abort();
            }
        }
    }
}

fn spawn(
    db: Arc<DatabaseConnection>,
    alarms: Arc<dyn AlarmSink>,
) -> (Arc<AccessLogShipper>, Vec<JoinHandle<()>>) {
    let (tx, rx) = mpsc::channel(CHANNEL_BATCHES);
    let (alarm_tx, alarm_rx) = mpsc::channel(ALARM_QUEUE);
    let (failed_tx, failed_rx) = mpsc::channel(ALARM_QUEUE);
    let dropped = Arc::new(DropCounter::default());
    let writer = Writer {
        db: Arc::clone(&db),
        dropped: Arc::clone(&dropped),
        grants: GrantCache::default(),
        window: AlertWindow::new(Utc::now()),
        alarm_tx,
        failed_fires: failed_rx,
    };
    let tasks = vec![
        tokio::spawn(writer.run(rx)),
        tokio::spawn(run_alarms(alarm_rx, alarms, db, failed_tx)),
    ];
    (Arc::new(AccessLogShipper { tx, dropped }), tasks)
}

pub(super) struct Writer {
    pub(super) db: Arc<DatabaseConnection>,
    pub(super) dropped: Arc<DropCounter>,
    pub(super) grants: GrantCache,
    pub(super) window: AlertWindow,
    pub(super) alarm_tx: mpsc::Sender<AlertAction>,
    /// Alarms the alarm task could not raise; the window forgets them so a
    /// later window over the threshold raises them again.
    pub(super) failed_fires: mpsc::Receiver<(VaultAlarm, Option<i32>)>,
}

impl Writer {
    async fn run(mut self, mut rx: mpsc::Receiver<Vec<AccessEvent>>) {
        let mut buffer: Vec<AccessEvent> = Vec::with_capacity(MAX_ROWS_PER_INSERT);
        let mut tick = tokio::time::interval(MAX_BUFFER_AGE);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                batch = rx.recv() => match batch {
                    Some(batch) => {
                        buffer.extend(batch);
                        if buffer.len() >= MAX_ROWS_PER_INSERT {
                            self.flush(&mut buffer).await;
                        }
                    }
                    None => {
                        self.flush(&mut buffer).await;
                        tracing::debug!("Vault access log writer stopped: no more proxy audit batches");
                        return;
                    }
                },
                _ = tick.tick() => {
                    self.flush(&mut buffer).await;
                    self.forget_failed_fires();
                    let actions = self.window.rotate(Utc::now());
                    self.queue_alarms(actions);
                }
            }
        }
    }

    /// Writes what is buffered (and a gap row for anything lost since the
    /// last write), then counts it toward the alarms.
    pub(super) async fn flush(&mut self, buffer: &mut Vec<AccessEvent>) {
        let unreported = self.dropped.take_unreported();
        if buffer.is_empty() && unreported == 0 {
            return;
        }
        let events = std::mem::take(buffer);
        let grant_ids = events.iter().filter_map(|e| e.grant_id.clone());
        let grants = match self.grants.resolve(self.db.as_ref(), grant_ids).await {
            Ok(grants) => grants,
            Err(error) => {
                // Stored anyway, with what the event itself says.
                tracing::warn!(%error, events = events.len(), "Vault access log stores a batch without its grants' sandbox, service and vault");
                Default::default()
            }
        };
        let stored: Vec<StoredEvent> = events
            .into_iter()
            .map(|event| StoredEvent::resolve(event, &grants))
            .collect();
        let now = Utc::now();
        let mut actions = Vec::new();
        for event in &stored {
            actions.extend(self.window.observe(event, now));
        }
        self.queue_alarms(actions);

        let lost = stored.len() as u64;
        let mut rows: Vec<_> = stored.into_iter().map(StoredEvent::into_model).collect();
        if unreported > 0 {
            rows.push(gap_marker(unreported, now));
        }
        let mut delay = Duration::from_millis(200);
        for attempt in 1..=INSERT_ATTEMPTS {
            match insert_rows(self.db.as_ref(), rows.clone()).await {
                Ok(()) => return,
                Err(error) if attempt < INSERT_ATTEMPTS => {
                    tracing::warn!(%error, attempt, retry_in_ms = delay.as_millis() as u64, "Vault access log write failed; retrying");
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
                Err(error) => {
                    tracing::error!(%error, attempts = INSERT_ATTEMPTS, "Vault access log could not store a batch; it is recorded as a gap");
                }
            }
        }
        self.dropped.add(lost.saturating_add(unreported));
    }

    pub(super) fn queue_alarms(&mut self, actions: Vec<AlertAction>) {
        for action in actions {
            if let Err(error) = self.alarm_tx.try_send(action) {
                let action = error.into_inner();
                tracing::warn!(
                    ?action,
                    "Vault access alarm queue is full or stopped; an alarm change is skipped"
                );
                if let AlertAction::Fire(fire) = action {
                    self.window.forget(fire.key());
                }
            }
        }
    }

    pub(super) fn forget_failed_fires(&mut self) {
        while let Ok(key) = self.failed_fires.try_recv() {
            self.window.forget(key);
        }
    }
}

async fn run_alarms(
    mut rx: mpsc::Receiver<AlertAction>,
    alarms: Arc<dyn AlarmSink>,
    db: Arc<DatabaseConnection>,
    failed: mpsc::Sender<(VaultAlarm, Option<i32>)>,
) {
    while let Some(mut action) = rx.recv().await {
        if let AlertAction::Fire(fire) = &mut action {
            name_sandbox(db.as_ref(), fire).await;
        }
        if let Some(key) = apply_alarm(alarms.as_ref(), action).await {
            // Full only if the writer is not draining; the alarm then stays
            // tracked until a quiet window, as before.
            let _ = failed.try_send(key);
        }
    }
}

/// Adds the sandbox's public ID and name, so the alarm names the sandbox and
/// links to its access log. Without them the alarm still fires, naming the
/// consumer.
pub(super) async fn name_sandbox(db: &DatabaseConnection, fire: &mut FireVaultAlarm) {
    let Some(sandbox_id) = fire.sandbox_id else {
        return;
    };
    match tokio::time::timeout(
        ALARM_DEADLINE,
        sandboxes::Entity::find_by_id(sandbox_id).one(db),
    )
    .await
    {
        Ok(Ok(Some(sandbox))) => {
            fire.sandbox = Some(SandboxRef {
                public_id: sandbox.public_id,
                name: sandbox.name,
            })
        }
        Ok(Ok(None)) => {
            tracing::debug!(
                sandbox_id,
                "Vault access alarm names a sandbox that no longer exists"
            )
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, sandbox_id, "Cannot look up the sandbox a vault access alarm is about")
        }
        Err(_) => tracing::warn!(
            sandbox_id,
            "Looking up the sandbox a vault access alarm is about timed out"
        ),
    }
}

/// Carries out one alarm change. Returns the alarm's key when a fire did not
/// reach the alarm service, so the window stops treating it as open.
pub(super) async fn apply_alarm(
    alarms: &dyn AlarmSink,
    action: AlertAction,
) -> Option<(VaultAlarm, Option<i32>)> {
    match action {
        AlertAction::Fire(fire) => {
            let alarm_type = fire.alarm.alarm_type().as_str();
            match tokio::time::timeout(ALARM_DEADLINE, alarms.fire(fire.request())).await {
                Ok(Ok(Some(alarm_id))) => {
                    tracing::info!(
                        alarm_id,
                        alarm_type,
                        project_id = ?fire.project_id,
                        subject = %fire.subject,
                        count = fire.count,
                        "Vault access alarm fired"
                    );
                    None
                }
                Ok(Ok(None)) => {
                    tracing::debug!(
                        alarm_type,
                        project_id = ?fire.project_id,
                        "Vault access alarm suppressed by its cooldown"
                    );
                    None
                }
                Ok(Err(error)) => {
                    tracing::warn!(%error, alarm_type, project_id = ?fire.project_id, "Cannot fire vault access alarm");
                    Some(fire.key())
                }
                Err(_) => {
                    tracing::warn!(alarm_type, project_id = ?fire.project_id, "Firing a vault access alarm timed out");
                    Some(fire.key())
                }
            }
        }
        AlertAction::Resolve { alarm, project_id } => {
            let alarm_type = alarm.alarm_type();
            match tokio::time::timeout(ALARM_DEADLINE, alarms.resolve(project_id, alarm_type)).await
            {
                Ok(Ok(ids)) => tracing::info!(
                    alarm_type = alarm_type.as_str(),
                    ?project_id,
                    resolved = ids.len(),
                    "Vault access alarm resolved after a window below its threshold"
                ),
                Ok(Err(error)) => {
                    tracing::warn!(%error, alarm_type = alarm_type.as_str(), ?project_id, "Cannot resolve vault access alarm")
                }
                Err(_) => tracing::warn!(
                    alarm_type = alarm_type.as_str(),
                    ?project_id,
                    "Resolving a vault access alarm timed out"
                ),
            }
            None
        }
    }
}
