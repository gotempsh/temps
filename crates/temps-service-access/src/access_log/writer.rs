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
//! notification never holds up writing. A change that did not take effect is
//! reported back through [`AlarmFeedbackBox`], one entry per alarm and
//! project, so a burst of failures cannot lose one.

use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, OnceLock, PoisonError,
};
use std::time::Duration;

use chrono::{DateTime, Utc};
use sea_orm::{DatabaseConnection, EntityTrait};
use temps_alarms::AlarmError;
use temps_entities::sandboxes;
use temps_service_access_runtime::{AuditEvent, AuditShipper, DataPlaneError, UpstreamDrops};
use tokio::{sync::mpsc, task::JoinHandle};

use super::{
    alerts::{
        AlarmSink, AlertAction, AlertWindow, FireVaultAlarm, SandboxRef, VaultAlarm,
        ALERT_WINDOW_SECS,
    },
    event::AccessEvent,
    resolve::{sandboxes_with_own_vault, GrantCache, GrantResolution},
    store::{gap_marker, insert_rows, StoredEvent},
};

pub const CHANNEL_BATCHES: usize = 64;
pub const MAX_ROWS_PER_INSERT: usize = 500;
/// Longest an event waits in the writer's buffer before it is written.
pub const MAX_BUFFER_AGE: Duration = Duration::from_secs(1);
pub const ALARM_QUEUE: usize = 64;
const INSERT_ATTEMPTS: u32 = 3;
const ALARM_DEADLINE: Duration = Duration::from_secs(15);
/// Longest a change waits for a slow earlier change to the same alarm. Long
/// enough for a slow insert or notification channel; past it the change goes
/// ahead, so one that hangs for good cannot hold that alarm's later changes.
pub(super) const EARLIER_CHANGE_DEADLINE: Duration = Duration::from_secs(120);
/// Alarm changes carried out at once. A change waits for a free one, so
/// changes that hang (an alarm service or notification channel gone silent)
/// cannot pile up tasks; meanwhile the bounded alarm queue fills, and the
/// writer retries what it could not queue in a later window.
pub(super) const MAX_ALARM_CHANGES: usize = 8;
/// Longest one alarm change may take before it is given up. A raise given
/// up stays tracked (the next window over the threshold checks whether it
/// is open); a resolution given up is tried again by the next quiet window.
pub(super) const ALARM_WORK_DEADLINE: Duration = Duration::from_secs(300);
/// Tries at closing an alarm a slow raise stored after its condition ended,
/// the first retry after [`LATE_CLOSE_FIRST_RETRY`], doubling up to
/// [`LATE_CLOSE_MAX_RETRY`]: about 45 minutes in all.
pub(super) const LATE_CLOSE_ATTEMPTS: u32 = 15;
const LATE_CLOSE_FIRST_RETRY: Duration = Duration::from_secs(5);
const LATE_CLOSE_MAX_RETRY: Duration = Duration::from_secs(300);
/// Longest one database call of the writer may take.
pub(super) const DB_DEADLINE: Duration = Duration::from_secs(10);
/// After a failed read of the alarms left open before a restart, the next
/// read waits this long, doubling up to [`OPEN_ALARMS_MAX_RETRY`].
pub(super) const OPEN_ALARMS_FIRST_RETRY: Duration = Duration::from_secs(30);
pub(super) const OPEN_ALARMS_MAX_RETRY: Duration = Duration::from_secs(300);
/// Most projects read per alarm type when looking for alarms left open
/// before a restart (8 bytes each). Far above the projects one instance
/// runs; a read that reaches it is logged.
pub(super) const MAX_OPEN_ALARMS_READ: u64 = 32_768;
/// Longest an alarm raised after a restart waits for the read of its type's
/// open alarms. Past it the alarm is raised anyway: a possible duplicate is
/// better than an alarm never raised.
pub(super) const OPEN_ALARMS_HOLD: Duration = Duration::from_secs(600);
/// Most credential rejections kept to count toward their service's alarm
/// while their grants cannot be looked up (each a few hundred bytes, without
/// its path, host or details). Far above the alarm's threshold of 10.
pub(super) const MAX_UNRESOLVED_REJECTIONS: usize = 1024;
/// After a failed grant lookup, the kept rejections' grants are looked up
/// again after this long, doubling up to [`UNRESOLVED_MAX_RETRY`].
pub(super) const UNRESOLVED_FIRST_RETRY: Duration = Duration::from_secs(5);
pub(super) const UNRESOLVED_MAX_RETRY: Duration = Duration::from_secs(60);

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

    /// Puts back a gap that was taken but could not be written. Those events
    /// were already counted in `total` when they were lost.
    fn restore_unreported(&self, count: u64) {
        self.unreported.fetch_add(count, Ordering::Relaxed);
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

    pub(super) fn unreported(&self) -> u64 {
        self.unreported.load(Ordering::Relaxed)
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
    /// the same shipper. `upstream` counts events the proxy lost before
    /// shipping them, which the log records as gaps like its own drops.
    pub fn start(
        &self,
        db: Arc<DatabaseConnection>,
        alarms: Arc<dyn AlarmSink>,
        upstream: UpstreamDrops,
    ) -> Arc<AccessLogShipper> {
        let (shipper, _) = self.started.get_or_init(|| spawn(db, alarms, upstream));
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
    upstream: UpstreamDrops,
) -> (Arc<AccessLogShipper>, Vec<JoinHandle<()>>) {
    let (tx, rx) = mpsc::channel(CHANNEL_BATCHES);
    let (alarm_tx, alarm_rx) = mpsc::channel(ALARM_QUEUE);
    let feedback = Arc::new(AlarmFeedbackBox::default());
    let dropped = Arc::new(DropCounter::default());
    let writer = Writer {
        db: Arc::clone(&db),
        dropped: Arc::clone(&dropped),
        grants: GrantCache::default(),
        window: AlertWindow::new(Utc::now()),
        alarm_tx,
        feedback: Arc::clone(&feedback),
        alarms: Arc::clone(&alarms),
        open_alarms: OpenAlarmsRead::default(),
        unresolved_rejections: UnresolvedRejections::default(),
        upstream_seen: upstream(),
        upstream,
    };
    let tasks = vec![
        tokio::spawn(writer.run(rx)),
        tokio::spawn(run_alarms(alarm_rx, alarms, db, feedback)),
    ];
    (Arc::new(AccessLogShipper { tx, dropped }), tasks)
}

/// What the alarm task reports back about an alarm change that did not take
/// effect, so the window can try it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlarmFeedback {
    /// Never raised (an error, or suppressed by the alarm cooldown): forget
    /// it, so the next window over the threshold raises it again. Carries the
    /// raise's attempt, so a late failure leaves a newer raise of the same
    /// alarm tracked. Attempt 0 forgets an alarm tracked only as known open
    /// once none is open any more.
    FireFailed((VaultAlarm, Option<i32>), u64),
    /// Not closed: keep it open, so the next quiet window closes it again.
    ResolveFailed((VaultAlarm, Option<i32>)),
}

impl AlarmFeedback {
    fn key(self) -> (VaultAlarm, Option<i32>) {
        match self {
            Self::FireFailed(key, _) | Self::ResolveFailed(key) => key,
        }
    }
}

/// Alarm changes that did not take effect, reported by the alarm task and
/// applied by the writer on its next tick. It keeps one entry per alarm and
/// project, so its size is bounded by the alarms that can exist (two per
/// project), not by how many changes fail at once: unlike a full queue, it
/// never drops a report that still matters.
#[derive(Default)]
pub struct AlarmFeedbackBox {
    reports: Mutex<HashMap<(VaultAlarm, Option<i32>), PendingFeedback>>,
}

/// What is pending for one alarm and project. Each kind is kept apart, so
/// one report never hides another the writer still needs.
#[derive(Default, Clone, Copy)]
struct PendingFeedback {
    /// An alarm is still open.
    resolve_failed: bool,
    /// None of it is open, checked after a late alarm was closed.
    none_open: bool,
    /// The newest failed raise: what the writer may still be tracking.
    fire_failed: Option<u64>,
}

impl AlarmFeedbackBox {
    pub(super) fn report(&self, feedback: AlarmFeedback) {
        let mut reports = self.reports.lock().unwrap_or_else(PoisonError::into_inner);
        let pending = reports.entry(feedback.key()).or_default();
        match feedback {
            // Whichever of these came last is the newer news about whether an
            // alarm is open.
            AlarmFeedback::ResolveFailed(_) => {
                pending.resolve_failed = true;
                pending.none_open = false;
            }
            AlarmFeedback::FireFailed(_, 0) => {
                pending.none_open = true;
                pending.resolve_failed = false;
            }
            AlarmFeedback::FireFailed(_, attempt) => {
                pending.fire_failed = Some(
                    pending
                        .fire_failed
                        .map_or(attempt, |kept| kept.max(attempt)),
                );
            }
        }
    }

    /// Takes what is pending, in the order the writer applies it. A failed
    /// resolution means an alarm is still open: it wins over a failed raise,
    /// which would otherwise untrack it.
    pub(super) fn take(&self) -> Vec<AlarmFeedback> {
        let mut taken = Vec::new();
        for (key, pending) in self
            .reports
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
        {
            if pending.resolve_failed {
                taken.push(AlarmFeedback::ResolveFailed(key));
                continue;
            }
            if let Some(attempt) = pending.fire_failed {
                taken.push(AlarmFeedback::FireFailed(key, attempt));
            }
            if pending.none_open {
                taken.push(AlarmFeedback::FireFailed(key, 0));
            }
        }
        taken
    }
}

/// What one read of the alarms left open before a restart found.
#[derive(Debug, Default)]
pub(super) struct OpenAlarms {
    pub(super) open: Vec<(VaultAlarm, Option<i32>)>,
    /// Alarm types whose open alarms could not be read.
    pub(super) unread: Vec<VaultAlarm>,
}

/// Reads the projects with an open alarm of each type, at most
/// [`MAX_OPEN_ALARMS_READ`] per type.
pub(super) async fn read_open_alarms(alarms: &dyn AlarmSink, types: &[VaultAlarm]) -> OpenAlarms {
    let mut read = OpenAlarms::default();
    for &alarm in types {
        let alarm_type = alarm.alarm_type();
        match tokio::time::timeout(
            ALARM_DEADLINE,
            alarms.open_projects(alarm_type, MAX_OPEN_ALARMS_READ),
        )
        .await
        {
            Ok(Ok(projects)) => {
                if projects.len() as u64 >= MAX_OPEN_ALARMS_READ {
                    tracing::warn!(
                        alarm_type = alarm_type.as_str(),
                        limit = MAX_OPEN_ALARMS_READ,
                        "More open vault access alarms than one read takes; the ones beyond it \
                         stay open until closed by hand"
                    );
                }
                read.open
                    .extend(projects.into_iter().map(|project_id| (alarm, project_id)));
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, alarm_type = alarm_type.as_str(), "Cannot read open vault access alarms; trying again later");
                read.unread.push(alarm);
            }
            Err(_) => {
                tracing::warn!(
                    alarm_type = alarm_type.as_str(),
                    "Reading open vault access alarms timed out; trying again later"
                );
                read.unread.push(alarm);
            }
        }
    }
    read
}

