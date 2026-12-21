// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The object a running instance holds.
//!
//! Owns the link state, the spool and the HTTP client, and exposes the two
//! operations the rest of the instance needs: [`CloudLink::record`], which must
//! never block or fail, and [`CloudLink::flush`], which a background task calls
//! on an interval.
//!
//! # Why `record` cannot fail
//!
//! It is called from wherever the instance already produces telemetry. If it
//! could return an error, every call site would need a decision about what to
//! do — and one of them would eventually decide to propagate it, which would
//! make an outage in *our* backend into an incident in the operator's
//! application. So it takes `&self`, returns `()`, and the worst it can do is
//! silently... no: the worst it can do is *count a drop the operator can see*.

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sqlx::{Connection as _, PgConnection};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

use temps_cloud_protocol::{
    ManagedAiAnalysisRequest, ManagedAiAnalysisResponse, ManagedAiCapability, ManagedAiChatRequest,
    ManagedAiChatResponse, ManagedBackupCapability, ManagedNotificationAccepted,
    ManagedNotificationRequest, NativeSnapshot, NativeSnapshotRequest, SpanRecord,
    WalGObjectCompleted, WalGObjectTarget, WalGObjectTargetRequest, WalGSnapshot,
    WalGSnapshotCompleted, WalGSnapshotRequest,
};
use uuid::Uuid;

use crate::consent::{AttributeConsent, ConsentLookupError, ConsentReprojector};
use crate::spool::{Spool, SpooledSpan};
use crate::state::{EnrollmentState, PendingSubmission};
use crate::status::{LinkStatus, MirrorHealth};
use crate::{BackendUrl, CloudClient, CloudError, CloudFeatureSwitches};

mod destination;
use destination::refuse_origin_change;
pub use destination::LinkedDestination;

/// Spans per shipment. Small enough that one failure loses little progress.
const BATCH_SIZE: usize = 500;
/// Number of producer batches accepted before the mirror starts shedding load.
/// The local telemetry store remains authoritative and is never affected.
const INCOMING_BATCH_CAPACITY: usize = 8;
/// Spans an open [`SubmissionScope`] may hold before it starts shedding.
///
/// Two shipments' worth. A scoped caller offers one batch and drains it before
/// offering the next, so this is headroom rather than a working set, and it
/// bounds what such a caller can cost a 4 GB instance.
const SCOPE_SPOOL_CAPACITY: usize = BATCH_SIZE * 2;
#[cfg(not(test))]
const STATE_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const STATE_WRITE_TIMEOUT: Duration = Duration::from_millis(100);
/// How long a mirror flush waits for the projects' current consent. The read
/// runs while the flush lock is held, so a stalled database must not hold
/// back outbox and scoped shipments behind it.
#[cfg(not(test))]
pub(crate) const CONSENT_READ_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
pub(crate) const CONSENT_READ_TIMEOUT: Duration = Duration::from_secs(1);

/// What a flush attempt did. Returned so a caller can log or schedule backoff.
#[derive(Debug, Clone, PartialEq)]
pub enum FlushOutcome {
    /// Nothing buffered.
    Idle,
    /// Not linked, so there is nothing to mirror to.
    NotLinked,
    Shipped {
        spans: usize,
    },
    /// Kept for a later attempt.
    Retained {
        spans: usize,
        reason: String,
    },
    /// Shipment needs operator action, but the batch remains retained.
    Blocked {
        spans: usize,
        reason: String,
    },
    /// A submission scope only: the link was re-enrolled, reconfigured or had
    /// telemetry export switched off since the scope was opened. Its spans were
    /// projected for the previous link (their pseudonyms are keyed by its
    /// credential), so they were discarded unsent, and the scope sends nothing
    /// more. Its caller opens a new scope to continue.
    LinkChanged {
        spans: usize,
    },
}

/// Why Cloud-primary projects are being handed back to local span storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudFallbackReason {
    /// `DELETE /cloud` — the operator disconnected the instance.
    Disconnected,
    /// The Cloud telemetry feature switch was turned off.
    TelemetryDisabled,
}

/// The instance's Cloud-primary write-mode owner, called when the link goes
/// away (ADR-041 §7c).
///
/// # Why this is a trait on the link rather than a call in `temps-cloud`
///
/// The write mode, its ledger and the durable outbox all live in `temps-otel`,
/// which depends on this crate and not the other way round. The link is the one
/// object both sides already hold, so it is where the "the link is going away"
/// event can be delivered without inverting that dependency or making this
/// crate know what a project is.
///
/// The implementation is registered at startup and is absent on an instance
/// that never wires Cloud-primary writes, in which case a disconnect has
/// nothing to undo.
#[async_trait::async_trait]
pub trait CloudTelemetryFallback: Send + Sync {
    /// Hand every Cloud-primary project back to local span storage, and spill
    /// whatever is still queued into the local store rather than dropping it.
    ///
    /// Must be idempotent: it is called on disconnect and again, at most once,
    /// by the outbox worker after a feature-switch change.
    ///
    /// Returns how many projects' declared write mode was actually rewritten.
    /// The disconnect path reports that number back to the operator when the
    /// Cloud-side revoke afterwards fails: the flip is deliberately not undone
    /// (local storage is always safe), but a failed disconnect that silently
    /// changed several projects' settings is exactly the kind of thing a
    /// self-hosted operator has nobody to ask about.
    ///
    /// An error means the projects' write mode could not be rewritten. The
    /// disconnect then stops before anything is revoked, and a feature-switch
    /// fallback is queued again, rather than reporting success with project
    /// rows still claiming Cloud-primary.
    async fn revert_to_local(
        &self,
        reason: CloudFallbackReason,
    ) -> Result<usize, CloudFallbackFailed>;
}

/// [`CloudTelemetryFallback::revert_to_local`] could not rewrite the
/// Cloud-primary projects' write mode.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{detail}")]
pub struct CloudFallbackFailed {
    pub detail: String,
}

/// Holds [`CloudLink::is_disconnecting`] set for the part of a revoke that
/// awaits, and clears it however that part ends — an error, or the request
/// being dropped midway — unless the revoke succeeded (the credential is then
/// about to be forgotten, which clears it). A flag left set would refuse every
/// switch to Cloud-primary and every activation until a restart.
struct DisconnectingGuard<'a> {
    flag: &'a AtomicBool,
    keep: bool,
}

impl<'a> DisconnectingGuard<'a> {
    fn set(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self { flag, keep: false }
    }
}

impl Drop for DisconnectingGuard<'_> {
    fn drop(&mut self) {
        if !self.keep {
            self.flag.store(false, Ordering::Release);
        }
    }
}

/// A disconnect whose Cloud-primary projects are back on local storage and
/// whose credential is not revoked yet; see [`CloudLink::prepare_disconnect`].
pub struct PreparedDisconnect<'a> {
    link: &'a CloudLink,
    disconnecting: DisconnectingGuard<'a>,
    reverted: usize,
    reverted_since_first_attempt: usize,
}

impl PreparedDisconnect<'_> {
    /// How many projects were switched back to local span storage.
    pub fn projects_reverted(&self) -> usize {
        self.reverted
    }

    /// How many projects this disconnect has switched back to local span
    /// storage, counting earlier attempts that stopped before the credential
    /// was forgotten. A retry finds those projects already local and reverts
    /// none itself; this is what it reports.
    pub fn projects_reverted_since_first_attempt(&self) -> usize {
        self.reverted_since_first_attempt
    }

    /// Revoke the credential at its issuing backend. Local state is left for
    /// the caller to forget once this succeeds (see [`CloudLink::revoke`]).
    pub async fn revoke(mut self) -> Result<(), CloudError> {
        let outcome = self.link.revoke_credential().await;
        // A revoked credential, or one Cloud already rejects (the caller
        // treats it as revoked and forgets it), is about to be forgotten,
        // which clears the flag. Anything else leaves the credential live and
        // the disconnect not happening, so the guard clears it now.
        self.disconnecting.keep = matches!(outcome, Ok(()) | Err(CloudError::CredentialRejected));
        let reverted = self.reverted;
        if let Err(error) = &outcome {
            if reverted > 0 {
                // The projects stay local: running the fallback before the
                // revoke is what guarantees there is never a window in which
                // the credential is gone and projects still believe they are
                // Cloud-primary. What is not acceptable is doing it quietly.
                tracing::error!(
                    projects = reverted,
                    %error,
                    "Temps Cloud could not be told to revoke this instance's credential, but \
                     {reverted} project(s) had already been switched back to storing spans on \
                     this instance. Nothing is lost — their spans are on this machine — but that \
                     change was kept. If you did not mean to disconnect, set those projects back \
                     to Cloud-primary in their project settings once the link is healthy again."
                );
            }
        }
        outcome
    }
}

/// What a Cloud-primary outbox shipment did (ADR-041 §3).
///
/// Deliberately a separate type from [`FlushOutcome`] even though the variants
/// rhyme. The two paths settle differently — `flush` owns its queue and this
/// one does not — and collapsing them would let a caller ack an outbox row on
/// an outcome that only ever meant "the spool kept it".
#[derive(Debug, Clone, PartialEq)]
pub enum OutboxShipOutcome {
    /// Nothing was offered.
    Idle,
    /// Not linked, or telemetry export is switched off. The rows stay pending;
    /// the write-mode fallback (ADR-041 §7) is what resolves this, not a retry.
    NotLinked,
    Shipped {
        spans: usize,
        /// Cloud accepted the batch but the tenant is degraded — over quota and
        /// sampling, most importantly. Under Cloud-primary writes this is not
        /// informational: sampling would be sampling away the only copy, so the
        /// caller must act on it (ADR-041 §7b).
        warning: Option<temps_cloud_protocol::Unavailable>,
    },
    /// Transient failure. Retry on the backoff curve.
    Retained { spans: usize, reason: String },
    /// Refused for a reason retrying cannot fix. The rows are still kept —
    /// never infer from a 4xx that a customer's telemetry is disposable.
    Blocked { spans: usize, reason: String },
    /// The projects' current consent could not be read in time, so nothing
    /// was offered. Not a delivery failure: the attempt should be given back.
    ConsentUnavailable { spans: usize, reason: String },
    /// Some of the batch's projects may no longer send queryable spans (their
    /// fidelity was lowered, or they are gone), so nothing was offered. A
    /// Cloud-primary row holds the only copy of its span: sending a metered
    /// placeholder and settling the row would lose it, so the caller writes
    /// these projects' queued spans back to local storage instead.
    NotQueryable { spans: usize, project_ids: Vec<i32> },
    /// Some rows were queued under a different credential than the one the
    /// link holds now: they were left queued when the instance disconnected,
    /// or the credential was renewed since. Nothing was offered. A queued row
    /// is never re-keyed to another credential; the caller writes exactly
    /// these rows back to local storage. Rows of the same projects queued
    /// under the current credential are not among them and stay queued.
    DestinationChanged {
        spans: usize,
        /// Positions, in the claimed batch, of the rows queued under another
        /// credential.
        stale_rows: Vec<usize>,
    },
}

struct IncomingBatch {
    generation: u64,
    spans: Vec<SpooledSpan>,
}

struct PostgresStateWrite {
    ciphertext: String,
    response: SyncSender<Result<(), String>>,
}

enum StatePersistence {
    Local,
    Postgres(SyncSender<PostgresStateWrite>),
}

/// Refused because a submission scope is already open on this link.
///
/// Scoped submissions are deliberately serialized: two of them would
/// reintroduce exactly the counter conflation a scope exists to remove, and
/// ADR-041 §3b forbids concurrent in-flight submissions from one instance until
/// Cloud confirms `/v1/telemetry`'s idempotency and metering tolerate them.
#[derive(Debug, thiserror::Error)]
#[error(
    "a Temps Cloud submission scope is already open on this link; only one \
     scoped submission may be in flight at a time, so wait for the running one \
     to finish and retry"
)]
pub struct SubmissionScopeBusy;

/// Why [`CloudLink::submission_scope_for_credential`] would not open a scope.
#[derive(Debug, thiserror::Error)]
pub enum CredentialScopeRefused {
    #[error(transparent)]
    Busy(#[from] SubmissionScopeBusy),
    /// Not linked, or a disconnect is under way.
    #[error(
        "this instance is not linked to Temps Cloud (or is disconnecting), so no \
         submission scope was opened for the credential issued at {expected}"
    )]
    NotLinked { expected: String },
    /// The link holds another credential than the one the work was approved
    /// for: it was disconnected and enrolled again in the meantime.
    #[error(
        "the Temps Cloud link now holds the credential issued at {current}, not the one \
         issued at {expected} this work was approved for, so no submission scope was \
         opened"
    )]
    CredentialChanged { expected: String, current: String },
}

/// A credential as an error message names it: when it was issued, never the
/// secret.
fn describe_issued_at(issued_at: Option<chrono::DateTime<chrono::Utc>>) -> String {
    issued_at
        .map(|at| at.to_rfc3339())
        .unwrap_or_else(|| "an unrecorded time".to_string())
}

/// What a successful [`CloudLink::enroll`] actually did to this instance's link.
///
/// # Why this exists
///
/// `enroll` is not first-time-only, and must not become so: overwriting the
/// token on an instance that is already linked is the *only* way an operator
/// recovers from `CredentialRejected` after a credential is revoked or rotated
/// at the backend. So "enrollment succeeded" and "this instance just became
/// linked" are different facts, and until this type existed there was no way to
/// tell them apart from the outside.
///
/// That mattered because enrollment carries automatic side effects, and one of
/// them spends money: ADR-042's purchase-triggered activation switches every
/// local-mode project to Cloud-primary and ships its history. Firing that on
/// every successful enroll means an operator re-authenticating a link they have
/// had for months silently re-activates projects they deliberately kept local
/// after the first activation — a decision they made once and cannot see being
/// undone.
///
/// # An organization change is never an enrollment
///
/// A linked instance only re-enrolls for the organization it is linked to.
/// A code for another organization is refused with
/// [`CloudError::LinkedToDifferentOrganization`]: switching organization goes
/// through disconnect, which hands every Cloud-primary project back to local
/// storage, spills what is queued and aborts the bulk activation job, so
/// nothing approved or queued for one organization can reach the next. The
/// enrollment after that disconnect is a [`Self::First`].
///
/// Targeted reconnect is explicit because a replacement installation has no
/// local token or tenant even though Cloud already holds the instance and its
/// history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrollmentKind {
    /// No credential was held before this call: the link is new.
    First,
    /// A targeted code reattached this installation to an existing Cloud
    /// identity. Cloud already holds this instance's history, so purchase-time
    /// activation must not run again.
    Reconnected { instance_id: Uuid },
    /// A credential was already held for this same organization: credential
    /// recovery, not a new link.
    ReEnrolled { tenant_id: Uuid },
}

impl EnrollmentKind {
    /// Classify an enrollment, or refuse one that would move a linked
    /// instance to another organization.
    ///
    /// The organization is compared by id, never inferred from the
    /// credential. A linked instance that recorded no organization cannot be
    /// shown to be the same one, so it is refused too: disconnecting first is
    /// always possible, while guessing wrong would carry one organization's
    /// queued telemetry and approved spend into another's account.
    fn classify(
        was_linked: bool,
        previous_tenant_id: Option<Uuid>,
        new_tenant_id: Uuid,
        requested_instance_id: Uuid,
        returned_instance_id: Option<Uuid>,
        reconnected: bool,
    ) -> Result<Self, CloudError> {
        if was_linked {
            return match previous_tenant_id {
                Some(previous) if previous == new_tenant_id => Ok(Self::ReEnrolled {
                    tenant_id: new_tenant_id,
                }),
                linked_tenant_id => Err(CloudError::LinkedToDifferentOrganization {
                    linked_tenant_id,
                    requested_tenant_id: new_tenant_id,
                }),
            };
        }
        if reconnected
            || returned_instance_id.is_some_and(|instance_id| instance_id != requested_instance_id)
        {
            return Ok(Self::Reconnected {
                instance_id: returned_instance_id.unwrap_or(requested_instance_id),
            });
        }
        Ok(Self::First)
    }

    /// Whether this enrollment established a link that did not exist before.
    ///
    /// The single question every side effect that belongs to *linking* should
    /// ask, so no caller has to re-derive it.
    pub fn establishes_new_link(&self) -> bool {
        matches!(self, Self::First)
    }

    /// A stable, greppable name for logs and audit records.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::First => "first",
            Self::Reconnected { .. } => "reconnected",
            Self::ReEnrolled { .. } => "re_enrolled",
        }
    }
}

/// A successful enrollment: what it did, and which credential it left.
///
/// `credential_issued_at` names the credential this enrollment installed. A
/// side effect the enrollment authorizes (the purchase-triggered activation)
/// carries it, so work started on its behalf is refused if the link holds a
/// different credential by the time that work is queued or runs — a
/// disconnect and a new enrollment in between included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Enrollment {
    pub kind: EnrollmentKind,
    pub credential_issued_at: chrono::DateTime<chrono::Utc>,
}

/// Clears a flag when dropped, so every return path of the function holding
/// it resets the flag.
struct ClearOnDrop<'a>(&'a AtomicBool);

impl Drop for ClearOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// What [`CloudLink::enroll_if_unlinked`] did.
///
/// Distinguishes the two ways of "not enrolling" because they leave the
/// backend in different states, and the caller has to tell the operator which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstLinkEnrollment {
    /// No credential was held; the code was redeemed and this instance now
    /// holds the resulting link. Carries the kind so callers can distinguish a
    /// genuinely fresh link from a targeted reconnect.
    Established(Enrollment),
    /// A credential was already held when the call started. The code was
    /// **not** sent to the backend; nothing changed anywhere.
    AlreadyLinked,
    /// The instance was unlinked when the call started, but another enrollment
    /// completed while this code was being redeemed. That link stands; the
    /// credential returned for this code was discarded unused. The backend
    /// **has** consumed the code, so its console may now show a link to the
    /// code's tenant that this instance does not hold.
    LostRaceToConcurrentEnrollment,
}

/// The queue behind an open [`SubmissionScope`].
///
/// Owned by [`CloudLink`] rather than by the handle so every path that must
/// forget exportable data — a telemetry-export revocation, a disconnect, an
/// origin change — can clear it exactly as it clears the mirror spool. A
/// scope's spans are customer data under the same consent rules as any other.
struct ScopedSubmission {
    spool: Spool,
    /// Kept across retries so a resubmission reuses its `submission_id` and
    /// Cloud's idempotency still covers it.
    pending: Option<PendingSubmission>,
    /// The link generation the scope was opened under. Its caller projects
    /// spans for that link, so a flush under any other generation sends none
    /// of them.
    opened_for: u64,
}

impl ScopedSubmission {
    fn new(opened_for: u64) -> Self {
        Self {
            spool: Spool::with_limits(SCOPE_SPOOL_CAPACITY, crate::spool::DEFAULT_CAPACITY_BYTES),
            pending: None,
            opened_for,
        }
    }

    /// Spans offered to this scope that Cloud has not acknowledged yet.
    fn queued(&self) -> usize {
        self.spool.len()
            + self
                .pending
                .as_ref()
                .map_or(0, |pending| pending.spans.len())
    }

    fn clear(&mut self) {
        self.spool.clear();
        self.pending = None;
    }
}

pub struct CloudLink {
    state: RwLock<Option<EnrollmentState>>,
    /// Present when a state file existed but could not be decoded. Mutations
    /// stay blocked so recoverable credentials are never overwritten.
    unreadable_state_path: Option<String>,
    outbound_blocked_reason: RwLock<Option<String>>,
    incoming_tx: mpsc::Sender<IncomingBatch>,
    incoming_rx: Mutex<mpsc::Receiver<IncomingBatch>>,
    incoming_spans: AtomicUsize,
    incoming_dropped: AtomicU64,
    linked: AtomicBool,
    spool: Mutex<Spool>,
    /// The active submission stays here until a matching full acknowledgement
    /// arrives, preserving its id across retries.
    pending: Mutex<Option<PendingSubmission>>,
    /// The queue of the one open [`SubmissionScope`], if any (ADR-042 §2).
    ///
    /// `Some` is also the claim: [`CloudLink::submission_scope`] refuses while
    /// it is set, and dropping the handle clears it.
    scoped_submission: Mutex<Option<ScopedSubmission>>,
    health: RwLock<MirrorHealth>,
    state_path: PathBuf,
    agent_version: String,
    /// Set when the backend refuses our token. Distinct from mirror health:
    /// this one needs the operator, not time.
    credential_rejected: AtomicBool,
    /// Set from the moment [`Self::revoke`] starts handing Cloud-primary
    /// projects back to local storage until [`Self::disconnect`] forgets the
    /// credential (or the revoke fails). The link is still linked in that
    /// window, so this is what stops a project being switched *to* Cloud
    /// after the fallback has already collected the ones it reverts.
    disconnecting: AtomicBool,
    generation: AtomicU64,
    /// Every telemetry revocation advances this channel. Flushes subscribe
    /// before starting I/O so disabling export drops the active HTTP future.
    telemetry_revocations: watch::Sender<u64>,
    flush_lock: tokio::sync::Mutex<()>,
    allow_loopback_development: bool,
    telemetry_enabled: AtomicBool,
    backups_enabled: AtomicBool,
    /// Whether a Cloud-managed backup destination (`s3_sources.managed_by_cloud`)
    /// currently exists on this instance. Kept in sync by the owner of that row
    /// (`temps-cloud`'s `CloudService`), which is the only writer of it.
    ///
    /// This is *not* a consent switch — [`CloudLink::backups_enabled`] is. It
    /// records a physical fact: backups written by this instance are landing in
    /// a bucket Cloud owns, using a credential Cloud vended. Once that is true,
    /// registering those objects with Cloud is mandatory bookkeeping rather than
    /// an export, because the alternative is objects sitting in Cloud storage
    /// that no Cloud record points at — invisible in the dashboard, unusable for
    /// restore, and impossible for the operator to notice.
    managed_backup_destination: AtomicBool,
    notifications_enabled: AtomicBool,
    /// ADR-045 §5: `cloud.console_access_enabled` consent. Read by
    /// [`CloudLink::feature_switches`] the same way as the three switches
    /// above; the `watch::Sender<bool>` a console-proxy worker actually
    /// blocks on lives on `temps-cloud`'s `CloudService`, not here, because
    /// only that layer needs `.changed()` semantics.
    console_access_enabled: AtomicBool,
    encryption: Option<Arc<temps_core::EncryptionService>>,
    state_persistence: StatePersistence,
    /// A timed-out PostgreSQL write may still commit after the caller returns.
    /// Once that outcome is uncertain, every later mutation must fail rather
    /// than reorder state around the late commit.
    persistence_poisoned: AtomicBool,
    /// ADR-041 §7c. Set once at startup by whoever owns the write mode.
    telemetry_fallback: RwLock<Option<Arc<dyn CloudTelemetryFallback>>>,
    /// Reads the projects' current attribute consent, applied to every mirror
    /// batch before it is sent (ADR-040 §10). Until the host registers one,
    /// mirror batches ship with no attributes rather than unchecked.
    consent: RwLock<Option<Arc<dyn ConsentReprojector>>>,
    /// How many projects the most recent fallback handed back to local span
    /// storage.
    ///
    /// Read by the disconnect path when the Cloud-side revoke afterwards fails,
    /// so the error can name the settings change that already happened instead
    /// of leaving the operator to discover it in project settings later.
    telemetry_reverted_projects: AtomicUsize,
    /// Projects switched back to local span storage by disconnect attempts
    /// since the last completed disconnect. An attempt that stops after its
    /// fallback (a later step failed) leaves them local; the retry reverts
    /// none itself and reports this instead. Cleared by [`CloudLink::disconnect`].
    disconnect_reverted_projects: AtomicUsize,
    /// Counts telemetry-export switch-offs, so the outbox worker can run the
    /// (async) fallback that [`CloudLink::set_feature_switches`] cannot run
    /// itself. A fallback is owed while this is ahead of
    /// `telemetry_fallback_completed`.
    ///
    /// Correctness does not depend on how quickly this is observed: the ingest
    /// path checks `telemetry_enabled()` directly, so local span writes have
    /// already resumed by the time this is read. What the fallback adds is the
    /// ledger entry and the spill of anything still queued.
    telemetry_fallback_requested: AtomicU64,
    /// The switch-off count the last successful fallback covered.
    ///
    /// Kept apart from the request count, rather than clearing a flag before
    /// the run, so a fallback stays owed (and
    /// [`CloudLink::telemetry_fallback_pending`] stays true) until one
    /// succeeds. Switching a project to Cloud-primary is refused meanwhile, so
    /// a retry that runs after export was switched back on reverts only the
    /// projects that were Cloud-primary when it was switched off, never one an
    /// operator chose afterwards.
    telemetry_fallback_completed: AtomicU64,
    /// Taken for writing by an enrollment while it replaces the credential,
    /// and for reading through [`CloudLink::hold_credential`] by work that
    /// checks the credential and then commits on its strength (a bulk
    /// activation job's switch to Cloud-primary), so a renewal cannot land
    /// between the check and the commit.
    credential_change: Arc<tokio::sync::RwLock<()>>,
}

