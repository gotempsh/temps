// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The per-project telemetry write mode, its gate, and its interval ledger
//! (ADR-041 §1, §7, §8).
//!
//! # The gate is here, not in the UI
//!
//! Setting `write_mode = cloud` is refused unless *all* of the project's
//! fidelity is `queryable`, the instance is linked, and the Cloud telemetry
//! switch is on. A Cloud-primary project at `Metered` fidelity would store
//! nothing readable anywhere — real spans discarded locally, unreadable
//! placeholders in Cloud — which is the single worst configuration this system
//! can be in. It has to be structurally unreachable rather than merely
//! discouraged, so the check lives in the service layer that every write path
//! goes through (API, UI, CLI), backed by a database `CHECK` constraint as the
//! second line and the ingest path's own
//! [`CloudTelemetryPolicy::is_cloud_primary`] as the third.
//!
//! Each refusal names a *different* missing prerequisite, because "raise the
//! fidelity", "link this instance" and "turn the telemetry switch on" are three
//! unrelated fixes and a self-hosted operator has nobody to ask which one they
//! need.
//!
//! # Why the mode and the ledger are separate
//!
//! `projects.cloud_telemetry_write_mode` is the operator's **declared intent**.
//! `project_telemetry_write_intervals` is where spans **actually went**. They
//! diverge on purpose: when Cloud's ingest allowance is exhausted, span writes
//! fall back to the local store immediately (ADR-041 §7b) while the operator's
//! declared intent is preserved, so the moment Cloud starts accepting again the
//! project returns to Cloud-primary without anyone having to remember to switch
//! it back.
//!
//! Only a disconnect changes the declared intent, and only because the gate
//! would refuse `cloud` anyway once the link is gone.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseBackend,
    DatabaseConnection, DbErr, EntityTrait, FromQueryResult, QueryFilter, QueryOrder, QuerySelect,
    Statement, TransactionTrait,
};
use temps_core::DBDateTime;
use temps_entities::cloud_analytics_write_mode::CloudAnalyticsWriteMode;
use temps_entities::cloud_telemetry_fidelity::CloudTelemetryFidelity;
use temps_entities::cloud_telemetry_write_mode::CloudTelemetryWriteMode;
use temps_entities::project_telemetry_write_intervals::{
    self as write_intervals, TelemetrySignalGroup, TelemetryWriteIntervalReason,
};
use temps_entities::{projects, telemetry_gap_windows};

use crate::services::cloud_fidelity::CloudPolicyCache;
use crate::storage::MetricConsentGate;

/// Console path that owns the Cloud link and its telemetry switch.
pub const CLOUD_SETUP_PATH: &str = "/settings/cloud";

/// Console path of a project's telemetry settings, where fidelity is set.
///
/// The console routes projects on `:slug` (`/projects/:slug/*` resolves through
/// `GET /projects/by-slug/{slug}`, an exact match), so a numeric project id in
/// this path would land on a "page not found" instead of the control.
pub fn project_telemetry_settings_path(project_slug: &str) -> String {
    format!("/projects/{project_slug}/settings/telemetry")
}

/// Writes a project's already-queued Cloud-bound spans back to the local span
/// store and settles the rows.
///
/// # Why this is a trait here rather than a direct dependency
///
/// Withdrawing consent has to reach the *durable* queue, not just the future
/// write path (ADR-041 §Risks, "fidelity downgrade racing a Cloud-primary
/// write" — now sharper, because the buffer survives restarts). But the spill
/// needs the local storage backend, which this service does not and should not
/// hold: it would drag the whole `OtelStorage` surface into the thing that
/// answers "what is this project's write mode".
///
/// So the implementation lives beside the disconnect path that already does
/// exactly this work
/// ([`OutboxSpiller`](crate::services::cloud_primary_fallback::OutboxSpiller)),
/// and is injected. When it is absent — an instance with no Cloud link, where
/// nothing can have been queued in the first place — the guard below falls back
/// to refusing a downgrade while rows remain, which is the safe direction.
#[async_trait::async_trait]
pub trait TelemetrySpiller: Send + Sync {
    /// Returns how many spans were written back to local storage.
    async fn spill_projects(&self, project_ids: &[i32]) -> usize;
}

/// Everything that can refuse a write-mode or fidelity change.
///
/// Every variant names the project and the specific prerequisite, because the
/// fixes are unrelated to each other.
#[derive(Debug, thiserror::Error)]
pub enum TelemetryWriteModeError {
    #[error(
        "Project {project_id} does not exist on this instance — it was never created, or it has \
         been deleted. Check the project id (the Console shows it in the project's URL)."
    )]
    ProjectNotFound { project_id: i32 },

    #[error(
        "Project {project_id} cannot use Cloud-primary telemetry writes at `{fidelity}` fidelity. \
         A Cloud-primary project stores no spans on this instance, and `metered` spans are \
         pseudonymised placeholders that cannot be read back — the project's traces would exist \
         nowhere. Raise this project's Cloud telemetry fidelity to `queryable` first."
    )]
    FidelityTooLow {
        project_id: i32,
        project_slug: String,
        fidelity: CloudTelemetryFidelity,
    },

    #[error(
        "Project {project_id} cannot use Cloud-primary telemetry writes: this instance is not \
         linked to Temps Cloud, so there is nowhere for its spans to go. Link the instance at \
         {setup_path}, then set the write mode."
    )]
    NotLinked {
        project_id: i32,
        setup_path: &'static str,
    },

    #[error(
        "Project {project_id} cannot use Cloud-primary telemetry writes: Temps Cloud telemetry \
         export is switched off for this instance, so no span would ever leave. Turn telemetry \
         export on at {setup_path}, then set the write mode."
    )]
    TelemetryExportDisabled {
        project_id: i32,
        setup_path: &'static str,
    },

    #[error(
        "Project {project_id} was not switched to Cloud-primary telemetry writes: Temps Cloud \
         telemetry export was switched off earlier, and this instance has not yet finished \
         switching that moment's Cloud-primary projects back to local span storage. Nothing was \
         changed. It retries on its own; try again once it completes, or check {setup_path} \
         for the error that holds it up."
    )]
    LocalFallbackPending {
        project_id: i32,
        setup_path: &'static str,
    },

    #[error(
        "Project {project_id} cannot use Cloud-primary telemetry writes: Temps Cloud rejected \
         this instance's credential, so nothing can be shipped. Re-enroll the instance at \
         {setup_path}, then set the write mode."
    )]
    CredentialRejected {
        project_id: i32,
        setup_path: &'static str,
    },

    #[error(
        "Project {project_id} was not switched to Cloud-primary telemetry writes: the switch \
         was approved for a Temps Cloud credential this instance no longer holds (it was \
         disconnected, or enrolled again, after the approval). Nothing was changed. Start the \
         activation again from {setup_path} so it is approved for the current link."
    )]
    CredentialChanged {
        project_id: i32,
        setup_path: &'static str,
    },

    #[error(
        "Project {project_id} cannot lower its Cloud telemetry fidelity to `{requested}` while \
         its telemetry write mode is `cloud`: its spans are not stored on this instance, and \
         `metered` spans cannot be read back, so the project's traces would exist nowhere. Set \
         the write mode back to `local` first."
    )]
    FidelityDowngradeBlockedByWriteMode {
        project_id: i32,
        project_slug: String,
        requested: CloudTelemetryFidelity,
    },

    #[error(
        "Project {project_id} cannot lower its Cloud telemetry fidelity to `{requested}` while \
         its analytics write mode is `cloud`: its analytics are not stored on this instance, \
         and `metered` data cannot be read back, so the project's analytics would exist \
         nowhere. Set the analytics write mode back to `local` first, or in the same request."
    )]
    FidelityDowngradeBlockedByAnalyticsWriteMode {
        project_id: i32,
        project_slug: String,
        requested: CloudTelemetryFidelity,
    },

    #[error(
        "Project {project_id} cannot lower its Cloud telemetry fidelity to `{requested}` yet: \
         {queued_spans} span(s) already captured at `queryable` fidelity are still queued for \
         delivery to Temps Cloud, and lowering the fidelity now would not stop them being sent. \
         This instance could not write them back to local storage \
         ({spill_blocked_reason}). Wait for the queue to drain — the Cloud telemetry status page \
         shows its depth — then lower the fidelity."
    )]
    FidelityDowngradeBlockedByQueuedSpans {
        project_id: i32,
        requested: CloudTelemetryFidelity,
        queued_spans: i64,
        spill_blocked_reason: &'static str,
    },

    #[error(
        "Project {project_id} cannot lower its Cloud telemetry fidelity to `{requested}` yet: \
         {queued_metrics} analytics metric row(s) captured while its analytics were stored in \
         Temps Cloud are still queued for delivery, and Cloud telemetry export is on, so they \
         would still be sent. Wait for the queue to drain — the Cloud telemetry status page \
         shows its depth — then lower the fidelity."
    )]
    FidelityDowngradeBlockedByQueuedMetrics {
        project_id: i32,
        requested: CloudTelemetryFidelity,
        queued_metrics: i64,
    },

    #[error(
        "Project {project_id} cannot lower its Cloud telemetry fidelity to `{requested}` without \
         discarding {queued_metrics} analytics metric row(s) captured while its analytics were \
         stored in Temps Cloud: Cloud telemetry export is off or the instance is unlinked, so \
         they cannot be delivered first, and after the downgrade they may never be sent. Turn \
         export back on to let them drain, or confirm the downgrade with \
         `discard_queued_metrics` to discard them; discarded rows are never delivered."
    )]
    FidelityDowngradeNeedsQueuedMetricsDiscard {
        project_id: i32,
        requested: CloudTelemetryFidelity,
        queued_metrics: i64,
    },

    #[error(
        "Project {project_id}'s Cloud telemetry consent change waited {after_secs} s for a \
         metric delivery in flight for it to finish, and gave up; nothing was changed. Retry \
         the change."
    )]
    ConsentWithdrawalTimedOut { project_id: i32, after_secs: u64 },

    #[error(
        "Project {project_id}'s Cloud telemetry consent change waited {after_secs} s for another \
         write holding a lock on the project's rows, and gave up; nothing was changed. Retry \
         the change."
    )]
    SettingsWriteLockTimedOut { project_id: i32, after_secs: u64 },

    #[error("Failed to read the telemetry write mode for project {project_id}: {source}")]
    Read {
        project_id: i32,
        #[source]
        source: DbErr,
    },

    #[error("Failed to update the telemetry write mode for project {project_id}: {source}")]
    Write {
        project_id: i32,
        #[source]
        source: DbErr,
    },

    #[error("Failed to update the telemetry write-mode ledger: {source}")]
    Ledger {
        #[source]
        source: DbErr,
    },
}

/// A snapshot of the Cloud link, taken by the caller.
///
/// Passed in rather than read from a `CloudLink` here so this service can be
/// unit-tested without an enrolled instance, and so the gate's inputs are
/// explicit at every call site instead of ambient.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CloudLinkSnapshot {
    pub linked: bool,
    pub telemetry_enabled: bool,
    pub credential_rejected: bool,
}

impl CloudLinkSnapshot {
    /// Whether Cloud can actually accept spans right now.
    pub fn can_accept_spans(&self) -> bool {
        self.linked && self.telemetry_enabled && !self.credential_rejected
    }
}

/// The Cloud link as it is at this instant, read under the write-mode
/// barrier when a project is switched to Cloud-primary.
///
/// A caller's [`CloudLinkSnapshot`] is taken before the switch and can be
/// stale by the time the row is written: a disconnect may have started
/// reverting projects in between. Re-reading the link while holding the
/// barrier that [`TelemetryWriteModeService::revert_all_to_local`] takes
/// exclusively closes that window.
#[async_trait::async_trait]
pub trait LiveCloudLink: Send + Sync {
    /// The gate inputs now. `linked` is false while a disconnect is under way.
    fn snapshot(&self) -> CloudLinkSnapshot;
    /// Issue time of the credential the link holds now, at the precision a
    /// job row keeps.
    fn credential_issued_at(&self) -> Option<DBDateTime>;
    /// Whether an earlier telemetry-export switch-off has not yet switched
    /// every Cloud-primary project of that moment back to local storage.
    fn telemetry_fallback_pending(&self) -> bool;
    /// Keep the credential from being replaced (by a renewal) until the
    /// returned value is dropped.
    async fn hold_credential(&self) -> Box<dyn Send + Sync>;
}

#[async_trait::async_trait]
impl LiveCloudLink for temps_cloud_client::CloudLink {
    fn snapshot(&self) -> CloudLinkSnapshot {
        CloudLinkSnapshot {
            linked: self.is_linked() && !self.is_disconnecting(),
            telemetry_enabled: self.telemetry_enabled(),
            credential_rejected: matches!(
                self.status(),
                temps_cloud_client::LinkStatus::CredentialRejected { .. }
            ),
        }
    }

    fn credential_issued_at(&self) -> Option<DBDateTime> {
        temps_cloud_client::CloudLink::credential_issued_at(self)
    }

    fn telemetry_fallback_pending(&self) -> bool {
        temps_cloud_client::CloudLink::telemetry_fallback_pending(self)
    }

    async fn hold_credential(&self) -> Box<dyn Send + Sync> {
        Box::new(temps_cloud_client::CloudLink::hold_credential(self).await)
    }
}

/// Which Temps Cloud credential a switch to Cloud-primary was approved for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CredentialPin {
    /// An operator's own request: the live link is checked, whatever its
    /// credential.
    Current,
    /// Work approved earlier (a bulk activation job): the live link must
    /// still hold the credential issued at this time (`None` for a link that
    /// never recorded one).
    IssuedAt(Option<DBDateTime>),
}

/// A project's Cloud telemetry settings as the API renders them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTelemetryWriteSettings {
    pub project_id: i32,
    /// What the console routes this project on; see
    /// [`project_telemetry_settings_path`].
    pub project_slug: String,
    pub fidelity: CloudTelemetryFidelity,
    pub write_mode: CloudTelemetryWriteMode,
    pub attribute_allowlist: Vec<String>,
    /// Where spans are going *right now*, which can differ from `write_mode`
    /// during a fallback.
    pub effective_mode: CloudTelemetryWriteMode,
    /// Why, when it differs. `None` when intent and reality agree.
    pub effective_reason: Option<TelemetryWriteIntervalReason>,
    /// ADR-043 §1: the independent analytics (metrics under Phase C1) write
    /// mode. Orthogonal to `write_mode`; carried on the same lookup for the
    /// same reason `write_mode` is.
    pub analytics_write_mode: CloudAnalyticsWriteMode,
}

/// Which store answers a query for a given window (ADR-041 §8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowResolution {
    pub source: CloudTelemetryWriteMode,
    /// Set when the requested window straddled two intervals and was narrowed
    /// to the newest one it touches. Never `None` alongside a silently merged
    /// result — this is the field that makes ADR-040 §3's "never serve local
    /// rows under a Cloud label" checkable by the client.
    pub window_clamped_at: Option<DBDateTime>,
    /// The window actually served.
    pub from: DBDateTime,
    pub to: DBDateTime,
}

/// Whether the operator can decommission their local span store (ADR-041 §1).
///
/// Derived, never stored, so it cannot drift out of sync with the projects it
/// summarises. A partial cutover yields **zero** resource win — one project
/// left in `local` mode keeps the entire local span store running — and
/// operators will reasonably believe they have saved something before they
/// have, which is exactly why this is prominent rather than implied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSpanStoreRequirement {
    pub required: bool,
    /// The specific reason, written for a human. Always populated when
    /// `required` is true.
    pub reason: Option<String>,
    pub local_mode_projects: u64,
    pub cloud_primary_projects: u64,
    /// Newest `local` interval end still inside local retention, when that is
    /// what keeps the store required.
    pub local_history_until: Option<DBDateTime>,
}