/// The read of the alarms left open before a restart, and its retries: in
/// its own task, so a slow alarm service never holds up writing.
#[derive(Default)]
pub(super) struct OpenAlarmsRead {
    pub(super) unread: Vec<VaultAlarm>,
    pub(super) next_at: Option<tokio::time::Instant>,
    pub(super) delay: Duration,
    pub(super) running: Option<JoinHandle<OpenAlarms>>,
    /// Alarms raised after the restart whose type has not been read yet,
    /// held so one already open is not raised a second time. At most one
    /// per alarm type and project.
    pub(super) held: Vec<FireVaultAlarm>,
    /// Until when alarms are held ([`OPEN_ALARMS_HOLD`] after the restart);
    /// `None` once every type is read or the time is up.
    pub(super) hold_until: Option<tokio::time::Instant>,
    /// Alarms resolved while a read ran: its snapshot may predate the
    /// resolution, so it must not bring them back.
    pub(super) resolved_meanwhile: HashSet<(VaultAlarm, Option<i32>)>,
}

impl OpenAlarmsRead {
    fn holds(&self, alarm: VaultAlarm) -> bool {
        self.hold_until
            .is_some_and(|until| tokio::time::Instant::now() < until)
            && self.unread.contains(&alarm)
    }
}

/// Credential rejections stored while their grants could not be looked up,
/// and when to look them up again.
#[derive(Default)]
pub(super) struct UnresolvedRejections {
    pub(super) events: Vec<AccessEvent>,
    retry_at: Option<tokio::time::Instant>,
    delay: Duration,
}