/// Keeps the link's credential from being replaced while it is held; see
/// [`CloudLink::hold_credential`].
pub struct CredentialHold {
    _guard: tokio::sync::OwnedRwLockReadGuard<()>,
}

impl CloudLink {
    /// Load from disk. An unlinked or absent state is a normal outcome, not an
    /// error — most instances never connect anything.
    pub fn load(data_dir: PathBuf, agent_version: impl Into<String>) -> Self {
        Self::load_inner(data_dir, agent_version, false, None)
    }

    pub fn load_encrypted(
        data_dir: PathBuf,
        agent_version: impl Into<String>,
        encryption: Arc<temps_core::EncryptionService>,
    ) -> Self {
        Self::load_inner(data_dir, agent_version, false, Some(encryption))
    }

    /// Load Cloud credentials from PostgreSQL for a replaceable stateless
    /// control plane. PostgreSQL is authoritative after an optional one-time
    /// migration from the encrypted local state file.
    pub async fn load_encrypted_postgres(
        data_dir: PathBuf,
        agent_version: impl Into<String>,
        encryption: Arc<temps_core::EncryptionService>,
        db: Arc<DatabaseConnection>,
        database_url: String,
        allow_loopback_development: bool,
    ) -> Result<Self, crate::state::StateError> {
        const LOCATION: &str = "PostgreSQL stateless_cloud_link_state";
        let row = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT ciphertext FROM stateless_cloud_link_state WHERE id = 1".to_string(),
            ))
            .await
            .map_err(|error| crate::state::StateError::Database {
                operation: "load stateless Cloud link state",
                reason: error.to_string(),
            })?;
        let state_path = data_dir.join("cloud-link").join("state.json");
        let database_state_missing = row.is_none();
        let state = match row {
            Some(row) => {
                let ciphertext: String = row.try_get("", "ciphertext").map_err(|error| {
                    crate::state::StateError::Database {
                        operation: "decode stateless Cloud link state",
                        reason: error.to_string(),
                    }
                })?;
                Some(EnrollmentState::from_encrypted_ciphertext(
                    &ciphertext,
                    &encryption,
                    LOCATION,
                )?)
            }
            None => EnrollmentState::load_encrypted(&state_path, &encryption)?,
        };

        let (sender, receiver) = sync_channel::<PostgresStateWrite>(1);
        std::thread::Builder::new()
            .name("temps-cloud-state-writer".to_string())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        while let Ok(write) = receiver.recv() {
                            let _ = write.response.send(Err(format!(
                                "could not create Cloud state database runtime: {error}"
                            )));
                        }
                        return;
                    }
                };
                let mut connection = match runtime.block_on(PgConnection::connect(&database_url)) {
                    Ok(connection) => connection,
                    Err(error) => {
                        while let Ok(write) = receiver.recv() {
                            let _ = write.response.send(Err(format!(
                                "could not connect dedicated Cloud state writer: {error}"
                            )));
                        }
                        return;
                    }
                };
                while let Ok(write) = receiver.recv() {
                    let result = runtime.block_on(
                        sqlx::query(
                            "INSERT INTO stateless_cloud_link_state (id, ciphertext, updated_at) \
                             VALUES (1, $1, NOW()) ON CONFLICT (id) DO UPDATE SET \
                             ciphertext = EXCLUDED.ciphertext, updated_at = EXCLUDED.updated_at",
                        )
                        .bind(write.ciphertext)
                        .execute(&mut connection),
                    );
                    let _ = write
                        .response
                        .send(result.map(|_| ()).map_err(|error| error.to_string()));
                }
            })
            .map_err(|error| crate::state::StateError::Database {
                operation: "start stateless Cloud state writer",
                reason: error.to_string(),
            })?;
        let link = Self::from_loaded(
            state.clone(),
            None,
            state_path,
            agent_version.into(),
            allow_loopback_development,
            Some(encryption),
            StatePersistence::Postgres(sender),
        );
        if database_state_missing {
            if let Some(state) = state.as_ref() {
                link.save_state(state)?;
            }
        }
        Ok(link)
    }

    /// Local-test constructor. Production callers must use [`CloudLink::load`].
    pub fn load_for_loopback_development(
        data_dir: PathBuf,
        agent_version: impl Into<String>,
    ) -> Self {
        Self::load_inner(data_dir, agent_version, true, None)
    }

    pub fn load_encrypted_for_loopback_development(
        data_dir: PathBuf,
        agent_version: impl Into<String>,
        encryption: Arc<temps_core::EncryptionService>,
    ) -> Self {
        Self::load_inner(data_dir, agent_version, true, Some(encryption))
    }

    fn load_inner(
        data_dir: PathBuf,
        agent_version: impl Into<String>,
        allow_loopback_development: bool,
        encryption: Option<Arc<temps_core::EncryptionService>>,
    ) -> Self {
        // Credentials live in their own directory; state hardening must never
        // chmod an operator's shared TEMPS_DATA_DIR.
        let state_path = data_dir.join("cloud-link").join("state.json");
        let loaded = encryption.as_ref().map_or_else(
            || EnrollmentState::load(&state_path),
            |encryption| EnrollmentState::load_encrypted(&state_path, encryption),
        );
        let (state, unreadable_state_path) = match loaded {
            Ok(state) => (state, None),
            Err(error) => {
                // Corruption is reported, not silently reset: overwriting would
                // destroy a token the operator may still be able to recover.
                tracing::error!(%error, "link state unreadable; Cloud link mutations are blocked");
                (None, Some(state_path.display().to_string()))
            }
        };
        Self::from_loaded(
            state,
            unreadable_state_path,
            state_path,
            agent_version.into(),
            allow_loopback_development,
            encryption,
            StatePersistence::Local,
        )
    }

    fn from_loaded(
        state: Option<EnrollmentState>,
        unreadable_state_path: Option<String>,
        state_path: PathBuf,
        agent_version: String,
        allow_loopback_development: bool,
        encryption: Option<Arc<temps_core::EncryptionService>>,
        state_persistence: StatePersistence,
    ) -> Self {
        let linked = state.as_ref().is_some_and(EnrollmentState::is_linked);
        let pending_submission = state
            .as_ref()
            .and_then(|state| state.pending_submission.clone());
        let (incoming_tx, incoming_rx) = mpsc::channel(INCOMING_BATCH_CAPACITY);
        let (telemetry_revocations, _) = watch::channel(0);

        Self {
            state: RwLock::new(state),
            unreadable_state_path,
            outbound_blocked_reason: RwLock::new(None),
            incoming_tx,
            incoming_rx: Mutex::new(incoming_rx),
            incoming_spans: AtomicUsize::new(0),
            incoming_dropped: AtomicU64::new(0),
            linked: AtomicBool::new(linked),
            spool: Mutex::new(Spool::with_default_capacity()),
            pending: Mutex::new(pending_submission),
            scoped_submission: Mutex::new(None),
            health: RwLock::new(MirrorHealth::Healthy),
            state_path,
            agent_version,
            credential_rejected: AtomicBool::new(false),
            disconnecting: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            telemetry_revocations,
            flush_lock: tokio::sync::Mutex::new(()),
            allow_loopback_development,
            telemetry_enabled: AtomicBool::new(false),
            backups_enabled: AtomicBool::new(false),
            managed_backup_destination: AtomicBool::new(false),
            notifications_enabled: AtomicBool::new(false),
            console_access_enabled: AtomicBool::new(false),
            encryption,
            state_persistence,
            persistence_poisoned: AtomicBool::new(false),
            telemetry_fallback: RwLock::new(None),
            consent: RwLock::new(None),
            telemetry_reverted_projects: AtomicUsize::new(0),
            disconnect_reverted_projects: AtomicUsize::new(0),
            telemetry_fallback_requested: AtomicU64::new(0),
            telemetry_fallback_completed: AtomicU64::new(0),
            credential_change: Arc::new(tokio::sync::RwLock::new(())),
        }
    }

    /// Register the owner of Cloud-primary write modes (ADR-041 §7c).
    pub fn set_telemetry_fallback(&self, fallback: Arc<dyn CloudTelemetryFallback>) {
        *self
            .telemetry_fallback
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(fallback);
    }

    /// Register where the projects' current Cloud attribute consent is read
    /// (ADR-040 §10).
    pub fn set_consent_source(&self, consent: Arc<dyn ConsentReprojector>) {
        *self
            .consent
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(consent);
    }

    /// The spans of `pending` as they may leave now. With no consent source
    /// registered yet (startup, before the host wires one), every span ships
    /// in the metered shape: the consent could not be checked, and the mirror
    /// is best effort.
    async fn consented_spans(
        &self,
        pending: &PendingSubmission,
    ) -> Result<Vec<SpanRecord>, ConsentLookupError> {
        let source = self
            .consent
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let consent = match source {
            Some(source) => source.current_consent(&pending.projects()).await?,
            None => AttributeConsent::default(),
        };
        Ok(pending.reprojected(&consent, &|domain, value| {
            self.pseudonymize_telemetry_id(domain, value).ok()
        }))
    }

    /// Keep the pending batch of `count` spans for the next attempt and say
    /// why in the mirror's health, so it never reads "all mirrored" while a
    /// batch waits. Spans already dropped stay counted.
    ///
    /// Producer batches accepted while this attempt was in flight are moved
    /// into the spool first, so the stored count includes them (and any
    /// overflow that move causes is counted as dropped): `health` returns this
    /// count as stored until something drops.
    fn retain_pending(&self, count: usize, reason: String) -> FlushOutcome {
        self.drain_incoming();
        let spool = self.spool.lock().unwrap_or_else(|p| p.into_inner());
        let spooled = self.incoming_spans.load(Ordering::Relaxed) + spool.len() + count;
        let dropped = spool
            .dropped()
            .saturating_add(self.incoming_dropped.load(Ordering::Relaxed));
        drop(spool);

        *self.health.write().unwrap_or_else(|p| p.into_inner()) = if dropped > 0 {
            MirrorHealth::Dropping {
                spooled,
                dropped,
                reason: reason.clone(),
            }
        } else {
            MirrorHealth::Buffering {
                spooled,
                reason: reason.clone(),
            }
        };
        FlushOutcome::Retained {
            spans: count,
            reason,
        }
    }

    fn telemetry_fallback(&self) -> Option<Arc<dyn CloudTelemetryFallback>> {
        self.telemetry_fallback
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Run the fallback owed for a telemetry-export switch-off, if any.
    ///
    /// Called by the outbox worker on each cycle. The fallback stays owed until
    /// a run succeeds: a failed run is retried on the next cycle, and a
    /// switch-off that lands while one runs is covered by a later run, because
    /// a run only settles the switch-offs counted before it started.
    pub async fn run_pending_telemetry_fallback(&self) {
        let requested = self.telemetry_fallback_requested.load(Ordering::Acquire);
        if self.telemetry_fallback_completed.load(Ordering::Acquire) >= requested {
            return;
        }
        let Some(fallback) = self.telemetry_fallback() else {
            // Nothing owns Cloud-primary write modes on this instance, so
            // there is nothing to revert. Settled, as before, so switches to
            // Cloud-primary are not refused for a fallback that cannot run.
            self.telemetry_fallback_completed
                .fetch_max(requested, Ordering::AcqRel);
            return;
        };
        match fallback
            .revert_to_local(CloudFallbackReason::TelemetryDisabled)
            .await
        {
            Ok(reverted) => {
                self.telemetry_reverted_projects
                    .store(reverted, Ordering::Release);
                self.telemetry_fallback_completed
                    .fetch_max(requested, Ordering::AcqRel);
            }
            Err(error) => {
                // Still owed: the next outbox cycle retries, rather than
                // leaving project rows claiming Cloud-primary.
                tracing::error!(
                    %error,
                    "Could not switch Cloud-primary projects back to local span storage \
                     after Temps Cloud telemetry export was turned off; retrying on the \
                     next outbox cycle"
                );
            }
        }
    }

    /// Hold off any credential change (an enrollment, including a renewal for
    /// the same organization) until the returned hold is dropped.
    ///
    /// For work that checks [`Self::credential_issued_at`] and then commits
    /// something on its strength: read the credential after taking the hold
    /// and keep the hold until the commit, and a renewal either finished
    /// before the read or waits for the commit. An enrollment waiting for a
    /// hold waits after its Cloud round trip, only to replace the credential.
    pub async fn hold_credential(&self) -> CredentialHold {
        CredentialHold {
            _guard: Arc::clone(&self.credential_change).read_owned().await,
        }
    }

    /// Whether a telemetry-export switch-off still owes its fallback: the
    /// Cloud-primary projects of that moment have not yet all been switched
    /// back to local span storage.
    ///
    /// Switching a project to Cloud-primary is refused while this is true,
    /// even with export switched back on, so the pending fallback cannot
    /// undo a choice made after the switch-off.
    pub fn telemetry_fallback_pending(&self) -> bool {
        self.telemetry_fallback_completed.load(Ordering::Acquire)
            < self.telemetry_fallback_requested.load(Ordering::Acquire)
    }

    /// Projects the most recent fallback handed back to local span storage.
    ///
    /// Zero until one has run. Only meaningful immediately after
    /// [`Self::revoke`] or [`Self::run_pending_telemetry_fallback`]; it is a
    /// last-outcome record for the error path, not a running total.
    pub fn telemetry_projects_reverted(&self) -> usize {
        self.telemetry_reverted_projects.load(Ordering::Acquire)
    }

    fn save_state(&self, state: &EnrollmentState) -> Result<(), crate::state::StateError> {
        if let StatePersistence::Postgres(sender) = &self.state_persistence {
            if self.persistence_poisoned.load(Ordering::Acquire) {
                return Err(crate::state::StateError::Write {
                    path: "PostgreSQL stateless_cloud_link_state".to_string(),
                    reason: "persistence is blocked after an earlier write had an uncertain outcome; restart the control plane before retrying".to_string(),
                });
            }
            let encryption =
                self.encryption
                    .as_ref()
                    .ok_or_else(|| crate::state::StateError::Encryption {
                        path: "PostgreSQL stateless_cloud_link_state".to_string(),
                        operation: "encrypt",
                        reason: "stateless Cloud state requires the installation encryption key"
                            .to_string(),
                    })?;
            let ciphertext = state
                .to_encrypted_ciphertext(encryption, "PostgreSQL stateless_cloud_link_state")?;
            let (response, result) = sync_channel(1);
            sender
                .try_send(PostgresStateWrite {
                    ciphertext,
                    response,
                })
                .map_err(|error| crate::state::StateError::Write {
                    path: "PostgreSQL stateless_cloud_link_state".to_string(),
                    reason: error.to_string(),
                })?;
            let outcome = result.recv_timeout(STATE_WRITE_TIMEOUT).map_err(|error| {
                self.persistence_poisoned.store(true, Ordering::Release);
                crate::state::StateError::Write {
                    path: "PostgreSQL stateless_cloud_link_state".to_string(),
                    reason: format!(
                        "write outcome is uncertain after waiting {STATE_WRITE_TIMEOUT:?}: {error}"
                    ),
                }
            })?;
            return outcome.map_err(|reason| crate::state::StateError::Write {
                path: "PostgreSQL stateless_cloud_link_state".to_string(),
                reason,
            });
        }
        match &self.encryption {
            Some(encryption) => state.save_encrypted(&self.state_path, encryption),
            None => state.save(&self.state_path),
        }
    }

    fn persist_pending(
        &self,
        pending_submission: Option<PendingSubmission>,
    ) -> Result<(), crate::state::StateError> {
        let mut guard = self.state.write().unwrap_or_else(|p| p.into_inner());
        let state = guard
            .as_ref()
            .ok_or_else(|| crate::state::StateError::Corrupt {
                path: self.state_path.display().to_string(),
                reason: "cannot persist a telemetry retry without link state".into(),
            })?;
        let mut next = state.clone();
        next.pending_submission = pending_submission;
        self.save_state(&next)?;
        *guard = Some(next);
        Ok(())
    }

    /// Whether a request built for link `generation` may still start: export
    /// is on and the link was neither disconnected nor re-pointed meanwhile.
    /// Disconnecting does not signal `telemetry_revocations`, so a path that
    /// awaited something (a consent read) under the flush lock checks this
    /// right before it offers anything.
    fn still_offering(&self, generation: u64) -> bool {
        self.telemetry_enabled.load(Ordering::Acquire)
            && self.linked.load(Ordering::Acquire)
            && self.generation.load(Ordering::SeqCst) == generation
    }

    /// Replace the pending batch `previous` with `spans` under a fresh
    /// submission id, persisted before it is offered. `Ok(None)` when the link
    /// changed origin or the batch was cleared meanwhile, so nothing may be
    /// sent.
    fn rebind_pending(
        &self,
        previous: &PendingSubmission,
        spans: &[SpanRecord],
        generation: u64,
    ) -> Result<Option<Uuid>, crate::state::StateError> {
        // Lock order is state -> spool -> pending, as everywhere else.
        let mut state_guard = self.state.write().unwrap_or_else(|p| p.into_inner());
        let Some(state) = state_guard.as_ref() else {
            return Ok(None);
        };
        if !state.is_linked() || self.generation.load(Ordering::SeqCst) != generation {
            return Ok(None);
        }
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        if pending
            .as_ref()
            .is_none_or(|current| current.submission_id != previous.submission_id)
        {
            return Ok(None);
        }
        let next = PendingSubmission {
            submission_id: Uuid::new_v4(),
            spans: spans.to_vec(),
            project_ids: previous.project_ids.clone(),
        };
        let mut persisted = state.clone();
        persisted.pending_submission = Some(next.clone());
        self.save_state(&persisted)?;
        *state_guard = Some(persisted);
        let submission_id = next.submission_id;
        *pending = Some(next);
        Ok(Some(submission_id))
    }

    fn ensure_state_readable(&self) -> Result<(), crate::state::StateError> {
        match &self.unreadable_state_path {
            Some(path) => {
                Err(crate::state::StateError::UnreadableStateBlocksMutation { path: path.clone() })
            }
            None => Ok(()),
        }
    }

    fn unreadable_cloud_error(&self) -> Option<CloudError> {
        self.unreadable_state_path
            .as_ref()
            .map(|path| CloudError::LinkStateUnreadable { path: path.clone() })
    }

    fn outbound_blocked_error(&self) -> Option<CloudError> {
        self.outbound_blocked_reason
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|reason| CloudError::ConfigurationBlocked {
                reason: reason.clone(),
            })
    }

    /// Block outbound submissions and attribute the block as the reason for
    /// any span that's already been, or is about to be, dropped.
    ///
    /// Without this, a block that fires before the flusher's next tick (e.g.
    /// startup reconciliation failing before any flush ever runs) leaves
    /// `self.health` at its default value while producer-side drops still
    /// accumulate. [`Self::health`]'s fallback then has no real reason to
    /// report and falls back to a placeholder that tells the operator nothing
    /// — exactly the failure mode `Dropping.reason` exists to prevent.
    pub fn block_outbound(&self, reason: impl Into<String>) {
        let reason = reason.into();
        *self
            .outbound_blocked_reason
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reason.clone());
        let (spooled, dropped) = {
            let spool = self
                .spool
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                spool.len(),
                spool
                    .dropped()
                    .saturating_add(self.incoming_dropped.load(Ordering::Relaxed)),
            )
        };
        *self
            .health
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = if dropped > 0 {
            MirrorHealth::Dropping {
                spooled,
                dropped,
                reason,
            }
        } else {
            MirrorHealth::Buffering { spooled, reason }
        };
    }

    fn clear_outbound_block(&self) {
        *self
            .outbound_blocked_reason
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// Apply persisted, operator-controlled export settings. This is lock-free
    /// on telemetry producers and deliberately independent of enrollment.
    pub fn set_feature_switches(
        &self,
        switches: CloudFeatureSwitches,
    ) -> Result<(), crate::state::StateError> {
        // Disable first, before taking any locks, so producers stop accepting
        // new export work immediately.
        let telemetry_was_enabled = self
            .telemetry_enabled
            .swap(switches.telemetry, Ordering::AcqRel);
        self.backups_enabled
            .store(switches.backups, Ordering::Release);
        self.notifications_enabled
            .store(switches.notifications, Ordering::Release);
        self.console_access_enabled
            .store(switches.console_access, Ordering::Release);
        if switches.telemetry {
            return Ok(());
        }

        if telemetry_was_enabled {
            // ADR-041 §7c: Cloud-primary projects must go back to local span
            // storage. Local writes have *already* resumed — the ingest path
            // reads `telemetry_enabled()` directly and this store happened
            // above, before any lock was taken — so what is queued here is the
            // ledger entry and the spill of anything still in the outbox, both
            // of which need async work this synchronous method cannot do.
            self.telemetry_fallback_requested
                .fetch_add(1, Ordering::AcqRel);
        }

        if telemetry_was_enabled {
            // Under the spool lock, like every generation bump: a concurrent
            // `drain_incoming` reads the generation under the same lock, so it
            // sees either the old generation before this bump (and the clear
            // below removes what it moved) or the new one after it.
            let generation = {
                let _spool = self.spool.lock().unwrap_or_else(|p| p.into_inner());
                self.generation.fetch_add(1, Ordering::SeqCst) + 1
            };
            self.telemetry_revocations.send_replace(generation);
        }

        // Persist the deletion before returning success. If persistence fails,
        // callers block outbound Cloud operations and surface the state error.
        let persistence = {
            let mut state = self.state.write().unwrap_or_else(|p| p.into_inner());
            match state.as_ref() {
                Some(current) if current.pending_submission.is_some() => {
                    let mut next = current.clone();
                    next.pending_submission = None;
                    let result = self.save_state(&next);
                    // Even on a disk failure, do not keep the revoked payload
                    // live in this process.
                    *state = Some(next);
                    result
                }
                _ => Ok(()),
            }
        };

        {
            let mut receiver = self.incoming_rx.lock().unwrap_or_else(|p| p.into_inner());
            while let Ok(batch) = receiver.try_recv() {
                self.incoming_spans
                    .fetch_sub(batch.spans.len(), Ordering::Relaxed);
            }
        }
        self.spool.lock().unwrap_or_else(|p| p.into_inner()).clear();
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        // Consent revocation must not leave exportable customer data resident
        // anywhere in the process, including in an open submission scope.
        self.clear_scoped_submission();
        *self.health.write().unwrap_or_else(|p| p.into_inner()) = MirrorHealth::Healthy;
        persistence
    }

    pub fn feature_switches(&self) -> CloudFeatureSwitches {
        CloudFeatureSwitches {
            telemetry: self.telemetry_enabled.load(Ordering::Acquire),
            backups: self.backups_enabled.load(Ordering::Acquire),
            notifications: self.notifications_enabled.load(Ordering::Acquire),
            console_access: self.console_access_enabled.load(Ordering::Acquire),
        }
    }

    pub fn backups_enabled(&self) -> bool {
        self.backups_enabled.load(Ordering::Acquire)
    }

    /// Record whether a Cloud-managed backup destination exists locally.
    ///
    /// Called by `CloudService` every time it provisions, rotates, or removes
    /// the `s3_sources.managed_by_cloud` row, and once at startup from the row's
    /// actual presence. See the field's documentation for why this is separate
    /// from the operator's export consent.
    pub fn set_managed_backup_destination(&self, present: bool) {
        self.managed_backup_destination
            .store(present, Ordering::Release);
    }

    pub fn managed_backup_destination(&self) -> bool {
        self.managed_backup_destination.load(Ordering::Acquire)
    }

    /// Whether this instance may register backup snapshots with Cloud.
    ///
    /// True when the operator turned Cloud backup export on, **or** when a
    /// Cloud-managed destination exists — in the second case the bytes are
    /// already inside Cloud-owned storage (Cloud vended the write credential
    /// and, on an instance with no other S3 source, made that bucket the
    /// default), so declaring them is the only thing that keeps them
    /// discoverable and restorable. Gating declaration on the consent switch
    /// alone does not stop a single byte reaching Cloud; it only guarantees the
    /// objects arrive with no record attached to them.
    pub fn backup_registration_permitted(&self) -> bool {
        self.backups_enabled() || self.managed_backup_destination()
    }

    pub fn telemetry_enabled(&self) -> bool {
        self.telemetry_enabled.load(Ordering::Acquire)
    }

    pub fn notifications_enabled(&self) -> bool {
        self.notifications_enabled.load(Ordering::Acquire)
    }

    pub fn notifications_available(&self) -> bool {
        self.notifications_enabled()
            && self.linked.load(Ordering::Acquire)
            && !self.credential_rejected.load(Ordering::Acquire)
    }

    /// Stable per-link pseudonym for identifiers that must remain joinable in
    /// Cloud without disclosing the local trace/span identifiers.
    pub fn pseudonymize_telemetry_id(
        &self,
        domain: &'static str,
        value: &str,
    ) -> Result<String, CloudError> {
        if !self.telemetry_enabled() {
            return Err(CloudError::FeatureDisabled {
                feature: "telemetry",
            });
        }
        self.pseudonymize_linked_id(domain, value)
    }

    pub fn pseudonymize_notification_id(&self, value: &str) -> Result<String, CloudError> {
        if !self.notifications_enabled() {
            return Err(CloudError::FeatureDisabled {
                feature: "notifications",
            });
        }
        self.pseudonymize_linked_id("notification", value)
    }

    fn pseudonymize_linked_id(
        &self,
        domain: &'static str,
        value: &str,
    ) -> Result<String, CloudError> {
        use hmac::{Hmac, KeyInit, Mac};
        let (_, token) = self.linked_credential()?;
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(token.as_bytes()).map_err(|error| {
            CloudError::ClientConfiguration {
                reason: format!("could not initialize telemetry identifier HMAC: {error}"),
            }
        })?;
        mac.update(domain.as_bytes());
        mac.update(&[0]);
        mac.update(value.as_bytes());
        Ok(mac.finalize().into_bytes().iter().fold(
            String::with_capacity(64),
            |mut output, byte| {
                use std::fmt::Write;
                let _ = write!(output, "{byte:02x}");
                output
            },
        ))
    }

    pub(crate) fn parse_backend(&self, value: &str) -> Result<BackendUrl, CloudError> {
        if self.allows_loopback_development() {
            BackendUrl::loopback_development(value)
        } else {
            BackendUrl::production(value)
        }
    }

    pub fn allows_loopback_development(&self) -> bool {
        self.allow_loopback_development
            || self
                .state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref()
                .is_some_and(|state| state.allow_loopback_development)
    }

    pub fn status(&self) -> LinkStatus {
        if let Some(state_path) = &self.unreadable_state_path {
            return LinkStatus::StateUnreadable {
                state_path: state_path.clone(),
            };
        }
        match &*self.state.read().unwrap_or_else(|p| p.into_inner()) {
            None => LinkStatus::NotConfigured,
            Some(s) if s.is_linked() => {
                let base_url = s.base_url.clone();
                // A token that still exists but is no longer accepted is its
                // own state: the operator must re-enroll, and no amount of
                // waiting will fix it. Reporting it as plain `Linked` would
                // leave them watching a spool that never drains.
                if self.credential_rejected.load(Ordering::SeqCst) {
                    LinkStatus::CredentialRejected { base_url }
                } else {
                    LinkStatus::Linked { base_url }
                }
            }
            Some(s) => LinkStatus::AwaitingEnrollment {
                base_url: s.base_url.clone(),
            },
        }
    }

    pub fn health(&self) -> MirrorHealth {
        let spool_dropped = self
            .spool
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .dropped();
        let dropped = spool_dropped.saturating_add(self.incoming_dropped.load(Ordering::Relaxed));
        if dropped > 0 {
            // Refresh the counts but keep whatever reason the last delivery
            // attempt (or producer backpressure, which never sees one) left
            // behind — never overwrite it with a blank one.
            let reason = match &*self.health.read().unwrap_or_else(|p| p.into_inner()) {
                MirrorHealth::Dropping { reason, .. } | MirrorHealth::Buffering { reason, .. } => {
                    reason.clone()
                }
                _ => "spans were discarded before a mirror delivery attempt could report why"
                    .to_string(),
            };
            return MirrorHealth::Dropping {
                spooled: self.spooled(),
                dropped,
                reason,
            };
        }
        self.health
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn instance_id(&self) -> Option<Uuid> {
        self.state
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|s| s.instance_id)
    }

    pub fn tenant_id(&self) -> Option<Uuid> {
        self.state
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|state| state.tenant_id)
    }

    pub fn account_email(&self) -> Option<String> {
        self.state
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|state| state.account_email.clone())
    }

    /// Lock-free fast-path hint for telemetry producers. Enrollment can race
    /// with an offer; generation tagging prevents a raced batch crossing links.
    pub fn is_linked(&self) -> bool {
        self.linked.load(Ordering::Acquire)
    }

    /// Whether a disconnect is under way: [`Self::revoke`] has started
    /// reverting Cloud-primary projects and the credential has not been
    /// forgotten yet. Nothing may be switched to Cloud-primary meanwhile.
    pub fn is_disconnecting(&self) -> bool {
        self.disconnecting.load(Ordering::Acquire)
    }

    /// Build identifier reported in [`Hello`](temps_cloud_protocol::Hello) and
    /// `EnrollRequest`, so every peer of this link agrees on what "this
    /// instance" means for support and skew diagnostics.
    pub(crate) fn agent_version(&self) -> &str {
        &self.agent_version
    }

    /// Estimated bytes currently held in the mirror spool, i.e. telemetry
    /// this instance would ship if the backend accepted it right now.
    ///
    /// Reported on the heartbeat channel as `pending_spool_bytes` so a growing
    /// value is visible from Cloud's side as "this instance is buffering
    /// because we are failing it" — the same signal [`Self::health`] already
    /// derives locally, just carried over the wire.
    pub fn spooled_bytes(&self) -> u64 {
        self.drain_incoming();
        self.spool
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .buffered_bytes() as u64
    }

    /// Point this instance at a backend without linking it yet.
    pub fn configure(&self, backend: BackendUrl) -> Result<(), crate::state::StateError> {
        self.ensure_state_readable()?;
        let mut guard = self.state.write().unwrap_or_else(|p| p.into_inner());
        let next_url = backend.as_str().to_string();
        let next_allows_loopback = backend.allows_loopback_development();
        if let Some(existing) = guard.as_ref() {
            refuse_origin_change(existing, &next_url)?;
            // Nothing changes, so there is nothing to persist and no new
            // generation: every enrollment configures the link first, and a
            // bump here would refuse the batches of a running job as
            // "link changed" even when the enrollment is then refused (an
            // enrollment code for another organization).
            if existing.base_url == next_url
                && existing.allow_loopback_development == next_allows_loopback
            {
                drop(guard);
                self.clear_outbound_block();
                return Ok(());
            }
        }
        let mut changed_origin = false;
        let next = match guard.as_ref() {
            Some(existing) => {
                let mut existing = existing.clone();
                if existing.base_url != next_url {
                    changed_origin = true;
                    // Credentials are origin-bound. Keeping a token while
                    // changing its destination would exfiltrate it on flush.
                    // Buffered telemetry is origin-bound for the same reason.
                    existing.unlink();
                }
                existing.base_url = next_url;
                existing.allow_loopback_development = next_allows_loopback;
                existing
            }
            None => {
                let mut state = EnrollmentState::new(next_url);
                state.allow_loopback_development = next_allows_loopback;
                state
            }
        };
        self.save_state(&next)?;
        if changed_origin {
            self.linked.store(false, Ordering::Release);
            self.spool
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take(usize::MAX);
            self.pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            // Buffered telemetry is origin-bound, and a scope's queue is no
            // exception.
            self.clear_scoped_submission();
            self.credential_rejected.store(false, Ordering::SeqCst);
            *self.health.write().unwrap_or_else(|p| p.into_inner()) = MirrorHealth::Healthy;
        }
        *guard = Some(next);
        self.bump_generation_under_spool_lock(false);
        self.linked.store(
            guard.as_ref().is_some_and(EnrollmentState::is_linked),
            Ordering::Release,
        );
        self.clear_outbound_block();
        Ok(())
    }

    /// Redeem an operator-pasted code and persist the resulting credential.
    ///
    /// Returns an [`Enrollment`], whose kind is not decoration: this method is
    /// deliberately **not** first-time-only — overwriting the token on an
    /// instance that is already linked to the same organization is how
    /// credential recovery works after a `CredentialRejected` — so a caller with
    /// a side effect that belongs to *establishing* a link has no other way to
    /// tell the two apart. See [`EnrollmentKind`] for why guessing is not
    /// acceptable.
    ///
    /// A linked instance is never moved to another organization here:
    /// [`CloudError::LinkedToDifferentOrganization`] asks the operator to
    /// disconnect first, and the instance keeps its current link untouched.
    ///
    /// A caller that must *not* overwrite an existing link — an unattended
    /// first-boot enrollment — uses [`Self::enroll_if_unlinked`] instead.
    pub async fn enroll(&self, code: &str) -> Result<Enrollment, CloudError> {
        match self.enroll_with_policy(code, false).await? {
            FirstLinkEnrollment::Established(enrollment) => Ok(enrollment),
            // Not reachable with `first_link_only = false`; a typed refusal is
            // still the right answer if that invariant ever breaks, because the
            // caller's next step is "try again", not "crash the server".
            FirstLinkEnrollment::AlreadyLinked
            | FirstLinkEnrollment::LostRaceToConcurrentEnrollment => {
                Err(CloudError::EnrollmentRefused {
                    detail: "link state changed while enrollment was in progress; try again".into(),
                })
            }
        }
    }

    /// Redeem `code` only if this instance holds no credential — and keep
    /// holding to that even if a credential appears while the code is in
    /// flight.
    ///
    /// This is the enrollment an unattended bootstrap wants. [`Self::enroll`]
    /// overwrites on purpose (credential recovery); a bootstrap reading a code
    /// out of the environment has no operator behind it to have made that
    /// choice, so it must never replace a link an operator established —
    /// including one established *between* "is this instance linked?" and
    /// "persist what the backend returned". A check made by the caller before
    /// calling in cannot close that window; this one is taken under the same
    /// lock as the pre-request snapshot and re-validated under the same lock
    /// as the write, alongside the generation guard.
    ///
    /// Never sends the code to the backend when the instance is already
    /// linked at the start, so a stale code left in the environment costs
    /// nothing. If the race is lost after the round-trip, the code *has*
    /// been redeemed on the backend and the credential it returned is
    /// discarded unused; [`FirstLinkEnrollment::LostRaceToConcurrentEnrollment`]
    /// says so, because the backend now shows a link this instance does not
    /// hold and only the caller can tell the operator to reconcile that.
    pub async fn enroll_if_unlinked(&self, code: &str) -> Result<FirstLinkEnrollment, CloudError> {
        self.enroll_with_policy(code, true).await
    }

    async fn enroll_with_policy(
        &self,
        code: &str,
        first_link_only: bool,
    ) -> Result<FirstLinkEnrollment, CloudError> {
        if let Some(error) = self.unreadable_cloud_error() {
            return Err(error);
        }
        if let Some(error) = self.outbound_blocked_error() {
            return Err(error);
        }
        let (base_url, instance_id, supports_instance_reassignment, generation) = {
            let guard = self.state.read().unwrap_or_else(|p| p.into_inner());
            let s = guard.as_ref().ok_or(CloudError::NotEnrolled)?;
            // Same guard as the generation snapshot below: a concurrent
            // enrollment cannot land between "unlinked" and "generation N".
            if first_link_only && s.is_linked() {
                return Ok(FirstLinkEnrollment::AlreadyLinked);
            }
            (
                s.base_url.clone(),
                s.instance_id,
                !s.is_linked(),
                self.generation.load(Ordering::SeqCst),
            )
        };

        let backend = self.parse_backend(&base_url)?;
        let res = CloudClient::new(backend)?
            .enroll_with_instance_reassignment(
                code,
                instance_id,
                &self.agent_version,
                supports_instance_reassignment,
            )
            .await?;

        // Before the state lock, and held until the credential is replaced:
        // work holding the credential (see `hold_credential`) finishes its
        // commit first, or reads the new credential.
        let _credential_change = self.credential_change.write().await;
        let mut guard = self.state.write().unwrap_or_else(|p| p.into_inner());
        let current = guard
            .as_ref()
            .ok_or_else(|| CloudError::EnrollmentRefused {
                detail: "link state changed while enrollment was in progress; try again".into(),
            })?;
        // Checked before the generation guard so the caller learns *why* the
        // write was refused: a link now exists, and it is not ours to replace.
        if first_link_only && current.is_linked() {
            return Ok(FirstLinkEnrollment::LostRaceToConcurrentEnrollment);
        }
        if self.generation.load(Ordering::SeqCst) != generation
            || current.base_url != base_url
            || current.instance_id != instance_id
        {
            return Err(CloudError::EnrollmentRefused {
                detail: "link state changed while enrollment was in progress; try again".into(),
            });
        }
        if !supports_instance_reassignment
            && res
                .instance_id
                .is_some_and(|response_id| response_id != instance_id)
        {
            return Err(CloudError::EnrollmentRefused {
                detail: "Cloud returned a different instance identity while this installation is linked; disconnect it before reconnecting with that enrollment code".into(),
            });
        }
        // Read *before* the overwrite below: after it, there is no record on
        // this instance that a different credential was ever held, and a caller
        // asking "did this call establish the link?" would have to guess.
        //
        // An organization change is refused here, before anything is written:
        // the credential, the spools, the outbox and every approval stay as
        // they were. Cloud only names the code's organization in this
        // response, so this is the earliest point it can be checked.
        let kind = match EnrollmentKind::classify(
            current.is_linked(),
            current.tenant_id,
            res.tenant_id,
            instance_id,
            res.instance_id,
            res.reconnected,
        ) {
            Ok(kind) => kind,
            Err(refusal) => {
                tracing::warn!(
                    linked_tenant_id = ?current.tenant_id,
                    requested_tenant_id = %res.tenant_id,
                    "Refused a Temps Cloud enrollment code for another organization while this \
                     instance is linked; the current link is unchanged. Disconnect from Cloud \
                     first, then enroll for the new organization with a new code."
                );
                return Err(refusal);
            }
        };

        let mut next = current.clone();
        next.instance_id = res.instance_id.unwrap_or(instance_id);
        next.token = Some(res.instance_token);
        next.tenant_id = Some(res.tenant_id);
        next.account_email = res.account_email;
        // Buffered telemetry was projected for the previous credential: its
        // pseudonyms are keyed by that token, and the tenant may have changed.
        // It must not leave under the new one.
        next.pending_submission = None;
        // Work approved before this moment (a bulk activation job, the resume
        // cursors it left) was approved for the previous credential and is
        // refused under this one. Microsecond precision, so the value stored on
        // a job row compares equal to the one held here.
        let credential_issued_at = chrono::SubsecRound::trunc_subsecs(chrono::Utc::now(), 6);
        next.credential_issued_at = Some(credential_issued_at);
        // Clone → save → swap: a failed disk write cannot leave a credential
        // alive only in memory.
        self.save_state(&next)
            .map_err(|e| CloudError::EnrollmentRefused {
                detail: format!("enrolled, but the credential could not be saved: {e}"),
            })?;
        *guard = Some(next);
        // A scope opened before the bump below keeps the old generation and is
        // refused at its flush; clearing it first means nothing it already
        // holds is left behind either.
        self.clear_scoped_submission();
        // Lock order is state -> spool -> pending; the state lock is held.
        self.bump_generation_under_spool_lock(true);
        self.linked.store(true, Ordering::Release);
        self.credential_rejected.store(false, Ordering::SeqCst);
        *self.health.write().unwrap_or_else(|p| p.into_inner()) = MirrorHealth::Healthy;
        Ok(FirstLinkEnrollment::Established(Enrollment {
            kind,
            credential_issued_at,
        }))
    }

    /// Revoke the active credential at its issuing backend.
    ///
    /// This deliberately leaves local state untouched. The caller may only
    /// remove the local credential after this succeeds, or after the backend
    /// confirms that the credential is already invalid.
    ///
    /// [`Self::prepare_disconnect`] followed by [`PreparedDisconnect::revoke`];
    /// a caller with other irreversible steps to take runs them in between,
    /// after the step that can still refuse the disconnect.
    pub async fn revoke(&self) -> Result<(), CloudError> {
        self.prepare_disconnect().await?.revoke().await
    }

    /// The first half of a disconnect: stop new Cloud-primary switches and
    /// hand every Cloud-primary project back to local span storage.
    ///
    /// ADR-041 §7c: this runs before the credential goes away, because it is
    /// the only point in the disconnect path that is both async and still has
    /// a usable link; after the revoke the token is gone and the outbox has
    /// nowhere to ship. It is also the step that can still refuse the
    /// disconnect, so a caller runs it before anything it cannot undo:
    /// on error nothing was revoked, the instance stays linked, and switches
    /// to Cloud-primary resume.
    ///
    /// Until the returned value is revoked or dropped, nothing may become
    /// Cloud-primary: the fallback collects the projects it reverts once, and
    /// a project switched after that read would be left pointing at a link
    /// that is about to disappear. Dropping it without revoking (a later step
    /// failed) lets switches resume; the projects already switched back stay
    /// local, which is always safe.
    pub async fn prepare_disconnect(&self) -> Result<PreparedDisconnect<'_>, CloudError> {
        let disconnecting = DisconnectingGuard::set(&self.disconnecting);
        let reverted = match self.telemetry_fallback() {
            Some(fallback) => {
                let reverted = fallback
                    .revert_to_local(CloudFallbackReason::Disconnected)
                    .await
                    .map_err(|error| {
                        // Nothing is revoked: the instance stays linked, and
                        // the guard lets Cloud-primary switches resume.
                        tracing::error!(
                            %error,
                            "Disconnect stopped before revoking the Temps Cloud credential: \
                             Cloud-primary projects could not be switched back to local span \
                             storage"
                        );
                        CloudError::TelemetryFallbackFailed {
                            detail: error.detail,
                        }
                    })?;
                self.telemetry_reverted_projects
                    .store(reverted, Ordering::Release);
                reverted
            }
            None => 0,
        };
        let reverted_since_first_attempt = self
            .disconnect_reverted_projects
            .fetch_add(reverted, Ordering::AcqRel)
            .saturating_add(reverted);
        Ok(PreparedDisconnect {
            link: self,
            disconnecting,
            reverted,
            reverted_since_first_attempt,
        })
    }

    /// The Cloud-side half of [`Self::revoke`], split out so the telemetry
    /// fallback's outcome is still in scope when this fails.
    async fn revoke_credential(&self) -> Result<(), CloudError> {
        if let Some(error) = self.unreadable_cloud_error() {
            return Err(error);
        }
        if let Some(error) = self.outbound_blocked_error() {
            return Err(error);
        }
        let (base_url, token) = {
            let guard = self.state.read().unwrap_or_else(|p| p.into_inner());
            let state = guard.as_ref().ok_or(CloudError::NotEnrolled)?;
            let token = state.token.clone().ok_or(CloudError::NotEnrolled)?;
            (state.base_url.clone(), token)
        };
        let backend = self.parse_backend(&base_url)?;
        CloudClient::new(backend)?.revoke(&token).await
    }

    pub async fn managed_ai_capability(&self) -> Result<ManagedAiCapability, CloudError> {
        let (base_url, token) = self.linked_credential()?;
        let backend = self.parse_backend(&base_url)?;
        CloudClient::new(backend)?
            .managed_ai_capability(&token)
            .await
    }

    /// Describe or vend a managed backup destination for this tenant. Does
    /// not require the `backups` feature switch: whether Cloud is *willing*
    /// to hand out a destination is a separate question from whether the
    /// operator has opted the local backup mirror into exporting to it.
    pub async fn managed_backup_credentials(&self) -> Result<ManagedBackupCapability, CloudError> {
        let (base_url, token) = self.linked_credential()?;
        let backend = self.parse_backend(&base_url)?;
        CloudClient::new(backend)?
            .managed_backup_credentials(&token)
            .await
    }

    /// A worker job's scoped credential for the managed bucket (ADR-102).
    pub async fn managed_backup_scoped_credentials(
        &self,
        request: &temps_cloud_protocol::ManagedBackupScopedCredentialsRequest,
    ) -> Result<temps_cloud_protocol::ManagedBackupScopedCredentials, CloudError> {
        let (base_url, token) = self.linked_credential()?;
        let backend = self.parse_backend(&base_url)?;
        CloudClient::new(backend)?
            .managed_backup_scoped_credentials(&token, request)
            .await
    }

    pub async fn managed_ai_analysis(
        &self,
        request: &ManagedAiAnalysisRequest,
    ) -> Result<ManagedAiAnalysisResponse, CloudError> {
        let (base_url, token) = self.linked_credential()?;
        let backend = self.parse_backend(&base_url)?;
        CloudClient::new(backend)?
            .managed_ai_analysis(&token, request)
            .await
    }

    pub async fn managed_ai_chat(
        &self,
        request: &ManagedAiChatRequest,
    ) -> Result<ManagedAiChatResponse, CloudError> {
        let (base_url, token) = self.linked_credential()?;
        let backend = self.parse_backend(&base_url)?;
        CloudClient::new(backend)?
            .managed_ai_chat(&token, request)
            .await
    }

    fn walg_client(&self) -> Result<(CloudClient, String, Uuid), CloudError> {
        let (base_url, token, instance_id) = self.linked_backup_credential()?;
        let backend = self.parse_backend(&base_url)?;
        Ok((CloudClient::new(backend)?, token, instance_id))
    }

    pub async fn declare_walg_snapshot(
        &self,
        request: &WalGSnapshotRequest,
    ) -> Result<WalGSnapshot, CloudError> {
        let (client, token, instance_id) = self.walg_client()?;
        if request.instance_id != instance_id {
            return Err(CloudError::Rejected {
                detail: "WAL-G snapshot instance_id does not match this Cloud link".into(),
            });
        }
        client.declare_walg_snapshot(&token, request).await
    }

    pub async fn declare_native_snapshot(
        &self,
        request: &NativeSnapshotRequest,
    ) -> Result<NativeSnapshot, CloudError> {
        let (client, token, instance_id) = self.walg_client()?;
        if request.instance_id != instance_id {
            return Err(CloudError::Rejected {
                detail: "native snapshot instance_id does not match this Cloud link".into(),
            });
        }
        client.declare_native_snapshot(&token, request).await
    }

    pub async fn native_object_target(
        &self,
        request: &WalGObjectTargetRequest,
    ) -> Result<WalGObjectTarget, CloudError> {
        let (client, token, instance_id) = self.walg_client()?;
        if request.instance_id != instance_id {
            return Err(CloudError::Rejected {
                detail: "native object instance_id does not match this Cloud link".into(),
            });
        }
        client.native_object_target(&token, request).await
    }

    pub async fn complete_native_object(
        &self,
        completion: &WalGObjectCompleted,
    ) -> Result<(), CloudError> {
        let (client, token, _) = self.walg_client()?;
        client.complete_native_object(&token, completion).await
    }

    pub async fn complete_native_snapshot(
        &self,
        completion: &WalGSnapshotCompleted,
    ) -> Result<(), CloudError> {
        let (client, token, _) = self.walg_client()?;
        client.complete_native_snapshot(&token, completion).await
    }

    pub async fn walg_object_target(
        &self,
        request: &WalGObjectTargetRequest,
    ) -> Result<WalGObjectTarget, CloudError> {
        let (client, token, instance_id) = self.walg_client()?;
        if request.instance_id != instance_id {
            return Err(CloudError::Rejected {
                detail: "WAL-G object instance_id does not match this Cloud link".into(),
            });
        }
        client.walg_object_target(&token, request).await
    }

    /// Stream a repository object to the exact short-lived destination Cloud
    /// issued. Destination validation and redirect prevention live in
    /// [`CloudClient`] and are therefore identical for WAL-G, native snapshots
    /// and local backup files.
    pub async fn upload_backup_object_reader<R>(
        &self,
        target: &WalGObjectTarget,
        reader: R,
        spooled_bytes: u64,
    ) -> Result<reqwest::Response, CloudError>
    where
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
    {
        let (client, _, _) = self.walg_client()?;
        client
            .upload_backup_object_reader(target, reader, spooled_bytes)
            .await
    }

    pub async fn complete_walg_object(
        &self,
        completion: &WalGObjectCompleted,
    ) -> Result<(), CloudError> {
        let (client, token, _) = self.walg_client()?;
        client.complete_walg_object(&token, completion).await
    }

    pub async fn complete_walg_snapshot(
        &self,
        completion: &WalGSnapshotCompleted,
    ) -> Result<(), CloudError> {
        let (client, token, _) = self.walg_client()?;
        client.complete_walg_snapshot(&token, completion).await
    }

    /// Push a backup lifecycle transition. Gated the same as every other
    /// backup call ([`Self::linked_backup_credential`]): a no-op unless
    /// backups are actually enabled/managed, since Cloud has no catalog
    /// entry to attach this to otherwise.
    pub async fn notify_backup_lifecycle(
        &self,
        event: &temps_cloud_protocol::BackupLifecycleEventRequest,
    ) -> Result<temps_cloud_protocol::BackupLifecycleEventAccepted, CloudError> {
        let (client, token, instance_id) = self.walg_client()?;
        if event.instance_id != instance_id {
            return Err(CloudError::Rejected {
                detail: "backup lifecycle event instance_id does not match this Cloud link".into(),
            });
        }
        client.notify_backup_lifecycle(&token, event).await
    }

    pub async fn send_notification(
        &self,
        request: &ManagedNotificationRequest,
    ) -> Result<ManagedNotificationAccepted, CloudError> {
        if !self.notifications_enabled.load(Ordering::Acquire) {
            return Err(CloudError::FeatureDisabled {
                feature: "notifications",
            });
        }
        let (base_url, token) = self.linked_credential()?;
        let backend = self.parse_backend(&base_url)?;
        CloudClient::new(backend)?
            .send_notification(&token, request)
            .await
    }

    /// The one place the instance credential is read. `pub(crate)` so
    /// [`crate::query`] reuses it instead of introducing a second source for
    /// the same token.
    pub(crate) fn linked_credential(&self) -> Result<(String, String), CloudError> {
        if let Some(error) = self.unreadable_cloud_error() {
            return Err(error);
        }
        if let Some(error) = self.outbound_blocked_error() {
            return Err(error);
        }
        let guard = self.state.read().unwrap_or_else(|p| p.into_inner());
        let state = guard.as_ref().ok_or(CloudError::NotEnrolled)?;
        let token = state.token.clone().ok_or(CloudError::NotEnrolled)?;
        Ok((state.base_url.clone(), token))
    }

    fn linked_backup_credential(&self) -> Result<(String, String, Uuid), CloudError> {
        if !self.backup_registration_permitted() {
            return Err(CloudError::FeatureDisabled { feature: "backups" });
        }
        if let Some(error) = self.unreadable_cloud_error() {
            return Err(error);
        }
        if let Some(error) = self.outbound_blocked_error() {
            return Err(error);
        }
        let guard = self.state.read().unwrap_or_else(|p| p.into_inner());
        let state = guard.as_ref().ok_or(CloudError::NotEnrolled)?;
        let token = state.token.clone().ok_or(CloudError::NotEnrolled)?;
        Ok((state.base_url.clone(), token, state.instance_id))
    }

    /// Forget the credential. Keeps the instance identity so re-linking later
    /// reattaches to the same record.
    pub fn disconnect(&self) -> Result<(), crate::state::StateError> {
        // Whatever happens below, the disconnect that `revoke` started is over:
        // either the credential is forgotten, or the operator retries.
        let _disconnect_finished = ClearOnDrop(&self.disconnecting);
        self.ensure_state_readable()?;
        self.linked.store(false, Ordering::Release);
        let mut guard = self.state.write().unwrap_or_else(|p| p.into_inner());
        if let Some(s) = guard.as_mut() {
            let mut next = s.clone();
            next.unlink();
            self.save_state(&next)?;
            *s = next;
        }
        self.clear_scoped_submission();
        self.bump_generation_under_spool_lock(true);
        self.credential_rejected.store(false, Ordering::SeqCst);
        self.disconnect_reverted_projects
            .store(0, Ordering::Release);
        *self.health.write().unwrap_or_else(|p| p.into_inner()) = MirrorHealth::Healthy;
        Ok(())
    }

    /// Move the link to a new generation, optionally discarding the mirror's
    /// spool and pending batch, all under one hold of the spool lock.
    ///
    /// `drain_incoming` compares each producer batch's own generation with
    /// the current one while it holds the same lock, so a batch captured under
    /// the previous generation can never be moved into the spool after this
    /// clear: either the drain ran first and the clear removes what it moved,
    /// or it runs after and sees the new generation. Lock order is
    /// state -> spool -> pending.
    fn bump_generation_under_spool_lock(&self, discard_buffered: bool) {
        let mut spool = self.spool.lock().unwrap_or_else(|p| p.into_inner());
        if discard_buffered {
            spool.take(usize::MAX);
            self.pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// When the current (or most recent) credential was issued, as persisted
    /// in the link state. `None` for a state written before this was recorded.
    ///
    /// Durable work approved before it (a bulk activation job and the resume
    /// cursors its runs left) was approved for another destination and must
    /// not continue under this credential.
    pub fn credential_issued_at(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.state
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|state| state.credential_issued_at)
            // The precision a database column keeps, so a value stored on a
            // job row compares equal to this one.
            .map(|issued_at| chrono::SubsecRound::trunc_subsecs(issued_at, 6))
    }

    /// Open an isolated submission scope (ADR-042 §2).
    ///
    /// [`Self::record`] and [`Self::flush`] share one spool with the live
    /// mirror, which is correct for the mirror and wrong for anyone who needs to
    /// know whether *its own* batch drained. On a running instance the mirror
    /// records continuously, so a caller looping `flush` until
    /// [`Self::spooled`] reaches zero would count the mirror's spans as its own
    /// and, on a busy instance, might never see zero at all. The Cloud telemetry
    /// backfill is that caller.
    ///
    /// A scope gives it its own queue, its own pending submission and its own
    /// drain-complete test, while still sharing the link's credential, its
    /// `flush_lock` — so submission concurrency stays 1 globally, per
    /// ADR-041 §3b — and its revocation signal.
    ///
    /// At most one scope may be open at a time; a second call returns
    /// [`SubmissionScopeBusy`] rather than silently sharing one. Closing it is
    /// `drop`.
    pub fn submission_scope(&self) -> Result<SubmissionScope<'_>, SubmissionScopeBusy> {
        self.open_scope_at(self.generation.load(Ordering::SeqCst))
    }

    /// [`Self::submission_scope`] for work approved for one credential (a bulk
    /// activation job): opened only while the link still holds the credential
    /// issued at `approved_issued_at`.
    ///
    /// The credential and the generation the scope is bound to are read under
    /// one hold of the state lock. Every enrollment and disconnect replaces the
    /// credential and bumps the generation while holding that lock for
    /// writing, so the pair is consistent: a scope opened here belongs to the
    /// approved credential, and any later change refuses its flush with
    /// [`FlushOutcome::LinkChanged`]. Without the binding, a scope opened
    /// after a disconnect and an enrollment for another organization would
    /// capture the new generation and send the old job's batches there.
    pub fn submission_scope_for_credential(
        &self,
        approved_issued_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<SubmissionScope<'_>, CredentialScopeRefused> {
        let state = self.state.read().unwrap_or_else(|p| p.into_inner());
        let Some(current) = state.as_ref().filter(|state| state.is_linked()) else {
            return Err(CredentialScopeRefused::NotLinked {
                expected: describe_issued_at(approved_issued_at),
            });
        };
        if self.is_disconnecting() {
            return Err(CredentialScopeRefused::NotLinked {
                expected: describe_issued_at(approved_issued_at),
            });
        }
        let current_issued_at = current
            .credential_issued_at
            .map(|issued_at| chrono::SubsecRound::trunc_subsecs(issued_at, 6));
        if current_issued_at != approved_issued_at {
            return Err(CredentialScopeRefused::CredentialChanged {
                expected: describe_issued_at(approved_issued_at),
                current: describe_issued_at(current_issued_at),
            });
        }
        // Lock order is state -> scoped submission, as in enroll and
        // disconnect, which clear an open scope while holding the state lock.
        Ok(self.open_scope_at(self.generation.load(Ordering::SeqCst))?)
    }

    fn open_scope_at(&self, generation: u64) -> Result<SubmissionScope<'_>, SubmissionScopeBusy> {
        let mut guard = self
            .scoped_submission
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if guard.is_some() {
            return Err(SubmissionScopeBusy);
        }
        *guard = Some(ScopedSubmission::new(generation));
        Ok(SubmissionScope { link: self })
    }

    /// Forget whatever an open scope still holds, leaving the scope itself open.
    ///
    /// Called from the same places that clear the mirror spool. The handle stays
    /// valid on purpose: its next `flush` then reports `NotLinked`, so the
    /// caller learns the link went away instead of seeing an empty queue and
    /// concluding it shipped everything.
    fn clear_scoped_submission(&self) {
        if let Some(scope) = self
            .scoped_submission
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
        {
            scope.clear();
        }
    }

    /// Offer spans to the mirror. Never blocks on IO, never fails.
    ///
    /// When the instance is not linked this is a no-op: buffering for a backend
    /// that does not exist would burn memory to no purpose. Telemetry is still
    /// stored locally by the instance itself — that path is untouched.
    ///
    /// Spans recorded here carry no project, so they ship with no attributes;
    /// the ingest path uses [`Self::record_for_projects`].
    pub fn record(&self, spans: Vec<SpanRecord>) {
        self.record_for_projects(spans.into_iter().map(SpooledSpan::unattributed).collect());
    }

    /// Offer spans to the mirror with the project each belongs to, so the
    /// project's consent at send time decides which attributes leave.
    ///
    /// The spans count as projected under the link as it is now. A caller
    /// that projects first and records later (the ingest path, which records
    /// only once the local write succeeded) uses
    /// [`Self::record_for_projects_from`] with the generation it read before
    /// projecting.
    pub fn record_for_projects(&self, spans: Vec<SpooledSpan>) {
        self.record_for_projects_from(self.mirror_generation(), spans);
    }

    /// The link generation to capture **before** projecting spans for the
    /// mirror, and to hand back to [`Self::record_for_projects_from`].
    ///
    /// Projection pseudonymises with the credential current at that moment. A
    /// re-enrollment between projection and recording moves the link to a new
    /// generation, and spans projected for the previous credential must not
    /// be offered under the new one.
    pub fn mirror_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// [`Self::record_for_projects`] for spans projected while the link was at
    /// `generation`. Spans from an earlier generation are dropped here, and
    /// [`Self::drain_incoming`] checks again under the spool lock, so they
    /// never reach the spool.
    pub fn record_for_projects_from(&self, generation: u64, spans: Vec<SpooledSpan>) {
        if spans.is_empty()
            || !self.telemetry_enabled.load(Ordering::Acquire)
            || !self.linked.load(Ordering::Acquire)
            || self.generation.load(Ordering::Acquire) != generation
        {
            return;
        }
        let count = spans.len();
        self.incoming_spans.fetch_add(count, Ordering::Relaxed);
        let batch = IncomingBatch { generation, spans };
        if let Err(error) = self.incoming_tx.try_send(batch) {
            let dropped = error.into_inner().spans.len();
            self.incoming_spans.fetch_sub(dropped, Ordering::Relaxed);
            self.incoming_dropped
                .fetch_add(dropped as u64, Ordering::Relaxed);
        }
    }

    pub fn spooled(&self) -> usize {
        // Status reads are off the ingest path and may opportunistically move
        // accepted producer batches into the bounded spool for an exact count.
        self.drain_incoming();
        let queued = self.spool.lock().unwrap_or_else(|p| p.into_inner()).len();
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map_or(0, |batch| batch.spans.len());
        self.incoming_spans.load(Ordering::Relaxed) + queued + pending
    }

    fn drain_incoming(&self) {
        let mut receiver = self.incoming_rx.lock().unwrap_or_else(|p| p.into_inner());
        let mut spool = self.spool.lock().unwrap_or_else(|p| p.into_inner());
        // Read under the spool lock: every generation bump happens under it
        // too (`bump_generation_under_spool_lock`), so a batch captured before
        // a re-enrollment cannot be moved in after that re-enrollment cleared
        // the spool.
        let current_generation = self.generation.load(Ordering::Acquire);
        while let Ok(batch) = receiver.try_recv() {
            self.incoming_spans
                .fetch_sub(batch.spans.len(), Ordering::Relaxed);
            if batch.generation == current_generation && self.linked.load(Ordering::Acquire) {
                spool.push(batch.spans);
            }
        }
    }

    /// Ship one already-durable batch straight to `POST /v1/telemetry`
    /// (ADR-041 §3).
    ///
    /// This is the Cloud-**primary** path and is deliberately *not*
    /// [`CloudLink::flush`]:
    ///
    /// - It never touches the in-memory [`Spool`] or the `pending_submission`
    ///   field in the encrypted state file. The durable record is the outbox
    ///   row, which already survives a restart; rewriting the whole state file
    ///   per batch on top of that would be a second, weaker copy and a
    ///   per-batch whole-file rewrite of a credential store.
    /// - It takes the batch as an argument rather than draining a queue, so the
    ///   caller owns claim/ack and the row is only settled after Cloud has
    ///   acknowledged it.
    ///
    /// Holds the same `flush_lock` as [`CloudLink::flush`] so the mirror path
    /// and the primary path never have two submissions in flight at once —
    /// ADR-041 §3b is explicit that sequential drain must be proven sufficient
    /// before any concurrency is added, because whether `/v1/telemetry`'s
    /// idempotency and metering tolerate concurrent submissions from one
    /// instance is an open question on the Cloud side.
    ///
    /// Subscribes to telemetry revocations before starting I/O, exactly as
    /// `flush` does, so switching export off drops the in-flight request rather
    /// than letting it complete after consent was withdrawn.
    ///
    /// Each project's current consent (ADR-040 §10) is read and applied only
    /// once the lock is held, right before the request: the wait for the lock
    /// can include another submission in flight, and a key removed during that
    /// wait must not leave. A project that may no longer send queryable spans
    /// makes the whole batch [`OutboxShipOutcome::NotQueryable`], unsent.
    /// `offered` is set just before the request starts, so a caller cancelled
    /// before then knows nothing reached Cloud.
    pub async fn ship_outbox_batch(
        &self,
        submission_id: Uuid,
        claimed: Vec<SpooledSpan>,
        consent: &dyn ConsentReprojector,
        offered: &AtomicBool,
    ) -> OutboxShipOutcome {
        if claimed.is_empty() {
            return OutboxShipOutcome::Idle;
        }
        let _flush = self.flush_lock.lock().await;
        let mut telemetry_revocations = self.telemetry_revocations.subscribe();

        if !self.telemetry_enabled.load(Ordering::Acquire) {
            return OutboxShipOutcome::NotLinked;
        }
        let (base_url, token) = match self.linked_credential() {
            Ok(credential) => credential,
            Err(error) => {
                return match error {
                    CloudError::NotEnrolled => OutboxShipOutcome::NotLinked,
                    other => OutboxShipOutcome::Blocked {
                        spans: claimed.len(),
                        reason: other.to_string(),
                    },
                }
            }
        };
        let generation = self.generation.load(Ordering::SeqCst);
        let count = claimed.len();

        let backend = match self.parse_backend(&base_url) {
            Ok(backend) => backend,
            Err(error) => {
                return OutboxShipOutcome::Blocked {
                    spans: count,
                    reason: error.to_string(),
                }
            }
        };
        let client = match CloudClient::new(backend) {
            Ok(client) => client,
            Err(error) => {
                return OutboxShipOutcome::Blocked {
                    spans: count,
                    reason: error.to_string(),
                }
            }
        };

        // A queryable row carries the project pseudonym it was projected
        // with, keyed by the credential current at enqueue. One that differs
        // from the pseudonym under the credential held now was queued for an
        // earlier credential, so it is not sent under this one. Only those
        // rows are reported: a project's rows queued under the current
        // credential are still this destination's to receive.
        let mut current_refs: std::collections::HashMap<i32, String> =
            std::collections::HashMap::new();
        let mut stale_rows: Vec<usize> = Vec::new();
        for (position, row) in claimed.iter().enumerate() {
            let Some(project_id) = row.project_id else {
                return OutboxShipOutcome::NotLinked;
            };
            let current_ref = match current_refs.entry(project_id) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let Ok(pseudonym) =
                        self.pseudonymize_telemetry_id("project", &project_id.to_string())
                    else {
                        return OutboxShipOutcome::NotLinked;
                    };
                    entry.insert(pseudonym)
                }
            };
            if row.span.project_ref != *current_ref {
                stale_rows.push(position);
            }
        }
        if !stale_rows.is_empty() {
            return OutboxShipOutcome::DestinationChanged {
                spans: count,
                stale_rows,
            };
        }

        let projects = crate::consent::distinct_projects(claimed.iter().map(|row| row.project_id));
        let read = tokio::select! {
            biased;
            changed = telemetry_revocations.changed() => {
                let _ = changed;
                return OutboxShipOutcome::NotLinked;
            }
            read = tokio::time::timeout(CONSENT_READ_TIMEOUT, consent.current_consent(&projects)) => read,
        };
        let current = match read {
            Ok(Ok(current)) => current,
            Ok(Err(error)) => {
                return OutboxShipOutcome::ConsentUnavailable {
                    spans: count,
                    reason: error.to_string(),
                }
            }
            Err(_) => {
                return OutboxShipOutcome::ConsentUnavailable {
                    spans: count,
                    reason: format!(
                        "the current Temps Cloud telemetry consent of projects {projects:?} could \
                         not be read within {} s, so their queued spans were not sent this cycle",
                        CONSENT_READ_TIMEOUT.as_secs()
                    ),
                }
            }
        };
        let not_queryable: Vec<i32> = projects
            .iter()
            .copied()
            .filter(|project_id| !current.allows_queryable(*project_id))
            .collect();
        if !not_queryable.is_empty() {
            return OutboxShipOutcome::NotQueryable {
                spans: count,
                project_ids: not_queryable,
            };
        }
        let pseudonymize =
            |domain: &'static str, value: &str| self.pseudonymize_telemetry_id(domain, value).ok();
        let mut spans: Vec<SpanRecord> = Vec::with_capacity(count);
        for row in claimed {
            let Some(project_id) = row.project_id else {
                return OutboxShipOutcome::NotLinked;
            };
            let Some(span) = current.apply(Some(project_id), row.span, &pseudonymize) else {
                // Pseudonymising fails only when telemetry export is off or
                // the link is gone. Send nothing rather than part of the batch.
                return OutboxShipOutcome::NotLinked;
            };
            spans.push(span);
        }

        if !self.still_offering(generation) {
            // Disconnected or re-pointed while the consent was read.
            return OutboxShipOutcome::NotLinked;
        }
        offered.store(true, Ordering::Release);
        let result = tokio::select! {
            biased;
            changed = telemetry_revocations.changed() => {
                let _ = changed;
                return OutboxShipOutcome::NotLinked;
            }
            result = client.ship(&token, submission_id, spans) => result,
        };

        if !self.telemetry_enabled.load(Ordering::Acquire)
            || self.generation.load(Ordering::SeqCst) != generation
        {
            // Consent was withdrawn, or the link changed origin, while the
            // request was in flight. The caller must keep the rows rather than
            // acking them against a link that no longer exists.
            return OutboxShipOutcome::NotLinked;
        }

        match result {
            Ok(ack) => {
                self.credential_rejected.store(false, Ordering::SeqCst);
                OutboxShipOutcome::Shipped {
                    spans: count,
                    warning: ack.warning,
                }
            }
            Err(error) => {
                if matches!(error, CloudError::CredentialRejected) {
                    self.credential_rejected.store(true, Ordering::SeqCst);
                }
                let reason = error.to_string();
                if error.is_retryable() {
                    OutboxShipOutcome::Retained {
                        spans: count,
                        reason,
                    }
                } else {
                    OutboxShipOutcome::Blocked {
                        spans: count,
                        reason,
                    }
                }
            }
        }
    }

    /// Ship one batch. Called on an interval by a background task.
    pub async fn flush(&self) -> FlushOutcome {
        let _flush = self.flush_lock.lock().await;
        let mut telemetry_revocations = self.telemetry_revocations.subscribe();
        self.drain_incoming();
        if !self.telemetry_enabled.load(Ordering::Acquire) {
            return FlushOutcome::NotLinked;
        }
        let (base_url, token, generation) = {
            let guard = self.state.read().unwrap_or_else(|p| p.into_inner());
            match guard.as_ref() {
                Some(s) if s.is_linked() => (
                    s.base_url.clone(),
                    s.token.clone().unwrap_or_default(),
                    self.generation.load(Ordering::SeqCst),
                ),
                _ => return FlushOutcome::NotLinked,
            }
        };

        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let pending = match pending {
            Some(pending) => Some(pending),
            None => {
                // Lock order is state -> spool -> pending everywhere. Keeping
                // that order prevents a concurrent disconnect from restoring
                // an origin-bound batch after it has cleared the link.
                let mut state_guard = self.state.write().unwrap_or_else(|p| p.into_inner());
                let Some(state) = state_guard.as_ref() else {
                    return FlushOutcome::NotLinked;
                };
                if !state.is_linked() || self.generation.load(Ordering::SeqCst) != generation {
                    return FlushOutcome::NotLinked;
                }
                let spans = self
                    .spool
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take(BATCH_SIZE);
                if spans.is_empty() {
                    None
                } else {
                    let next = PendingSubmission::from_spooled(Uuid::new_v4(), spans);
                    let mut persisted = state.clone();
                    persisted.pending_submission = Some(next.clone());
                    if let Err(error) = self.save_state(&persisted) {
                        self.spool
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .requeue(next.into_spooled());
                        return FlushOutcome::Blocked {
                            spans: 0,
                            reason: format!("persist telemetry retry before upload: {error}"),
                        };
                    }
                    *state_guard = Some(persisted);
                    *self.pending.lock().unwrap_or_else(|p| p.into_inner()) = Some(next.clone());
                    Some(next)
                }
            }
        };
        let Some(pending) = pending else {
            *self.health.write().unwrap_or_else(|p| p.into_inner()) = MirrorHealth::Healthy;
            return FlushOutcome::Idle;
        };
        let count = pending.spans.len();
        let backend = match self.parse_backend(&base_url) {
            Ok(backend) => backend,
            Err(e) => {
                return FlushOutcome::Blocked {
                    spans: count,
                    reason: e.to_string(),
                }
            }
        };

        let client = match CloudClient::new(backend) {
            Ok(client) => client,
            Err(e) => {
                return FlushOutcome::Blocked {
                    spans: count,
                    reason: e.to_string(),
                }
            }
        };

        // The batch was projected under the consent in force when it was
        // captured, possibly before a restart. Re-apply each project's
        // consent as it is now. When it cannot be read in time nothing is
        // sent; the batch stays pending for the next attempt. Revoking
        // telemetry export interrupts the read like it does the upload.
        let consented = tokio::select! {
            biased;
            changed = telemetry_revocations.changed() => {
                let _ = changed;
                return FlushOutcome::NotLinked;
            }
            read = tokio::time::timeout(CONSENT_READ_TIMEOUT, self.consented_spans(&pending)) => read,
        };
        let spans = match consented {
            Ok(Ok(spans)) => spans,
            Ok(Err(error)) => return self.retain_pending(count, error.to_string()),
            Err(_) => {
                return self.retain_pending(
                    count,
                    format!(
                        "the current Temps Cloud telemetry consent of projects {:?} could not \
                         be read within {} s, so their queued spans were not sent this cycle",
                        pending.projects(),
                        CONSENT_READ_TIMEOUT.as_secs()
                    ),
                )
            }
        };
        if spans.len() != count {
            // A span that may now leave only in the metered shape needs its ids
            // pseudonymised, which fails only when telemetry export is off or
            // the link is gone. Keep the whole batch rather than ship part of it
            // under an id that would then be acknowledged as complete.
            return self.retain_pending(
                count,
                format!(
                    "{} of {count} queued span(s) could not be reduced to the metered shape \
                     Temps Cloud telemetry consent now allows, because their ids could not be \
                     pseudonymised",
                    count - spans.len()
                ),
            );
        }
        // A submission id names one payload: Cloud may already hold the
        // earlier attempt's bytes under it, with only the acknowledgement
        // lost. When the consent in force now changes those bytes, the batch
        // leaves under a new id, persisted before the upload so a retry after
        // a restart reuses it. Cloud's record of the old id, if any, is
        // outside what this instance can change.
        if !self.still_offering(generation) {
            // Disconnected or re-pointed while the consent was read: the
            // batch belongs to a link that is gone.
            return FlushOutcome::NotLinked;
        }
        let submission_id = if spans == pending.spans {
            pending.submission_id
        } else {
            match self.rebind_pending(&pending, &spans, generation) {
                Ok(Some(submission_id)) => submission_id,
                Ok(None) => return FlushOutcome::NotLinked,
                Err(error) => {
                    return self.retain_pending(
                        count,
                        format!(
                            "persist telemetry batch {} under a new submission after Temps \
                             Cloud telemetry consent changed it: {error}",
                            pending.submission_id
                        ),
                    )
                }
            }
        };
        let result = tokio::select! {
            biased;
            changed = telemetry_revocations.changed() => {
                let _ = changed;
                return FlushOutcome::NotLinked;
            }
            result = client.ship(&token, submission_id, spans) => result,
        };
        if !self.telemetry_enabled.load(Ordering::Acquire)
            || self.generation.load(Ordering::SeqCst) != generation
        {
            return FlushOutcome::NotLinked;
        }

        match result {
            Ok(ack) => {
                if let Err(error) = self.persist_pending(None) {
                    *self.health.write().unwrap_or_else(|p| p.into_inner()) =
                        MirrorHealth::Buffering {
                            spooled: self.spooled(),
                            reason: format!(
                                "Cloud accepted the submission but its durable acknowledgement could not be saved: {error}"
                            ),
                        };
                    return FlushOutcome::Retained {
                        spans: count,
                        reason: format!("persist Cloud acknowledgement: {error}"),
                    };
                }
                let mut current = self.pending.lock().unwrap_or_else(|p| p.into_inner());
                if current
                    .as_ref()
                    .is_some_and(|value| value.submission_id == submission_id)
                {
                    current.take();
                }
                self.credential_rejected.store(false, Ordering::SeqCst);
                *self.health.write().unwrap_or_else(|p| p.into_inner()) = match ack.warning {
                    Some(detail) => MirrorHealth::Degraded { detail },
                    None => MirrorHealth::Healthy,
                };
                FlushOutcome::Shipped { spans: count }
            }

            Err(e) if e.is_retryable() => {
                if matches!(e, CloudError::CredentialRejected) {
                    self.credential_rejected.store(true, Ordering::SeqCst);
                }
                self.retain_pending(count, e.to_string())
            }

            Err(e) => {
                // Never infer that a 4xx or version-skew response makes customer
                // telemetry disposable. Keep the bounded pending batch and make
                // the operator-visible state explicit.
                *self.health.write().unwrap_or_else(|p| p.into_inner()) = MirrorHealth::Buffering {
                    spooled: self.spooled(),
                    reason: e.to_string(),
                };
                FlushOutcome::Blocked {
                    spans: count,
                    reason: e.to_string(),
                }
            }
        }
    }
}