/// Why Cloud-primary writes are currently suspended process-wide.
///
/// Encoded as a `u8` so the ingest path reads it with one relaxed atomic load
/// rather than taking a lock per batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CloudWriteSuspension {
    /// Cloud is accepting writes.
    None = 0,
    /// `Unavailable::QuotaExhausted` — the plan allowance is spent.
    QuotaExhausted = 1,
    /// The credential was refused.
    CredentialRejected = 2,
}

impl CloudWriteSuspension {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => CloudWriteSuspension::QuotaExhausted,
            2 => CloudWriteSuspension::CredentialRejected,
            _ => CloudWriteSuspension::None,
        }
    }

    /// The ledger reason this suspension opens a `local` interval with.
    pub fn interval_reason(&self) -> TelemetryWriteIntervalReason {
        match self {
            // `None` never opens an interval; mapping it to the operator reason
            // keeps the function total without inventing a sixth variant.
            CloudWriteSuspension::None => TelemetryWriteIntervalReason::Operator,
            CloudWriteSuspension::QuotaExhausted => TelemetryWriteIntervalReason::QuotaExhausted,
            CloudWriteSuspension::CredentialRejected => {
                TelemetryWriteIntervalReason::CredentialRejected
            }
        }
    }

    pub fn is_suspended(&self) -> bool {
        !matches!(self, CloudWriteSuspension::None)
    }
}

/// The service.
pub struct TelemetryWriteModeService {
    db: Arc<DatabaseConnection>,
    /// Invalidated whenever a project's mode or fidelity changes, so the ingest
    /// path picks the change up on the very next batch rather than up to one
    /// TTL later.
    policy_cache: Option<Arc<CloudPolicyCache>>,
    /// Drains a project's durable outbox back into local storage when it stops
    /// being Cloud-primary, so a consent withdrawal reaches the spans that were
    /// already serialized and queued rather than only the ones not yet written.
    spiller: Option<Arc<dyn TelemetrySpiller>>,
    /// Process-wide suspension of Cloud-primary writes (ADR-041 §7b).
    ///
    /// Read on the ingest path with one relaxed load; written by the outbox
    /// worker when Cloud refuses for a reason only the operator can fix.
    suspension: AtomicU8,
    suspension_detail: Mutex<Option<String>>,
    /// One lock per project, held across a settings change's gates and its
    /// writes, so two overlapping requests for the same project cannot
    /// interleave: one passing its gates against a fidelity the other then
    /// lowers before the first one's writes. Settings writes are rare operator
    /// actions; the map holds one small entry per project ever changed.
    settings_locks: Mutex<HashMap<i32, Arc<tokio::sync::Mutex<()>>>>,
    /// The link a switch to Cloud-primary is re-checked against while the
    /// barrier below is held. `None` on an instance without a Cloud link and
    /// in unit tests, where the caller's snapshot is the only input.
    live_link: Option<Arc<dyn LiveCloudLink>>,
    /// Shared by every switch to Cloud-primary, exclusive for
    /// [`Self::revert_all_to_local`]. The revert's `SELECT ... FOR UPDATE`
    /// cannot see a project another transaction is switching to `cloud` but
    /// has not committed, so without this a switch racing a disconnect could
    /// commit after the revert and leave the project Cloud-primary on an
    /// unlinked instance.
    cloud_primary_barrier: tokio::sync::RwLock<()>,
    /// Shared with the metric outbox drain: a settings write that withdraws
    /// consent holds it exclusively from its queue count to its commit, so
    /// no metric offer is in flight under the consent it replaces.
    metric_consent_gate: MetricConsentGate,
    /// The metric outbox, whose byte count is re-read after a downgrade
    /// discards queued rows. `None` on an instance without a Cloud link.
    metric_outbox: Option<Arc<temps_cloud_client::TelemetryOutbox>>,
}

/// The settings a request changes, as stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommittedTelemetrySettings {
    pub fidelity: CloudTelemetryFidelity,
    pub write_mode: CloudTelemetryWriteMode,
    pub analytics_write_mode: CloudAnalyticsWriteMode,
}

/// What [`TelemetryWriteModeService::update_settings`] committed.
///
/// Built from the row it changed and the request, not read back after the
/// commit: a read that fails then must not hide a change that was made (and
/// has to be audited).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTelemetrySettingsUpdated {
    pub project_id: i32,
    pub before: CommittedTelemetrySettings,
    pub after: CommittedTelemetrySettings,
    /// Analytics metric rows still queued for Cloud that the request's
    /// fidelity downgrade discarded (dead-lettered, never sent), with the
    /// operator's confirmation: with export off or the instance unlinked
    /// they could not drain first.
    pub discarded_queued_metrics: u64,
}

/// Why a downgrade dead-letters a project's queued analytics metric rows.
const QUEUED_METRICS_DISCARDED: &str = "captured while the project allowed queryable Cloud \
     telemetry; its fidelity was lowered while Cloud telemetry export was off or the instance \
     unlinked, so it is never sent";

/// One settings request for [`TelemetryWriteModeService::update_settings`];
/// `None` leaves that setting as it is.
#[derive(Debug, Clone, Default)]
pub struct ProjectTelemetrySettingsUpdate {
    pub fidelity: Option<CloudTelemetryFidelity>,
    pub attribute_allowlist: Option<Vec<String>>,
    pub write_mode: Option<CloudTelemetryWriteMode>,
    pub analytics_write_mode: Option<CloudAnalyticsWriteMode>,
    /// The operator confirmed that a fidelity downgrade may discard analytics
    /// metric rows that cannot be delivered first. Without it such a
    /// downgrade is refused with the count.
    pub discard_queued_metrics: bool,
}

/// The §1 gate a Cloud-primary write mode (spans or analytics) must pass at
/// `fidelity`. Nothing to check when `cloud_primary` is false: an operator
/// can always bring a project back to local storage.
fn cloud_primary_gate(
    project_id: i32,
    project_slug: &str,
    fidelity: CloudTelemetryFidelity,
    cloud_primary: bool,
    link: CloudLinkSnapshot,
) -> Result<(), TelemetryWriteModeError> {
    if !cloud_primary {
        return Ok(());
    }
    // Order matters only for which message the operator sees first, and
    // fidelity is the one they can fix without touching the instance's Cloud
    // link at all.
    if !fidelity.is_queryable() {
        return Err(TelemetryWriteModeError::FidelityTooLow {
            project_id,
            project_slug: project_slug.to_string(),
            fidelity,
        });
    }
    if !link.linked {
        return Err(TelemetryWriteModeError::NotLinked {
            project_id,
            setup_path: CLOUD_SETUP_PATH,
        });
    }
    if link.credential_rejected {
        return Err(TelemetryWriteModeError::CredentialRejected {
            project_id,
            setup_path: CLOUD_SETUP_PATH,
        });
    }
    if !link.telemetry_enabled {
        return Err(TelemetryWriteModeError::TelemetryExportDisabled {
            project_id,
            setup_path: CLOUD_SETUP_PATH,
        });
    }
    Ok(())
}

#[derive(Debug, FromQueryResult)]
struct ProjectModeRow {
    id: i32,
    slug: String,
    cloud_telemetry_fidelity: CloudTelemetryFidelity,
    cloud_telemetry_write_mode: CloudTelemetryWriteMode,
    cloud_analytics_write_mode: CloudAnalyticsWriteMode,
    cloud_telemetry_attribute_allowlist: Vec<String>,
}

#[derive(Debug, FromQueryResult)]
struct ModeCount {
    n: i64,
}

#[derive(Debug, FromQueryResult)]
struct EnvironmentProject {
    project_id: i32,
}