impl UnresolvedRejections {
    /// Keeps the credential rejections of a batch whose grants could not be
    /// looked up, up to [`MAX_UNRESOLVED_REJECTIONS`] that can still count
    /// (from `oldest` on), without what counting them does not need.
    fn keep<'e>(
        &mut self,
        batch: impl IntoIterator<Item = &'e AccessEvent>,
        oldest: DateTime<Utc>,
    ) {
        self.drop_older_than(oldest);
        let mut lost = 0usize;
        for event in batch
            .into_iter()
            .filter(|e| e.is_credential_rejection() && e.grant_id.is_some() && e.at >= oldest)
        {
            if self.events.len() >= MAX_UNRESOLVED_REJECTIONS {
                lost += 1;
                continue;
            }
            self.events.push(AccessEvent {
                host: None,
                path: None,
                detail: Default::default(),
                ..event.clone()
            });
        }
        if lost > 0 {
            tracing::warn!(
                lost,
                cap = MAX_UNRESOLVED_REJECTIONS,
                "Too many vault credential rejections wait for their grants to be looked up; these are stored but not counted toward the rejection alarm"
            );
        }
        if !self.events.is_empty() && self.retry_at.is_none() {
            self.delay = UNRESOLVED_FIRST_RETRY;
            self.retry_at = Some(tokio::time::Instant::now() + self.delay);
        }
    }

    /// Drops those too old to count, from before `oldest`, and says how
    /// many: they are stored, but the rejection alarm never counted them.
    pub(super) fn drop_older_than(&mut self, oldest: DateTime<Utc>) -> usize {
        let kept = self.events.len();
        self.events.retain(|event| event.at >= oldest);
        let dropped = kept - self.events.len();
        log_uncounted(dropped);
        if self.events.is_empty() {
            self.retry_at = None;
        }
        dropped
    }

    fn due(&self) -> bool {
        self.retry_at
            .is_some_and(|at| tokio::time::Instant::now() >= at)
    }

    fn back_off(&mut self) {
        self.delay = (self.delay * 2).min(UNRESOLVED_MAX_RETRY);
        self.retry_at = Some(tokio::time::Instant::now() + self.delay);
    }
}

pub(super) struct Writer {
    pub(super) db: Arc<DatabaseConnection>,
    pub(super) dropped: Arc<DropCounter>,
    pub(super) grants: GrantCache,
    pub(super) window: AlertWindow,
    pub(super) alarm_tx: mpsc::Sender<AlertAction>,
    pub(super) feedback: Arc<AlarmFeedbackBox>,
    /// Read only for the alarms left open before a restart.
    pub(super) alarms: Arc<dyn AlarmSink>,
    pub(super) open_alarms: OpenAlarmsRead,
    /// Credential rejections stored while their grants could not be looked
    /// up. Only a grant names the service the alarm is about, so they are
    /// counted once a later lookup works, instead of never.
    pub(super) unresolved_rejections: UnresolvedRejections,
    /// Events the proxy dropped before shipping, and how many of them the
    /// log has already counted.
    pub(super) upstream: UpstreamDrops,
    pub(super) upstream_seen: u64,
}