/// Confirms, once a scoped flush holds the flush lock, that the batch its
/// caller projected may still leave as projected (ADR-040 §10).
///
/// A scope's caller projects a batch under the consent it read, then waits
/// for the lock it shares with the mirror and the outbox. A consent change
/// during that wait must reach the batch, so the check runs after the wait,
/// right before the request. A refusal discards the scope's queued batch:
/// nothing was offered under its submission id, and the caller re-projects
/// or stops.
#[async_trait::async_trait]
pub trait ScopedOfferCheck: Send + Sync {
    /// Why the batch may not leave as projected.
    type Refusal: Send;

    async fn confirm(&self) -> Result<(), Self::Refusal>;
}

/// The check of a caller with nothing to confirm.
struct NothingToConfirm;

#[async_trait::async_trait]
impl ScopedOfferCheck for NothingToConfirm {
    type Refusal = std::convert::Infallible;

    async fn confirm(&self) -> Result<(), Self::Refusal> {
        Ok(())
    }
}

/// One caller's private view of the link's submission path (ADR-042 §2).
///
/// Obtained from [`CloudLink::submission_scope`] and released by dropping it.
/// Everything it reports — [`Self::spooled`], [`Self::dropped`], the spans in
/// each [`FlushOutcome`] — is about spans offered through *this* handle. The
/// live mirror can be recording and flushing throughout and none of it appears
/// here, which is what lets a caller loop `flush` until its own queue is empty
/// and treat "still queued" as a real failure.
pub struct SubmissionScope<'link> {
    link: &'link CloudLink,
}