impl TelemetryWriteModeService {
    /// The project environment `environment_id` belongs to, or `None` when
    /// there is no such environment. An environment's spans are its
    /// project's, so this is whose ledger routes an environment-filtered
    /// read.
    pub async fn environment_project(&self, environment_id: i32) -> Result<Option<i32>, DbErr> {
        Ok(
            EnvironmentProject::find_by_statement(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT project_id FROM environments WHERE id = $1",
                [environment_id.into()],
            ))
            .one(self.db.as_ref())
            .await?
            .map(|row| row.project_id),
        )
    }

    /// Each project's Temps Cloud attribute allowlist
    /// (`projects.cloud_telemetry_attribute_allowlist`): the only attribute
    /// keys whose values may leave this instance for it. One query for all of
    /// `project_ids`; a project with no row is absent, and callers treat
    /// absence as an empty allowlist, which sends nothing.
    ///
    /// The allowlist is consent only while the project is at `queryable`
    /// fidelity (ADR-040 §1). Lowering fidelity to `metered` keeps the stored
    /// keys, so a project whose fidelity is not queryable *now* gets an empty
    /// allowlist here: a filter on a historical Cloud window must not send a
    /// new attribute or path value after the operator withdrew consent.
    pub async fn cloud_attribute_allowlists(
        &self,
        project_ids: &[i32],
    ) -> Result<std::collections::BTreeMap<i32, std::collections::BTreeSet<String>>, DbErr> {
        if project_ids.is_empty() {
            return Ok(Default::default());
        }
        #[derive(FromQueryResult)]
        struct Allowlist {
            id: i32,
            cloud_telemetry_fidelity: CloudTelemetryFidelity,
            cloud_telemetry_attribute_allowlist: Vec<String>,
        }
        Ok(projects::Entity::find()
            .select_only()
            .columns([
                projects::Column::Id,
                projects::Column::CloudTelemetryFidelity,
                projects::Column::CloudTelemetryAttributeAllowlist,
            ])
            .filter(projects::Column::Id.is_in(project_ids.to_vec()))
            .into_model::<Allowlist>()
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|row| {
                let keys = if row.cloud_telemetry_fidelity.is_queryable() {
                    row.cloud_telemetry_attribute_allowlist
                        .into_iter()
                        .collect()
                } else {
                    Default::default()
                };
                (row.id, keys)
            })
            .collect())
    }

    /// Two batched metadata reads, independent of the number of projects.
    pub async fn global_trace_scopes(
        &self,
        project_id: Option<i32>,
        hidden: &[i32],
        from: DBDateTime,
        to: DBDateTime,
    ) -> Result<
        (
            Vec<crate::storage::global_traces::TraceReadScope>,
            std::collections::BTreeMap<i32, (String, String)>,
        ),
        DbErr,
    > {
        let mut query = projects::Entity::find().filter(projects::Column::IsDeleted.eq(false));
        if let Some(id) = project_id {
            query = query.filter(projects::Column::Id.eq(id));
        }
        if !hidden.is_empty() {
            query = query.filter(projects::Column::Id.is_not_in(hidden.to_vec()));
        }
        #[derive(FromQueryResult)]
        struct Identity {
            id: i32,
            name: String,
            slug: String,
        }
        let projects = query
            .select_only()
            .columns([
                projects::Column::Id,
                projects::Column::Name,
                projects::Column::Slug,
            ])
            .into_model::<Identity>()
            .all(self.db.as_ref())
            .await?;
        let ids: Vec<i32> = projects.iter().map(|p| p.id).collect();
        if ids.is_empty() {
            return Ok((Vec::new(), Default::default()));
        }
        let intervals = write_intervals::Entity::find()
            .filter(write_intervals::Column::ProjectId.is_in(ids))
            .filter(write_intervals::Column::SignalGroup.eq(TelemetrySignalGroup::Spans))
            .filter(write_intervals::Column::EffectiveFrom.lte(to))
            .filter(
                sea_orm::Condition::any()
                    .add(write_intervals::Column::EffectiveTo.is_null())
                    .add(write_intervals::Column::EffectiveTo.gte(from)),
            )
            .all(self.db.as_ref())
            .await?;
        let mut grouped: std::collections::BTreeMap<i32, Vec<write_intervals::Model>> =
            Default::default();
        for interval in intervals {
            grouped
                .entry(interval.project_id)
                .or_default()
                .push(interval);
        }
        // Spill ranges matter only where Cloud serves some of the window.
        let with_cloud: Vec<i32> = grouped
            .iter()
            .filter(|(_, intervals)| {
                crate::services::telemetry_spill_windows::any_cloud_interval(intervals)
            })
            .map(|(project_id, _)| *project_id)
            .collect();
        let spills = crate::services::telemetry_spill_windows::spill_windows_overlapping(
            self.db.as_ref(),
            &with_cloud,
            bindable_instant(from),
            bindable_instant(to),
        )
        .await?;
        for (project_id, ranges) in &spills {
            if let Some(intervals) = grouped.get_mut(project_id) {
                *intervals = crate::services::telemetry_spill_windows::overlay_spill_windows(
                    intervals, ranges,
                );
            }
        }
        let mut scopes = Vec::new();
        let mut names = std::collections::BTreeMap::new();
        for p in projects {
            let resolution = resolve_window(
                grouped.get(&p.id).map(Vec::as_slice).unwrap_or(&[]),
                from,
                to,
            );
            scopes.push(crate::storage::global_traces::TraceReadScope {
                project_id: p.id,
                from: resolution.from,
                to: resolution.to,
                cloud: resolution.source == CloudTelemetryWriteMode::Cloud,
                window_clamped_at: resolution.window_clamped_at,
            });
            names.insert(p.id, (p.name, p.slug));
        }
        Ok((scopes, names))
    }
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self {
            db,
            policy_cache: None,
            spiller: None,
            suspension: AtomicU8::new(CloudWriteSuspension::None as u8),
            suspension_detail: Mutex::new(None),
            settings_locks: Mutex::new(HashMap::new()),
            live_link: None,
            cloud_primary_barrier: tokio::sync::RwLock::new(()),
            metric_consent_gate: MetricConsentGate::default(),
            metric_outbox: None,
        }
    }

    /// Order consent withdrawals against the metric drain sharing `gate`.
    pub fn with_metric_consent_gate(mut self, gate: MetricConsentGate) -> Self {
        self.metric_consent_gate = gate;
        self
    }

    /// The metric outbox a downgrade's discarded rows are counted out of.
    pub fn with_metric_outbox(mut self, outbox: Arc<temps_cloud_client::TelemetryOutbox>) -> Self {
        self.metric_outbox = Some(outbox);
        self
    }

    /// Whether queued metric rows can still reach Cloud: the instance is
    /// linked and exports telemetry. The live link when there is one,
    /// otherwise the caller's snapshot; with neither, assume they can.
    fn queued_metrics_can_ship(&self, link: Option<CloudLinkSnapshot>) -> bool {
        let snapshot = match self.live_link.as_ref() {
            Some(live) => Some(live.snapshot()),
            None => link,
        };
        snapshot.is_none_or(|link| link.linked && link.telemetry_enabled)
    }

    /// Re-read the metric outbox's byte count after rows left it outside
    /// its own settle path.
    async fn resync_metric_outbox(&self, project_id: i32) {
        if let Some(outbox) = self.metric_outbox.as_ref() {
            if let Err(error) = outbox.resync().await {
                tracing::warn!(
                    project_id,
                    %error,
                    "Could not re-read the Temps Cloud metric outbox size after discarding a \
                     project's queued rows; it corrects itself at the next resync"
                );
            }
        }
    }

    /// Wait (bounded) for metric offers in flight for `project_id`, then hold
    /// later ones off until the returned hold is dropped.
    async fn withdraw_consent(
        &self,
        project_id: i32,
    ) -> Result<crate::storage::ConsentWithdrawal, TelemetryWriteModeError> {
        tokio::time::timeout(
            crate::storage::cloud_metrics::CONSENT_WITHDRAWAL_WAIT,
            self.metric_consent_gate.withdrawing(project_id),
        )
        .await
        .map_err(
            |_elapsed| TelemetryWriteModeError::ConsentWithdrawalTimedOut {
                project_id,
                after_secs: crate::storage::cloud_metrics::CONSENT_WITHDRAWAL_WAIT.as_secs(),
            },
        )
    }

    /// Re-check every switch to Cloud-primary against `link` as it is when
    /// the row is written, not only against the caller's earlier snapshot.
    pub fn with_live_link(mut self, link: Arc<dyn LiveCloudLink>) -> Self {
        self.live_link = Some(link);
        self
    }

    /// Wait for, and hold, the right to change `project_id`'s telemetry
    /// settings.
    async fn lock_settings(&self, project_id: i32) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self
            .settings_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(project_id)
            .or_default()
            .clone();
        lock.lock_owned().await
    }

    pub fn with_policy_cache(mut self, cache: Arc<CloudPolicyCache>) -> Self {
        self.policy_cache = Some(cache);
        self
    }

    pub fn with_spiller(mut self, spiller: Arc<dyn TelemetrySpiller>) -> Self {
        self.spiller = Some(spiller);
        self
    }

    // ── Suspension (ADR-041 §7b) ─────────────────────────────────────────

    /// Current suspension state. One relaxed atomic load; safe on the ingest
    /// path.
    pub fn suspension(&self) -> CloudWriteSuspension {
        CloudWriteSuspension::from_u8(self.suspension.load(Ordering::Relaxed))
    }

    /// Human-readable detail for the current suspension, for the status
    /// surfaces only.
    pub fn suspension_detail(&self) -> Option<String> {
        self.suspension_detail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Suspend Cloud-primary writes and move every affected project's ledger to
    /// a `local` interval.
    ///
    /// The declared `write_mode` on the project row is deliberately left alone:
    /// the operator's intent has not changed, only Cloud's willingness to
    /// accept. [`Self::resume_cloud_writes`] reverses this without them having
    /// to remember anything.
    ///
    /// Returns the projects whose ledger moved.
    pub async fn suspend_cloud_writes(
        &self,
        suspension: CloudWriteSuspension,
        detail: impl Into<String>,
    ) -> Result<Vec<i32>, TelemetryWriteModeError> {
        let detail = detail.into();
        let already = self.suspension();
        self.suspension.store(suspension as u8, Ordering::Relaxed);
        *self
            .suspension_detail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(detail);

        if already == suspension {
            // Already suspended for this reason; the ledger is already correct
            // and re-running the transaction each cycle would be pure churn.
            return Ok(Vec::new());
        }

        let reason = suspension.interval_reason();
        let moved = self
            .move_declared_cloud_projects_to(CloudTelemetryWriteMode::Local, reason)
            .await?;
        if !moved.is_empty() {
            tracing::warn!(
                projects = ?moved,
                reason = %reason,
                "Cloud-primary telemetry writes suspended; these projects are storing spans on \
                 this instance until Temps Cloud accepts again"
            );
        }
        Ok(moved)
    }

    /// Clear a suspension and reopen `cloud` intervals for projects whose
    /// declared mode is still `cloud`.
    pub async fn resume_cloud_writes(&self) -> Result<Vec<i32>, TelemetryWriteModeError> {
        if !self.suspension().is_suspended() {
            return Ok(Vec::new());
        }
        self.suspension
            .store(CloudWriteSuspension::None as u8, Ordering::Relaxed);
        *self
            .suspension_detail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;

        let moved = self
            .move_declared_cloud_projects_to(
                CloudTelemetryWriteMode::Cloud,
                TelemetryWriteIntervalReason::CloudRecovered,
            )
            .await?;
        if !moved.is_empty() {
            tracing::info!(
                projects = ?moved,
                "Temps Cloud is accepting telemetry again; these projects are Cloud-primary once \
                 more"
            );
        }
        Ok(moved)
    }

    // ── The gate (ADR-041 §1) ────────────────────────────────────────────

    /// Read a project's Cloud telemetry settings, including where its spans are
    /// actually going right now.
    pub async fn settings(
        &self,
        project_id: i32,
    ) -> Result<ProjectTelemetryWriteSettings, TelemetryWriteModeError> {
        let row = self.project_row(project_id).await?;
        let open = self.open_interval(project_id).await?;

        let (effective_mode, effective_reason) = match open {
            Some(interval) if interval.mode != row.cloud_telemetry_write_mode => {
                (interval.mode, Some(interval.reason))
            }
            Some(interval) => (interval.mode, None),
            // No ledger row yet means the project has never left the default,
            // which *is* `local`. Reporting anything else would claim a cutover
            // that never happened.
            None => (row.cloud_telemetry_write_mode, None),
        };

        Ok(ProjectTelemetryWriteSettings {
            project_id,
            project_slug: row.slug,
            fidelity: row.cloud_telemetry_fidelity,
            write_mode: row.cloud_telemetry_write_mode,
            attribute_allowlist: row.cloud_telemetry_attribute_allowlist,
            effective_mode,
            effective_reason,
            analytics_write_mode: row.cloud_analytics_write_mode,
        })
    }

    /// Apply one settings request (fidelity, allowlist, span and analytics
    /// write modes) so that a refusal leaves nothing written.
    ///
    /// Every gate a later step would apply is checked first, against the
    /// fidelity the request leaves the project at, including the live link a
    /// switch to Cloud-primary needs (checked while the write-mode barrier is
    /// held, so a disconnect cannot start reverting in between). The writes
    /// then commit in one transaction. Before, the fidelity and allowlist were
    /// committed first, and a live link found disconnecting by the write-mode
    /// step refused the request with them already changed.
    pub async fn update_settings(
        &self,
        project_id: i32,
        update: ProjectTelemetrySettingsUpdate,
        link: CloudLinkSnapshot,
    ) -> Result<ProjectTelemetrySettingsUpdated, TelemetryWriteModeError> {
        // Held from the gates to the last write: another request for this
        // project cannot change what the gates checked in between.
        let _settings = self.lock_settings(project_id).await;
        let row = self.project_row(project_id).await?;
        let fidelity_after = update.fidelity.unwrap_or(row.cloud_telemetry_fidelity);
        if let Some(write_mode) = update.write_mode {
            cloud_primary_gate(
                project_id,
                &row.slug,
                fidelity_after,
                write_mode.is_cloud_primary(),
                link,
            )?;
        }
        if let Some(analytics_write_mode) = update.analytics_write_mode {
            cloud_primary_gate(
                project_id,
                &row.slug,
                fidelity_after,
                analytics_write_mode.is_cloud_primary(),
                link,
            )?;
        }

        // The fidelity step's own refusals, before anything is written.
        // Raising fidelity is what makes a Cloud-primary write mode reachable
        // in the same request; lowering it while the mode is already `cloud`
        // is refused. Analytics is judged by the mode this request leaves:
        // moving it back to `local` in the same request is what makes the
        // downgrade valid, and the writes below are ordered so it lands first.
        let fidelity_change = update.fidelity.is_some() || update.attribute_allowlist.is_some();
        let analytics_after = update
            .analytics_write_mode
            .unwrap_or(row.cloud_analytics_write_mode);
        if fidelity_change {
            self.check_fidelity_change(&row, fidelity_after, analytics_after)
                .await?;
        }

        // A request that withdraws consent (lowers fidelity, or moves
        // analytics off Cloud) waits for any metric offer in flight for this
        // project under the consent it replaces, and holds later ones off
        // until it commits: they then read the new consent. Only this
        // project's shard is held, and only from the queue count to the
        // commit; the span spill above and the reads after run outside it.
        let withdraws_consent = (row.cloud_telemetry_fidelity.is_queryable()
            && !fidelity_after.is_queryable())
            || (row.cloud_analytics_write_mode.is_cloud_primary()
                && update
                    .analytics_write_mode
                    .is_some_and(|mode| !mode.is_cloud_primary()));
        let metric_offers = if withdraws_consent {
            Some(self.withdraw_consent(project_id).await?)
        } else {
            None
        };
        let downgrading =
            row.cloud_telemetry_fidelity.is_queryable() && !fidelity_after.is_queryable();
        let queued_metrics_to_discard = if fidelity_change && downgrading {
            self.queued_metrics_to_discard(
                project_id,
                fidelity_after,
                Some(link),
                update.discard_queued_metrics,
            )
            .await?
        } else {
            0
        };

        // Held from the live-link check to the commit; see
        // `set_write_mode_locked`. Either mode going to Cloud needs it: a
        // disconnect's revert switches analytics back too.
        let to_cloud = update
            .write_mode
            .is_some_and(|mode| mode.is_cloud_primary())
            || update
                .analytics_write_mode
                .is_some_and(|mode| mode.is_cloud_primary());
        let barrier = if to_cloud {
            let guard = self.cloud_primary_barrier.read().await;
            self.check_live_link(
                project_id,
                &row.slug,
                fidelity_after,
                CredentialPin::Current,
            )?;
            Some(guard)
        } else {
            None
        };

        let span_mode_change = update
            .write_mode
            .filter(|mode| *mode != row.cloud_telemetry_write_mode);
        let analytics_mode_change = update
            .analytics_write_mode
            .filter(|mode| *mode != row.cloud_analytics_write_mode);
        let mut discarded_queued_metrics = 0;
        if fidelity_change || span_mode_change.is_some() || analytics_mode_change.is_some() {
            discarded_queued_metrics = self
                .write_settings(
                    project_id,
                    SettingsWrite {
                        fidelity: fidelity_change.then_some(fidelity_after),
                        span_mode: span_mode_change,
                        analytics_mode: analytics_mode_change,
                        attribute_allowlist: update.attribute_allowlist,
                        discard_queued_metrics: queued_metrics_to_discard > 0,
                        bound_lock_waits: metric_offers.is_some(),
                    },
                )
                .await
                .map_err(|error| error.lock_wait_named(project_id))?;
            self.invalidate(project_id);
        }
        drop(barrier);
        drop(metric_offers);
        if discarded_queued_metrics > 0 {
            self.resync_metric_outbox(project_id).await;
        }

        // As in `set_write_mode_locked`: leaving Cloud-primary reaches what is
        // already queued, after the flip so the drain terminates.
        if span_mode_change.is_some_and(|mode| !mode.is_cloud_primary()) {
            self.spill_project(project_id).await;
        }
        Ok(ProjectTelemetrySettingsUpdated {
            project_id,
            before: CommittedTelemetrySettings {
                fidelity: row.cloud_telemetry_fidelity,
                write_mode: row.cloud_telemetry_write_mode,
                analytics_write_mode: row.cloud_analytics_write_mode,
            },
            after: CommittedTelemetrySettings {
                fidelity: fidelity_after,
                write_mode: update.write_mode.unwrap_or(row.cloud_telemetry_write_mode),
                analytics_write_mode: analytics_after,
            },
            discarded_queued_metrics,
        })
    }

    /// Set a project's write mode, enforcing the §1 gate.
    ///
    /// Setting `local` is always allowed — an operator must always be able to
    /// bring a project's spans back to storage they control, whatever state
    /// Cloud is in — and it drains that project's durable outbox back to the
    /// local span store on the way (see [`Self::spill_project`]).
    pub async fn set_write_mode(
        &self,
        project_id: i32,
        requested: CloudTelemetryWriteMode,
        link: CloudLinkSnapshot,
    ) -> Result<ProjectTelemetryWriteSettings, TelemetryWriteModeError> {
        let _settings = self.lock_settings(project_id).await;
        self.set_write_mode_locked(project_id, requested, link, CredentialPin::Current)
            .await
    }

    /// [`Self::set_write_mode`] for work approved for one Temps Cloud
    /// credential (a bulk activation job): switching to Cloud-primary is
    /// refused with [`TelemetryWriteModeError::CredentialChanged`] unless the
    /// live link still holds the credential issued at
    /// `approved_credential_issued_at`, checked while the write-mode barrier
    /// is held.
    pub async fn set_write_mode_for_credential(
        &self,
        project_id: i32,
        requested: CloudTelemetryWriteMode,
        link: CloudLinkSnapshot,
        approved_credential_issued_at: Option<DBDateTime>,
    ) -> Result<ProjectTelemetryWriteSettings, TelemetryWriteModeError> {
        let _settings = self.lock_settings(project_id).await;
        self.set_write_mode_locked(
            project_id,
            requested,
            link,
            CredentialPin::IssuedAt(approved_credential_issued_at),
        )
        .await
    }

    /// Refuse a switch to Cloud-primary the live link can no longer take.
    ///
    /// Called with the write-mode barrier held, so a disconnect cannot start
    /// reverting projects between this check and the write that follows.
    fn check_live_link(
        &self,
        project_id: i32,
        project_slug: &str,
        fidelity: CloudTelemetryFidelity,
        pin: CredentialPin,
    ) -> Result<(), TelemetryWriteModeError> {
        let Some(live) = self.live_link.as_ref() else {
            return Ok(());
        };
        cloud_primary_gate(project_id, project_slug, fidelity, true, live.snapshot())?;
        // Read under the barrier the fallback's revert takes exclusively: a
        // switch let through here commits before that revert starts, and a
        // revert still owed for an earlier switch-off would otherwise undo a
        // choice made after export was switched back on.
        if live.telemetry_fallback_pending() {
            return Err(TelemetryWriteModeError::LocalFallbackPending {
                project_id,
                setup_path: CLOUD_SETUP_PATH,
            });
        }
        if let CredentialPin::IssuedAt(approved) = pin {
            if live.credential_issued_at() != approved {
                return Err(TelemetryWriteModeError::CredentialChanged {
                    project_id,
                    setup_path: CLOUD_SETUP_PATH,
                });
            }
        }
        Ok(())
    }

    /// [`Self::set_write_mode`] for a caller already holding the project's settings
    /// lock.
    async fn set_write_mode_locked(
        &self,
        project_id: i32,
        requested: CloudTelemetryWriteMode,
        link: CloudLinkSnapshot,
        pin: CredentialPin,
    ) -> Result<ProjectTelemetryWriteSettings, TelemetryWriteModeError> {
        let row = self.project_row(project_id).await?;

        cloud_primary_gate(
            project_id,
            &row.slug,
            row.cloud_telemetry_fidelity,
            requested.is_cloud_primary(),
            link,
        )?;

        // Held across the re-check and the write of a switch to Cloud-primary;
        // a disconnect's revert waits for it, and any switch after the revert
        // started sees the link as unlinked. Work approved for one credential
        // also holds the credential itself, so a renewal for the same
        // organization cannot land between the check and the commit either.
        let _barrier = if requested.is_cloud_primary() {
            let guard = self.cloud_primary_barrier.read().await;
            let credential = match (pin, self.live_link.as_ref()) {
                (CredentialPin::IssuedAt(_), Some(live)) => Some(live.hold_credential().await),
                _ => None,
            };
            self.check_live_link(project_id, &row.slug, row.cloud_telemetry_fidelity, pin)?;
            Some((guard, credential))
        } else {
            None
        };

        if row.cloud_telemetry_write_mode != requested {
            self.persist_mode_and_interval(
                project_id,
                requested,
                TelemetryWriteIntervalReason::Operator,
            )
            .await?;
            self.invalidate(project_id);

            // Leaving Cloud-primary has to reach what is already queued, not
            // only what has not been captured yet. The rows in
            // `cloud_telemetry_outbox` (entity_type = 'span') are serialized
            // `Queryable` projections of real spans; without this they keep
            // shipping to Cloud after the operator has moved the project back to
            // local storage, and — because the fidelity gate only blocks a
            // downgrade while the mode is still `cloud` — a two-step withdrawal
            // (`write_mode = local`, then `fidelity = metered`) would export up
            // to a full queue of real span data *after* consent was withdrawn.
            //
            // Deliberately after the flip, not before: once the mode is `local`
            // the ingest path stops enqueueing for this project, so the drain
            // below terminates instead of racing new arrivals.
            if !requested.is_cloud_primary() {
                self.spill_project(project_id).await;
            }
        }

        self.settings(project_id).await
    }

    /// Set a project's analytics write mode (ADR-043 §1), enforcing the same
    /// gate as `set_write_mode`.
    ///
    /// Setting `local` is always allowed — an operator must always be able to
    /// bring a project's analytics back to storage they control.
    pub async fn set_analytics_write_mode(
        &self,
        project_id: i32,
        requested: CloudAnalyticsWriteMode,
        link: CloudLinkSnapshot,
    ) -> Result<CloudAnalyticsWriteMode, TelemetryWriteModeError> {
        let _settings = self.lock_settings(project_id).await;
        self.set_analytics_write_mode_locked(project_id, requested, link)
            .await
    }

    /// [`Self::set_analytics_write_mode`] for a caller already holding the project's settings
    /// lock.
    async fn set_analytics_write_mode_locked(
        &self,
        project_id: i32,
        requested: CloudAnalyticsWriteMode,
        link: CloudLinkSnapshot,
    ) -> Result<CloudAnalyticsWriteMode, TelemetryWriteModeError> {
        let row = self.project_row(project_id).await?;

        cloud_primary_gate(
            project_id,
            &row.slug,
            row.cloud_telemetry_fidelity,
            requested.is_cloud_primary(),
            link,
        )?;

        // The same barrier and live-link check as a span switch: a
        // disconnect's revert switches analytics back too, and an owed
        // switch-off fallback would undo this.
        let _barrier = if requested.is_cloud_primary() {
            let guard = self.cloud_primary_barrier.read().await;
            self.check_live_link(
                project_id,
                &row.slug,
                row.cloud_telemetry_fidelity,
                CredentialPin::Current,
            )?;
            Some(guard)
        } else {
            None
        };

        if row.cloud_analytics_write_mode != requested {
            self.persist_analytics_mode_and_interval(
                project_id,
                requested,
                TelemetryWriteIntervalReason::Operator,
            )
            .await?;
            self.invalidate(project_id);
        }

        Ok(requested)
    }

    /// Write this project's queued Cloud-bound spans back to local storage.
    ///
    /// Best effort by construction, and that is the right trade here: the
    /// alternative to a partial spill is refusing to let an operator move a
    /// project back to storage they control, which would trap the project as
    /// Cloud-primary and keep *new* spans leaving too. Anything the spill does
    /// not reach stays queued — never dropped — and
    /// [`Self::set_fidelity`]'s guard is what stops that residue turning into an
    /// egress after consent is withdrawn.
    async fn spill_project(&self, project_id: i32) {
        let Some(spiller) = self.spiller.as_ref() else {
            return;
        };
        let spilled = spiller.spill_projects(&[project_id]).await;
        if spilled > 0 {
            tracing::info!(
                project_id,
                spilled,
                "Wrote this project's queued Temps Cloud spans back to local storage after it \
                 stopped being Cloud-primary"
            );
        }
    }

    /// How many of this project's spans are still queued for Cloud.
    ///
    /// Read straight from the outbox table rather than from a `SpanOutbox`
    /// handle: the rows outlive the link that created them, so the answer has to
    /// be available on an instance that has since disconnected.
    pub async fn queued_span_count(&self, project_id: i32) -> Result<i64, TelemetryWriteModeError> {
        let row = ModeCount::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT COUNT(*)::bigint AS n FROM cloud_telemetry_outbox \
             WHERE entity_type = 'span' AND project_id = $1 AND state = 'pending'",
            vec![project_id.into()],
        ))
        .one(self.db.as_ref())
        .await
        .map_err(|source| TelemetryWriteModeError::Read { project_id, source })?;
        Ok(row.map_or(0, |row| row.n.max(0)))
    }

    /// Analytics metric rows still queued for delivery to Temps Cloud for
    /// `project_id`. They were captured while its analytics were Cloud-primary,
    /// at the fidelity of that moment, and nothing re-checks it before they
    /// ship.
    pub async fn queued_metric_count(
        &self,
        project_id: i32,
    ) -> Result<i64, TelemetryWriteModeError> {
        let row = ModeCount::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT COUNT(*)::bigint AS n FROM cloud_telemetry_outbox \
             WHERE entity_type = 'metric' AND project_id = $1 AND state = 'pending'",
            vec![project_id.into()],
        ))
        .one(self.db.as_ref())
        .await
        .map_err(|source| TelemetryWriteModeError::Read { project_id, source })?;
        Ok(row.map_or(0, |row| row.n.max(0)))
    }

    /// Set a project's fidelity, refusing a downgrade that would strand a
    /// Cloud-primary project or leak spans already captured under the higher
    /// tier.
    ///
    /// The error names the write mode as the thing to change first, rather than
    /// reporting a generic conflict: an operator who reads "cannot lower
    /// fidelity" without being told why will try again.
    ///
    /// # A downgrade is a consent withdrawal, and the queue is durable
    ///
    /// Blocking the downgrade only while `write_mode = cloud` closes the
    /// simultaneous case and not the sequential one. `write_mode = local`
    /// followed by `fidelity = metered` is two individually-allowed requests
    /// that together withdraw consent while up to a full byte cap of
    /// already-serialized `Queryable` spans sit in `cloud_span_outbox` waiting
    /// to ship — and the worker never re-checks either setting before shipping
    /// them.
    ///
    /// So a downgrade first drains that project's queue into local storage, and
    /// then refuses if anything is still there. Refusing is the correct
    /// direction for this one specifically (unlike returning to `write_mode =
    /// local`, which must always be allowed): the project keeps the *higher*
    /// consent tier it already had until the data captured under it has stopped
    /// being in flight, which is a delay rather than a loss, and the message
    /// names the queue depth and where to watch it drain.
    pub async fn set_fidelity(
        &self,
        project_id: i32,
        requested: CloudTelemetryFidelity,
        attribute_allowlist: Option<Vec<String>>,
    ) -> Result<ProjectTelemetryWriteSettings, TelemetryWriteModeError> {
        let _settings = self.lock_settings(project_id).await;
        self.set_fidelity_locked(project_id, requested, attribute_allowlist)
            .await
    }

    /// [`Self::set_fidelity`] for a caller already holding the project's settings
    /// lock.
    /// Write one settings change in a single transaction and return how many
    /// queued analytics rows it discarded.
    ///
    /// Every statement must leave a row the CHECK constraints accept (a
    /// `cloud` mode needs `queryable` fidelity): a raised fidelity is written
    /// before a mode goes to Cloud, a lowered one after the modes have left
    /// it. A write that holds the metric consent gate bounds its lock waits,
    /// see [`CONSENT_WITHDRAWAL_LOCK_TIMEOUT`].
    async fn write_settings(
        &self,
        project_id: i32,
        change: SettingsWrite,
    ) -> Result<u64, TelemetryWriteModeError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(|source| TelemetryWriteModeError::Write { project_id, source })?;
        if change.bound_lock_waits {
            bound_lock_waits(&txn, project_id).await?;
        }
        let mut allowlist = change.attribute_allowlist;
        let raised = change.fidelity.filter(|fidelity| fidelity.is_queryable());
        let lowered = change.fidelity.filter(|fidelity| !fidelity.is_queryable());
        if let Some(fidelity) = raised {
            write_fidelity(&txn, project_id, fidelity, allowlist.take()).await?;
        }
        if let Some(mode) = change.span_mode {
            write_mode_and_interval(
                &txn,
                project_id,
                mode,
                TelemetryWriteIntervalReason::Operator,
            )
            .await?;
        }
        if let Some(mode) = change.analytics_mode {
            write_analytics_mode_and_interval(
                &txn,
                project_id,
                mode,
                TelemetryWriteIntervalReason::Operator,
            )
            .await?;
        }
        if let Some(fidelity) = lowered {
            write_fidelity(&txn, project_id, fidelity, allowlist).await?;
        }
        let discarded = if change.discard_queued_metrics {
            discard_queued_metrics(&txn, project_id).await?
        } else {
            0
        };
        txn.commit()
            .await
            .map_err(|source| TelemetryWriteModeError::Write { project_id, source })?;
        Ok(discarded)
    }

    async fn set_fidelity_locked(
        &self,
        project_id: i32,
        requested: CloudTelemetryFidelity,
        attribute_allowlist: Option<Vec<String>>,
    ) -> Result<ProjectTelemetryWriteSettings, TelemetryWriteModeError> {
        let row = self.project_row(project_id).await?;
        self.check_fidelity_change(&row, requested, row.cloud_analytics_write_mode)
            .await?;
        // See `update_settings`: a downgrade holds this project's metric
        // offers off from its queue count to its commit. This path never
        // discards queued analytics; a downgrade that would have to is
        // refused with the count.
        let downgrading = row.cloud_telemetry_fidelity.is_queryable() && !requested.is_queryable();
        let metric_offers = if downgrading {
            let hold = self.withdraw_consent(project_id).await?;
            self.queued_metrics_to_discard(project_id, requested, None, false)
                .await?;
            Some(hold)
        } else {
            None
        };

        let mut active: projects::ActiveModel = projects::ActiveModel {
            id: Set(project_id),
            ..Default::default()
        };
        active.cloud_telemetry_fidelity = Set(requested);
        if let Some(allowlist) = attribute_allowlist {
            active.cloud_telemetry_attribute_allowlist = Set(allowlist);
        }
        let written = async {
            let txn = self
                .db
                .begin()
                .await
                .map_err(|source| TelemetryWriteModeError::Write { project_id, source })?;
            if metric_offers.is_some() {
                bound_lock_waits(&txn, project_id).await?;
            }
            active
                .update(&txn)
                .await
                .map_err(|source| TelemetryWriteModeError::Write { project_id, source })?;
            txn.commit()
                .await
                .map_err(|source| TelemetryWriteModeError::Write { project_id, source })
        };
        written
            .await
            .map_err(|error| error.lock_wait_named(project_id))?;
        drop(metric_offers);

        self.invalidate(project_id);
        self.settings(project_id).await
    }

    /// Refuse a fidelity change the project cannot take, before it is
    /// written: a downgrade while Cloud-primary, or a downgrade with spans
    /// still queued for Cloud that could not be written back locally first.
    ///
    /// `analytics_after` is the analytics write mode the request leaves the
    /// project at. The span write mode is the stored one on purpose: spans
    /// still queued for Cloud are drained before a downgrade, which needs the
    /// project to have left Cloud-primary first.
    ///
    /// Runs before the consent gate is taken: the span spill can take a while
    /// and does not need it. Queued analytics are checked under the gate, by
    /// [`Self::queued_metrics_to_discard`].
    async fn check_fidelity_change(
        &self,
        row: &ProjectModeRow,
        requested: CloudTelemetryFidelity,
        analytics_after: CloudAnalyticsWriteMode,
    ) -> Result<(), TelemetryWriteModeError> {
        let project_id = row.id;
        let downgrading = !requested.is_queryable() && row.cloud_telemetry_fidelity.is_queryable();

        if !requested.is_queryable() && row.cloud_telemetry_write_mode.is_cloud_primary() {
            return Err(
                TelemetryWriteModeError::FidelityDowngradeBlockedByWriteMode {
                    project_id,
                    project_slug: row.slug.clone(),
                    requested,
                },
            );
        }

        if !requested.is_queryable() && analytics_after.is_cloud_primary() {
            return Err(
                TelemetryWriteModeError::FidelityDowngradeBlockedByAnalyticsWriteMode {
                    project_id,
                    project_slug: row.slug.clone(),
                    requested,
                },
            );
        }

        if downgrading {
            self.spill_project(project_id).await;
            let queued_spans = self.queued_span_count(project_id).await?;
            if queued_spans > 0 {
                return Err(
                    TelemetryWriteModeError::FidelityDowngradeBlockedByQueuedSpans {
                        project_id,
                        requested,
                        queued_spans,
                        spill_blocked_reason: if self.spiller.is_some() {
                            "the local span store did not accept them"
                        } else {
                            "it has no local span store wired for Temps Cloud fallback"
                        },
                    },
                );
            }
        }
        Ok(())
    }

    /// How many analytics metric rows a downgrade must discard in its
    /// transaction, read while it holds the project's consent gate.
    ///
    /// Analytics have no local write-back for their queue: a downgrade in
    /// the same request that moves them back to local storage would still
    /// let the rows captured under the higher tier ship. While they can ship,
    /// the downgrade waits for them. With export off or the instance unlinked
    /// they never drain: the downgrade discards them, but only when the
    /// operator confirmed it (`discard`), because discarded rows are never
    /// delivered.
    async fn queued_metrics_to_discard(
        &self,
        project_id: i32,
        requested: CloudTelemetryFidelity,
        link: Option<CloudLinkSnapshot>,
        discard: bool,
    ) -> Result<i64, TelemetryWriteModeError> {
        let queued_metrics = self.queued_metric_count(project_id).await?;
        if queued_metrics == 0 {
            return Ok(0);
        }
        if self.queued_metrics_can_ship(link) {
            return Err(
                TelemetryWriteModeError::FidelityDowngradeBlockedByQueuedMetrics {
                    project_id,
                    requested,
                    queued_metrics,
                },
            );
        }
        if !discard {
            return Err(
                TelemetryWriteModeError::FidelityDowngradeNeedsQueuedMetricsDiscard {
                    project_id,
                    requested,
                    queued_metrics,
                },
            );
        }
        Ok(queued_metrics)
    }

    // ── Disconnect and fallback (ADR-041 §7c) ────────────────────────────

    /// Hand every Cloud-primary project back to local span storage, in one
    /// transaction, and change their declared intent too.
    ///
    /// Called when the link goes away — `DELETE /cloud`, or the Cloud telemetry
    /// switch being turned off. Unlike a quota fallback this *does* rewrite
    /// `projects.cloud_telemetry_write_mode`, because the gate would refuse
    /// `cloud` anyway once there is no link, and leaving the column claiming
    /// `cloud` would show the operator a setting that does nothing.
    ///
    /// There is never a state in which the instance is storing spans nowhere:
    /// the column and the ledger move together, and the ingest path's own
    /// link check (which does not read either) has already resumed local
    /// writes by the time this commits.
    pub async fn revert_all_to_local(
        &self,
        reason: TelemetryWriteIntervalReason,
    ) -> Result<Vec<i32>, TelemetryWriteModeError> {
        // Exclusive: waits for every switch to Cloud-primary already past its
        // live-link check to commit, so the read below sees it, and any later
        // switch re-checks a link that is already disconnecting.
        let _barrier = self.cloud_primary_barrier.write().await;
        let txn = self
            .db
            .begin()
            .await
            .map_err(|source| TelemetryWriteModeError::Ledger { source })?;

        let cloud_projects = ProjectModeRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT id, slug, cloud_telemetry_fidelity, cloud_telemetry_write_mode, \
                    cloud_analytics_write_mode, cloud_telemetry_attribute_allowlist \
             FROM projects \
             WHERE cloud_telemetry_write_mode = 'cloud' OR cloud_analytics_write_mode = 'cloud' \
             FOR UPDATE",
            vec![],
        ))
        .all(&txn)
        .await
        .map_err(|source| TelemetryWriteModeError::Ledger { source })?;

        if cloud_projects.is_empty() {
            txn.commit()
                .await
                .map_err(|source| TelemetryWriteModeError::Ledger { source })?;
            return Ok(Vec::new());
        }

        let ids: Vec<i32> = cloud_projects.iter().map(|row| row.id).collect();
        let span_ids: Vec<i32> = cloud_projects
            .iter()
            .filter(|row| row.cloud_telemetry_write_mode.is_cloud_primary())
            .map(|row| row.id)
            .collect();
        // Analytics too: metrics written Cloud-primary after the link is gone
        // would queue for whichever link comes next.
        let analytics_ids: Vec<i32> = cloud_projects
            .iter()
            .filter(|row| row.cloud_analytics_write_mode.is_cloud_primary())
            .map(|row| row.id)
            .collect();

        if !span_ids.is_empty() {
            txn.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE projects SET cloud_telemetry_write_mode = 'local' WHERE id = ANY($1)",
                vec![span_ids.clone().into()],
            ))
            .await
            .map_err(|source| TelemetryWriteModeError::Ledger { source })?;
            close_and_open_intervals(&txn, &span_ids, CloudTelemetryWriteMode::Local, reason)
                .await?;
        }
        if !analytics_ids.is_empty() {
            txn.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE projects SET cloud_analytics_write_mode = 'local' WHERE id = ANY($1)",
                vec![analytics_ids.clone().into()],
            ))
            .await
            .map_err(|source| TelemetryWriteModeError::Ledger { source })?;
            close_and_open_analytics_intervals(
                &txn,
                &analytics_ids,
                CloudTelemetryWriteMode::Local,
                reason,
            )
            .await?;
        }

        txn.commit()
            .await
            .map_err(|source| TelemetryWriteModeError::Ledger { source })?;

        for id in &ids {
            self.invalidate(*id);
        }
        tracing::info!(
            projects = ?ids,
            reason = %reason,
            "Cloud-primary projects reverted to local span storage"
        );
        Ok(ids)
    }

    /// Move the *ledger* for every project whose declared mode is `cloud`,
    /// without touching their declared intent.
    ///
    /// This is the quota/credential fallback, and its inverse on recovery.
    async fn move_declared_cloud_projects_to(
        &self,
        mode: CloudTelemetryWriteMode,
        reason: TelemetryWriteIntervalReason,
    ) -> Result<Vec<i32>, TelemetryWriteModeError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(|source| TelemetryWriteModeError::Ledger { source })?;

        let rows = ProjectModeRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT id, slug, cloud_telemetry_fidelity, cloud_telemetry_write_mode, \
                    cloud_analytics_write_mode, cloud_telemetry_attribute_allowlist \
             FROM projects WHERE cloud_telemetry_write_mode = 'cloud' FOR UPDATE",
            vec![],
        ))
        .all(&txn)
        .await
        .map_err(|source| TelemetryWriteModeError::Ledger { source })?;

        let ids: Vec<i32> = rows.iter().map(|row| row.id).collect();
        if ids.is_empty() {
            txn.commit()
                .await
                .map_err(|source| TelemetryWriteModeError::Ledger { source })?;
            return Ok(Vec::new());
        }

        close_and_open_intervals(&txn, &ids, mode, reason).await?;
        txn.commit()
            .await
            .map_err(|source| TelemetryWriteModeError::Ledger { source })?;
        Ok(ids)
    }

    /// Project ids whose *declared* mode is `cloud`.
    /// Every live project still writing its spans to this instance, ascending.
    ///
    /// The candidate set for a bulk Cloud activation (ADR-042 §4). Projects
    /// already Cloud-primary are deliberately absent: there is nothing to
    /// switch, and including them would quote the operator for history that
    /// is already on the other side. Soft-deleted projects are excluded for the
    /// same reason every other lookup in this service excludes them — a
    /// deleted project is gone to the operator, and shipping its history would
    /// spend money on data nobody asked to keep.
    pub async fn local_mode_project_ids(&self) -> Result<Vec<i32>, TelemetryWriteModeError> {
        #[derive(FromQueryResult)]
        struct Id {
            id: i32,
        }
        let rows = Id::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT id FROM projects \
             WHERE cloud_telemetry_write_mode = 'local' AND deleted_at IS NULL \
             ORDER BY id",
            vec![],
        ))
        .all(self.db.as_ref())
        .await
        .map_err(|source| TelemetryWriteModeError::Ledger { source })?;
        Ok(rows.into_iter().map(|row| row.id).collect())
    }

    pub async fn cloud_primary_project_ids(&self) -> Result<Vec<i32>, TelemetryWriteModeError> {
        #[derive(FromQueryResult)]
        struct Id {
            id: i32,
        }
        let rows = Id::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT id FROM projects \
             WHERE cloud_telemetry_write_mode = 'cloud' AND deleted_at IS NULL \
             ORDER BY id",
            vec![],
        ))
        .all(self.db.as_ref())
        .await
        .map_err(|source| TelemetryWriteModeError::Ledger { source })?;
        Ok(rows.into_iter().map(|row| row.id).collect())
    }

    // ── The ledger (ADR-041 §8) ──────────────────────────────────────────

    /// The open interval for a project, if any.
    pub async fn open_interval(
        &self,
        project_id: i32,
    ) -> Result<Option<write_intervals::Model>, TelemetryWriteModeError> {
        write_intervals::Entity::find()
            .filter(write_intervals::Column::ProjectId.eq(project_id))
            .filter(write_intervals::Column::EffectiveTo.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(|source| TelemetryWriteModeError::Read { project_id, source })
    }

    /// Every interval for a project, newest first, bounded.
    ///
    /// For display only. Never use this to answer a routing question — see
    /// [`Self::intervals_covering`] for why a `LIMIT` is the wrong bound there.
    pub async fn intervals(
        &self,
        project_id: i32,
        limit: u64,
    ) -> Result<Vec<write_intervals::Model>, TelemetryWriteModeError> {
        write_intervals::Entity::find()
            .filter(write_intervals::Column::ProjectId.eq(project_id))
            .order_by_desc(write_intervals::Column::EffectiveFrom)
            .limit(limit)
            .all(self.db.as_ref())
            .await
            .map_err(|source| TelemetryWriteModeError::Read { project_id, source })
    }

    /// Every interval that overlaps `from..to`, as a real range query.
    ///
    /// # Why this is not `intervals(project_id, N)`
    ///
    /// Routing has to see *all* the intervals a window touches, and a
    /// `LIMIT`-bounded newest-first fetch does not guarantee that. Intervals are
    /// not only opened by an operator: a quota suspension closes the `cloud`
    /// interval and opens a `local` one automatically, and the recovery closes
    /// that and opens another (§7b), so a project on a flapping allowance
    /// accumulates them without anyone touching a setting. Past the limit, an
    /// older interval simply falls out of the fetched set — and a window that
    /// genuinely straddles the cutover then looks like it sits entirely inside
    /// the newest interval, so the read is served from Cloud, unclamped, with
    /// `window_clamped_at: None`, as a complete answer for a period that
    /// predates the cutover. That is precisely the implicit cross-boundary
    /// answer ADR-040 §3 forbids, and it fails *silently*.
    ///
    /// An open interval (`effective_to IS NULL`) extends to now, so it is
    /// treated as ending at infinity. A bound outside what `timestamptz` can
    /// represent — the read decorator uses `DateTime::MIN_UTC` to mean "whatever
    /// you have" — is treated as unbounded on that side rather than bound
    /// verbatim, which the database would reject.
    /// Every span-group interval that overlaps `from..to` (ADR-041 §8).
    ///
    /// Filters to `signal_group = 'spans'` so span and analytics ledgers remain
    /// independent — the routing decorator for each domain calls its own method.
    pub async fn intervals_covering(
        &self,
        project_id: i32,
        from: DBDateTime,
        to: DBDateTime,
    ) -> Result<Vec<write_intervals::Model>, TelemetryWriteModeError> {
        self.intervals_covering_for_group(project_id, from, to, TelemetrySignalGroup::Spans)
            .await
    }

    /// Every analytics-group interval that overlaps `from..to` (ADR-043 §3).
    pub async fn analytics_intervals_covering(
        &self,
        project_id: i32,
        from: DBDateTime,
        to: DBDateTime,
    ) -> Result<Vec<write_intervals::Model>, TelemetryWriteModeError> {
        self.intervals_covering_for_group(project_id, from, to, TelemetrySignalGroup::Analytics)
            .await
    }

    async fn intervals_covering_for_group(
        &self,
        project_id: i32,
        from: DBDateTime,
        to: DBDateTime,
        group: TelemetrySignalGroup,
    ) -> Result<Vec<write_intervals::Model>, TelemetryWriteModeError> {
        write_intervals::Model::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT id, project_id, signal_group, mode, effective_from, effective_to, reason \
             FROM project_telemetry_write_intervals \
             WHERE project_id = $1 \
               AND signal_group = $4 \
               AND effective_from <= COALESCE($3, 'infinity'::timestamptz) \
               AND COALESCE(effective_to, 'infinity'::timestamptz) \
                   >= COALESCE($2, '-infinity'::timestamptz) \
             ORDER BY effective_from",
            vec![
                project_id.into(),
                bindable_instant(from).into(),
                bindable_instant(to).into(),
                group.to_string().into(),
            ],
        ))
        .all(self.db.as_ref())
        .await
        .map_err(|source| TelemetryWriteModeError::Read { project_id, source })
    }

    /// Which store answers a span query for `from..to`, clamping a straddle.
    ///
    /// Never merges. ADR-040 §3's reasons stand unchanged: the source badge can
    /// only name one source, and paginating across two stores is not coherently
    /// solvable with cursors. A clamped window with `window_clamped_at` set is
    /// an answer the client can render honestly; a merged one is not.
    pub async fn resolve_read_window(
        &self,
        project_id: i32,
        from: DBDateTime,
        to: DBDateTime,
    ) -> Result<WindowResolution, TelemetryWriteModeError> {
        let intervals = self.intervals_covering(project_id, from, to).await?;
        if !crate::services::telemetry_spill_windows::any_cloud_interval(&intervals) {
            return Ok(resolve_window(&intervals, from, to));
        }
        // Spans written back from the outbox live locally inside Cloud time;
        // their ranges are served by the local store.
        let spills = crate::services::telemetry_spill_windows::spill_windows_overlapping(
            self.db.as_ref(),
            &[project_id],
            bindable_instant(from),
            bindable_instant(to),
        )
        .await
        .map_err(|source| TelemetryWriteModeError::Read { project_id, source })?;
        let overlaid = crate::services::telemetry_spill_windows::overlay_spill_windows(
            &intervals,
            spills.get(&project_id).map(Vec::as_slice).unwrap_or(&[]),
        );
        Ok(resolve_window(&overlaid, from, to))
    }

    /// Which store answers an analytics (metric/event) query for `from..to`.
    ///
    /// Uses the `analytics` signal group's independent ledger (ADR-043 §3).
    pub async fn resolve_analytics_read_window(
        &self,
        project_id: i32,
        from: DBDateTime,
        to: DBDateTime,
    ) -> Result<WindowResolution, TelemetryWriteModeError> {
        let intervals = self
            .analytics_intervals_covering(project_id, from, to)
            .await?;
        Ok(resolve_window(&intervals, from, to))
    }

    /// Gap windows intersecting `from..to`, newest first.
    pub async fn gap_windows(
        &self,
        project_id: i32,
        from: DBDateTime,
        to: DBDateTime,
        limit: u64,
    ) -> Result<Vec<telemetry_gap_windows::Model>, TelemetryWriteModeError> {
        telemetry_gap_windows::Entity::find()
            .filter(telemetry_gap_windows::Column::ProjectId.eq(project_id))
            .filter(telemetry_gap_windows::Column::StartedAt.lte(to))
            .filter(telemetry_gap_windows::Column::EndedAt.gte(from))
            .order_by_desc(telemetry_gap_windows::Column::StartedAt)
            .limit(limit)
            .all(self.db.as_ref())
            .await
            .map_err(|source| TelemetryWriteModeError::Read { project_id, source })
    }

    /// Recent gap windows across every project, for the Cloud settings page.
    pub async fn recent_gap_windows(
        &self,
        limit: u64,
    ) -> Result<Vec<telemetry_gap_windows::Model>, TelemetryWriteModeError> {
        telemetry_gap_windows::Entity::find()
            .order_by_desc(telemetry_gap_windows::Column::StartedAt)
            .limit(limit)
            .all(self.db.as_ref())
            .await
            .map_err(|source| TelemetryWriteModeError::Ledger { source })
    }

    // ── The derived decommission signal (ADR-041 §1, §5) ─────────────────

    /// Whether a local span store is still needed, and why.
    ///
    /// `retention_days` is the instance's OTel span retention, which decides
    /// whether pre-cutover local history is still readable. It is passed in
    /// rather than read here so this service does not need `ConfigService` and
    /// the caller cannot accidentally use a different number than the one the
    /// retention job actually applies.
    pub async fn local_span_store_requirement(
        &self,
        retention_days: u32,
    ) -> Result<LocalSpanStoreRequirement, TelemetryWriteModeError> {
        let local = self
            .count_projects_with_mode(CloudTelemetryWriteMode::Local)
            .await?;
        let cloud = self
            .count_projects_with_mode(CloudTelemetryWriteMode::Cloud)
            .await?;

        if local > 0 {
            return Ok(LocalSpanStoreRequirement {
                required: true,
                reason: Some(format!(
                    "{local} project{} still write{} spans to this instance. Every project must be \
                     Cloud-primary before the local span store can be decommissioned — one \
                     project in `local` mode keeps the whole store running.",
                    if local == 1 { "" } else { "s" },
                    if local == 1 { "s" } else { "" },
                )),
                local_mode_projects: local,
                cloud_primary_projects: cloud,
                local_history_until: None,
            });
        }

        // Every project is Cloud-primary. Local history from before the cutover
        // is still real data the operator paid to collect, and it stays
        // readable until it ages out of retention.
        #[derive(FromQueryResult)]
        struct LatestLocal {
            latest: Option<DBDateTime>,
        }
        let latest = LatestLocal::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT MAX(COALESCE(effective_to, NOW())) AS latest \
             FROM project_telemetry_write_intervals \
             WHERE mode = 'local' \
               AND COALESCE(effective_to, NOW()) > NOW() - ($1 * INTERVAL '1 day')",
            vec![(retention_days as i64).into()],
        ))
        .one(self.db.as_ref())
        .await
        .map_err(|source| TelemetryWriteModeError::Ledger { source })?
        .and_then(|row| row.latest);

        // Spans written back from the outbox are local copies of Cloud-time
        // spans that Cloud never received; they keep the store required for as
        // long as retention keeps them.
        let spilled = crate::services::telemetry_spill_windows::latest_retained_spill(
            self.db.as_ref(),
            retention_days,
        )
        .await
        .map_err(|source| TelemetryWriteModeError::Ledger { source })?;
        if let Some(until) = spilled.filter(|spill| latest.is_none_or(|local| *spill > local)) {
            return Ok(LocalSpanStoreRequirement {
                required: true,
                reason: Some(format!(
                    "All {cloud} project{} are Cloud-primary, but spans that were queued for \
                     Temps Cloud and written back to this instance instead are still within its \
                     {retention_days}-day retention (through {}). They exist only here; \
                     decommissioning the local span store now destroys them permanently.",
                    if cloud == 1 { "" } else { "s" },
                    until.format("%-d %b %Y"),
                )),
                local_mode_projects: 0,
                cloud_primary_projects: cloud,
                local_history_until: Some(until),
            });
        }

        match latest {
            Some(until) => Ok(LocalSpanStoreRequirement {
                required: true,
                reason: Some(format!(
                    "All {cloud} project{} are Cloud-primary, but local span history from before \
                     the cutover is still within this instance's {retention_days}-day retention \
                     (through {}). Decommissioning the local span store now destroys that history \
                     permanently.",
                    if cloud == 1 { "" } else { "s" },
                    until.format("%-d %b %Y"),
                )),
                local_mode_projects: 0,
                cloud_primary_projects: cloud,
                local_history_until: Some(until),
            }),
            None => Ok(LocalSpanStoreRequirement {
                required: false,
                reason: None,
                local_mode_projects: 0,
                cloud_primary_projects: cloud,
                local_history_until: None,
            }),
        }
    }

    // ── Internals ────────────────────────────────────────────────────────

    async fn count_projects_with_mode(
        &self,
        mode: CloudTelemetryWriteMode,
    ) -> Result<u64, TelemetryWriteModeError> {
        let row = ModeCount::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT COUNT(*)::bigint AS n FROM projects \
             WHERE cloud_telemetry_write_mode = $1 AND deleted_at IS NULL",
            vec![mode.to_string().into()],
        ))
        .one(self.db.as_ref())
        .await
        .map_err(|source| TelemetryWriteModeError::Ledger { source })?;
        Ok(row.map_or(0, |row| row.n.max(0) as u64))
    }

    async fn project_row(
        &self,
        project_id: i32,
    ) -> Result<ProjectModeRow, TelemetryWriteModeError> {
        projects::Entity::find()
            .select_only()
            .column(projects::Column::Id)
            .column(projects::Column::Slug)
            .column(projects::Column::CloudTelemetryFidelity)
            .column(projects::Column::CloudTelemetryWriteMode)
            .column(projects::Column::CloudAnalyticsWriteMode)
            .column(projects::Column::CloudTelemetryAttributeAllowlist)
            .filter(projects::Column::Id.eq(project_id))
            // Soft-deleted projects are "gone" to an operator naming one, and
            // silently editing a deleted project's telemetry settings would be
            // a write nobody can see the result of.
            .filter(projects::Column::DeletedAt.is_null())
            .into_model::<ProjectModeRow>()
            .one(self.db.as_ref())
            .await
            .map_err(|source| TelemetryWriteModeError::Read { project_id, source })?
            .ok_or(TelemetryWriteModeError::ProjectNotFound { project_id })
    }

    async fn persist_mode_and_interval(
        &self,
        project_id: i32,
        mode: CloudTelemetryWriteMode,
        reason: TelemetryWriteIntervalReason,
    ) -> Result<(), TelemetryWriteModeError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(|source| TelemetryWriteModeError::Write { project_id, source })?;
        write_mode_and_interval(&txn, project_id, mode, reason).await?;
        txn.commit()
            .await
            .map_err(|source| TelemetryWriteModeError::Write { project_id, source })
    }

    async fn persist_analytics_mode_and_interval(
        &self,
        project_id: i32,
        mode: CloudAnalyticsWriteMode,
        reason: TelemetryWriteIntervalReason,
    ) -> Result<(), TelemetryWriteModeError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(|source| TelemetryWriteModeError::Write { project_id, source })?;
        write_analytics_mode_and_interval(&txn, project_id, mode, reason).await?;
        txn.commit()
            .await
            .map_err(|source| TelemetryWriteModeError::Write { project_id, source })
    }

    fn invalidate(&self, project_id: i32) {
        if let Some(cache) = &self.policy_cache {
            cache.invalidate(project_id);
        }
    }
}