impl Writer {
    async fn run(mut self, mut rx: mpsc::Receiver<Vec<AccessEvent>>) {
        self.start_open_alarms_read();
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
                _ = tick.tick() => self.on_tick(&mut buffer).await,
            }
        }
    }

    /// Once a second: write what is buffered, apply alarm feedback, close the
    /// window if it is over, then take the restart read's progress. Rotating
    /// before releasing held alarms lets a quiet window drop a held raise
    /// whose condition already ended.
    pub(super) async fn on_tick(&mut self, buffer: &mut Vec<AccessEvent>) {
        self.count_upstream_drops();
        self.flush(buffer).await;
        self.apply_feedback();
        let actions = self.window.rotate(Utc::now());
        self.queue_alarms(actions);
        self.retry_unresolved_rejections().await;
        self.retry_open_alarms().await;
    }

    /// Alarms raised before a restart are still open in the database: track
    /// them, so a quiet window closes them and a lasting problem does not
    /// raise them a second time. The read runs in the background while the
    /// writer drains the proxy's batches; alarms raised meanwhile wait for
    /// it. A read that fails is retried with backoff.
    pub(super) fn start_open_alarms_read(&mut self) {
        self.open_alarms.unread = vec![VaultAlarm::AccessDenied, VaultAlarm::CredentialRejected];
        self.open_alarms.hold_until = Some(tokio::time::Instant::now() + OPEN_ALARMS_HOLD);
        self.spawn_open_alarms_read();
    }

    fn spawn_open_alarms_read(&mut self) {
        self.open_alarms.resolved_meanwhile.clear();
        let alarms = Arc::clone(&self.alarms);
        let types = self.open_alarms.unread.clone();
        self.open_alarms.running = Some(tokio::spawn(async move {
            read_open_alarms(alarms.as_ref(), &types).await
        }));
    }

    pub(super) fn apply_open_alarms(&mut self, read: OpenAlarms) {
        let resolved_meanwhile = std::mem::take(&mut self.open_alarms.resolved_meanwhile);
        for &key in &read.open {
            if !resolved_meanwhile.contains(&key) {
                self.window.reopen(key);
            }
        }
        // Held alarms are raised unless the read shows them open; those of a
        // type still unread are held again by `queue_alarms` until a read of
        // their type works.
        let raise: Vec<_> = std::mem::take(&mut self.open_alarms.held)
            .into_iter()
            .filter(|fire| {
                let open = read.open.contains(&fire.key());
                if open {
                    tracing::debug!(
                        alarm = ?fire.alarm,
                        project_id = ?fire.project_id,
                        "Vault access alarm already open from before a restart; not raised again"
                    );
                }
                !open
            })
            .map(AlertAction::Fire)
            .collect();
        if read.unread.is_empty() {
            self.open_alarms.hold_until = None;
        }
        let retry = &mut self.open_alarms;
        retry.unread = read.unread;
        if retry.unread.is_empty() {
            retry.next_at = None;
            retry.delay = OPEN_ALARMS_FIRST_RETRY;
        } else {
            retry.delay = if retry.next_at.is_none() {
                OPEN_ALARMS_FIRST_RETRY
            } else {
                (retry.delay * 2).min(OPEN_ALARMS_MAX_RETRY)
            };
            retry.next_at = Some(tokio::time::Instant::now() + retry.delay);
        }
        // After `unread` is updated, so these are not held again.
        self.queue_alarms(raise);
    }

    /// Takes the result of a retried read once it has finished, and starts
    /// the next one when it is due. Never waits: it awaits only a read that
    /// has already finished.
    pub(super) async fn retry_open_alarms(&mut self) {
        // A read that finished is applied before overdue held alarms are
        // released, so one it shows open is not raised a second time.
        if let Some(running) = self.open_alarms.running.take() {
            if running.is_finished() {
                let read = match running.await {
                    Ok(read) => read,
                    // A panic or a cancel: read every type again.
                    _ => OpenAlarms {
                        open: Vec::new(),
                        unread: std::mem::take(&mut self.open_alarms.unread),
                    },
                };
                self.apply_open_alarms(read);
            } else {
                self.open_alarms.running = Some(running);
            }
        }
        self.release_held_alarms_when_overdue();
        if self.open_alarms.running.is_some() {
            return;
        }
        let due = self
            .open_alarms
            .next_at
            .is_some_and(|at| tokio::time::Instant::now() >= at);
        if due && !self.open_alarms.unread.is_empty() {
            self.spawn_open_alarms_read();
        }
    }

    /// Adds what the proxy dropped since the last tick to the next gap row.
    pub(super) fn count_upstream_drops(&mut self) {
        let now = (self.upstream)();
        let new = now.saturating_sub(self.upstream_seen);
        self.upstream_seen = now;
        if new > 0 && self.dropped.add(new) {
            tracing::warn!(
                events = new,
                "The credential proxy dropped audit events before shipping them; a gap row \
                 will record how many"
            );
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
        let grants = match with_deadline(self.grants.resolve(self.db.as_ref(), grant_ids)).await {
            Ok(Ok(grants)) => grants,
            Ok(Err(error)) => {
                // Stored anyway, with what the event itself says.
                tracing::warn!(%error, events = events.len(), "Vault access log stores a batch without the sandbox, service and vault of grants it has not looked up before");
                self.resolve_from_cache(&events)
            }
            Err(TimedOut) => {
                tracing::warn!(events = events.len(), deadline_secs = DB_DEADLINE.as_secs(), "Resolving grants for the vault access log timed out; the batch is stored without the sandbox, service and vault of grants it has not looked up before");
                self.resolve_from_cache(&events)
            }
        };
        let mut stored: Vec<StoredEvent> = events
            .into_iter()
            .map(|event| StoredEvent::resolve(event, &grants))
            .collect();
        self.scope_refusals(&mut stored).await;
        let now = Utc::now();
        let actions = self.count_by_window(&stored, now);
        self.queue_alarms(actions);

        let lost = stored.len() as u64;
        let mut rows: Vec<_> = stored.into_iter().map(StoredEvent::into_model).collect();
        if unreported > 0 {
            rows.push(gap_marker(unreported, now));
        }
        let mut delay = Duration::from_millis(200);
        for attempt in 1..=INSERT_ATTEMPTS {
            let error = match with_deadline(insert_rows(self.db.as_ref(), rows.clone())).await {
                Ok(Ok(())) => return,
                Ok(Err(error)) => error.to_string(),
                Err(TimedOut) => format!("no answer within {}s", DB_DEADLINE.as_secs()),
            };
            if attempt < INSERT_ATTEMPTS {
                tracing::warn!(%error, attempt, retry_in_ms = delay.as_millis() as u64, "Vault access log write failed; retrying");
                tokio::time::sleep(delay).await;
                delay *= 2;
            } else {
                tracing::error!(%error, attempts = INSERT_ATTEMPTS, "Vault access log could not store a batch; it is recorded as a gap");
            }
        }
        self.dropped.add(lost);
        self.dropped.restore_unreported(unreported);
    }

    /// Marks the refusals of sandboxes that have a vault linked to them
    /// directly, so their alarms are system alarms whether or not a refusal
    /// names a grant (most do not), and all of one sandbox's refusals count
    /// together. If that cannot be looked up, every refusal in the batch is
    /// treated as such: an alarm only an administrator sees, rather than one
    /// that may show a project what it cannot see.
    async fn scope_refusals(&self, stored: &mut [StoredEvent]) {
        let sandboxes: HashSet<i32> = stored
            .iter()
            .filter(|e| e.event.is_refusal())
            .filter_map(|e| e.sandbox_id)
            .collect();
        if sandboxes.is_empty() {
            return;
        }
        let count = sandboxes.len();
        let linked = match with_deadline(sandboxes_with_own_vault(
            self.db.as_ref(),
            sandboxes.into_iter().collect(),
        ))
        .await
        {
            Ok(Ok(linked)) => Some(linked),
            Ok(Err(error)) => {
                tracing::warn!(%error, sandboxes = count, "Vault access refusals of this batch raise system alarms: their sandboxes' vault links could not be read");
                None
            }
            Err(TimedOut) => {
                tracing::warn!(sandboxes = count, deadline_secs = DB_DEADLINE.as_secs(), "Vault access refusals of this batch raise system alarms: reading their sandboxes' vault links timed out");
                None
            }
        };
        for event in stored.iter_mut().filter(|e| e.event.is_refusal()) {
            let own_vault = match (&linked, event.sandbox_id) {
                (Some(linked), Some(id)) => linked.contains(&id),
                (Some(_), None) => false,
                (None, _) => true,
            };
            event.sandbox_link |= own_vault;
        }
    }

    /// When the grant lookup fails: the grants already cached still resolve,
    /// and only the credential rejections of the others wait for a retry.
    fn resolve_from_cache(&mut self, events: &[AccessEvent]) -> HashMap<String, GrantResolution> {
        let cached = self
            .grants
            .cached(events.iter().filter_map(|e| e.grant_id.as_deref()));
        let oldest = self.oldest_countable();
        self.unresolved_rejections.keep(
            events.iter().filter(|e| {
                e.grant_id
                    .as_ref()
                    .is_some_and(|id| !cached.contains_key(id))
            }),
            oldest,
        );
        cached
    }

    /// Looks up again, once due, the grants of credential rejections stored
    /// while they could not be, apart from any batch so a failing lookup
    /// holds up nothing else, and counts those still within a window toward
    /// the rejection alarm. Only a grant names the service the alarm is
    /// about. A failed lookup is retried with backoff.
    pub(super) async fn retry_unresolved_rejections(&mut self) {
        let oldest = self.oldest_countable();
        self.unresolved_rejections.drop_older_than(oldest);
        if !self.unresolved_rejections.due() {
            return;
        }
        let grant_ids = self
            .unresolved_rejections
            .events
            .iter()
            .filter_map(|e| e.grant_id.clone());
        let grants = match with_deadline(self.grants.resolve(self.db.as_ref(), grant_ids)).await {
            Ok(Ok(grants)) => grants,
            Ok(Err(error)) => {
                tracing::warn!(%error, rejections = self.unresolved_rejections.events.len(), "Cannot look up the grants of vault credential rejections yet; retrying");
                self.unresolved_rejections.back_off();
                return;
            }
            Err(TimedOut) => {
                tracing::warn!(
                    rejections = self.unresolved_rejections.events.len(),
                    deadline_secs = DB_DEADLINE.as_secs(),
                    "Looking up the grants of vault credential rejections timed out; retrying"
                );
                self.unresolved_rejections.back_off();
                return;
            }
        };
        let retrying: Vec<StoredEvent> = std::mem::take(&mut self.unresolved_rejections)
            .events
            .into_iter()
            .map(|event| StoredEvent::resolve(event, &grants))
            .collect();
        // Counted late, as of when the lookup is done.
        let actions = self.count_by_window(&retrying, Utc::now());
        self.queue_alarms(actions);
    }

    /// Counts events toward the alarms by the window they happened in, not
    /// the one open when they reach the writer (a backlog behind a slow
    /// database, or a grant lookup that failed, can hold them for minutes),
    /// so the events an alarm reports span less than a window. Those of the
    /// window open until now, and of the one before it, are counted before
    /// it closes, so its resolution sees them; the rest after. Ones from
    /// before the window before the one counting at `now` (a window left
    /// open past its end, or a lookup that ran across a window's end) are
    /// stored but not counted, and logged.
    fn count_by_window(&mut self, events: &[StoredEvent], now: DateTime<Utc>) -> Vec<AlertAction> {
        let window = chrono::Duration::seconds(ALERT_WINDOW_SECS);
        let open_since = self.window.started();
        let open_until = open_since + window;
        let oldest = self.window.current_start(now) - window;
        let mut actions = Vec::new();
        let mut before_open = Vec::new();
        let mut after_open = Vec::new();
        let mut too_old = 0usize;
        for event in events {
            let at = event.event.at;
            if at < oldest {
                too_old += 1;
            } else if at >= open_since && (at < open_until || now < open_until) {
                actions.extend(self.window.count(event));
            } else if at >= open_until {
                after_open.push(event);
            } else {
                before_open.push(event);
            }
        }
        actions.extend(self.window.observe_previous_window(before_open));
        actions.extend(self.window.rotate(now));
        // Only after the window open until now closed: what happened since.
        let since = self.window.started();
        let mut previous = Vec::new();
        for event in after_open {
            if event.event.at >= since {
                actions.extend(self.window.count(event));
            } else if event.event.at >= since - window {
                previous.push(event);
            } else {
                too_old += 1;
            }
        }
        actions.extend(self.window.observe_previous_window(previous));
        log_uncounted(too_old);
        actions
    }

    /// The start of the window before the one counting now: rejections
    /// from before it can no longer count.
    fn oldest_countable(&self) -> DateTime<Utc> {
        self.window.current_start(Utc::now()) - chrono::Duration::seconds(ALERT_WINDOW_SECS)
    }

    /// Raises the held alarms once [`OPEN_ALARMS_HOLD`] has passed without a
    /// read of their type: a possible duplicate is better than none.
    fn release_held_alarms_when_overdue(&mut self) {
        let overdue = self
            .open_alarms
            .hold_until
            .is_some_and(|until| tokio::time::Instant::now() >= until);
        if !overdue {
            return;
        }
        self.open_alarms.hold_until = None;
        let held = std::mem::take(&mut self.open_alarms.held);
        if !held.is_empty() {
            tracing::warn!(
                alarms = held.len(),
                hold_secs = OPEN_ALARMS_HOLD.as_secs(),
                "Open vault access alarms from before the restart still cannot be read; raising \
                 the held alarms, which may repeat one already open"
            );
        }
        self.queue_alarms(held.into_iter().map(AlertAction::Fire).collect());
    }

    pub(super) fn queue_alarms(&mut self, actions: Vec<AlertAction>) {
        for action in actions {
            let action = match action {
                AlertAction::Recheck(fire) if !self.open_alarms.held.is_empty() => {
                    // The initial raise is still waiting for the restart read.
                    // Keep the latest attempt so feedback matches the window.
                    if let Some(held) = self
                        .open_alarms
                        .held
                        .iter_mut()
                        .find(|held| held.key() == fire.key())
                    {
                        *held = fire;
                        continue;
                    }
                    AlertAction::Recheck(fire)
                }
                AlertAction::Fire(fire) if self.open_alarms.holds(fire.alarm) => {
                    self.open_alarms.held.push(fire);
                    continue;
                }
                AlertAction::Resolve { alarm, project_id } => {
                    // Its condition ended before a held raise of it went out:
                    // drop the raise, which would open an alarm nothing
                    // closes, and the resolution, since this writer raised
                    // nothing (one open from before the restart is found by
                    // the read of its type and closed by a later quiet
                    // window).
                    let held = self.open_alarms.held.len();
                    self.open_alarms
                        .held
                        .retain(|fire| fire.key() != (alarm, project_id));
                    if self.open_alarms.held.len() < held {
                        continue;
                    }
                    if self.open_alarms.running.is_some() {
                        self.open_alarms
                            .resolved_meanwhile
                            .insert((alarm, project_id));
                    }
                    AlertAction::Resolve { alarm, project_id }
                }
                action => action,
            };
            if let Err(error) = self.alarm_tx.try_send(action) {
                let action = error.into_inner();
                tracing::warn!(
                    ?action,
                    "Vault access alarm queue is full or stopped; the change is tried again later"
                );
                match action {
                    AlertAction::Fire(fire) => self.window.forget(fire.key(), fire.attempt),
                    // A missed check says nothing about the existing alarm.
                    AlertAction::Recheck(_) => {}
                    AlertAction::Resolve { alarm, project_id } => {
                        self.window.reopen((alarm, project_id));
                    }
                }
            }
        }
    }

    pub(super) fn apply_feedback(&mut self) {
        for feedback in self.feedback.take() {
            match feedback {
                AlarmFeedback::FireFailed(key, 0) => {
                    // None of it is open: a restart read that ran before it
                    // was closed must not track it again.
                    if self.open_alarms.running.is_some() {
                        self.open_alarms.resolved_meanwhile.insert(key);
                    }
                    self.window.forget(key, 0);
                }
                AlarmFeedback::FireFailed(key, attempt) => self.window.forget(key, attempt),
                AlarmFeedback::ResolveFailed(key) => {
                    self.window.reopen(key);
                }
            }
        }
    }
}