impl SubmissionScope<'_> {
    /// Offer spans to this scope. Never blocks on IO, never fails.
    ///
    /// Unlike [`CloudLink::record`] there is no bounded producer channel in
    /// front of the queue. A scoped caller is a control-plane loop that offers
    /// one bounded batch and waits for it, not a telemetry producer on the
    /// ingest path, so the channel's load-shedding would buy nothing and would
    /// make the caller's own accounting lossy.
    pub fn record(&self, spans: Vec<SpanRecord>) {
        if spans.is_empty() {
            return;
        }
        // A cleared scope — revocation, disconnect, origin change — drops what
        // is offered. The next `flush` reports `NotLinked`, which is what the
        // caller has to act on; buffering for a link that is gone would only
        // delay it.
        if let Some(scope) = self
            .link
            .scoped_submission
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
        {
            // A scope's spans are projected by its caller under the consent
            // read just before, and are never persisted. The caller confirms
            // that consent again under the flush lock through
            // `flush_checked`, so they need no project to re-apply it here.
            scope
                .spool
                .push(spans.into_iter().map(SpooledSpan::unattributed));
        }
    }

    /// Spans this scope has offered that Cloud has not acknowledged yet.
    ///
    /// Counts only this scope's spans. Live mirror traffic recorded through
    /// [`CloudLink::record`] is invisible here, which is the entire point:
    /// `spooled() == 0` means *this caller's* batch drained.
    pub fn spooled(&self) -> usize {
        self.link
            .scoped_submission
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map_or(0, ScopedSubmission::queued)
    }

    /// Spans this scope discarded because its queue was full.
    ///
    /// A scoped caller ships history the operator is paying for, so it must be
    /// able to tell "everything drained" from "everything that survived
    /// drained". Zero in normal operation, since a caller offers one batch at a
    /// time and drains it.
    pub fn dropped(&self) -> u64 {
        self.link
            .scoped_submission
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map_or(0, |scope| scope.spool.dropped())
    }

    /// Ship one of this scope's batches.
    ///
    /// Takes the same `flush_lock` as [`CloudLink::flush`] and
    /// [`CloudLink::ship_outbox_batch`], so the mirror, the Cloud-primary outbox
    /// and a scoped caller never have two submissions in flight at once
    /// (ADR-041 §3b). Subscribes to telemetry revocations before starting I/O,
    /// exactly as those two do, so switching export off drops the in-flight
    /// request rather than letting it complete after consent was withdrawn.
    ///
    /// Deliberately does **not** touch [`MirrorHealth`] or the state file's
    /// `pending_submission`. The first is the mirror's operator-visible status
    /// and a backfill must not rewrite it — an operator reading "buffering,
    /// 4000 spooled" needs that to be about their live telemetry. The second is
    /// a per-batch whole-file rewrite of a credential store, which a scoped
    /// caller carrying its own durable cursor does not need, for the same
    /// reason [`CloudLink::ship_outbox_batch`] avoids it.
    pub async fn flush(&self) -> FlushOutcome {
        match self.flush_checked(&NothingToConfirm).await {
            Ok(outcome) => outcome,
            Err(never) => match never {},
        }
    }

    /// [`Self::flush`], confirming with `check` once the flush lock is held
    /// that the queued batch may still leave as its caller projected it.
    ///
    /// The check is bounded like a consent read and raced against telemetry
    /// revocation. If it cannot answer in time the batch stays queued and the
    /// flush returns `Retained`. If it refuses, the scope's queued batch is
    /// discarded unsent and the refusal is returned for the caller to act on.
    pub async fn flush_checked<C>(&self, check: &C) -> Result<FlushOutcome, C::Refusal>
    where
        C: ScopedOfferCheck + ?Sized,
    {
        let _flush = self.link.flush_lock.lock().await;
        let mut telemetry_revocations = self.link.telemetry_revocations.subscribe();
        if !self.link.telemetry_enabled.load(Ordering::Acquire) {
            return Ok(FlushOutcome::NotLinked);
        }
        let (base_url, token, generation) = {
            let guard = self.link.state.read().unwrap_or_else(|p| p.into_inner());
            match guard.as_ref() {
                Some(state) if state.is_linked() => (
                    state.base_url.clone(),
                    state.token.clone().unwrap_or_default(),
                    self.link.generation.load(Ordering::SeqCst),
                ),
                _ => return Ok(FlushOutcome::NotLinked),
            }
        };

        let submission = {
            let mut guard = self
                .link
                .scoped_submission
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let Some(scope) = guard.as_mut() else {
                // The scope was cleared under us by a revocation or a
                // disconnect. Reporting `Idle` here would tell the caller its
                // batch shipped.
                return Ok(FlushOutcome::NotLinked);
            };
            if scope.opened_for != generation {
                // Disconnected, re-enrolled, reconfigured, or export cycled
                // while this batch waited for the lock: what the caller
                // projected belongs to the previous link.
                let spans = scope.queued();
                scope.clear();
                return Ok(FlushOutcome::LinkChanged { spans });
            }
            match scope.pending.clone() {
                Some(pending) => pending,
                None => {
                    let spans = scope.spool.take(BATCH_SIZE);
                    if spans.is_empty() {
                        return Ok(FlushOutcome::Idle);
                    }
                    let next = PendingSubmission::from_spooled(Uuid::new_v4(), spans);
                    scope.pending = Some(next.clone());
                    next
                }
            }
        };
        let count = submission.spans.len();

        let backend = match self.link.parse_backend(&base_url) {
            Ok(backend) => backend,
            Err(error) => {
                return Ok(FlushOutcome::Blocked {
                    spans: count,
                    reason: error.to_string(),
                })
            }
        };
        let client = match CloudClient::new(backend) {
            Ok(client) => client,
            Err(error) => {
                return Ok(FlushOutcome::Blocked {
                    spans: count,
                    reason: error.to_string(),
                })
            }
        };

        let confirmed = tokio::select! {
            biased;
            changed = telemetry_revocations.changed() => {
                let _ = changed;
                return Ok(FlushOutcome::NotLinked);
            }
            confirmed = tokio::time::timeout(CONSENT_READ_TIMEOUT, check.confirm()) => confirmed,
        };
        match confirmed {
            Ok(Ok(())) => {}
            Ok(Err(refusal)) => {
                // What the caller projected no longer reflects consent. Nothing
                // was offered under this submission id, so dropping it is safe.
                if let Some(scope) = self
                    .link
                    .scoped_submission
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_mut()
                {
                    if scope
                        .pending
                        .as_ref()
                        .is_some_and(|value| value.submission_id == submission.submission_id)
                    {
                        scope.pending = None;
                    }
                    scope.spool.take(usize::MAX);
                }
                return Err(refusal);
            }
            Err(_) => {
                return Ok(FlushOutcome::Retained {
                    spans: count,
                    reason: format!(
                        "the Temps Cloud telemetry consent of a scoped batch could not be \
                         confirmed within {} s, so it was not sent this attempt",
                        CONSENT_READ_TIMEOUT.as_secs()
                    ),
                })
            }
        }
        if !self.link.still_offering(generation) {
            return Ok(FlushOutcome::NotLinked);
        }

        let result = tokio::select! {
            biased;
            changed = telemetry_revocations.changed() => {
                let _ = changed;
                return Ok(FlushOutcome::NotLinked);
            }
            result = client.ship(&token, submission.submission_id, submission.spans.clone()) => result,
        };

        if !self.link.telemetry_enabled.load(Ordering::Acquire)
            || self.link.generation.load(Ordering::SeqCst) != generation
        {
            // Consent was withdrawn, or the link changed origin, while the
            // request was in flight. The batch must not be counted as shipped
            // against a link that no longer exists.
            return Ok(FlushOutcome::NotLinked);
        }

        Ok(match result {
            Ok(ack) => {
                self.link.credential_rejected.store(false, Ordering::SeqCst);
                if let Some(scope) = self
                    .link
                    .scoped_submission
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_mut()
                {
                    if scope
                        .pending
                        .as_ref()
                        .is_some_and(|value| value.submission_id == submission.submission_id)
                    {
                        scope.pending = None;
                    }
                }
                if let Some(warning) = ack.warning {
                    // The mirror path records this as `MirrorHealth::Degraded`;
                    // a scope must not overwrite that surface, but the operator
                    // still has to be able to find out that Cloud accepted this
                    // submission while degraded.
                    tracing::warn!(
                        spans = count,
                        warning = ?warning,
                        "Temps Cloud accepted a scoped submission but the tenant is degraded"
                    );
                }
                FlushOutcome::Shipped { spans: count }
            }
            Err(error) => {
                if matches!(error, CloudError::CredentialRejected) {
                    self.link.credential_rejected.store(true, Ordering::SeqCst);
                }
                let reason = error.to_string();
                // The batch stays in the scope's pending slot with its
                // submission id, so a retry is idempotent. Never infer from a
                // refusal that the caller's spans are disposable.
                if error.is_retryable() {
                    FlushOutcome::Retained {
                        spans: count,
                        reason,
                    }
                } else {
                    FlushOutcome::Blocked {
                        spans: count,
                        reason,
                    }
                }
            }
        })
    }
}