/// One settings change for [`TelemetryWriteModeService::write_settings`]:
/// only the fields that change.
struct SettingsWrite {
    fidelity: Option<CloudTelemetryFidelity>,
    span_mode: Option<CloudTelemetryWriteMode>,
    analytics_mode: Option<CloudAnalyticsWriteMode>,
    attribute_allowlist: Option<Vec<String>>,
    discard_queued_metrics: bool,
    bound_lock_waits: bool,
}

/// How long a settings write that withdraws consent waits for a row lock.
/// It holds the project's metric consent shard until it commits, and the
/// metric drain waits on that shard, so a write stuck behind another
/// transaction's lock must give up rather than stall deliveries with it.
const CONSENT_WITHDRAWAL_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Bound every lock wait of the caller's transaction by
/// [`CONSENT_WITHDRAWAL_LOCK_TIMEOUT`].
async fn bound_lock_waits(
    txn: &sea_orm::DatabaseTransaction,
    project_id: i32,
) -> Result<(), TelemetryWriteModeError> {
    txn.execute(Statement::from_string(
        DatabaseBackend::Postgres,
        format!(
            "SET LOCAL lock_timeout = '{}ms'",
            CONSENT_WITHDRAWAL_LOCK_TIMEOUT.as_millis()
        ),
    ))
    .await
    .map(|_| ())
    .map_err(|source| TelemetryWriteModeError::Write { project_id, source })
}