/// Says how many access events came too late to count toward the alarms,
/// if any.
fn log_uncounted(too_old: usize) {
    if too_old > 0 {
        tracing::warn!(
            too_old,
            "Vault access events reached the alerts more than a window after they happened (a slow database, or grants that could not be looked up); they are stored but not counted toward the alarms"
        );
    }
}

/// A database call that did not answer within [`DB_DEADLINE`].
#[derive(Debug, PartialEq, Eq)]
pub(super) struct TimedOut;

/// Bounds one database call, so a stuck query cannot stop the writer
/// draining the proxy's batches and closing alert windows.
pub(super) async fn with_deadline<T>(
    operation: impl std::future::Future<Output = T>,
) -> Result<T, TimedOut> {
    tokio::time::timeout(DB_DEADLINE, operation)
        .await
        .map_err(|_| TimedOut)
}

/// Carries out alarm changes one after another. Each runs in its own task,
/// so one that outlasts [`ALARM_DEADLINE`] (a slow notification channel) is
/// not cancelled half done: it finishes on its own and reports back, while
/// this loop moves on. A change waits for a slow earlier change to the same
/// alarm and project, so a resolution never runs before the raise it closes
/// has stored its alarm; other alarms do not wait. The wait is bounded by
/// [`EARLIER_CHANGE_DEADLINE`]: a resolution that stops waiting keeps watching
/// the raise, and closes the alarm it stores by its ID if the resolution did
/// not. At most [`MAX_ALARM_CHANGES`] changes run at once, each given up
/// after [`ALARM_WORK_DEADLINE`], so hung changes cannot pile up tasks.
pub(super) async fn run_alarms(
    mut rx: mpsc::Receiver<AlertAction>,
    alarms: Arc<dyn AlarmSink>,
    db: Arc<DatabaseConnection>,
    feedback: Arc<AlarmFeedbackBox>,
) {
    // Changes still running past the deadline, by alarm and project.
    // Each change's task answers with the alarm a raise stored.
    let mut slow: HashMap<(VaultAlarm, Option<i32>), JoinHandle<Option<i32>>> = HashMap::new();
    let permits = Arc::new(tokio::sync::Semaphore::new(MAX_ALARM_CHANGES));
    while let Some(action) = rx.recv().await {
        let Ok(permit) = Arc::clone(&permits).acquire_owned().await else {
            // The semaphore is never closed.
            return;
        };
        slow.retain(|_, change| !change.is_finished());
        let key = action.key();
        let earlier = slow.remove(&key);
        let alarms = Arc::clone(&alarms);
        let db = Arc::clone(&db);
        let feedback = Arc::clone(&feedback);
        let mut change = tokio::spawn(async move {
            let _permit = permit;
            // A failed outcome was reported by the change itself; here only
            // the order matters, and whether a raise stored its alarm late.
            let mut still_running = None;
            if let Some(mut earlier) = earlier {
                if tokio::time::timeout(EARLIER_CHANGE_DEADLINE, &mut earlier)
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        alarm = ?key.0,
                        project_id = ?key.1,
                        deadline_secs = EARLIER_CHANGE_DEADLINE.as_secs(),
                        "An earlier vault access alarm change is still running; this one goes ahead"
                    );
                    still_running = Some(earlier);
                }
            }
            // Taken once every earlier change to this alarm is done, and
            // before any later one starts: a resolution closes the raises
            // before it and never one after it.
            let decided_at = Utc::now();
            let resolving = matches!(action, AlertAction::Resolve { .. });
            let applied = match tokio::time::timeout(
                ALARM_WORK_DEADLINE,
                carry_out(alarms.as_ref(), db.as_ref(), action, decided_at),
            )
            .await
            {
                Ok(applied) => applied,
                Err(_) => {
                    tracing::warn!(
                        alarm = ?key.0,
                        project_id = ?key.1,
                        deadline_secs = ALARM_WORK_DEADLINE.as_secs(),
                        "A vault access alarm change did not finish in time; it is given up"
                    );
                    Applied {
                        failed: resolving.then_some(AlarmFeedback::ResolveFailed(key)),
                        ..Applied::default()
                    }
                }
            };
            if let Some(failed) = applied.failed {
                feedback.report(failed);
            }
            if let (true, Some(earlier)) = (resolving, still_running) {
                // The raise may store its alarm after this resolution ran, or
                // have stored it and still be notifying. Close the alarm it
                // stored, by its ID, unless this resolution closed it: an
                // alarm the condition no longer holds open, which nothing
                // else tracks. A closed one (by an operator, say) stays as it
                // is, and the window's tracking is not touched, so a new
                // breach raises a new alarm.
                tokio::spawn(async move {
                    let Ok(Some(alarm_id)) = earlier.await else {
                        return;
                    };
                    if !applied.closed.contains(&alarm_id)
                        && close_late_alarm(alarms.as_ref(), key, alarm_id).await
                    {
                        untrack_if_none_open(alarms.as_ref(), &feedback, key).await;
                    }
                });
            }
            applied.stored
        });
        if tokio::time::timeout(ALARM_DEADLINE, &mut change)
            .await
            .is_err()
        {
            tracing::warn!(
                deadline_secs = ALARM_DEADLINE.as_secs(),
                "A vault access alarm change is slow; it finishes in the background"
            );
            // Not polled to completion, so a later change can still await it.
            slow.insert(key, change);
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
    match with_deadline(sandboxes::Entity::find_by_id(sandbox_id).one(db)).await {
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
        Err(TimedOut) => tracing::warn!(
            sandbox_id,
            "Looking up the sandbox a vault access alarm is about timed out"
        ),
    }
}