/// Names the type without reading its queue. Formatting deliberately takes no
/// lock: a `Debug` impl that did could deadlock whoever is holding one, and the
/// interesting numbers are already available through [`SubmissionScope::spooled`]
/// and [`SubmissionScope::dropped`].
impl std::fmt::Debug for SubmissionScope<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubmissionScope").finish_non_exhaustive()
    }
}

impl Drop for SubmissionScope<'_> {
    /// Release the claim. Anything still queued is discarded: a scoped caller
    /// resumes from its own durable cursor, so holding a half-shipped batch
    /// after the caller has gone would be a leak, not a recovery.
    fn drop(&mut self) {
        *self
            .link
            .scoped_submission
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
    }
}

#[cfg(test)]
mod postgres_persistence_tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn postgres_state_save_does_not_depend_on_the_callers_runtime() {
        let encryption = Arc::new(
            temps_core::EncryptionService::new(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            )
            .expect("test encryption key"),
        );
        let state = EnrollmentState::new("https://cloud.example.test");
        let (sender, receiver) = sync_channel::<PostgresStateWrite>(1);
        let writer = std::thread::spawn(move || {
            let write = receiver.recv().expect("state write request");
            assert!(!write.ciphertext.is_empty());
            write.response.send(Ok(())).expect("state write response");
        });
        let link = CloudLink::from_loaded(
            Some(state.clone()),
            None,
            PathBuf::from("unused-in-postgres-mode"),
            "test-agent".to_string(),
            false,
            Some(encryption),
            StatePersistence::Postgres(sender),
        );