/// Whether `source` is PostgreSQL giving up a lock wait (SQLSTATE 55P03,
/// "canceling statement due to lock timeout").
fn is_lock_timeout(source: &DbErr) -> bool {
    let message = source.to_string();
    message.contains("55P03") || message.contains("due to lock timeout")
}

impl TelemetryWriteModeError {
    /// Name a write that gave up on a lock wait for what it is: retryable,
    /// with nothing changed.
    fn lock_wait_named(self, project_id: i32) -> Self {
        match self {
            Self::Write { source, .. } | Self::Ledger { source } if is_lock_timeout(&source) => {
                Self::SettingsWriteLockTimedOut {
                    project_id,
                    after_secs: CONSENT_WITHDRAWAL_LOCK_TIMEOUT.as_secs(),
                }
            }
            other => other,
        }
    }
}

/// Dead-letter every analytics metric row `project_id` still has queued for
/// Cloud, inside the downgrade's transaction, with the reason. Returns how
/// many it settled.
///
/// The row content is dropped at once: it was captured under the consent
/// being withdrawn and is never sent, so nothing needs it. The delivery
/// metadata (when, how large, why) stays for the operator.
async fn discard_queued_metrics(
    txn: &sea_orm::DatabaseTransaction,
    project_id: i32,
) -> Result<u64, TelemetryWriteModeError> {
    let result = txn
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE cloud_telemetry_outbox \
             SET state = 'dead_letter', settled_at = NOW(), last_error = $2, \
                 payload_row = NULL, payload = NULL \
             WHERE entity_type = 'metric' AND project_id = $1 AND state = 'pending'",
            vec![project_id.into(), QUEUED_METRICS_DISCARDED.into()],
        ))
        .await
        .map_err(|source| TelemetryWriteModeError::Write { project_id, source })?;
    Ok(result.rows_affected())
}

