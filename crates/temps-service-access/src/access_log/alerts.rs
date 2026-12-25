// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The two vault alarms (ADR-132 §5), counted from the events the writer is
//! already storing, so there is no query loop.
//!
//! Counters cover a 5-minute tumbling window. An alarm fires the moment a
//! counter reaches its threshold, once per type and project for as long as
//! the problem lasts: a window still over the threshold keeps the open alarm
//! unless an operator resolved it. The alarm worker checks that state once
//! per breaching scope each window, off the writer's path. An alarm this
//! writer fired is resolved after a full window in which no key of its type
//! and project reached the threshold, acknowledged or not. A fire that never
//! reached the alarm service is forgotten ([`AlertWindow::forget`]), so the
//! next window over the threshold tries again; a resolution that did not
//! take effect is kept open ([`AlertWindow::reopen`]), so the next quiet
//! window tries again. Alarms still open from before a restart are tracked
//! the same way.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use temps_alarms::alarm_service::{
    AlarmError, AlarmService, AlarmSeverity, AlarmType, FireAlarmRequest,
};

use super::store::StoredEvent;

pub const ALERT_WINDOW_SECS: i64 = 300;
/// Refused requests by one consumer in a window that raise `VaultAccessDenied`.
pub const DENIED_THRESHOLD: u32 = 20;
/// 401/403 answers to one service's brokered requests in a window that raise
/// `VaultCredentialRejected`.
pub const REJECTED_THRESHOLD: u32 = 10;
/// Keys counted per alarm and window. A key past the cap is not counted, so
/// a flood of distinct consumers cannot grow the writer without bound.
pub const MAX_ALERT_KEYS: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VaultAlarm {
    AccessDenied,
    CredentialRejected,
}

impl VaultAlarm {
    pub fn alarm_type(self) -> AlarmType {
        match self {
            Self::AccessDenied => AlarmType::VaultAccessDenied,
            Self::CredentialRejected => AlarmType::VaultCredentialRejected,
        }
    }

    fn threshold(self) -> u32 {
        match self {
            Self::AccessDenied => DENIED_THRESHOLD,
            Self::CredentialRejected => REJECTED_THRESHOLD,
        }
    }
}

/// What a counter is keyed by: the project the alarm is raised in, and the
/// consumer (denied) or service (rejected) it is about.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AlertKey {
    project_id: Option<i32>,
    subject: String,
}

/// Raise or close an alarm. Built by [`AlertWindow`], carried out by
/// [`AlarmSink`] off the writer's path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlertAction {
    Fire(FireVaultAlarm),
    /// Raise only if the previously tracked alarm has been resolved.
    Recheck(FireVaultAlarm),
    Resolve {
        alarm: VaultAlarm,
        project_id: Option<i32>,
    },
}