        link.save_state(&state)
            .expect("dedicated writer must complete while current-thread runtime is blocked");
        writer.join().expect("writer thread");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn uncertain_postgres_write_poisons_later_mutations() {
        let encryption = Arc::new(
            temps_core::EncryptionService::new(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            )
            .expect("test encryption key"),
        );
        let state = EnrollmentState::new("https://cloud.example.test");
        let (sender, receiver) = sync_channel::<PostgresStateWrite>(1);
        let writer = std::thread::spawn(move || {
            let write = receiver.recv().expect("state write request");
            std::thread::sleep(Duration::from_millis(200));
            let _ = write.response.send(Ok(()));
        });
        let link = CloudLink::from_loaded(
            Some(state.clone()),
            None,
            PathBuf::from("unused-in-postgres-mode"),
            "test-agent".to_string(),
            false,
            Some(encryption),
            StatePersistence::Postgres(sender),
        );

        let first = link
            .save_state(&state)
            .expect_err("timed-out write must have an uncertain outcome");
        assert!(first.to_string().contains("uncertain"));
        let second = link
            .save_state(&state)
            .expect_err("later mutations must remain blocked");
        assert!(second.to_string().contains("restart the control plane"));
        writer.join().expect("writer thread");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn postgres_state_survives_scratch_directory_replacement() {
        let database = match temps_test_utils::TestDatabase::new().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping Cloud state integration test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("Cloud state test database failed: {error}"),
        };
        database
            .db
            .execute(Statement::from_string(
                DatabaseBackend::Postgres,
                "CREATE TABLE stateless_cloud_link_state (\
                    id SMALLINT PRIMARY KEY CHECK (id = 1), \
                    ciphertext TEXT NOT NULL, updated_at TIMESTAMPTZ NOT NULL\
                )"
                .to_string(),
            ))
            .await
            .expect("create Cloud state table");
        let encryption = Arc::new(
            temps_core::EncryptionService::new(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            )
            .expect("test encryption key"),
        );
        let first_directory = tempfile::tempdir().expect("first scratch directory");
        let state_path = first_directory.path().join("cloud-link/state.json");
        let tenant_id = Uuid::new_v4();
        let mut original = EnrollmentState::new("https://cloud.example.test");
        original.token = Some("test-instance-token".to_string());
        original.tenant_id = Some(tenant_id);
        original
            .save_encrypted(&state_path, &encryption)
            .expect("persist legacy local Cloud state");
        let expected_instance_id = original.instance_id;

        let migrated = CloudLink::load_encrypted_postgres(
            first_directory.path().to_path_buf(),
            "test-agent",
            encryption.clone(),
            database.db.clone(),
            database.database_url.clone(),
            false,
        )
        .await
        .expect("migrate local Cloud state to PostgreSQL");
        assert!(migrated.is_linked());
        assert_eq!(migrated.instance_id(), Some(expected_instance_id));
        assert_eq!(migrated.tenant_id(), Some(tenant_id));
        drop(migrated);
        drop(first_directory);

        let replacement_directory = tempfile::tempdir().expect("replacement scratch directory");
        let restored = CloudLink::load_encrypted_postgres(
            replacement_directory.path().to_path_buf(),
            "test-agent",
            encryption,
            database.db.clone(),
            database.database_url.clone(),
            false,
        )
        .await
        .expect("load Cloud state after scratch replacement");
        assert!(restored.is_linked());
        assert_eq!(restored.instance_id(), Some(expected_instance_id));
        assert_eq!(restored.tenant_id(), Some(tenant_id));
        assert!(!replacement_directory
            .path()
            .join("cloud-link/state.json")
            .exists());
    }
}

#[cfg(test)]
mod enrollment_kind_tests {
    use super::*;

    #[test]
    fn an_instance_with_no_credential_is_a_first_enrollment() {
        let tenant = Uuid::new_v4();
        let instance = Uuid::new_v4();
        let kind = EnrollmentKind::classify(false, None, tenant, instance, None, false)
            .expect("an unlinked instance may enroll for any organization");

        assert_eq!(kind, EnrollmentKind::First);
        assert!(kind.establishes_new_link());
        assert_eq!(kind.as_str(), "first");
    }

    #[test]
    fn re_authenticating_the_same_tenant_does_not_establish_a_new_link() {
        // The credential-recovery path: a token was revoked or rotated at the
        // backend and the operator pasted a fresh code for the *same* account.
        // Nothing about the link is new, so nothing that belongs to linking —
        // least of all a spend — may fire again.
        let tenant = Uuid::new_v4();
        let instance = Uuid::new_v4();
        let kind =
            EnrollmentKind::classify(true, Some(tenant), tenant, instance, Some(instance), false)
                .expect("re-enrolling for the same organization is allowed");

        assert_eq!(kind, EnrollmentKind::ReEnrolled { tenant_id: tenant });
        assert!(!kind.establishes_new_link());
        assert_eq!(kind.as_str(), "re_enrolled");
    }

    #[test]
    fn a_linked_instance_is_never_classified_onto_another_organization() {
        // Switching organization is a disconnect followed by a first
        // enrollment. A code for another organization on a linked instance is
        // refused with both organizations named, never classified as a link.
        let linked = Uuid::new_v4();
        let requested = Uuid::new_v4();
        let instance = Uuid::new_v4();

        let refusal = EnrollmentKind::classify(
            true,
            Some(linked),
            requested,
            instance,
            Some(instance),
            false,
        )
        .expect_err("another organization's code must be refused while linked");

        match refusal {
            CloudError::LinkedToDifferentOrganization {
                linked_tenant_id,
                requested_tenant_id,
            } => {
                assert_eq!(linked_tenant_id, Some(linked));
                assert_eq!(requested_tenant_id, requested);
            }
            other => panic!("expected an organization refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_link_with_no_recorded_organization_must_disconnect_before_enrolling_again() {
        // A half-written older state can carry a token and no organization.
        // It cannot be shown to be the same organization, and disconnecting
        // first is always possible, so it is refused rather than guessed.
        let tenant = Uuid::new_v4();
        let instance = Uuid::new_v4();

        let refusal = EnrollmentKind::classify(true, None, tenant, instance, None, false)
            .expect_err("an unrecorded organization cannot be shown to be the same one");

        assert!(matches!(
            refusal,
            CloudError::LinkedToDifferentOrganization {
                linked_tenant_id: None,
                ..
            }
        ));
        assert!(refusal.to_string().contains("Disconnect from Cloud first"));
    }

    #[test]
    fn a_targeted_reconnect_does_not_establish_a_new_link() {
        let requested_instance_id = Uuid::new_v4();
        let historical_instance_id = Uuid::new_v4();
        let kind = EnrollmentKind::classify(
            false,
            None,
            Uuid::new_v4(),
            requested_instance_id,
            Some(historical_instance_id),
            true,
        )
        .expect("an unlinked instance may reconnect");

        assert_eq!(
            kind,
            EnrollmentKind::Reconnected {
                instance_id: historical_instance_id
            }
        );
        assert!(!kind.establishes_new_link());
        assert_eq!(kind.as_str(), "reconnected");
    }

    #[test]
    fn a_same_identity_targeted_reconnect_uses_the_explicit_marker() {
        let instance_id = Uuid::new_v4();
        let kind = EnrollmentKind::classify(
            false,
            None,
            Uuid::new_v4(),
            instance_id,
            Some(instance_id),
            true,
        )
        .expect("an unlinked instance may reconnect");

        assert_eq!(kind, EnrollmentKind::Reconnected { instance_id });
        assert!(!kind.establishes_new_link());
    }
}

#[cfg(test)]
mod unreadable_state_tests {
    use super::*;
    use crate::state::StateError;

    #[test]
    fn explicit_loopback_policy_survives_encrypted_restart() {
        let directory = tempfile::tempdir().unwrap();
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "restart-loopback-policy-key",
        ));
        let first = CloudLink::load_encrypted_for_loopback_development(
            directory.path().to_path_buf(),
            "test-agent",
            encryption.clone(),
        );
        first
            .configure(BackendUrl::loopback_development("http://127.0.0.1:19202").unwrap())
            .unwrap();
        drop(first);

        let restarted =
            CloudLink::load_encrypted(directory.path().to_path_buf(), "test-agent", encryption);
        assert!(restarted.allows_loopback_development());
        assert!(restarted.parse_backend("http://127.0.0.1:19202").is_ok());
        assert!(matches!(
            restarted.status(),
            LinkStatus::AwaitingEnrollment { base_url }
                if base_url == "http://127.0.0.1:19202/"
        ));
    }

    #[tokio::test]
    async fn corrupt_state_is_visible_and_cannot_be_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let state_path = directory.path().join("cloud-link/state.json");
        std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        let corrupt = b"{recoverable-but-currently-corrupt";
        std::fs::write(&state_path, corrupt).unwrap();

        let link =
            CloudLink::load_for_loopback_development(directory.path().to_path_buf(), "test-agent");
        assert!(matches!(link.status(), LinkStatus::StateUnreadable { .. }));

        let backend = BackendUrl::loopback_development("http://127.0.0.1:19200").unwrap();
        assert!(matches!(
            link.configure(backend),
            Err(StateError::UnreadableStateBlocksMutation { .. })
        ));
        assert!(matches!(
            link.disconnect(),
            Err(StateError::UnreadableStateBlocksMutation { .. })
        ));
        assert!(matches!(
            link.enroll("code").await,
            Err(CloudError::LinkStateUnreadable { .. })
        ));
        assert_eq!(std::fs::read(&state_path).unwrap(), corrupt);
    }

    #[test]
    fn encryption_key_mismatch_blocks_mutation_and_preserves_ciphertext() {
        let directory = tempfile::tempdir().unwrap();
        let state_path = directory.path().join("cloud-link/state.json");
        let original_encryption =
            temps_core::EncryptionService::new_from_password("original-cloud-link-key");
        EnrollmentState::new("http://127.0.0.1:19200")
            .save_encrypted(&state_path, &original_encryption)
            .unwrap();
        let ciphertext = std::fs::read(&state_path).unwrap();

        let wrong_encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "different-cloud-link-key",
        ));
        let link = CloudLink::load_encrypted_for_loopback_development(
            directory.path().to_path_buf(),
            "test-agent",
            wrong_encryption,
        );

        assert!(matches!(link.status(), LinkStatus::StateUnreadable { .. }));
        let backend = BackendUrl::loopback_development("http://127.0.0.1:19201").unwrap();
        assert!(matches!(
            link.configure(backend),
            Err(StateError::UnreadableStateBlocksMutation { .. })
        ));
        assert_eq!(std::fs::read(&state_path).unwrap(), ciphertext);
    }
}

#[cfg(test)]
mod submission_scope_tests {
    use std::net::SocketAddr;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use axum::{extract::State, routing::post, Json, Router};
    use temps_cloud_protocol::TelemetryBatch;

    use super::*;

    /// Counts accepted spans per producer, keyed by the prefix each test gives
    /// its span names. The whole question a scope answers is "whose spans were
    /// those", so the stub has to be able to answer it too.
    #[derive(Clone, Default)]
    struct Stub {
        mirror_spans: Arc<AtomicUsize>,
        scoped_spans: Arc<AtomicUsize>,
    }