/// Carries out one alarm change, to completion. Returns what did not take
/// effect, so the window can try it again. A resolution closes only alarms
/// fired at or before `decided_at`, so one carried out late cannot close a
/// newer occurrence.
#[cfg(test)]
pub(super) async fn apply_alarm(
    alarms: &dyn AlarmSink,
    action: AlertAction,
    decided_at: DateTime<Utc>,
) -> Option<AlarmFeedback> {
    let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection();
    carry_out(alarms, &db, action, decided_at).await.failed
}

/// What one alarm change did.
#[derive(Default)]
pub(super) struct Applied {
    /// What did not take effect, for the window to try again.
    pub(super) failed: Option<AlarmFeedback>,
    /// The alarm a raise stored.
    pub(super) stored: Option<i32>,
    /// The alarms a resolution closed.
    pub(super) closed: Vec<i32>,
}

/// Closes an alarm a slow raise stored after the resolution meant to close
/// it, retrying with backoff. Failing to close it never marks the alarm open
/// in the window: a database error does not show that it is (an operator
/// may have closed it), and tracking it would keep a new breach from raising
/// a new alarm. If every try fails, the error says which alarm to close.
/// Returns whether it is closed.
async fn close_late_alarm(
    alarms: &dyn AlarmSink,
    key: (VaultAlarm, Option<i32>),
    alarm_id: i32,
) -> bool {
    let mut delay = LATE_CLOSE_FIRST_RETRY;
    for attempt in 1..=LATE_CLOSE_ATTEMPTS {
        let closed = match with_deadline(alarms.close(alarm_id, key.1)).await {
            Ok(Ok(()) | Err(AlarmError::NotFound { .. })) => Ok(()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(TimedOut) => Err(format!("no answer within {}s", DB_DEADLINE.as_secs())),
        };
        match closed {
            Ok(()) => {
                tracing::info!(
                    alarm_id,
                    alarm = ?key.0,
                    project_id = ?key.1,
                    "Closed a vault access alarm a slow raise stored after its condition ended"
                );
                return true;
            }
            Err(error) if attempt < LATE_CLOSE_ATTEMPTS => {
                tracing::warn!(%error, alarm_id, attempt, retry_in_secs = delay.as_secs(), "Cannot close a vault access alarm stored after its condition ended; retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(LATE_CLOSE_MAX_RETRY);
            }
            Err(error) => {
                tracing::error!(%error, alarm_id, alarm = ?key.0, project_id = ?key.1, attempts = LATE_CLOSE_ATTEMPTS, "Cannot close a vault access alarm stored after its condition ended; close it by hand if it is still open");
            }
        }
    }
    false
}

/// After a late alarm is closed: the window may track its alarm as known
/// open (a resolution that failed, or the restart read, found the late
/// alarm). If none of it is open any more, stop tracking it, so a new breach
/// raises a new alarm. Tracking left by a newer raise is kept. A failed read
/// is retried with backoff; if every try fails, the tracking is released
/// all the same: a possible duplicate is better than an alarm never raised.
async fn untrack_if_none_open(
    alarms: &dyn AlarmSink,
    feedback: &AlarmFeedbackBox,
    key: (VaultAlarm, Option<i32>),
) {
    let mut delay = LATE_CLOSE_FIRST_RETRY;
    for attempt in 1..=LATE_CLOSE_ATTEMPTS {
        let open = match with_deadline(alarms.is_open(key.1, key.0.alarm_type())).await {
            Ok(result) => result.map_err(|error| error.to_string()),
            Err(TimedOut) => Err(format!("no answer within {}s", DB_DEADLINE.as_secs())),
        };
        match open {
            Ok(false) => {
                feedback.report(AlarmFeedback::FireFailed(key, 0));
                return;
            }
            Ok(true) => return,
            Err(error) if attempt < LATE_CLOSE_ATTEMPTS => {
                tracing::warn!(%error, alarm = ?key.0, project_id = ?key.1, attempt, retry_in_secs = delay.as_secs(), "Cannot check whether a vault access alarm is still open after closing a late one; retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(LATE_CLOSE_MAX_RETRY);
            }
            Err(error) => {
                tracing::error!(%error, alarm = ?key.0, project_id = ?key.1, attempts = LATE_CLOSE_ATTEMPTS, "Cannot check whether a vault access alarm is still open after closing a late one; no longer tracking it, so a new breach may raise one already open");
                feedback.report(AlarmFeedback::FireFailed(key, 0));
            }
        }
    }
}

async fn carry_out(
    alarms: &dyn AlarmSink,
    db: &DatabaseConnection,
    action: AlertAction,
    decided_at: DateTime<Utc>,
) -> Applied {
    let failed = |feedback| Applied {
        failed: Some(feedback),
        ..Applied::default()
    };
    // Check after earlier changes to this scope and before looking up a
    // sandbox. On read failure keep tracking the alarm so a quiet window
    // can still close it and a continuing breach checks again.
    if let AlertAction::Recheck(fire) = &action {
        match with_deadline(alarms.is_open(fire.project_id, fire.alarm.alarm_type())).await {
            Ok(Ok(false)) => {}
            Ok(Ok(true)) => return Applied::default(),
            Ok(Err(error)) => {
                tracing::warn!(%error, alarm = ?fire.alarm, project_id = ?fire.project_id, "Cannot check whether the vault alarm is still open");
                return Applied::default();
            }
            Err(TimedOut) => {
                tracing::warn!(alarm = ?fire.alarm, project_id = ?fire.project_id, "Checking whether the vault alarm is still open timed out");
                return Applied::default();
            }
        }
    }
    match action {
        AlertAction::Fire(mut fire) | AlertAction::Recheck(mut fire) => {
            name_sandbox(db, &mut fire).await;
            let alarm_type = fire.alarm.alarm_type().as_str();
            match alarms.fire(fire.request()).await {
                Ok(Some(alarm_id)) => {
                    tracing::info!(
                        alarm_id,
                        alarm_type,
                        project_id = ?fire.project_id,
                        subject = %fire.subject,
                        count = fire.count,
                        "Vault access alarm fired"
                    );
                    Applied {
                        stored: Some(alarm_id),
                        ..Applied::default()
                    }
                }
                Ok(None) => {
                    // No alarm row was created (one of this type was raised
                    // in the project in the last few minutes, even if since
                    // resolved), so do not track it as open: a later window
                    // over the threshold raises it once the cooldown ends.
                    tracing::debug!(
                        alarm_type,
                        project_id = ?fire.project_id,
                        "Vault access alarm suppressed by its cooldown; a later window tries again"
                    );
                    failed(AlarmFeedback::FireFailed(fire.key(), fire.attempt))
                }
                Err(error) => {
                    tracing::warn!(%error, alarm_type, project_id = ?fire.project_id, "Cannot fire vault access alarm; the next window over the threshold tries again");
                    failed(AlarmFeedback::FireFailed(fire.key(), fire.attempt))
                }
            }
        }
        AlertAction::Resolve { alarm, project_id } => {
            let alarm_type = alarm.alarm_type();
            match alarms.resolve(project_id, alarm_type, decided_at).await {
                Ok(ids) => {
                    tracing::info!(
                        alarm_type = alarm_type.as_str(),
                        ?project_id,
                        resolved = ids.len(),
                        "Vault access alarm resolved after a window below its threshold"
                    );
                    Applied {
                        closed: ids,
                        ..Applied::default()
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, alarm_type = alarm_type.as_str(), ?project_id, "Cannot resolve vault access alarm; the next quiet window tries again");
                    failed(AlarmFeedback::ResolveFailed((alarm, project_id)))
                }
            }
        }
    }
}