/// Close each project's open span-group interval and open a new one, inside
/// the caller's transaction.
///
/// Skips projects whose open interval already has the requested mode, so a
/// repeated call is a no-op rather than a zero-length interval — the ledger is
/// read as "where did spans go between these two instants", and a run of empty
/// intervals makes that unreadable.
/// A project's span write mode and its ledger interval, on the caller's
/// transaction.
/// Write a project's fidelity, and its attribute allowlist when given, inside
/// the caller's transaction.
async fn write_fidelity<C: ConnectionTrait>(
    txn: &C,
    project_id: i32,
    fidelity: CloudTelemetryFidelity,
    allowlist: Option<Vec<String>>,
) -> Result<(), TelemetryWriteModeError> {
    let mut active: projects::ActiveModel = projects::ActiveModel {
        id: Set(project_id),
        ..Default::default()
    };
    active.cloud_telemetry_fidelity = Set(fidelity);
    if let Some(allowlist) = allowlist {
        active.cloud_telemetry_attribute_allowlist = Set(allowlist);
    }
    active
        .update(txn)
        .await
        .map_err(|source| TelemetryWriteModeError::Write { project_id, source })?;
    Ok(())
}

async fn write_mode_and_interval<C: ConnectionTrait>(
    txn: &C,
    project_id: i32,
    mode: CloudTelemetryWriteMode,
    reason: TelemetryWriteIntervalReason,
) -> Result<(), TelemetryWriteModeError> {
    txn.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE projects SET cloud_telemetry_write_mode = $2 WHERE id = $1",
        vec![project_id.into(), mode.to_string().into()],
    ))
    .await
    .map_err(|source| TelemetryWriteModeError::Write { project_id, source })?;
    close_and_open_intervals(txn, &[project_id], mode, reason).await
}

/// A project's analytics write mode and its ledger interval, on the caller's
/// transaction.
async fn write_analytics_mode_and_interval<C: ConnectionTrait>(
    txn: &C,
    project_id: i32,
    mode: CloudAnalyticsWriteMode,
    reason: TelemetryWriteIntervalReason,
) -> Result<(), TelemetryWriteModeError> {
    txn.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE projects SET cloud_analytics_write_mode = $2 WHERE id = $1",
        vec![project_id.into(), mode.to_string().into()],
    ))
    .await
    .map_err(|source| TelemetryWriteModeError::Write { project_id, source })?;
    // Map CloudAnalyticsWriteMode → CloudTelemetryWriteMode for the shared
    // interval ledger. The ledger table uses CloudTelemetryWriteMode for
    // both signal groups because the binary local/cloud split is the same.
    let ledger_mode = if mode.is_cloud_primary() {
        CloudTelemetryWriteMode::Cloud
    } else {
        CloudTelemetryWriteMode::Local
    };
    close_and_open_analytics_intervals(txn, &[project_id], ledger_mode, reason).await
}

async fn close_and_open_intervals<C: ConnectionTrait>(
    txn: &C,
    project_ids: &[i32],
    mode: CloudTelemetryWriteMode,
    reason: TelemetryWriteIntervalReason,
) -> Result<(), TelemetryWriteModeError> {
    close_and_open_intervals_for_group(txn, project_ids, mode, reason, TelemetrySignalGroup::Spans)
        .await
}

/// Close each project's open analytics-group interval and open a new one.
async fn close_and_open_analytics_intervals<C: ConnectionTrait>(
    txn: &C,
    project_ids: &[i32],
    mode: CloudTelemetryWriteMode,
    reason: TelemetryWriteIntervalReason,
) -> Result<(), TelemetryWriteModeError> {
    close_and_open_intervals_for_group(
        txn,
        project_ids,
        mode,
        reason,
        TelemetrySignalGroup::Analytics,
    )
    .await
}

async fn close_and_open_intervals_for_group<C: ConnectionTrait>(
    txn: &C,
    project_ids: &[i32],
    mode: CloudTelemetryWriteMode,
    reason: TelemetryWriteIntervalReason,
    group: TelemetrySignalGroup,
) -> Result<(), TelemetryWriteModeError> {
    if project_ids.is_empty() {
        return Ok(());
    }

    // Close every open interval for this signal_group that disagrees with the
    // requested mode. The signal_group filter is required: without it, closing
    // a span interval would also close an open analytics interval for the same
    // project, and vice versa.
    txn.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE project_telemetry_write_intervals \
         SET effective_to = NOW() \
         WHERE project_id = ANY($1) AND signal_group = $3 \
           AND effective_to IS NULL AND mode <> $2",
        vec![
            project_ids.to_vec().into(),
            mode.to_string().into(),
            group.to_string().into(),
        ],
    ))
    .await
    .map_err(|source| TelemetryWriteModeError::Ledger { source })?;

    // Open one for every project that now has none for this signal_group. The
    // partial unique index on `(project_id, signal_group) WHERE effective_to IS
    // NULL` is what makes this safe under a concurrent writer.
    txn.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO project_telemetry_write_intervals \
             (project_id, signal_group, mode, effective_from, effective_to, reason) \
         SELECT id, $4, $2, NOW(), NULL, $3 FROM UNNEST($1::int[]) AS t(id) \
         WHERE NOT EXISTS ( \
             SELECT 1 FROM project_telemetry_write_intervals open \
             WHERE open.project_id = t.id AND open.signal_group = $4 \
               AND open.effective_to IS NULL \
         )",
        vec![
            project_ids.to_vec().into(),
            mode.to_string().into(),
            reason.to_string().into(),
            group.to_string().into(),
        ],
    ))
    .await
    .map_err(|source| TelemetryWriteModeError::Ledger { source })?;

    Ok(())
}

/// `None` for an instant PostgreSQL's `timestamptz` cannot hold, so the caller
/// can bind it as "unbounded on that side" instead of as a value the database
/// will reject.
///
/// This is not hypothetical: `CloudRoutedOtelStorage` deliberately uses
/// `DateTime::<Utc>::MIN_UTC` (year −262143) to mean "everything you have" for a
/// query with no lower bound, which is thousands of years outside the column's
/// range. Binding it verbatim turns every unbounded trace query into a ledger
/// read failure — and a ledger read failure resolves to *local*, so a
/// Cloud-primary project's traces would silently come back empty.
fn bindable_instant(value: DBDateTime) -> Option<DBDateTime> {
    use chrono::Datelike;
    // PostgreSQL's `timestamptz` spans 4713 BC to 294276 AD. This is a
    // deliberately conservative subset of it: no real interval boundary falls
    // outside year 1..=9999, and anything that does is a sentinel, not a date.
    (value.year() >= 1 && value.year() <= 9999).then_some(value)
}