    async fn serve(stub: Stub) -> Option<String> {
        let app = Router::new()
            .route(
                "/v1/enroll",
                post(|| async {
                    Json(serde_json::json!({
                        "tenant_id": Uuid::new_v4(),
                        "instance_token": "inst_submission_scope_test"
                    }))
                }),
            )
            .route(
                "/v1/telemetry",
                post(
                    |State(stub): State<Stub>, Json(batch): Json<TelemetryBatch>| async move {
                        let spans = batch.spans.len();
                        for span in &batch.spans {
                            if span.name.starts_with("scoped") {
                                stub.scoped_spans.fetch_add(1, Ordering::SeqCst);
                            } else {
                                stub.mirror_spans.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        Json(serde_json::json!({
                            "submission_id": batch.submission_id,
                            "processed_spans": spans,
                            "stored_spans": spans,
                            "metered_bytes": 1
                        }))
                    },
                ),
            )
            .with_state(stub);
        let listener = match tokio::net::TcpListener::bind::<SocketAddr>(
            "127.0.0.1:0".parse().expect("loopback address must parse"),
        )
        .await
        {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipping submission scope network test: sandbox denied TCP bind");
                return None;
            }
            Err(error) => panic!("test server must bind: {error}"),
        };
        let address = listener.local_addr().expect("test server has an address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Some(format!("http://{address}"))
    }

    fn span(name: String) -> SpanRecord {
        SpanRecord {
            trace_id: "4bf92f3577b34da6a3ce929d0e0e4736".into(),
            span_id: format!("span-{name}"),
            name,
            ts_millis: 1,
            duration_ms: 1.0,
            attributes: Default::default(),
            ..Default::default()
        }
    }

    fn spans(prefix: &str, count: usize) -> Vec<SpanRecord> {
        (0..count).map(|i| span(format!("{prefix}-{i}"))).collect()
    }

    async fn linked_test_link(stub: Stub) -> Option<(Arc<CloudLink>, tempfile::TempDir)> {
        let directory = tempfile::tempdir().expect("temporary directory must be created");
        let backend = serve(stub).await?;
        let link = Arc::new(CloudLink::load_for_loopback_development(
            directory.path().to_path_buf(),
            "submission-scope-test",
        ));
        link.configure(
            crate::BackendUrl::loopback_development(&backend)
                .expect("stub backend URL must be accepted"),
        )
        .expect("test link must be configured");
        link.enroll("scope-code")
            .await
            .expect("test link must enroll");
        link.set_feature_switches(crate::CloudFeatureSwitches {
            telemetry: true,
            ..Default::default()
        })
        .expect("enable telemetry export");
        Some((link, directory))
    }

    /// Poll until `condition` holds, so the test never depends on a sleep being
    /// long enough on a loaded machine.
    async fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
        for _ in 0..2_000 {
            if condition() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        false
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_scope_drains_its_own_batch_while_the_mirror_is_recording() {
        // ADR-042 P0. This is the whole reason a scope exists: the shared spool
        // is being written to and drained by the live mirror throughout, and the
        // scoped caller must still be able to say "my batch shipped".
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };

        let mirror_running = Arc::new(AtomicBool::new(true));
        let mirror = tokio::spawn({
            let link = Arc::clone(&link);
            let mirror_running = Arc::clone(&mirror_running);
            async move {
                while mirror_running.load(Ordering::SeqCst) {
                    link.record(spans("mirror", 5));
                    let _ = link.flush().await;
                    tokio::task::yield_now().await;
                }
            }
        });

        // Do not start measuring until the mirror is demonstrably shipping, or
        // a green test would prove nothing about concurrency.
        assert!(
            wait_until(|| stub.mirror_spans.load(Ordering::SeqCst) > 0).await,
            "the mirror must be shipping before the scoped submission starts"
        );
        let mirror_baseline = stub.mirror_spans.load(Ordering::SeqCst);

        let scope = link
            .submission_scope()
            .expect("a fresh link has no open scope");
        // More than one `BATCH_SIZE`, so the drain loop runs several times with
        // the mirror interleaving between iterations.
        let offered = BATCH_SIZE + 137;
        scope.record(spans("scoped", offered));

        let mut shipped = 0usize;
        for _ in 0..8 {
            match scope.flush().await {
                FlushOutcome::Shipped { spans } => shipped += spans,
                FlushOutcome::Idle => break,
                other => panic!("scoped flush must not fail: {other:?}"),
            }
            if scope.spooled() == 0 {
                break;
            }
        }

        assert_eq!(
            scope.spooled(),
            0,
            "the scope's drain-complete test must settle even while the mirror records"
        );
        assert_eq!(
            shipped, offered,
            "the scope must count exactly the spans it offered, not the mirror's"
        );
        assert_eq!(scope.dropped(), 0, "nothing may be shed at this size");
        assert_eq!(
            stub.scoped_spans.load(Ordering::SeqCst),
            offered,
            "Cloud must have received exactly the scoped batch"
        );
        assert!(
            stub.mirror_spans.load(Ordering::SeqCst) > mirror_baseline,
            "the mirror must have kept shipping during the scoped submission"
        );

        mirror_running.store(false, Ordering::SeqCst);
        let _ = tokio::time::timeout(Duration::from_secs(5), mirror).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mirror_traffic_is_invisible_to_a_scope_and_the_scope_to_the_mirror() {
        // The two counters must not see each other in either direction: a
        // backfill that counted mirror spans would over-report progress, and a
        // mirror whose `spooled()` included a backfill would tell the operator
        // their live telemetry is backlogged when it is not.
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };

        let scope = link
            .submission_scope()
            .expect("a fresh link has no open scope");
        scope.record(spans("scoped", 40));
        link.record(spans("mirror", 25));

        assert_eq!(scope.spooled(), 40, "the scope sees only its own spans");
        assert_eq!(link.spooled(), 25, "the mirror sees only its own spans");

        assert_eq!(scope.flush().await, FlushOutcome::Shipped { spans: 40 });
        assert_eq!(
            scope.spooled(),
            0,
            "the scope drained without touching the mirror's queue"
        );
        assert_eq!(
            link.spooled(),
            25,
            "a scoped flush must never ship the mirror's spans"
        );
        assert_eq!(stub.scoped_spans.load(Ordering::SeqCst), 40);
        assert_eq!(stub.mirror_spans.load(Ordering::SeqCst), 0);

        assert_eq!(link.flush().await, FlushOutcome::Shipped { spans: 25 });
        assert_eq!(stub.mirror_spans.load(Ordering::SeqCst), 25);
    }

    #[tokio::test]
    async fn only_one_scope_may_be_open_at_a_time() {
        // Two scoped callers would reintroduce exactly the conflation a scope
        // removes, so the second one is refused rather than quietly sharing.
        let directory = tempfile::tempdir().expect("temporary directory must be created");
        let link = CloudLink::load_for_loopback_development(
            directory.path().to_path_buf(),
            "submission-scope-test",
        );

        let first = link.submission_scope().expect("the first scope opens");
        let busy = link
            .submission_scope()
            .expect_err("a second concurrent scope must be refused");
        assert!(
            busy.to_string().contains("already open"),
            "the refusal must say what is in the way: {busy}"
        );

        drop(first);
        assert!(
            link.submission_scope().is_ok(),
            "dropping a scope must release the claim"
        );
    }

    #[tokio::test]
    async fn revoking_telemetry_export_empties_an_open_scope() {
        // Consent withdrawal must not leave exportable customer data resident in
        // a scope any more than in the mirror spool, and the caller must learn
        // why rather than seeing an empty queue and assuming success.
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let scope = link
            .submission_scope()
            .expect("a fresh link has no open scope");
        scope.record(spans("scoped", 12));
        assert_eq!(scope.spooled(), 12);

        link.set_feature_switches(crate::CloudFeatureSwitches::default())
            .expect("disable telemetry export");

        assert_eq!(scope.spooled(), 0, "revocation must drop the queued spans");
        assert_eq!(
            scope.flush().await,
            FlushOutcome::NotLinked,
            "the caller must be told the link went away, not that it drained"
        );
        assert_eq!(stub.scoped_spans.load(Ordering::SeqCst), 0);
    }
}

#[cfg(test)]
mod first_link_enrollment_tests {
    use std::net::SocketAddr;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use axum::{extract::State, routing::post, Json, Router};
    use temps_cloud_protocol::EnrollRequest;
    use tokio::sync::Notify;

    use super::*;

    /// A backend that answers immediately for any code, except one whose
    /// code starts with `SLOW-`: that request is parked until the test says
    /// `release`, which is how the test puts an operator enrollment in the
    /// middle of an unattended one's round-trip. Every response carries a
    /// tenant derived from the code so the test can tell whose link stuck.
    #[derive(Clone, Default)]
    struct Stub {
        slow_requests_parked: Arc<AtomicUsize>,
        release: Arc<Notify>,
        redeemed: Arc<AtomicUsize>,
        reassignment_support: Arc<Mutex<Vec<bool>>>,
    }

    /// A code ending in `-RENEWED` belongs to the same organization as the
    /// code without it, as a fresh code for the same account does.
    fn tenant_for(code: &str) -> Uuid {
        let organization = code.strip_suffix("-RENEWED").unwrap_or(code);
        Uuid::new_v5(&Uuid::NAMESPACE_OID, organization.as_bytes())
    }

    async fn serve(stub: Stub) -> Option<String> {
        let app = Router::new()
            .route(
                "/v1/enroll",
                post(
                    |State(stub): State<Stub>, Json(request): Json<EnrollRequest>| async move {
                        if request.enrollment_code.starts_with("SLOW-") {
                            stub.slow_requests_parked.fetch_add(1, Ordering::SeqCst);
                            stub.release.notified().await;
                        }
                        stub.redeemed.fetch_add(1, Ordering::SeqCst);
                        stub.reassignment_support
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push(request.supports_instance_reassignment);
                        let reassigned_instance_id =
                            (request.enrollment_code.starts_with("RECONNECT-")
                                || request.enrollment_code.starts_with("UNSAFE-RECONNECT-"))
                            .then(|| tenant_for("historical-instance"));
                        Json(temps_cloud_protocol::EnrollResponse {
                            tenant_id: tenant_for(&request.enrollment_code),
                            instance_id: reassigned_instance_id,
                            reconnected: request.enrollment_code.starts_with("RECONNECT-"),
                            instance_token: format!("inst_{}", request.enrollment_code),
                            account_email: None,
                            capabilities: vec![],
                        })
                    },
                ),
            )
            .with_state(stub);
        let listener = match tokio::net::TcpListener::bind::<SocketAddr>(
            "127.0.0.1:0".parse().expect("loopback address must parse"),
        )
        .await
        {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipping first-link enrollment network test: sandbox denied TCP bind");
                return None;
            }
            Err(error) => panic!("test server must bind: {error}"),
        };
        let address = listener.local_addr().expect("test server has an address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Some(format!("http://{address}"))
    }

    async fn configured_link(stub: Stub) -> Option<(Arc<CloudLink>, tempfile::TempDir)> {
        let directory = tempfile::tempdir().expect("temporary directory must be created");
        let backend = serve(stub).await?;
        let link = Arc::new(CloudLink::load_for_loopback_development(
            directory.path().to_path_buf(),
            "first-link-test",
        ));
        link.configure(
            crate::BackendUrl::loopback_development(&backend)
                .expect("stub backend URL must be accepted"),
        )
        .expect("test link must be configured");
        Some((link, directory))
    }

    async fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
        for _ in 0..2_000 {
            if condition() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        false
    }

    #[tokio::test]
    async fn an_unlinked_instance_is_linked_by_the_first_link_only_path() {
        let stub = Stub::default();
        let Some((link, _directory)) = configured_link(stub.clone()).await else {
            return;
        };

        let outcome = link
            .enroll_if_unlinked("first-code")
            .await
            .expect("enrollment must succeed against the stub");

        match outcome {
            FirstLinkEnrollment::Established(enrollment) => {
                assert_eq!(enrollment.kind, EnrollmentKind::First);
                assert_eq!(
                    link.credential_issued_at(),
                    Some(enrollment.credential_issued_at)
                );
            }
            other => panic!("expected a first enrollment, got {other:?}"),
        }
        assert!(link.is_linked());
        assert_eq!(link.tenant_id(), Some(tenant_for("FIRST-CODE")));
    }

    #[tokio::test]
    async fn an_already_linked_instance_never_sends_the_code_to_the_backend() {
        let stub = Stub::default();
        let Some((link, _directory)) = configured_link(stub.clone()).await else {
            return;
        };
        link.enroll("operator-code")
            .await
            .expect("operator enrollment must succeed");
        let before = stub.redeemed.load(Ordering::SeqCst);

        let outcome = link
            .enroll_if_unlinked("stale-env-code")
            .await
            .expect("a no-op must not be an error");

        assert_eq!(outcome, FirstLinkEnrollment::AlreadyLinked);
        assert_eq!(
            stub.redeemed.load(Ordering::SeqCst),
            before,
            "a stale code must not be redeemed on the backend"
        );
        assert_eq!(link.tenant_id(), Some(tenant_for("OPERATOR-CODE")));
    }

    #[tokio::test]
    async fn a_targeted_enrollment_atomically_adopts_and_persists_the_cloud_identity() {
        let stub = Stub::default();
        let Some((link, directory)) = configured_link(stub.clone()).await else {
            return;
        };
        let generated_instance_id = link.instance_id().expect("configured instance identity");
        let historical_instance_id = tenant_for("historical-instance");

        let kind = link
            .enroll("reconnect-abcd-efgh")
            .await
            .expect("targeted enrollment must succeed")
            .kind;

        assert_eq!(
            kind,
            EnrollmentKind::Reconnected {
                instance_id: historical_instance_id
            }
        );
        assert!(!kind.establishes_new_link());
        assert_ne!(generated_instance_id, historical_instance_id);
        assert_eq!(link.instance_id(), Some(historical_instance_id));
        assert_eq!(
            stub.reassignment_support
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_slice(),
            &[true]
        );

        drop(link);
        let restored = CloudLink::load_for_loopback_development(
            directory.path().to_path_buf(),
            "first-link-test",
        );
        assert_eq!(restored.instance_id(), Some(historical_instance_id));
        assert!(restored.is_linked());
    }

    #[tokio::test]
    async fn credential_recovery_does_not_advertise_identity_reassignment() {
        let stub = Stub::default();
        let Some((link, _directory)) = configured_link(stub.clone()).await else {
            return;
        };

        link.enroll("first-code").await.expect("first enrollment");
        link.enroll("first-code-renewed")
            .await
            .expect("credential recovery enrollment");

        assert_eq!(
            stub.reassignment_support
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_slice(),
            &[true, false]
        );
    }

    #[tokio::test]
    async fn a_linked_instance_rejects_a_different_returned_identity_without_persisting_it() {
        let stub = Stub::default();
        let Some((link, directory)) = configured_link(stub.clone()).await else {
            return;
        };
        link.enroll("first-code").await.expect("first enrollment");
        let linked_instance_id = link.instance_id().expect("linked instance identity");
        let linked_tenant_id = link.tenant_id().expect("linked tenant identity");

        let error = link
            .enroll("unsafe-reconnect-abcd-efgh")
            .await
            .expect_err("a linked installation must not change identity");

        assert!(error.to_string().contains("disconnect"));
        assert_eq!(link.instance_id(), Some(linked_instance_id));
        assert_eq!(link.tenant_id(), Some(linked_tenant_id));
        drop(link);

        let restored = CloudLink::load_for_loopback_development(
            directory.path().to_path_buf(),
            "first-link-test",
        );
        assert_eq!(restored.instance_id(), Some(linked_instance_id));
        assert_eq!(restored.tenant_id(), Some(linked_tenant_id));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_operator_enrollment_during_the_round_trip_is_never_overwritten() {
        // The race the first-link-only path exists to close: the instance is
        // unlinked when the unattended enrollment starts, an operator links
        // it to *their* tenant while the environment code is still being
        // redeemed, and the delayed response must not replace that choice.
        let stub = Stub::default();
        let Some((link, _directory)) = configured_link(stub.clone()).await else {
            return;
        };

        let unattended = tokio::spawn({
            let link = Arc::clone(&link);
            async move { link.enroll_if_unlinked("slow-env-code").await }
        });
        assert!(
            wait_until(|| stub.slow_requests_parked.load(Ordering::SeqCst) == 1).await,
            "the unattended enrollment must be in flight before the operator acts"
        );

        let operator = link
            .enroll("operator-code")
            .await
            .expect("operator enrollment must succeed while the other is parked");
        assert_eq!(operator.kind, EnrollmentKind::First);
        assert_eq!(link.tenant_id(), Some(tenant_for("OPERATOR-CODE")));

        stub.release.notify_one();
        let outcome = unattended
            .await
            .expect("unattended task must not panic")
            .expect("losing the race is an outcome, not an error");

        assert_eq!(outcome, FirstLinkEnrollment::LostRaceToConcurrentEnrollment);
        assert_eq!(
            link.tenant_id(),
            Some(tenant_for("OPERATOR-CODE")),
            "the operator's tenant must survive the delayed unattended response"
        );
        assert!(link.is_linked());
    }
}

#[cfg(test)]
mod consent_reprojection_tests {
    use std::collections::{BTreeMap, BTreeSet, HashMap};
    use std::net::SocketAddr;

    use axum::{extract::State, routing::post, Json, Router};
    use temps_cloud_protocol::TelemetryBatch;

    use super::*;

    /// Keeps every batch Cloud accepted, so a test can read the attributes
    /// that actually left.
    #[derive(Clone, Default)]
    struct Stub {
        accepted: Arc<Mutex<Vec<TelemetryBatch>>>,
        /// Batches still to be stored but answered with an acknowledgement
        /// the client cannot accept, as when the real one is lost.
        lose_acks: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Stub {
        fn accepted(&self) -> Vec<TelemetryBatch> {
            self.accepted
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    const ORGANIZATION: Uuid = Uuid::from_u128(0x0a);
    const OTHER_ORGANIZATION: Uuid = Uuid::from_u128(0x0b);

    fn organization_of(code: &str) -> Uuid {
        if code.to_ascii_lowercase().starts_with("other-org") {
            OTHER_ORGANIZATION
        } else {
            ORGANIZATION
        }
    }

    async fn serve(stub: Stub) -> Option<String> {
        let app = Router::new()
            .route(
                "/v1/enroll",
                // A distinct credential per enrollment code, as Cloud issues
                // one per enrollment: re-enrolling changes the pseudonym key.
                // Every code belongs to one organization except those starting
                // `other-org`, which belong to a second one.
                post(
                    |Json(request): Json<temps_cloud_protocol::EnrollRequest>| async move {
                        Json(serde_json::json!({
                            "tenant_id": organization_of(&request.enrollment_code),
                            "instance_token": format!("inst_{}", request.enrollment_code)
                        }))
                    },
                ),
            )
            .route(
                "/v1/telemetry",
                post(
                    |State(stub): State<Stub>, Json(batch): Json<TelemetryBatch>| async move {
                        let mut spans = batch.spans.len();
                        let submission_id = batch.submission_id;
                        stub.accepted
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push(batch);
                        // Requests arrive one at a time (the flush lock), so a
                        // plain read-then-decrement cannot race here.
                        if stub.lose_acks.load(Ordering::SeqCst) > 0 {
                            stub.lose_acks.fetch_sub(1, Ordering::SeqCst);
                            spans = 0;
                        }
                        Json(serde_json::json!({
                            "submission_id": submission_id,
                            "processed_spans": spans,
                            "stored_spans": spans,
                            "metered_bytes": 1
                        }))
                    },
                ),
            )
            .with_state(stub);
        let listener = match tokio::net::TcpListener::bind::<SocketAddr>(
            "127.0.0.1:0".parse().expect("loopback address must parse"),
        )
        .await
        {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipping consent reprojection network test: sandbox denied TCP bind");
                return None;
            }
            Err(error) => panic!("test server must bind: {error}"),
        };
        let address = listener.local_addr().expect("test server has an address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Some(format!("http://{address}"))
    }

    async fn linked_test_link(stub: Stub) -> Option<(Arc<CloudLink>, tempfile::TempDir)> {
        let directory = tempfile::tempdir().expect("temporary directory must be created");
        let backend = serve(stub).await?;
        let link = Arc::new(CloudLink::load_for_loopback_development(
            directory.path().to_path_buf(),
            "consent-reprojection-test",
        ));
        link.configure(
            crate::BackendUrl::loopback_development(&backend)
                .expect("stub backend URL must be accepted"),
        )
        .expect("test link must be configured");
        link.enroll("consent-code")
            .await
            .expect("test link must enroll");
        link.set_feature_switches(crate::CloudFeatureSwitches {
            telemetry: true,
            ..Default::default()
        })
        .expect("enable telemetry export");
        Some((link, directory))
    }

    /// The link persisted in `directory`, loaded again with export enabled.
    async fn linked_again(directory: &std::path::Path, _stub: &Stub) -> Arc<CloudLink> {
        let link = Arc::new(CloudLink::load_for_loopback_development(
            directory.to_path_buf(),
            "consent-reprojection-test",
        ));
        link.set_feature_switches(crate::CloudFeatureSwitches {
            telemetry: true,
            ..Default::default()
        })
        .expect("enable telemetry export");
        link
    }

    /// The projects' allowlists as the operator has them right now; a test
    /// edits it between recording and flushing.
    #[derive(Default)]
    struct Allowlists(Mutex<HashMap<i32, BTreeSet<String>>>);

    impl Allowlists {
        fn set(&self, project_id: i32, keys: &[&str]) {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(project_id, keys.iter().map(|key| key.to_string()).collect());
        }
    }

    /// Projects in the map are queryable with those keys; any other project
    /// is answered metered-only.

    #[async_trait::async_trait]
    impl ConsentReprojector for Allowlists {
        async fn current_consent(
            &self,
            project_ids: &[i32],
        ) -> Result<AttributeConsent, ConsentLookupError> {
            let allowlists = self
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            Ok(AttributeConsent::new(
                project_ids
                    .iter()
                    .map(|id| {
                        let consent = match allowlists.get(id) {
                            Some(keys) => crate::consent::ProjectConsent::Queryable {
                                allowed_keys: keys.clone(),
                            },
                            None => crate::consent::ProjectConsent::MeteredOnly,
                        };
                        (*id, consent)
                    })
                    .collect(),
            ))
        }
    }

    struct UnreadableConsent;

    #[async_trait::async_trait]
    impl ConsentReprojector for UnreadableConsent {
        async fn current_consent(
            &self,
            project_ids: &[i32],
        ) -> Result<AttributeConsent, ConsentLookupError> {
            Err(ConsentLookupError {
                project_ids: project_ids.to_vec(),
                reason: "the project table could not be read".into(),
            })
        }
    }

    /// A span as the queryable projection captures it.
    fn span(name: &str, attributes: &[(&str, &str)]) -> SpanRecord {
        SpanRecord {
            trace_id: "4bf92f3577b34da6a3ce929d0e0e4736".into(),
            span_id: format!("span-{name}"),
            name: name.into(),
            ts_millis: 1,
            duration_ms: 1.0,
            attributes: attributes
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            project_ref: "project-pseudonym".into(),
            ..Default::default()
        }
    }

    /// A Cloud-primary outbox row as the ingest path enqueues it: projected
    /// under the credential the link holds now, so it carries that
    /// credential's project pseudonym.
    fn outbox_row(link: &CloudLink, project_id: i32, mut span: SpanRecord) -> SpooledSpan {
        span.project_ref = link
            .pseudonymize_telemetry_id("project", &project_id.to_string())
            .expect("pseudonymise under the current credential");
        SpooledSpan {
            project_id: Some(project_id),
            span,
        }
    }

    fn attributes_of(batch: &TelemetryBatch, name: &str) -> BTreeMap<String, String> {
        batch
            .spans
            .iter()
            .find(|span| span.name == name)
            .unwrap_or_else(|| panic!("span {name} must have shipped"))
            .attributes
            .clone()
    }

    #[tokio::test]
    async fn a_spooled_span_whose_key_was_removed_ships_without_it() {
        // ADR-040 §10: the span was projected while `user.tier` was allowed,
        // then waited in the spool while the operator removed it. What leaves
        // is decided by the consent at flush time, not at capture time.
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let consent = Arc::new(Allowlists::default());
        consent.set(7, &["http.route", "user.tier"]);
        link.set_consent_source(consent.clone());

        link.record_for_projects(vec![
            SpooledSpan {
                project_id: Some(7),
                span: span(
                    "checkout",
                    &[("http.route", "/checkout"), ("user.tier", "gold")],
                ),
            },
            SpooledSpan {
                project_id: Some(8),
                span: span("orphan", &[("http.route", "/orphan")]),
            },
        ]);
        // Project 8 was queryable when its span was captured and is not any
        // more: the consent source no longer answers for it as queryable.
        consent.set(7, &["http.route"]);

        assert_eq!(link.flush().await, FlushOutcome::Shipped { spans: 2 });
        let accepted = stub.accepted();
        assert_eq!(accepted.len(), 1, "one submission must have reached Cloud");
        assert_eq!(
            attributes_of(&accepted[0], "checkout"),
            BTreeMap::from([("http.route".to_string(), "/checkout".to_string())]),
            "the withdrawn key must not leave; the one still allowed must"
        );
        let orphan = accepted[0]
            .spans
            .iter()
            .find(|shipped| shipped.name != "checkout")
            .expect("the other span must have shipped");
        assert_eq!(
            (
                orphan.name.as_str(),
                orphan.attributes.len(),
                orphan.project_ref.as_str()
            ),
            ("span", 0, ""),
            "a project no longer queryable ships only the metered shape: {orphan:?}"
        );
        assert_ne!(
            orphan.span_id, "span-orphan",
            "its real span id must not leave"
        );
    }

    #[tokio::test]
    async fn a_mirror_batch_whose_consent_cannot_be_read_waits_unsent() {
        // A consent that could not be checked is not a reason to ship the batch
        // as it was projected, nor to drop it: it stays pending, and the next
        // attempt applies the consent it can read then.
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        link.set_consent_source(Arc::new(UnreadableConsent));
        link.record_for_projects(vec![SpooledSpan {
            project_id: Some(7),
            span: span(
                "checkout",
                &[("http.route", "/checkout"), ("user.tier", "gold")],
            ),
        }]);

        match link.flush().await {
            FlushOutcome::Retained { spans, reason } => {
                assert_eq!(spans, 1);
                assert!(
                    reason.contains("consent") && reason.contains('7'),
                    "the reason must say whose consent could not be read: {reason}"
                );
            }
            other => panic!("an unreadable consent must keep the batch: {other:?}"),
        }
        assert!(stub.accepted().is_empty(), "nothing may leave unchecked");
        match link.health() {
            MirrorHealth::Buffering { spooled, reason } => {
                assert_eq!(spooled, 1);
                assert!(reason.contains("consent"), "{reason}");
            }
            other => panic!("health must say a batch is waiting and why, not {other:?}"),
        }

        let consent = Arc::new(Allowlists::default());
        consent.set(7, &["http.route"]);
        link.set_consent_source(consent);

        assert_eq!(link.flush().await, FlushOutcome::Shipped { spans: 1 });
        let accepted = stub.accepted();
        assert_eq!(accepted.len(), 1);
        assert_eq!(
            attributes_of(&accepted[0], "checkout"),
            BTreeMap::from([("http.route".to_string(), "/checkout".to_string())])
        );
    }

    /// A consent read that never answers, like a query stuck on a database
    /// that stopped responding. Signals when the read has started.
    #[derive(Default)]
    struct StalledConsent {
        entered: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl ConsentReprojector for StalledConsent {
        async fn current_consent(
            &self,
            _project_ids: &[i32],
        ) -> Result<AttributeConsent, ConsentLookupError> {
            self.entered.notify_one();
            std::future::pending().await
        }
    }

    fn checkout_span() -> Vec<SpooledSpan> {
        vec![SpooledSpan {
            project_id: Some(7),
            span: span("checkout", &[("http.route", "/checkout")]),
        }]
    }

    #[tokio::test]
    async fn a_consent_read_that_stalls_gives_up_and_keeps_the_batch() {
        // The read runs under the flush lock, so a stuck database must not
        // hold every other shipment back: it times out, nothing is sent, and
        // the batch waits for the next attempt.
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let consent = Arc::new(StalledConsent::default());
        link.set_consent_source(consent.clone());
        link.record_for_projects(checkout_span());

        let flush = tokio::spawn({
            let link = Arc::clone(&link);
            async move { link.flush().await }
        });
        // A producer batch accepted while the read is stuck must show in the
        // waiting count too, not only the batch being retained.
        consent.entered.notified().await;
        link.record_for_projects(checkout_span());

        let outcome = tokio::time::timeout(CONSENT_READ_TIMEOUT * 5, flush)
            .await
            .expect("the flush must give up on the consent read")
            .expect("the flush task completes");
        match outcome {
            FlushOutcome::Retained { spans, reason } => {
                assert_eq!(spans, 1);
                assert!(reason.contains("could not be read within"), "{reason}");
            }
            other => panic!("a stalled consent read must keep the batch: {other:?}"),
        }
        assert!(stub.accepted().is_empty(), "nothing may leave unchecked");
        match link.health() {
            MirrorHealth::Buffering { spooled, .. } => assert_eq!(
                spooled,
                link.spooled(),
                "the retained batch and the one accepted meanwhile both wait"
            ),
            other => panic!("health must say spans are waiting, not {other:?}"),
        }
        assert_eq!(link.spooled(), 2);

        let consent = Arc::new(Allowlists::default());
        consent.set(7, &["http.route"]);
        link.set_consent_source(consent);
        assert_eq!(link.flush().await, FlushOutcome::Shipped { spans: 1 });
        assert_eq!(link.flush().await, FlushOutcome::Shipped { spans: 1 });
    }

    #[tokio::test]
    async fn revoking_telemetry_export_interrupts_a_stalled_consent_read() {
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let consent = Arc::new(StalledConsent::default());
        link.set_consent_source(consent.clone());
        link.record_for_projects(checkout_span());

        let flush = tokio::spawn({
            let link = Arc::clone(&link);
            async move { link.flush().await }
        });
        consent.entered.notified().await;
        link.set_feature_switches(crate::CloudFeatureSwitches::default())
            .expect("disable telemetry export");

        let outcome = tokio::time::timeout(CONSENT_READ_TIMEOUT / 2, flush)
            .await
            .expect("revocation must end the flush before the read's own deadline")
            .expect("the flush task completes");
        assert_eq!(outcome, FlushOutcome::NotLinked);
        assert!(stub.accepted().is_empty());
    }

    #[tokio::test]
    async fn an_outbox_batch_waiting_for_the_flush_lock_ships_under_the_consent_in_force_when_it_gets_it(
    ) {
        // ADR-040 §10: the primary path waits behind any mirror or scoped
        // flush for the shared lock. A key the operator removes during that
        // wait must not leave, so the consent is read once the lock is held.
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let consent = Arc::new(Allowlists::default());
        consent.set(7, &["http.route", "user.tier"]);

        let held = link.flush_lock.lock().await;
        let shipping = tokio::spawn({
            let link = link.clone();
            let consent = consent.clone();
            async move {
                let offered = AtomicBool::new(false);
                let outcome = link
                    .ship_outbox_batch(
                        Uuid::new_v4(),
                        vec![outbox_row(
                            &link,
                            7,
                            span(
                                "checkout",
                                &[("http.route", "/checkout"), ("user.tier", "gold")],
                            ),
                        )],
                        consent.as_ref(),
                        &offered,
                    )
                    .await;
                (outcome, offered.load(Ordering::Acquire))
            }
        });
        // Let the ship task reach the lock and park on it before the edit.
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(
            !shipping.is_finished(),
            "the batch must be waiting for the lock"
        );
        consent.set(7, &["http.route"]);
        drop(held);

        let (outcome, offered) = shipping.await.expect("ship task must not panic");
        assert!(
            matches!(outcome, OutboxShipOutcome::Shipped { spans: 1, .. }),
            "{outcome:?}"
        );
        assert!(offered);
        let accepted = stub.accepted();
        assert_eq!(accepted.len(), 1);
        let attributes = attributes_of(&accepted[0], "checkout");
        assert_eq!(
            attributes.get("http.route").map(String::as_str),
            Some("/checkout")
        );
        assert!(
            !attributes.contains_key("user.tier"),
            "a key removed while the batch waited for the lock must not leave: {attributes:?}"
        );
    }

    #[tokio::test]
    async fn an_outbox_batch_whose_consent_cannot_be_read_is_not_offered() {
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let offered = AtomicBool::new(false);

        let outcome = link
            .ship_outbox_batch(
                Uuid::new_v4(),
                vec![outbox_row(
                    &link,
                    7,
                    span("checkout", &[("http.route", "/checkout")]),
                )],
                &UnreadableConsent,
                &offered,
            )
            .await;

        match outcome {
            OutboxShipOutcome::ConsentUnavailable { spans, reason } => {
                assert_eq!(spans, 1);
                assert!(reason.contains("project table"), "{reason}");
            }
            other => panic!("expected the consent to be unavailable, got {other:?}"),
        }
        assert!(
            !offered.load(Ordering::Acquire),
            "nothing was offered, so the caller may give the attempt back"
        );
        assert!(stub.accepted().is_empty());
    }

    #[tokio::test]
    async fn a_retry_whose_consent_narrowed_leaves_under_a_new_submission_id() {
        // Cloud stored the first attempt but its acknowledgement was lost.
        // The operator then removed `user.tier`. The retry must not carry
        // different bytes under the id Cloud may already hold.
        let stub = Stub::default();
        stub.lose_acks.store(1, Ordering::SeqCst);
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let consent = Arc::new(Allowlists::default());
        consent.set(7, &["http.route", "user.tier"]);
        link.set_consent_source(consent.clone());
        link.record_for_projects(vec![SpooledSpan {
            project_id: Some(7),
            span: span(
                "checkout",
                &[("http.route", "/checkout"), ("user.tier", "gold")],
            ),
        }]);

        let first = link.flush().await;
        assert!(matches!(first, FlushOutcome::Retained { .. }), "{first:?}");
        consent.set(7, &["http.route"]);
        assert_eq!(link.flush().await, FlushOutcome::Shipped { spans: 1 });

        let accepted = stub.accepted();
        assert_eq!(accepted.len(), 2);
        assert!(attributes_of(&accepted[0], "checkout").contains_key("user.tier"));
        assert!(
            !attributes_of(&accepted[1], "checkout").contains_key("user.tier"),
            "the withdrawn key must not leave on the retry"
        );
        assert_ne!(
            accepted[0].submission_id, accepted[1].submission_id,
            "changed bytes must not reuse the submission id"
        );
        assert_eq!(link.spooled(), 0);
    }

    #[tokio::test]
    async fn a_retry_under_unchanged_consent_reuses_its_submission_id() {
        let stub = Stub::default();
        stub.lose_acks.store(1, Ordering::SeqCst);
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let consent = Arc::new(Allowlists::default());
        consent.set(7, &["http.route"]);
        link.set_consent_source(consent.clone());
        link.record_for_projects(vec![SpooledSpan {
            project_id: Some(7),
            span: span("checkout", &[("http.route", "/checkout")]),
        }]);

        let first = link.flush().await;
        assert!(matches!(first, FlushOutcome::Retained { .. }), "{first:?}");
        assert_eq!(link.flush().await, FlushOutcome::Shipped { spans: 1 });

        let accepted = stub.accepted();
        assert_eq!(accepted.len(), 2);
        assert_eq!(
            accepted[0].submission_id, accepted[1].submission_id,
            "an unchanged retry is the same submission, so Cloud can deduplicate it"
        );
    }

    /// Answers like `inner`, but only once the test releases it, so a test
    /// can act while the read is in progress.
    struct GatedConsent {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        inner: Allowlists,
    }

    impl GatedConsent {
        fn allowing(project_id: i32, keys: &[&str]) -> Arc<Self> {
            let gated = Arc::new(Self {
                entered: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                inner: Allowlists::default(),
            });
            gated.inner.set(project_id, keys);
            gated
        }
    }

    #[async_trait::async_trait]
    impl ConsentReprojector for GatedConsent {
        async fn current_consent(
            &self,
            project_ids: &[i32],
        ) -> Result<AttributeConsent, ConsentLookupError> {
            self.entered.notify_one();
            self.release.notified().await;
            self.inner.current_consent(project_ids).await
        }
    }

    #[tokio::test]
    async fn a_mirror_batch_whose_link_disconnects_during_the_consent_read_is_not_sent() {
        // Disconnecting does not signal a telemetry revocation, so the flush
        // must notice the link is gone after the read, before the upload.
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let consent = GatedConsent::allowing(7, &["http.route"]);
        link.set_consent_source(consent.clone());
        link.record_for_projects(checkout_span());

        let flush = tokio::spawn({
            let link = link.clone();
            async move { link.flush().await }
        });
        tokio::time::timeout(Duration::from_secs(30), consent.entered.notified())
            .await
            .expect("the flush must reach the consent read");
        link.disconnect().expect("disconnect the link");
        consent.release.notify_one();

        let outcome = flush.await.expect("the flush task completes");
        assert_eq!(outcome, FlushOutcome::NotLinked);
        assert!(
            stub.accepted().is_empty(),
            "nothing may be posted for a link that disconnected"
        );
    }

    #[tokio::test]
    async fn an_outbox_batch_whose_link_disconnects_during_the_consent_read_is_not_offered() {
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let consent = GatedConsent::allowing(7, &["http.route"]);

        let shipping = tokio::spawn({
            let link = link.clone();
            let consent = consent.clone();
            async move {
                let offered = AtomicBool::new(false);
                let outcome = link
                    .ship_outbox_batch(
                        Uuid::new_v4(),
                        vec![outbox_row(
                            &link,
                            7,
                            span("checkout", &[("http.route", "/checkout")]),
                        )],
                        consent.as_ref(),
                        &offered,
                    )
                    .await;
                (outcome, offered.load(Ordering::Acquire))
            }
        });
        tokio::time::timeout(Duration::from_secs(30), consent.entered.notified())
            .await
            .expect("the ship path must reach the consent read");
        link.disconnect().expect("disconnect the link");
        consent.release.notify_one();

        let (outcome, offered) = shipping.await.expect("the ship task completes");
        assert!(
            matches!(outcome, OutboxShipOutcome::NotLinked),
            "{outcome:?}"
        );
        assert!(
            !offered,
            "nothing was offered, so the attempt can be given back"
        );
        assert!(stub.accepted().is_empty());
    }

    #[tokio::test]
    async fn a_scoped_batch_refused_by_its_check_is_discarded_unsent() {
        // The caller's projection no longer reflects consent: nothing leaves,
        // and the scope's queue is emptied for the caller to project again.
        struct Refuses;

        #[async_trait::async_trait]
        impl ScopedOfferCheck for Refuses {
            type Refusal = &'static str;

            async fn confirm(&self) -> Result<(), &'static str> {
                Err("policy changed")
            }
        }

        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let scope = link.submission_scope().expect("open a scope");
        scope.record(vec![span("historical", &[("http.route", "/old")])]);

        assert_eq!(scope.flush_checked(&Refuses).await, Err("policy changed"));
        assert_eq!(scope.spooled(), 0);
        assert!(stub.accepted().is_empty());
    }

    #[tokio::test]
    async fn a_scoped_batch_waiting_while_the_instance_moves_to_another_organization_is_not_sent() {
        // A backfill batch was projected for organization A, then waited for
        // the flush lock while the operator disconnected and enrolled this
        // instance for organization B on the same backend — the only way an
        // organization can change. It must not leave under B's credential.
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let held = link.flush_lock.lock().await;
        let flushing = tokio::spawn({
            let link = link.clone();
            async move {
                let scope = link.submission_scope().expect("open a scope");
                scope.record(vec![span("historical", &[("http.route", "/old")])]);
                let outcome = scope.flush().await;
                (outcome, scope.spooled())
            }
        });
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        link.disconnect().expect("disconnect");
        let enrollment = link
            .enroll("other-org-code")
            .await
            .expect("an unlinked instance enrolls for another organization");
        assert_eq!(enrollment.kind, EnrollmentKind::First);
        assert_eq!(link.tenant_id(), Some(OTHER_ORGANIZATION));
        drop(held);

        let (outcome, spooled) = flushing.await.expect("the flush task completes");
        assert_eq!(outcome, FlushOutcome::LinkChanged { spans: 0 });
        assert_eq!(spooled, 0);
        assert!(
            stub.accepted().is_empty(),
            "a batch projected for the previous link must not be sent"
        );
    }

    #[tokio::test]
    async fn a_renewal_waits_for_a_held_credential_before_replacing_it() {
        // Work that checked the credential and commits on its strength holds
        // it; a renewal for the same organization waits for that commit
        // instead of replacing the credential under it.
        let Some((link, _directory)) = linked_test_link(Stub::default()).await else {
            return;
        };
        let before = link.credential_issued_at();
        let hold = link.hold_credential().await;

        let renewal = tokio::spawn({
            let link = Arc::clone(&link);
            async move { link.enroll("renewal-code").await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!renewal.is_finished(), "the renewal waits for the hold");
        assert_eq!(link.credential_issued_at(), before);

        drop(hold);
        renewal
            .await
            .expect("the renewal task joins")
            .expect("renew the credential for the same organization");
        assert_ne!(link.credential_issued_at(), before);
    }

    #[tokio::test]
    async fn a_scope_opened_before_a_re_enrollment_refuses_what_it_was_given() {
        // The batch reached the scope's pending slot before the re-enrollment,
        // so clearing the queues alone would not catch it.
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let scope = link.submission_scope().expect("open a scope");
        link.enroll("renewal-code")
            .await
            .expect("renew the credential for the same organization");
        scope.record(vec![span("historical", &[("http.route", "/old")])]);

        assert_eq!(scope.flush().await, FlushOutcome::LinkChanged { spans: 1 });
        assert!(stub.accepted().is_empty());
    }

    #[tokio::test]
    async fn mirror_spans_buffered_before_a_re_enrollment_do_not_leave_under_the_new_credential() {
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        link.record_for_projects(checkout_span());
        assert_eq!(link.spooled(), 1);

        link.enroll("renewal-code")
            .await
            .expect("renew the credential for the same organization");

        assert_eq!(link.spooled(), 0);
        assert_eq!(link.flush().await, FlushOutcome::Idle);
        assert!(stub.accepted().is_empty());
    }

    #[tokio::test]
    async fn an_outbox_batch_queued_before_a_credential_renewal_is_never_sent_under_the_new_one() {
        // A row projected under the previous credential is not re-keyed to the
        // renewed one. Nothing is offered, and exactly the stale rows are
        // reported: a row of the same project queued under the credential held
        // now is not among them.
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let queued_before = vec![
            outbox_row(&link, 7, span("checkout", &[("http.route", "/checkout")])),
            outbox_row(&link, 9, span("billing", &[("http.route", "/billing")])),
        ];
        link.enroll("renewal-code")
            .await
            .expect("renew the credential for the same organization");
        let consent = Allowlists::default();
        consent.set(7, &["http.route"]);
        consent.set(9, &["http.route"]);
        let offered = AtomicBool::new(false);
        let mut mixed = queued_before;
        mixed.push(outbox_row(
            &link,
            7,
            span("checkout", &[("http.route", "/checkout")]),
        ));

        let outcome = link
            .ship_outbox_batch(Uuid::new_v4(), mixed, &consent, &offered)
            .await;

        assert_eq!(
            outcome,
            OutboxShipOutcome::DestinationChanged {
                spans: 3,
                stale_rows: vec![0, 1],
            }
        );
        assert!(!offered.load(Ordering::Acquire), "nothing was offered");
        assert!(stub.accepted().is_empty());

        // A row queued under the credential held now still ships.
        let outcome = link
            .ship_outbox_batch(
                Uuid::new_v4(),
                vec![outbox_row(
                    &link,
                    7,
                    span("checkout", &[("http.route", "/checkout")]),
                )],
                &consent,
                &offered,
            )
            .await;
        assert!(
            matches!(outcome, OutboxShipOutcome::Shipped { spans: 1, .. }),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn an_enrollment_code_for_another_organization_is_refused_and_changes_nothing() {
        // The linked organization keeps its credential, its pseudonyms, its
        // buffered mirror spans, its queued outbox rows and every approval
        // keyed to the credential's issue time. The operator is told to
        // disconnect first, with both organizations named.
        let stub = Stub::default();
        let Some((link, directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        link.record_for_projects(checkout_span());
        let queued = vec![outbox_row(
            &link,
            7,
            span("checkout", &[("http.route", "/checkout")]),
        )];
        let pseudonym_before = link
            .pseudonymize_telemetry_id("project", "7")
            .expect("pseudonymise under the linked credential");
        let issued_before = link.credential_issued_at();
        let generation_before = link.mirror_generation();

        let refusal = link
            .enroll("other-org-code")
            .await
            .expect_err("a linked instance refuses another organization's code");

        match &refusal {
            CloudError::LinkedToDifferentOrganization {
                linked_tenant_id,
                requested_tenant_id,
            } => {
                assert_eq!(*linked_tenant_id, Some(ORGANIZATION));
                assert_eq!(*requested_tenant_id, OTHER_ORGANIZATION);
            }
            other => panic!("expected an organization refusal, got {other:?}"),
        }
        assert!(refusal
            .to_string()
            .contains("Disconnect from Cloud first, then enroll for the new organization"));
        assert!(link.is_linked());
        assert_eq!(link.tenant_id(), Some(ORGANIZATION));
        assert_eq!(link.credential_issued_at(), issued_before);
        assert_eq!(link.mirror_generation(), generation_before);
        assert_eq!(
            link.pseudonymize_telemetry_id("project", "7")
                .expect("pseudonymise under the kept credential"),
            pseudonym_before
        );
        assert_eq!(link.spooled(), 1, "buffered mirror spans are kept");
        drop(link);
        let restored = CloudLink::load_for_loopback_development(
            directory.path().to_path_buf(),
            "consent-reprojection-test",
        );
        assert_eq!(
            restored.tenant_id(),
            Some(ORGANIZATION),
            "nothing was persisted"
        );
        assert_eq!(restored.credential_issued_at(), issued_before);
        drop(restored);

        // The queued row still belongs to this destination and ships.
        let link = linked_again(directory.path(), &stub).await;
        let consent = Allowlists::default();
        consent.set(7, &["http.route"]);
        let offered = AtomicBool::new(false);
        let outcome = link
            .ship_outbox_batch(Uuid::new_v4(), queued, &consent, &offered)
            .await;
        assert!(
            matches!(outcome, OutboxShipOutcome::Shipped { spans: 1, .. }),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn re_enrolling_for_the_same_organization_still_renews_the_credential() {
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let pseudonym_before = link
            .pseudonymize_telemetry_id("project", "7")
            .expect("pseudonymise under the first credential");
        let issued_before = link.credential_issued_at();

        let enrollment = link
            .enroll("renewal-code")
            .await
            .expect("re-enrolling for the same organization is allowed");

        assert_eq!(
            enrollment.kind,
            EnrollmentKind::ReEnrolled {
                tenant_id: ORGANIZATION
            }
        );
        assert_eq!(
            link.credential_issued_at(),
            Some(enrollment.credential_issued_at)
        );
        assert_ne!(link.credential_issued_at(), issued_before);
        assert_ne!(
            link.pseudonymize_telemetry_id("project", "7")
                .expect("pseudonymise under the renewed credential"),
            pseudonym_before,
            "the renewed credential keys a new pseudonym"
        );
    }

    #[tokio::test]
    async fn a_scope_opened_before_a_disconnect_sends_nothing_even_after_relinking_elsewhere() {
        // The scope's spans were projected for the link it was opened under.
        // A disconnect, a backend change made while unlinked, and an
        // enrollment at that other backend must all leave it refusing them.
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let scope = link.submission_scope().expect("open a scope");
        scope.record(vec![span("historical", &[("http.route", "/old")])]);

        link.disconnect().expect("disconnect");
        assert_ne!(
            scope.flush().await,
            FlushOutcome::Idle,
            "an unlinked scope reports its batch unsent"
        );
        scope.record(vec![span("historical", &[("http.route", "/old")])]);

        let other = Stub::default();
        let Some(other_backend) = serve(other.clone()).await else {
            return;
        };
        link.configure(
            crate::BackendUrl::loopback_development(&other_backend)
                .expect("other stub backend URL must be accepted"),
        )
        .expect("an unlinked instance may change backend");
        link.enroll("other-org-code")
            .await
            .expect("enroll at the other backend");

        let outcome = scope.flush().await;
        assert!(
            matches!(
                outcome,
                FlushOutcome::LinkChanged { .. } | FlushOutcome::NotLinked
            ),
            "{outcome:?}"
        );
        assert!(stub.accepted().is_empty());
        assert!(other.accepted().is_empty());
    }

    /// A fallback that never finishes, or that fails, as a disconnect sees it.
    struct TestFallback {
        fails: bool,
    }

    #[async_trait::async_trait]
    impl CloudTelemetryFallback for TestFallback {
        async fn revert_to_local(
            &self,
            _reason: CloudFallbackReason,
        ) -> Result<usize, CloudFallbackFailed> {
            if self.fails {
                return Err(CloudFallbackFailed {
                    detail: "the database refused the transaction".to_string(),
                });
            }
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn a_disconnect_dropped_mid_fallback_clears_the_disconnecting_flag() {
        // The request is dropped (client gone, timeout) while projects are
        // being reverted. The flag used to stay set until a restart, refusing
        // every switch to Cloud-primary and every activation.
        let Some((link, _directory)) = linked_test_link(Stub::default()).await else {
            return;
        };
        link.set_telemetry_fallback(Arc::new(TestFallback { fails: false }));

        let mut revoke = Box::pin(link.revoke());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut revoke)
                .await
                .is_err(),
            "the fallback never finishes"
        );
        assert!(link.is_disconnecting(), "set while the fallback runs");
        drop(revoke);

        assert!(
            !link.is_disconnecting(),
            "cleared once the revoke is dropped"
        );
        assert!(link.is_linked());
    }

    #[tokio::test]
    async fn a_disconnect_whose_fallback_fails_revokes_nothing_and_stays_linked() {
        // A failed revert used to report zero projects and let the disconnect
        // succeed, leaving project rows claiming Cloud-primary behind a link
        // that was gone.
        let Some((link, _directory)) = linked_test_link(Stub::default()).await else {
            return;
        };
        link.set_telemetry_fallback(Arc::new(TestFallback { fails: true }));
        let credential = link.credential_issued_at();

        let error = link.revoke().await.expect_err("the fallback failed");

        // The stub serves no revoke route: reaching Cloud would have been a
        // different error.
        assert!(
            matches!(error, CloudError::TelemetryFallbackFailed { .. }),
            "{error}"
        );
        assert!(!link.is_disconnecting());
        assert!(link.is_linked());
        assert_eq!(link.credential_issued_at(), credential);
    }

    /// A fallback whose outcome a test switches between runs, counting them.
    struct ScriptedFallback {
        fails: AtomicBool,
        runs: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl CloudTelemetryFallback for ScriptedFallback {
        async fn revert_to_local(
            &self,
            _reason: CloudFallbackReason,
        ) -> Result<usize, CloudFallbackFailed> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            if self.fails.load(Ordering::SeqCst) {
                return Err(CloudFallbackFailed {
                    detail: "the database refused the transaction".to_string(),
                });
            }
            Ok(1)
        }
    }

    #[tokio::test]
    async fn a_failed_switch_off_fallback_stays_owed_after_export_is_switched_back_on() {
        // Export is switched off and its fallback fails, then export is
        // switched back on. The fallback is still owed (the projects of the
        // switch-off still claim Cloud-primary), so it stays pending, which
        // refuses new Cloud-primary switches until a retry succeeds. Before,
        // the retry ran with nothing marking it as owed by an earlier
        // switch-off, and could undo a switch made after export came back.
        let Some((link, _directory)) = linked_test_link(Stub::default()).await else {
            return;
        };
        let fallback = Arc::new(ScriptedFallback {
            fails: AtomicBool::new(true),
            runs: AtomicUsize::new(0),
        });
        link.set_telemetry_fallback(fallback.clone());
        let on = CloudFeatureSwitches {
            telemetry: true,
            ..Default::default()
        };
        link.set_feature_switches(on).expect("export on");
        assert!(!link.telemetry_fallback_pending());

        link.set_feature_switches(CloudFeatureSwitches::default())
            .expect("export off");
        assert!(link.telemetry_fallback_pending());
        link.run_pending_telemetry_fallback().await;
        assert_eq!(fallback.runs.load(Ordering::SeqCst), 1);
        assert!(
            link.telemetry_fallback_pending(),
            "a failed run settles nothing"
        );

        link.set_feature_switches(on).expect("export back on");
        assert!(
            link.telemetry_fallback_pending(),
            "switching export back on does not settle the switch-off"
        );

        fallback.fails.store(false, Ordering::SeqCst);
        link.run_pending_telemetry_fallback().await;
        assert_eq!(fallback.runs.load(Ordering::SeqCst), 2);
        assert!(!link.telemetry_fallback_pending());

        // Settled: later cycles do not run it again.
        link.run_pending_telemetry_fallback().await;
        assert_eq!(fallback.runs.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_switch_off_with_no_fallback_registered_owes_nothing() {
        let Some((link, _directory)) = linked_test_link(Stub::default()).await else {
            return;
        };
        link.set_feature_switches(CloudFeatureSwitches::default())
            .expect("export off");
        link.run_pending_telemetry_fallback().await;
        assert!(!link.telemetry_fallback_pending());
    }

    #[tokio::test]
    async fn a_scope_for_an_approved_credential_is_refused_once_the_link_moved_to_another() {
        // A bulk activation job checks its credential, then awaits (the
        // cancellation flag, the policy read) before its backfill opens a
        // scope. A disconnect and an enrollment for another organization in
        // between must not hand the job a scope under the new credential.
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let approved = link.credential_issued_at();
        assert!(
            approved.is_some(),
            "an enrolled link records its credential"
        );
        drop(
            link.submission_scope_for_credential(approved)
                .expect("the approved credential opens a scope"),
        );

        link.disconnect().expect("disconnect");
        assert!(matches!(
            link.submission_scope_for_credential(approved),
            Err(CredentialScopeRefused::NotLinked { .. })
        ));

        let other = Stub::default();
        let Some(other_backend) = serve(other.clone()).await else {
            return;
        };
        link.configure(
            crate::BackendUrl::loopback_development(&other_backend)
                .expect("other stub backend URL must be accepted"),
        )
        .expect("an unlinked instance may change backend");
        link.enroll("other-org-code")
            .await
            .expect("enroll at the other backend");

        let refused = link.submission_scope_for_credential(approved);
        assert!(
            matches!(
                refused,
                Err(CredentialScopeRefused::CredentialChanged { .. })
            ),
            "{:?}",
            refused.err()
        );
        // The new credential opens one; nothing was offered to either backend.
        drop(
            link.submission_scope_for_credential(link.credential_issued_at())
                .expect("the current credential opens a scope"),
        );
        assert!(stub.accepted().is_empty());
        assert!(other.accepted().is_empty());
    }

    #[tokio::test]
    async fn spans_projected_before_a_re_enrollment_and_recorded_after_it_are_not_offered() {
        // The ingest path projects, writes locally (with retries), and only
        // then records the mirror copy. It captures the generation before
        // projecting, so a re-enrollment in between drops the copy instead of
        // tagging it with the new generation.
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        let generation = link.mirror_generation();
        let projected = checkout_span();
        link.enroll("renewal-code")
            .await
            .expect("renew the credential for the same organization");

        link.record_for_projects_from(generation, projected);

        assert_eq!(link.spooled(), 0);
        assert_eq!(link.flush().await, FlushOutcome::Idle);
        assert!(stub.accepted().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(
        clippy::await_holding_lock,
        reason = "the receiver lock is held across the re-enrollment on purpose, to park a \
                  drain at exactly the point the race needs; enroll never takes that lock"
    )]
    async fn a_drain_racing_a_re_enrollment_cannot_put_a_previous_batch_back_into_the_spool() {
        // A producer batch captured before the re-enrollment is waiting in the
        // channel. A drain that started before the re-enrollment is held at
        // the receiver lock while the re-enrollment clears the spool and moves
        // the generation on; when it resumes, it must compare the batch with
        // the generation as it is under the spool lock, not as it was when the
        // drain began.
        let stub = Stub::default();
        let Some((link, _directory)) = linked_test_link(stub.clone()).await else {
            return;
        };
        link.record_for_projects(checkout_span());

        let receiver = link
            .incoming_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let draining = std::thread::spawn({
            let link = Arc::clone(&link);
            move || link.drain_incoming()
        });
        // Give the drain time to start and block on the receiver lock.
        std::thread::sleep(Duration::from_millis(50));
        link.enroll("renewal-code")
            .await
            .expect("renew the credential for the same organization");
        drop(receiver);
        draining.join().expect("the drain thread must not panic");

        assert_eq!(link.spooled(), 0, "the previous batch must not be spooled");
        assert_eq!(link.flush().await, FlushOutcome::Idle);
        assert!(stub.accepted().is_empty());
    }
}