impl AlertAction {
    /// The (type, project) the change is about.
    pub fn key(&self) -> (VaultAlarm, Option<i32>) {
        match self {
            Self::Fire(fire) | Self::Recheck(fire) => fire.key(),
            Self::Resolve { alarm, project_id } => (*alarm, *project_id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FireVaultAlarm {
    pub alarm: VaultAlarm,
    pub project_id: Option<i32>,
    /// `consumer_sandbox_<id>` for denied requests, the service ID for
    /// rejected credentials.
    pub subject: String,
    pub sandbox_id: Option<i32>,
    /// The sandbox's public ID and name, looked up when the alarm is raised
    /// so the alarm can name it and link to its access log.
    pub sandbox: Option<SandboxRef>,
    pub service_name: Option<String>,
    /// Only for rejected credentials, whose service belongs to one vault. A
    /// consumer's refusals often have no vault at all (no rule matched).
    pub vault_id: Option<String>,
    pub count: u32,
    /// Which raise of this alarm this is, so a failure that comes back late
    /// cannot stop the tracking of a newer raise of the same alarm.
    pub attempt: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxRef {
    pub public_id: String,
    pub name: String,
}

impl FireVaultAlarm {
    /// The (type, project) this alarm is tracked by while it is open.
    pub fn key(&self) -> (VaultAlarm, Option<i32>) {
        (self.alarm, self.project_id)
    }
}

impl FireVaultAlarm {
    pub fn request(&self) -> FireAlarmRequest {
        let minutes = ALERT_WINDOW_SECS / 60;
        let (title, message, severity) = match self.alarm {
            VaultAlarm::AccessDenied => (
                "Repeated vault access refusals".to_owned(),
                format!(
                    "The credential proxy refused {} requests from {} in {minutes} minutes. \
                     It is asking for services or paths its grants do not cover. Check its \
                     access log, then its grants or what it is running.",
                    self.count,
                    match &self.sandbox {
                        Some(sandbox) =>
                            format!("sandbox {} ({})", sandbox.name, sandbox.public_id),
                        None => self.subject.clone(),
                    },
                ),
                AlarmSeverity::Warning,
            ),
            VaultAlarm::CredentialRejected => (
                "Upstream rejects a vault credential".to_owned(),
                format!(
                    "The upstream of service {} answered 401 or 403 to {} brokered requests in \
                     {minutes} minutes. The stored credential was most likely revoked or \
                     rotated at the provider: replace it in the vault.",
                    self.service_name.as_deref().unwrap_or(&self.subject),
                    self.count,
                ),
                AlarmSeverity::Critical,
            ),
        };
        let mut metadata = serde_json::Map::new();
        let subject_key = match self.alarm {
            VaultAlarm::AccessDenied => "consumer_id",
            VaultAlarm::CredentialRejected => "access_service_id",
        };
        metadata.insert(subject_key.into(), self.subject.clone().into());
        if let Some(sandbox) = &self.sandbox {
            metadata.insert("sandbox_id".into(), sandbox.public_id.clone().into());
            metadata.insert("sandbox_name".into(), sandbox.name.clone().into());
        }
        if let Some(name) = &self.service_name {
            metadata.insert("access_service_name".into(), name.clone().into());
        }
        if let Some(id) = &self.vault_id {
            metadata.insert("vault_id".into(), id.clone().into());
        }
        metadata.insert("count".into(), self.count.into());
        metadata.insert("threshold".into(), self.alarm.threshold().into());
        metadata.insert("window_secs".into(), ALERT_WINDOW_SECS.into());
        FireAlarmRequest {
            project_id: self.project_id,
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: self.alarm.alarm_type(),
            severity,
            title,
            message,
            metadata: Some(serde_json::Value::Object(metadata)),
        }
    }
}

#[derive(PartialEq, Eq)]
enum Breach {
    /// Extra late events for a threshold already reached last window keep
    /// the alarm open, but must not consume this window's first check.
    CarriedOver,
    Checked,
}

pub struct AlertWindow {
    started: DateTime<Utc>,
    counts: HashMap<(VaultAlarm, AlertKey), u32>,
    /// The counts of the window just closed, which events found late (their
    /// grant could not be looked up in time) still add to.
    previous: HashMap<(VaultAlarm, AlertKey), u32>,
    /// (alarm, project) that reached a threshold in the current window.
    over: HashMap<(VaultAlarm, Option<i32>), Breach>,
    /// Alarms this writer fired, or found open, and has not resolved, with
    /// the raise that owns each ([`FireVaultAlarm::attempt`], 0 for one found
    /// open). Not capped: it holds at most one entry per alarm type and
    /// project (20 bytes each), and a cap here would leave an open alarm that
    /// nothing closes.
    firing: HashMap<(VaultAlarm, Option<i32>), u64>,
    /// The last raise numbered.
    attempts: u64,
    /// Events not counted this window because the key cap was reached.
    uncounted: u64,
}

impl AlertWindow {
    pub fn new(now: DateTime<Utc>) -> Self {
        Self {
            started: now,
            counts: HashMap::new(),
            previous: HashMap::new(),
            over: HashMap::new(),
            firing: HashMap::new(),
            attempts: 0,
            uncounted: 0,
        }
    }

    /// When the window counting now began.
    pub fn started(&self) -> DateTime<Utc> {
        self.started
    }

    /// When the window counting at `now` begins, as [`Self::rotate`] would
    /// set it: rotation runs on the writer's tick, so this can be ahead of
    /// [`Self::started`].
    pub fn current_start(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        let elapsed = now - self.started;
        if elapsed < Self::window() {
            self.started
        } else if elapsed >= Self::window() * 2 {
            now
        } else {
            self.started + Self::window()
        }
    }

    fn window() -> Duration {
        Duration::seconds(ALERT_WINDOW_SECS)
    }

    /// The alarm and key an event counts toward, if any.
    /// The project an event's alarm is raised on. One about a vault linked
    /// to the sandbox itself is a system alarm, which only an administrator
    /// can read: project members may not see that sandbox or vault, and the
    /// alarm names both.
    fn alarm_scope(event: &StoredEvent) -> Option<i32> {
        if event.sandbox_link {
            None
        } else {
            event.project_id
        }
    }

    fn counted(event: &StoredEvent) -> Option<(VaultAlarm, AlertKey)> {
        if event.event.is_refusal() {
            event.consumer_id.clone().map(|consumer| {
                (
                    VaultAlarm::AccessDenied,
                    AlertKey {
                        project_id: Self::alarm_scope(event),
                        subject: consumer,
                    },
                )
            })
        } else if event.event.is_credential_rejection() {
            event.service_id.clone().map(|service| {
                (
                    VaultAlarm::CredentialRejected,
                    AlertKey {
                        project_id: Self::alarm_scope(event),
                        subject: service,
                    },
                )
            })
        } else {
            None
        }
    }

    /// Counts one stored event, closing the window first if it has ended.
    #[cfg(test)]
    pub fn observe(&mut self, event: &StoredEvent, now: DateTime<Utc>) -> Vec<AlertAction> {
        let mut actions = self.rotate(now);
        actions.extend(self.count(event));
        actions
    }

    /// Counts one stored event in the window open now, without closing it.
    pub fn count(&mut self, event: &StoredEvent) -> Vec<AlertAction> {
        let mut actions = Vec::new();
        let Some((alarm, key)) = Self::counted(event) else {
            return actions;
        };
        if !self.counts.contains_key(&(alarm, key.clone())) && self.counts.len() >= MAX_ALERT_KEYS {
            if self.uncounted == 0 {
                tracing::warn!(
                    cap = MAX_ALERT_KEYS,
                    "Vault access alert counters are full; new consumers and services are not \
                     counted until the window ends"
                );
            }
            self.uncounted = self.uncounted.saturating_add(1);
            return actions;
        }
        let count = self.counts.entry((alarm, key.clone())).or_insert(0);
        *count = count.saturating_add(1);
        let count = *count;
        if count == alarm.threshold() {
            actions.extend(self.raise(alarm, key, event, count));
        }
        actions
    }

    /// Counts events from the window before this one, found only now (their
    /// grant could not be looked up in time), with that window's own counts:
    /// counted with this one's they could span more than a window. Raises the
    /// alarms they bring to the threshold, and keeps an alarm over it open
    /// through this window too: its events may be just as late, and the
    /// problem is not over because they have not arrived yet.
    pub fn observe_previous_window<'a>(
        &mut self,
        events: impl IntoIterator<Item = &'a StoredEvent>,
    ) -> Vec<AlertAction> {
        let mut actions = Vec::new();
        for event in events {
            let Some((alarm, key)) = Self::counted(event) else {
                continue;
            };
            let counter = (alarm, key.clone());
            if !self.previous.contains_key(&counter) && self.previous.len() >= MAX_ALERT_KEYS {
                continue;
            }
            let count = self.previous.entry(counter).or_insert(0);
            *count = count.saturating_add(1);
            let count = *count;
            if count == alarm.threshold() {
                actions.extend(self.raise(alarm, key, event, count));
            } else if count > alarm.threshold() {
                self.over
                    .entry((alarm, key.project_id))
                    .or_insert(Breach::CarriedOver);
            }
        }
        actions
    }

    /// Recheck a tracked alarm on the first breach in each window. Other
    /// subjects in that scope share the check. A failed raise that has
    /// already been forgotten may still retry for a different subject.
    fn raise(
        &mut self,
        alarm: VaultAlarm,
        key: AlertKey,
        event: &StoredEvent,
        count: u32,
    ) -> Option<AlertAction> {
        let scope = (alarm, key.project_id);
        let previous = self.over.insert(scope, Breach::Checked);
        let tracked = self.firing.contains_key(&scope);
        if tracked && previous == Some(Breach::Checked) {
            return None;
        }
        self.attempts += 1;
        self.firing.insert(scope, self.attempts);
        let fire = FireVaultAlarm {
            alarm,
            project_id: key.project_id,
            subject: key.subject,
            sandbox_id: event.sandbox_id,
            sandbox: None,
            service_name: event.service_name.clone(),
            vault_id: match alarm {
                VaultAlarm::AccessDenied => None,
                VaultAlarm::CredentialRejected => event.vault_id.clone(),
            },
            count,
            attempt: self.attempts,
        };
        Some(if tracked {
            AlertAction::Recheck(fire)
        } else {
            AlertAction::Fire(fire)
        })
    }

    /// Ends the window if it is over: resolves the alarms this writer fired
    /// whose type and project stayed below the threshold for a whole window,
    /// and starts counting again.
    pub fn rotate(&mut self, now: DateTime<Utc>) -> Vec<AlertAction> {
        let elapsed = now - self.started;
        if elapsed < Self::window() {
            return Vec::new();
        }
        // A whole window with no events at all passed, so everything firing
        // was below its threshold for at least one full window.
        let idle_window_passed = elapsed >= Self::window() * 2;
        let resolved: Vec<_> = self
            .firing
            .keys()
            .filter(|key| idle_window_passed || !self.over.contains_key(*key))
            .copied()
            .collect();
        for key in &resolved {
            self.firing.remove(key);
        }
        self.started = if idle_window_passed {
            now
        } else {
            self.started + Self::window()
        };
        // The window just closed is the one before this, unless a whole idle
        // window passed: then it counted nothing.
        self.previous = std::mem::take(&mut self.counts);
        if idle_window_passed {
            self.previous.clear();
        }
        self.over.clear();
        self.uncounted = 0;
        resolved
            .into_iter()
            .map(|(alarm, project_id)| AlertAction::Resolve { alarm, project_id })
            .collect()
    }

    /// Stops tracking an alarm whose fire never reached the alarm service
    /// (queue full, error, timeout), so the next window over the threshold
    /// raises it again instead of assuming it is open. Only while that raise
    /// still owns the alarm: a newer raise keeps its tracking.
    pub fn forget(&mut self, key: (VaultAlarm, Option<i32>), attempt: u64) {
        if self.firing.get(&key) == Some(&attempt) {
            self.firing.remove(&key);
        }
    }

    /// Tracks an alarm as open: one raised before a restart, or one whose
    /// resolution did not take effect, so the next quiet window closes it
    /// (again) and a lasting problem does not raise a second one. The alarm
    /// is known open, so no raise owns it any more: a raise of it that fails
    /// later must not stop it being closed.
    pub fn reopen(&mut self, key: (VaultAlarm, Option<i32>)) {
        self.firing.insert(key, 0);
    }

    #[cfg(test)]
    pub(super) fn is_firing(&self, key: (VaultAlarm, Option<i32>)) -> bool {
        self.firing.contains_key(&key)
    }

    #[cfg(test)]
    pub(super) fn firing(&self) -> usize {
        self.firing.len()
    }
}

/// Where alert actions go: the alarm service in production, a recorder in
/// tests.
#[async_trait::async_trait]
pub trait AlarmSink: Send + Sync {
    async fn fire(&self, request: FireAlarmRequest) -> Result<Option<i32>, AlarmError>;
    /// Closes the project's open alarms of this type fired at or before
    /// `fired_before`, acknowledged ones too.
    async fn resolve(
        &self,
        project_id: Option<i32>,
        alarm_type: AlarmType,
        fired_before: DateTime<Utc>,
    ) -> Result<Vec<i32>, AlarmError>;
    /// The projects with an open alarm of this type, at most `limit`.
    async fn open_projects(
        &self,
        alarm_type: AlarmType,
        limit: u64,
    ) -> Result<Vec<Option<i32>>, AlarmError>;
    /// A truncated list cannot prove that the alarm is absent. The database
    /// sink overrides this with a lookup restricted to the exact scope.
    async fn is_open(
        &self,
        project_id: Option<i32>,
        alarm_type: AlarmType,
    ) -> Result<bool, AlarmError> {
        let limit = super::writer::MAX_OPEN_ALARMS_READ;
        let open = self.open_projects(alarm_type, limit).await?;
        Ok(open.len() as u64 >= limit || open.contains(&project_id))
    }
    /// Closes one alarm by its ID, if it is still open.
    async fn close(&self, alarm_id: i32, project_id: Option<i32>) -> Result<(), AlarmError>;
}

#[async_trait::async_trait]
impl AlarmSink for AlarmService {
    async fn fire(&self, request: FireAlarmRequest) -> Result<Option<i32>, AlarmError> {
        self.fire_alarm(request).await
    }

    async fn resolve(
        &self,
        project_id: Option<i32>,
        alarm_type: AlarmType,
        fired_before: DateTime<Utc>,
    ) -> Result<Vec<i32>, AlarmError> {
        self.resolve_open_project_alarms(project_id, alarm_type, fired_before)
            .await
    }

    async fn open_projects(
        &self,
        alarm_type: AlarmType,
        limit: u64,
    ) -> Result<Vec<Option<i32>>, AlarmError> {
        self.open_project_alarm_scopes(alarm_type, limit).await
    }

    async fn is_open(
        &self,
        project_id: Option<i32>,
        alarm_type: AlarmType,
    ) -> Result<bool, AlarmError> {
        self.has_open_project_alarm(project_id, alarm_type).await
    }

    async fn close(&self, alarm_id: i32, project_id: Option<i32>) -> Result<(), AlarmError> {
        self.resolve_alarm(alarm_id, project_id).await
    }
}