/// Resolve a read window against a project's intervals (ADR-041 §8).
///
/// Pure, so the clamping rule — the part ADR-040 §3's no-merge contract rests
/// on — is testable without a database.
///
/// Rules, in order:
/// 1. No ledger at all → `Local`. A project that never cut over has always
///    written locally, and inventing a Cloud interval for it would send the
///    query to a store that has never held its spans.
/// 2. Window entirely inside one interval → that interval's mode, unclamped.
/// 3. Window straddles → clamp to the **newest** interval it touches and report
///    where it was cut. Newest rather than oldest because a user asking for
///    "the last 24 hours" during a cutover wants the data that exists now, and
///    because the clamp is visible either way.
pub fn resolve_window(
    intervals: &[write_intervals::Model],
    from: DBDateTime,
    to: DBDateTime,
) -> WindowResolution {
    // Intervals that overlap the requested window at all.
    let mut touched: Vec<&write_intervals::Model> = intervals
        .iter()
        .filter(|interval| {
            let ends = interval.effective_to.unwrap_or(DBDateTime::MAX_UTC);
            interval.effective_from <= to && ends >= from
        })
        .collect();

    touched.sort_by_key(|interval| interval.effective_from);
    let Some(newest) = touched.last().copied() else {
        return WindowResolution {
            source: CloudTelemetryWriteMode::Local,
            window_clamped_at: None,
            from,
            to,
        };
    };

    // Distinct modes across the touched intervals decide whether this is a
    // straddle. Two adjacent `local` intervals (an operator flipped away and
    // back) are not a straddle: both answers come from the same store.
    let straddles = touched.iter().any(|interval| interval.mode != newest.mode);

    if !straddles {
        return WindowResolution {
            source: newest.mode,
            window_clamped_at: None,
            from,
            to,
        };
    }

    let clamp_at = newest.effective_from.max(from);
    WindowResolution {
        source: newest.mode,
        window_clamped_at: Some(clamp_at),
        from: clamp_at,
        to,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration as ChronoDuration, Utc};

    #[tokio::test]
    async fn global_traces_resolve_a_large_catalog_in_two_metadata_queries() {
        use sea_orm::MockDatabase;
        let rows: Vec<std::collections::BTreeMap<String, sea_orm::Value>> = (1..=105)
            .map(|id| {
                std::collections::BTreeMap::from([
                    ("id".into(), id.into()),
                    ("name".into(), format!("Project {id}").into()),
                    ("slug".into(), format!("project-{id}").into()),
                ])
            })
            .collect();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([rows])
                .append_query_results([Vec::<write_intervals::Model>::new()])
                .into_connection(),
        );
        let service = TelemetryWriteModeService::new(db.clone());
        let (scopes, names) = service
            .global_trace_scopes(None, &[999], mins_ago(60), Utc::now())
            .await
            .unwrap();
        assert_eq!(scopes.len(), 105);
        assert_eq!(names.len(), 105);
        assert!(scopes
            .iter()
            .all(|s| !s.cloud && s.window_clamped_at.is_none()));
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("sole test database owner")
            .into_transaction_log();
        assert_eq!(log.len(), 2);
        let sql = format!("{log:?}");
        assert!(sql.contains("NOT IN"));
        assert!(sql.contains("is_deleted"));
    }

    #[tokio::test]
    async fn global_trace_scopes_preserve_both_cutover_directions() {
        use sea_orm::MockDatabase;
        let to = Utc::now();
        let from = to - ChronoDuration::hours(2);
        let cutover = to - ChronoDuration::minutes(30);
        for (old, new) in [
            (
                CloudTelemetryWriteMode::Local,
                CloudTelemetryWriteMode::Cloud,
            ),
            (
                CloudTelemetryWriteMode::Cloud,
                CloudTelemetryWriteMode::Local,
            ),
        ] {
            let rows = vec![std::collections::BTreeMap::<String, sea_orm::Value>::from(
                [
                    ("id".into(), 7.into()),
                    ("name".into(), "Project".into()),
                    ("slug".into(), "project".into()),
                ],
            )];
            let mut before = interval(1, old, 240, Some(30));
            before.effective_to = Some(cutover);
            let mut after = interval(2, new, 30, None);
            after.effective_from = cutover;
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([rows])
                    .append_query_results([vec![before, after]])
                    // One side of the cutover is Cloud, so the spill ranges
                    // inside it are looked up too (none here).
                    .append_query_results([
                        Vec::<std::collections::BTreeMap<&str, sea_orm::Value>>::new(),
                    ])
                    .into_connection(),
            );
            let service = TelemetryWriteModeService::new(db.clone());
            let (scopes, _) = service
                .global_trace_scopes(Some(7), &[], from, to)
                .await
                .unwrap();
            assert_eq!(scopes.len(), 1);
            assert_eq!(scopes[0].from, cutover);
            assert_eq!(scopes[0].to, to);
            assert_eq!(scopes[0].window_clamped_at, Some(cutover));
            assert_eq!(scopes[0].cloud, new == CloudTelemetryWriteMode::Cloud);
            drop(service);
            assert_eq!(Arc::try_unwrap(db).unwrap().into_transaction_log().len(), 3);
        }
    }

    #[tokio::test]
    async fn a_refused_write_mode_leaves_the_allowlist_and_fidelity_unwritten() {
        // One PATCH removes an allowlist key and asks for Cloud-primary while
        // the instance's telemetry export is off. The write-mode gate refuses,
        // and the refusal must leave the allowlist as it was: before, the
        // allowlist and fidelity were committed first.
        use sea_orm::MockDatabase;
        let row = std::collections::BTreeMap::<String, sea_orm::Value>::from([
            ("id".into(), 7.into()),
            ("slug".into(), "project".into()),
            (
                "cloud_telemetry_fidelity".into(),
                CloudTelemetryFidelity::Queryable.to_string().into(),
            ),
            (
                "cloud_telemetry_write_mode".into(),
                CloudTelemetryWriteMode::Local.to_string().into(),
            ),
            (
                "cloud_analytics_write_mode".into(),
                CloudAnalyticsWriteMode::Local.to_string().into(),
            ),
            (
                "cloud_telemetry_attribute_allowlist".into(),
                vec!["url.path".to_string()].into(),
            ),
        ]);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![row]])
                .into_connection(),
        );
        let service = TelemetryWriteModeService::new(db.clone());
        let error = service
            .update_settings(
                7,
                ProjectTelemetrySettingsUpdate {
                    attribute_allowlist: Some(Vec::new()),
                    write_mode: Some(CloudTelemetryWriteMode::Cloud),
                    ..Default::default()
                },
                CloudLinkSnapshot {
                    linked: true,
                    telemetry_enabled: false,
                    credential_rejected: false,
                },
            )
            .await
            .expect_err("telemetry export is off");
        assert!(
            matches!(
                error,
                TelemetryWriteModeError::TelemetryExportDisabled { project_id: 7, .. }
            ),
            "{error}"
        );
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("sole test database owner")
            .into_transaction_log();
        let sql = format!("{log:?}");
        assert_eq!(log.len(), 1, "only the project read ran: {sql}");
        assert!(!sql.contains("UPDATE"), "nothing was written: {sql}");
    }

    #[tokio::test]
    async fn a_settings_request_waits_for_another_on_the_same_project() {
        // Two overlapping requests: B lowering fidelity between A's gates and
        // A's writes is what let a refused A keep its allowlist change. A
        // request for the same project now waits until the other has finished
        // every write; one for another project does not.
        use sea_orm::MockDatabase;
        let service = Arc::new(TelemetryWriteModeService::new(Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
        )));
        let in_flight = service.lock_settings(7).await;

        let same_project = tokio::spawn({
            let service = Arc::clone(&service);
            async move {
                service
                    .update_settings(
                        7,
                        ProjectTelemetrySettingsUpdate {
                            fidelity: Some(CloudTelemetryFidelity::Metered),
                            ..Default::default()
                        },
                        CloudLinkSnapshot {
                            linked: true,
                            telemetry_enabled: true,
                            credential_rejected: false,
                        },
                    )
                    .await
            }
        });
        let other_project =
            tokio::time::timeout(std::time::Duration::from_secs(5), service.lock_settings(8)).await;
        assert!(other_project.is_ok(), "another project is not held up");

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !same_project.is_finished(),
            "the second request must not read or write while the first holds the project"
        );

        drop(in_flight);
        let finished = tokio::time::timeout(std::time::Duration::from_secs(5), same_project)
            .await
            .expect("the request proceeds once the first one is done")
            .expect("the request task completes");
        // The mock has no rows, so it ends at the project read; what matters
        // is that it only got there after the first request let go.
        assert!(finished.is_err());
    }

    /// A live link a test can disconnect or renew mid-call.
    struct FakeLiveLink {
        linked: std::sync::atomic::AtomicBool,
        issued_at: std::sync::Mutex<Option<DBDateTime>>,
        fallback_pending: std::sync::atomic::AtomicBool,
        /// What a renewal takes for writing while it replaces the credential.
        credential_change: Arc<tokio::sync::RwLock<()>>,
    }

    impl FakeLiveLink {
        fn linked_since(issued_at: DBDateTime) -> Arc<Self> {
            Arc::new(Self {
                linked: std::sync::atomic::AtomicBool::new(true),
                issued_at: std::sync::Mutex::new(Some(issued_at)),
                fallback_pending: std::sync::atomic::AtomicBool::new(false),
                credential_change: Arc::new(tokio::sync::RwLock::new(())),
            })
        }
    }

    #[async_trait::async_trait]
    impl LiveCloudLink for FakeLiveLink {
        fn snapshot(&self) -> CloudLinkSnapshot {
            CloudLinkSnapshot {
                linked: self.linked.load(std::sync::atomic::Ordering::SeqCst),
                telemetry_enabled: true,
                credential_rejected: false,
            }
        }

        fn credential_issued_at(&self) -> Option<DBDateTime> {
            *self.issued_at.lock().unwrap()
        }

        fn telemetry_fallback_pending(&self) -> bool {
            self.fallback_pending
                .load(std::sync::atomic::Ordering::SeqCst)
        }

        async fn hold_credential(&self) -> Box<dyn Send + Sync> {
            Box::new(Arc::clone(&self.credential_change).read_owned().await)
        }
    }

    fn local_queryable_row() -> std::collections::BTreeMap<String, sea_orm::Value> {
        std::collections::BTreeMap::from([
            ("id".into(), 7.into()),
            ("slug".into(), "project".into()),
            (
                "cloud_telemetry_fidelity".into(),
                CloudTelemetryFidelity::Queryable.to_string().into(),
            ),
            (
                "cloud_telemetry_write_mode".into(),
                CloudTelemetryWriteMode::Local.to_string().into(),
            ),
            (
                "cloud_analytics_write_mode".into(),
                CloudAnalyticsWriteMode::Local.to_string().into(),
            ),
            (
                "cloud_telemetry_attribute_allowlist".into(),
                Vec::<String>::new().into(),
            ),
        ])
    }

    const LINKED: CloudLinkSnapshot = CloudLinkSnapshot {
        linked: true,
        telemetry_enabled: true,
        credential_rejected: false,
    };

    /// Assert the mock ran only the project read: nothing was written.
    fn assert_only_the_project_read(db: Arc<sea_orm::DatabaseConnection>) {
        let log = Arc::try_unwrap(db)
            .expect("sole test database owner")
            .into_transaction_log();
        let sql = format!("{log:?}");
        assert_eq!(log.len(), 1, "only the project read ran: {sql}");
        assert!(!sql.contains("UPDATE"), "nothing was written: {sql}");
    }

    #[tokio::test]
    async fn a_job_switch_to_cloud_primary_is_refused_once_its_credential_was_renewed() {
        // Review finding #10: the job's snapshot said linked, but the link now
        // holds a different credential. The switch is refused before any
        // write, so a stale job cannot persist Cloud-primary mode.
        use sea_orm::MockDatabase;
        let approved = chrono::Utc::now() - chrono::Duration::hours(1);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![local_queryable_row()]])
                .into_connection(),
        );
        let live = FakeLiveLink::linked_since(approved + chrono::Duration::minutes(5));
        let service = TelemetryWriteModeService::new(db.clone()).with_live_link(live);

        let error = service
            .set_write_mode_for_credential(
                7,
                CloudTelemetryWriteMode::Cloud,
                LINKED,
                Some(approved),
            )
            .await
            .expect_err("the credential changed");
        assert!(
            matches!(
                error,
                TelemetryWriteModeError::CredentialChanged { project_id: 7, .. }
            ),
            "{error}"
        );
        drop(service);
        assert_only_the_project_read(db);
    }

    #[tokio::test]
    async fn a_job_switch_waits_for_a_renewal_in_progress_and_is_refused_by_its_credential() {
        // A renewal for the same organization replaces the credential while
        // holding the credential lock. A job switch that checked the old
        // credential just before used to commit Cloud-primary under the new
        // link; it now holds the credential from its check to its commit, so
        // it waits for the renewal and then sees the credential it replaced.
        use sea_orm::MockDatabase;
        let approved = chrono::Utc::now() - chrono::Duration::hours(1);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![local_queryable_row()]])
                .into_connection(),
        );
        let live = FakeLiveLink::linked_since(approved);
        let renewal = Arc::clone(&live.credential_change).write_owned().await;
        let service =
            Arc::new(TelemetryWriteModeService::new(db.clone()).with_live_link(live.clone()));

        let switch = tokio::spawn({
            let service = Arc::clone(&service);
            async move {
                service
                    .set_write_mode_for_credential(
                        7,
                        CloudTelemetryWriteMode::Cloud,
                        LINKED,
                        Some(approved),
                    )
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!switch.is_finished(), "the switch waits for the renewal");

        *live.issued_at.lock().unwrap() = Some(approved + chrono::Duration::minutes(5));
        drop(renewal);
        let error = switch
            .await
            .expect("the switch task joins")
            .expect_err("the credential was renewed");
        assert!(
            matches!(
                error,
                TelemetryWriteModeError::CredentialChanged { project_id: 7, .. }
            ),
            "{error}"
        );
        drop(service);
        assert_only_the_project_read(db);
    }

    #[tokio::test]
    async fn a_settings_request_refused_by_a_disconnecting_link_writes_nothing() {
        // The caller's snapshot says linked; the live link has started
        // disconnecting. One request removes an allowlist key and asks for
        // Cloud-primary. The live-link check refuses it, and it must do so
        // before the allowlist is written: before, the allowlist was committed
        // first and the refusal came from the write-mode step after it.
        use sea_orm::MockDatabase;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![local_queryable_row()]])
                .into_connection(),
        );
        let live = FakeLiveLink::linked_since(chrono::Utc::now() - chrono::Duration::hours(1));
        live.linked
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let service = TelemetryWriteModeService::new(db.clone()).with_live_link(live);

        let error = service
            .update_settings(
                7,
                ProjectTelemetrySettingsUpdate {
                    attribute_allowlist: Some(Vec::new()),
                    write_mode: Some(CloudTelemetryWriteMode::Cloud),
                    ..Default::default()
                },
                LINKED,
            )
            .await
            .expect_err("the link is disconnecting");
        assert!(
            matches!(error, TelemetryWriteModeError::NotLinked { .. }),
            "{error}"
        );
        drop(service);
        assert_only_the_project_read(db);
    }

    #[tokio::test]
    async fn a_switch_to_cloud_primary_is_refused_while_an_earlier_switch_off_still_owes_its_fallback(
    ) {
        // Export was switched off, then on again, before the fallback that the
        // switch-off owes succeeded. A switch made now would be undone by that
        // fallback's retry, so it is refused and nothing is written.
        use sea_orm::MockDatabase;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![local_queryable_row()]])
                .into_connection(),
        );
        let live = FakeLiveLink::linked_since(chrono::Utc::now() - chrono::Duration::hours(1));
        live.fallback_pending
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let service = TelemetryWriteModeService::new(db.clone()).with_live_link(live);

        let error = service
            .set_write_mode(7, CloudTelemetryWriteMode::Cloud, LINKED)
            .await
            .expect_err("a fallback is still owed");
        assert!(
            matches!(
                error,
                TelemetryWriteModeError::LocalFallbackPending { project_id: 7, .. }
            ),
            "{error}"
        );
        drop(service);
        assert_only_the_project_read(db);
    }

    #[tokio::test]
    async fn an_analytics_only_switch_to_cloud_checks_the_live_link_under_the_barrier() {
        // Only a span switch took the barrier and read the live link, so an
        // analytics-only switch to Cloud landed while a disconnect reverted
        // projects, or while a switch-off still owed its fallback. Both entry
        // points now refuse it, with only the project read run.
        use sea_orm::MockDatabase;
        for owed_fallback in [false, true] {
            for settings_request in [false, true] {
                let db = Arc::new(
                    MockDatabase::new(DatabaseBackend::Postgres)
                        .append_query_results([vec![local_queryable_row()]])
                        .into_connection(),
                );
                let live =
                    FakeLiveLink::linked_since(chrono::Utc::now() - chrono::Duration::hours(1));
                if owed_fallback {
                    live.fallback_pending
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                } else {
                    live.linked
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                }
                let service = TelemetryWriteModeService::new(db.clone()).with_live_link(live);

                let error = if settings_request {
                    service
                        .update_settings(
                            7,
                            ProjectTelemetrySettingsUpdate {
                                analytics_write_mode: Some(CloudAnalyticsWriteMode::Cloud),
                                ..Default::default()
                            },
                            LINKED,
                        )
                        .await
                        .expect_err("the live link refuses it")
                } else {
                    service
                        .set_analytics_write_mode(7, CloudAnalyticsWriteMode::Cloud, LINKED)
                        .await
                        .expect_err("the live link refuses it")
                };
                if owed_fallback {
                    assert!(
                        matches!(error, TelemetryWriteModeError::LocalFallbackPending { .. }),
                        "{error}"
                    );
                } else {
                    assert!(
                        matches!(error, TelemetryWriteModeError::NotLinked { .. }),
                        "{error}"
                    );
                }
                drop(service);
                assert_only_the_project_read(db);
            }
        }
    }

    #[tokio::test]
    async fn a_job_switch_to_cloud_primary_is_refused_while_the_link_disconnects() {
        // The caller's snapshot predates the disconnect; the live link is what
        // is checked, under the barrier.
        use sea_orm::MockDatabase;
        let approved = chrono::Utc::now() - chrono::Duration::hours(1);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![local_queryable_row()]])
                .into_connection(),
        );
        let live = FakeLiveLink::linked_since(approved);
        live.linked
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let service = TelemetryWriteModeService::new(db.clone()).with_live_link(live);

        let error = service
            .set_write_mode_for_credential(
                7,
                CloudTelemetryWriteMode::Cloud,
                LINKED,
                Some(approved),
            )
            .await
            .expect_err("the link is disconnecting");
        assert!(
            matches!(error, TelemetryWriteModeError::NotLinked { .. }),
            "{error}"
        );
        drop(service);
        assert_only_the_project_read(db);
    }

    #[tokio::test]
    async fn a_switch_waiting_on_a_disconnects_revert_rechecks_the_link_and_is_refused() {
        // The revert holds the barrier exclusively. A switch that arrives
        // meanwhile waits, then re-reads the link, which is now unlinked:
        // it cannot commit Cloud-primary behind the revert's back.
        use sea_orm::MockDatabase;
        let approved = chrono::Utc::now() - chrono::Duration::hours(1);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![local_queryable_row()]])
                .into_connection(),
        );
        let live = FakeLiveLink::linked_since(approved);
        let service =
            Arc::new(TelemetryWriteModeService::new(db.clone()).with_live_link(live.clone()));

        let revert_in_progress = service.cloud_primary_barrier.write().await;
        let switch = tokio::spawn({
            let service = Arc::clone(&service);
            async move {
                service
                    .set_write_mode_for_credential(
                        7,
                        CloudTelemetryWriteMode::Cloud,
                        LINKED,
                        Some(approved),
                    )
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!switch.is_finished(), "the switch waits for the revert");

        live.linked
            .store(false, std::sync::atomic::Ordering::SeqCst);
        drop(revert_in_progress);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), switch)
            .await
            .expect("the switch proceeds once the revert is done")
            .expect("the switch task completes");
        assert!(
            matches!(result, Err(TelemetryWriteModeError::NotLinked { .. })),
            "{result:?}"
        );
        drop(Arc::try_unwrap(service).ok().expect("sole service owner"));
        assert_only_the_project_read(db);
    }

    fn allowlist_row(
        id: i32,
        fidelity: CloudTelemetryFidelity,
        keys: &[&str],
    ) -> std::collections::BTreeMap<String, sea_orm::Value> {
        std::collections::BTreeMap::from([
            ("id".into(), id.into()),
            (
                "cloud_telemetry_fidelity".into(),
                fidelity.to_string().into(),
            ),
            (
                "cloud_telemetry_attribute_allowlist".into(),
                keys.iter()
                    .map(|key| key.to_string())
                    .collect::<Vec<String>>()
                    .into(),
            ),
        ])
    }

    #[tokio::test]
    async fn a_metered_project_sends_no_attribute_filter_even_with_a_stored_allowlist() {
        // Saving `metered` keeps the allowlist the project had at
        // `queryable`. A historical Cloud-window read must still send none of
        // those keys' values: consent ended with the downgrade.
        use sea_orm::MockDatabase;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![
                    allowlist_row(7, CloudTelemetryFidelity::Metered, &["url.path"]),
                    allowlist_row(8, CloudTelemetryFidelity::Queryable, &["url.path"]),
                ]])
                .into_connection(),
        );
        let service = TelemetryWriteModeService::new(db);
        let allowlists = service.cloud_attribute_allowlists(&[7, 8]).await.unwrap();
        assert!(
            allowlists.get(&7).is_none_or(|keys| keys.is_empty()),
            "a metered project must expose no Cloud attribute keys: {allowlists:?}"
        );
        assert_eq!(
            allowlists.get(&8).map(|keys| keys.contains("url.path")),
            Some(true),
            "a queryable project keeps its allowlist: {allowlists:?}"
        );
    }

    fn interval(
        id: i64,
        mode: CloudTelemetryWriteMode,
        from_mins_ago: i64,
        to_mins_ago: Option<i64>,
    ) -> write_intervals::Model {
        let now = Utc::now();
        write_intervals::Model {
            id,
            project_id: 7,
            signal_group: TelemetrySignalGroup::Spans,
            mode,
            effective_from: now - ChronoDuration::minutes(from_mins_ago),
            effective_to: to_mins_ago.map(|mins| now - ChronoDuration::minutes(mins)),
            reason: TelemetryWriteIntervalReason::Operator,
        }
    }

    fn mins_ago(mins: i64) -> DBDateTime {
        Utc::now() - ChronoDuration::minutes(mins)
    }

    // ── §8: window resolution never merges two sources ───────────────────

    #[test]
    fn a_project_with_no_ledger_reads_locally() {
        // A project that never cut over has always written locally. Inventing a
        // Cloud interval for it would send the query to a store that has never
        // held one of its spans and return a confident, empty answer.
        let resolution = resolve_window(&[], mins_ago(60), Utc::now());
        assert_eq!(resolution.source, CloudTelemetryWriteMode::Local);
        assert!(resolution.window_clamped_at.is_none());
    }

    #[test]
    fn a_window_inside_one_interval_is_not_clamped() {
        let intervals = vec![interval(1, CloudTelemetryWriteMode::Cloud, 240, None)];
        let resolution = resolve_window(&intervals, mins_ago(60), Utc::now());

        assert_eq!(resolution.source, CloudTelemetryWriteMode::Cloud);
        assert!(
            resolution.window_clamped_at.is_none(),
            "a window that does not straddle must not report a clamp"
        );
    }

    #[test]
    fn a_window_straddling_two_modes_is_clamped_to_the_newest() {
        // The single most important behaviour in §8: the answer names one
        // source and says exactly where it stopped, rather than stitching two
        // stores into one page the badge cannot label.
        let intervals = vec![
            interval(1, CloudTelemetryWriteMode::Local, 240, Some(120)),
            interval(2, CloudTelemetryWriteMode::Cloud, 120, None),
        ];
        let resolution = resolve_window(&intervals, mins_ago(200), Utc::now());

        assert_eq!(resolution.source, CloudTelemetryWriteMode::Cloud);
        let clamped = resolution
            .window_clamped_at
            .expect("a straddle must report where it was cut");
        assert_eq!(clamped, intervals[1].effective_from);
        assert_eq!(
            resolution.from, clamped,
            "the served window must start at the clamp, not at the request"
        );
    }

    #[test]
    fn a_window_entirely_in_the_older_interval_serves_that_one() {
        let intervals = vec![
            interval(1, CloudTelemetryWriteMode::Local, 240, Some(120)),
            interval(2, CloudTelemetryWriteMode::Cloud, 120, None),
        ];
        let resolution = resolve_window(&intervals, mins_ago(220), mins_ago(180));

        assert_eq!(resolution.source, CloudTelemetryWriteMode::Local);
        assert!(resolution.window_clamped_at.is_none());
    }

    #[test]
    fn two_adjacent_intervals_of_the_same_mode_are_not_a_straddle() {
        // An operator who flipped away and back, or a quota fallback that
        // resolved, produces several intervals with the same destination.
        // Clamping there would truncate a query for no reason at all.
        let intervals = vec![
            interval(1, CloudTelemetryWriteMode::Local, 240, Some(180)),
            interval(2, CloudTelemetryWriteMode::Local, 180, None),
        ];
        let resolution = resolve_window(&intervals, mins_ago(220), Utc::now());

        assert_eq!(resolution.source, CloudTelemetryWriteMode::Local);
        assert!(resolution.window_clamped_at.is_none());
    }

    #[test]
    fn a_straddle_across_three_intervals_still_names_exactly_one_source() {
        let intervals = vec![
            interval(1, CloudTelemetryWriteMode::Local, 300, Some(240)),
            interval(2, CloudTelemetryWriteMode::Cloud, 240, Some(60)),
            interval(3, CloudTelemetryWriteMode::Local, 60, None),
        ];
        let resolution = resolve_window(&intervals, mins_ago(280), Utc::now());

        assert_eq!(resolution.source, CloudTelemetryWriteMode::Local);
        assert_eq!(
            resolution.window_clamped_at,
            Some(intervals[2].effective_from)
        );
    }

    #[test]
    fn the_clamp_never_moves_the_window_start_backwards() {
        // If the request already begins inside the newest interval there is
        // nothing to clamp *to* — reporting the interval's start would widen
        // the window the caller asked for.
        let intervals = vec![
            interval(1, CloudTelemetryWriteMode::Local, 240, Some(120)),
            interval(2, CloudTelemetryWriteMode::Cloud, 120, None),
        ];
        let resolution = resolve_window(&intervals, mins_ago(30), Utc::now());

        assert_eq!(resolution.source, CloudTelemetryWriteMode::Cloud);
        assert!(resolution.window_clamped_at.is_none());
        assert!(resolution.from >= intervals[1].effective_from);
    }

    // ── §7b: suspension mapping ──────────────────────────────────────────

    #[test]
    fn each_suspension_opens_the_ledger_interval_that_explains_it() {
        assert_eq!(
            CloudWriteSuspension::QuotaExhausted.interval_reason(),
            TelemetryWriteIntervalReason::QuotaExhausted
        );
        assert_eq!(
            CloudWriteSuspension::CredentialRejected.interval_reason(),
            TelemetryWriteIntervalReason::CredentialRejected
        );
    }

    #[test]
    fn only_a_real_suspension_counts_as_suspended() {
        assert!(!CloudWriteSuspension::None.is_suspended());
        assert!(CloudWriteSuspension::QuotaExhausted.is_suspended());
        assert!(CloudWriteSuspension::CredentialRejected.is_suspended());
    }

    #[test]
    fn an_unknown_suspension_discriminant_reads_as_not_suspended() {
        // The atomic is a `u8`; an out-of-range value must never be read as a
        // suspension nobody can clear.
        assert_eq!(
            CloudWriteSuspension::from_u8(200),
            CloudWriteSuspension::None
        );
    }

    // ── The gate's messages ──────────────────────────────────────────────

    #[test]
    fn each_refusal_names_a_different_prerequisite_and_its_fix() {
        // Three unrelated fixes. An operator who reads a generic "cannot enable"
        // has to guess which of the three they need.
        let fidelity = TelemetryWriteModeError::FidelityTooLow {
            project_id: 7,
            project_slug: "storefront".to_string(),
            fidelity: CloudTelemetryFidelity::Metered,
        }
        .to_string();
        assert!(fidelity.contains("queryable"), "{fidelity}");
        assert!(
            fidelity.contains("project 7") || fidelity.contains("Project 7"),
            "{fidelity}"
        );

        let unlinked = TelemetryWriteModeError::NotLinked {
            project_id: 7,
            setup_path: CLOUD_SETUP_PATH,
        }
        .to_string();
        assert!(unlinked.contains("not linked"), "{unlinked}");
        assert!(unlinked.contains(CLOUD_SETUP_PATH), "{unlinked}");

        let switched_off = TelemetryWriteModeError::TelemetryExportDisabled {
            project_id: 7,
            setup_path: CLOUD_SETUP_PATH,
        }
        .to_string();
        assert!(switched_off.contains("switched off"), "{switched_off}");
        assert!(switched_off.contains(CLOUD_SETUP_PATH), "{switched_off}");

        // All three must be distinguishable from each other, not just non-empty.
        assert_ne!(fidelity, unlinked);
        assert_ne!(unlinked, switched_off);
        assert_ne!(fidelity, switched_off);
    }

    #[test]
    fn a_straddle_is_still_detected_when_the_older_interval_is_far_back() {
        // The reason `resolve_read_window` fetches by *range* rather than by a
        // `LIMIT`-bounded newest-first list. Quota suspend/resume opens and
        // closes intervals on its own (§7b), so a project on a flapping
        // allowance accumulates hundreds without anyone touching a setting. Past
        // a limit, the oldest ones fall out of the fetched set — and a window
        // that genuinely straddles the cutover then looks like it sits inside
        // the newest interval, so it is served from Cloud, *unclamped*, as a
        // complete answer for a period that predates the cutover.
        let mut intervals = vec![interval(
            1,
            CloudTelemetryWriteMode::Local,
            100_000,
            Some(600),
        )];
        // 300 short `cloud` intervals since, of the shape a flapping quota
        // produces — more than any fixed `LIMIT` this code used to apply.
        for i in 0..300 {
            let from = 600 - i * 2;
            intervals.push(interval(
                2 + i,
                CloudTelemetryWriteMode::Cloud,
                from,
                if i == 299 { None } else { Some(from - 1) },
            ));
        }

        let resolution = resolve_window(&intervals, mins_ago(90_000), Utc::now());
        assert_eq!(resolution.source, CloudTelemetryWriteMode::Cloud);
        assert!(
            resolution.window_clamped_at.is_some(),
            "a window reaching back into the pre-cutover local interval must be clamped, \
             however many intervals the project has accumulated since"
        );
    }

    #[test]
    fn the_sentinel_the_read_decorator_uses_for_an_unbounded_window_is_not_bound_verbatim() {
        // `CloudRoutedOtelStorage` passes `MIN_UTC` to mean "everything you
        // have". PostgreSQL cannot hold it, and binding it would turn every
        // unbounded trace query into a ledger read failure — which resolves to
        // *local*, so a Cloud-primary project's traces would come back silently
        // empty.
        assert!(bindable_instant(DBDateTime::MIN_UTC).is_none());
        assert!(bindable_instant(DBDateTime::MAX_UTC).is_none());
        let now = Utc::now();
        assert_eq!(bindable_instant(now), Some(now));
    }

    #[test]
    fn the_queued_span_refusal_names_the_depth_and_where_to_watch_it() {
        // "Try again later" with no number is a dead end. The operator needs to
        // know whether they are waiting on twelve spans or on a queue that is
        // not moving.
        let message = TelemetryWriteModeError::FidelityDowngradeBlockedByQueuedSpans {
            project_id: 7,
            requested: CloudTelemetryFidelity::Metered,
            queued_spans: 4_096,
            spill_blocked_reason: "the local span store did not accept them",
        }
        .to_string();

        assert!(message.contains("4096"), "{message}");
        assert!(message.contains("Project 7"), "{message}");
        assert!(
            message.contains("would not stop them being sent"),
            "the refusal must say why lowering the fidelity now is not enough: {message}"
        );
        assert!(
            message.contains("status page"),
            "must point at where the queue depth is visible: {message}"
        );
    }

    #[test]
    fn the_two_downgrade_refusals_are_distinguishable() {
        // They have different fixes: one is "change the write mode", the other
        // is "wait". A shared message would send an operator to change a setting
        // that is already correct.
        let by_mode = TelemetryWriteModeError::FidelityDowngradeBlockedByWriteMode {
            project_id: 7,
            project_slug: "storefront".to_string(),
            requested: CloudTelemetryFidelity::Metered,
        }
        .to_string();
        let by_queue = TelemetryWriteModeError::FidelityDowngradeBlockedByQueuedSpans {
            project_id: 7,
            requested: CloudTelemetryFidelity::Metered,
            queued_spans: 3,
            spill_blocked_reason: "the local span store did not accept them",
        }
        .to_string();
        assert_ne!(by_mode, by_queue);
    }

    #[test]
    fn the_downgrade_refusal_names_the_write_mode_as_the_thing_to_change() {
        let message = TelemetryWriteModeError::FidelityDowngradeBlockedByWriteMode {
            project_id: 7,
            project_slug: "storefront".to_string(),
            requested: CloudTelemetryFidelity::Metered,
        }
        .to_string();

        assert!(
            message.contains("write mode"),
            "must name the write mode, not just refuse: {message}"
        );
        assert!(
            message.contains("`local`"),
            "must say what to set it to: {message}"
        );
        assert!(message.contains("cloud"), "{message}");
    }

    #[test]
    fn a_link_that_cannot_accept_spans_is_recognised_in_every_broken_state() {
        assert!(CloudLinkSnapshot {
            linked: true,
            telemetry_enabled: true,
            credential_rejected: false
        }
        .can_accept_spans());

        for snapshot in [
            CloudLinkSnapshot::default(),
            CloudLinkSnapshot {
                linked: true,
                telemetry_enabled: false,
                credential_rejected: false,
            },
            CloudLinkSnapshot {
                linked: true,
                telemetry_enabled: true,
                credential_rejected: true,
            },
        ] {
            assert!(
                !snapshot.can_accept_spans(),
                "{snapshot:?} must not be treated as able to accept spans"
            );
        }
    }
}
