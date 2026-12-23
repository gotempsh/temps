// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The loop that turns "the registry serves something new" into a deployment
//! (ADR-140 D3 to D5).
//!
//! A tick claims the sources that are due, scans each one against its
//! registry, and queues a digest-pinned deployment for every source whose
//! registry resolved to a digest it has not attempted yet. Nothing here holds
//! a database connection or a lock across a registry call: the claim is one
//! statement, the scan is network only, and what its result means is decided
//! in one short transaction (`ImageSourceService::decide`).

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use temps_core::jobs::JobQueue;
use temps_core::notifications::{
    NotificationData, NotificationPriority, NotificationService, NotificationType,
};
use temps_core::{
    AuditLogger, DeployImageRequestedJob, ImageAutomationTrigger,
    ImageSourcePausedAfterRollbackAudit, Job,
};
use temps_entities::environment_image_sources as sources;
use tokio::sync::Semaphore;
use tracing::{debug, error, info, warn};

use crate::access::RegistryAccessSource;
use crate::audit::ImageAutomationDeploymentRequestedAudit;
use crate::error::ImageAutomationError;
use crate::host_limits::HostLimits;
use crate::image_ref::ImageRepository;
use crate::policy::{Policy, PolicyError, PolicyKind};
use crate::registry::{ImageRegistry, RegistryError, ResolvedImage};
use crate::services::{Attempt, Decision, ImageSourceService};

/// How often the loop looks for due sources. A source's own interval decides
/// how often it is scanned; this only bounds how late a scan can start.
const TICK: Duration = Duration::from_secs(15);
/// Sources claimed per statement.
const CLAIM_BATCH: u32 = 8;
/// Claim statements per tick: at most `CLAIM_BATCH * MAX_BATCHES_PER_TICK`
/// scans start in one tick, however many sources are due.
const MAX_BATCHES_PER_TICK: usize = 8;
/// Scans in flight at once.
const SCAN_CONCURRENCY: usize = 4;
/// Ceiling on one scan, token exchange and every tag page included.
const SCAN_DEADLINE: Duration = Duration::from_secs(60);
/// Longest wait between scans of a failing source.
const MAX_BACKOFF: Duration = Duration::from_secs(6 * 60 * 60);
/// Longest a rate-limited registry can hold back its other sources.
const MAX_REGISTRY_DEFERRAL: Duration = Duration::from_secs(60 * 60);
/// Failed scans in a row before people are told. The third wait is already
/// four intervals long, so this is a registry that stays broken, not a blip.
const NOTIFY_AFTER_FAILURES: i32 = 5;
/// Ceiling on sending that notification, which happens inside a scan's slot.
const NOTIFY_DEADLINE: Duration = Duration::from_secs(30);
/// Deferral applied to a rate-limited registry that named no wait.
const DEFAULT_REGISTRY_DEFERRAL: Duration = Duration::from_secs(5 * 60);

/// What one scan did, for logs and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanOutcome {
    /// The registry resolved to the digest that was already attempted.
    Unchanged,
    /// The environment already runs the resolved reference; recorded as
    /// attempted without deploying.
    AlreadyRunning,
    /// A deployment of this pinned reference was queued.
    Deployed { image_ref: String },
    /// The registry was read and no tag qualifies under the policy.
    NoMatchingTag,
    /// Another scan, or a configuration change, got there first.
    Superseded,
    /// There is a new image and it is not deployed for now; the reason is
    /// stored on the source.
    Held { reason: String },
    /// The environment was rolled back, so the source was paused instead.
    PausedAfterRollback { deployment_id: i32 },
    /// The registry asked callers to wait, so it was not contacted. The
    /// source is scanned again once that time has passed.
    Deferred,
    /// The scan failed; the message is stored on the source.
    Failed { message: String },
}

pub struct ImageReconciler {
    sources: Arc<ImageSourceService>,
    registry: Arc<dyn ImageRegistry>,
    access: Arc<dyn RegistryAccessSource>,
    queue: Arc<dyn JobQueue>,
    audit: Arc<dyn AuditLogger>,
    /// `None` when no notification plugin is registered: failures are then
    /// only shown on the source.
    notifications: Option<Arc<dyn NotificationService>>,
    host_limits: HostLimits,
    /// [`SCAN_CONCURRENCY`] slots shared by the scans of every host.
    slots: Semaphore,
}

impl ImageReconciler {
    pub fn new(
        sources: Arc<ImageSourceService>,
        registry: Arc<dyn ImageRegistry>,
        access: Arc<dyn RegistryAccessSource>,
        queue: Arc<dyn JobQueue>,
        audit: Arc<dyn AuditLogger>,
        notifications: Option<Arc<dyn NotificationService>>,
    ) -> Self {
        Self {
            sources,
            registry,
            access,
            queue,
            audit,
            notifications,
            host_limits: HostLimits::default(),
            slots: Semaphore::new(SCAN_CONCURRENCY),
        }
    }

    /// Run until the process exits. A failed tick is logged and the next one
    /// runs: the claim that failed left nothing half-done.
    pub async fn run(self: Arc<Self>) {
        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if let Err(error) = self.tick().await {
                warn!(%error, "Image source reconciliation tick failed; retrying on the next tick");
            }
        }
    }

    /// Scan every source that is due now, in bounded batches. Returns how
    /// many scans ran.
    pub async fn tick(&self) -> Result<usize, ImageAutomationError> {
        let mut scanned = 0;
        for _ in 0..MAX_BATCHES_PER_TICK {
            let claimed = self.sources.claim_due(CLAIM_BATCH).await?;
            let batch = claimed.len();
            if batch == 0 {
                break;
            }
            futures::stream::iter(claimed)
                // `scan` bounds what runs. A batch is started whole so that a
                // scan waiting for its registry's turn holds back no other.
                .for_each_concurrent(None, |source| async move {
                    let outcome = self.scan(&source).await;
                    debug!(
                        source_id = source.id,
                        project_id = source.project_id,
                        environment_id = source.environment_id,
                        ?outcome,
                        "Image source scanned"
                    );
                })
                .await;
            scanned += batch;
            if batch < CLAIM_BATCH as usize {
                break;
            }
        }
        Ok(scanned)
    }

    /// Scan one claimed source and store the result.
    pub async fn scan(&self, source: &sources::Model) -> ScanOutcome {
        let repository = ImageRepository::from_parts(&source.registry_host, &source.repository);
        // Outside the deadline: waiting for a turn is not the scan's failure.
        // The turn ends with the registry read; deciding what it means needs
        // no turn.
        let turn = match self.host_limits.enter(&source.registry_host).await {
            Ok(turn) => turn,
            Err(wait) => return self.deferred(source, wait).await,
        };
        // After the turn, never before: a scan waiting for a slow registry
        // must not occupy a slot another registry's scan could use. The
        // semaphore is never closed.
        let _slot = self.slots.acquire().await.ok();
        // The host's other scan may have been told to stay away meanwhile.
        if let Some(wait) = self.host_limits.wait_left(&source.registry_host) {
            return self.deferred(source, wait).await;
        }
        let resolved =
            match tokio::time::timeout(SCAN_DEADLINE, self.resolve(source, &repository)).await {
                Ok(Ok(resolved)) => resolved,
                Ok(Err(ScanError::Registry(error))) => {
                    return self.registry_failed(source, &error).await;
                }
                Ok(Err(ScanError::Policy(error))) => {
                    return self.failed(source, error.to_string(), None).await;
                }
                Err(_) => {
                    let message = format!(
                        "The scan of '{}' did not finish within {} seconds",
                        repository.name(),
                        SCAN_DEADLINE.as_secs()
                    );
                    return self.failed(source, message, None).await;
                }
            };

        drop(turn);

        match self.apply(source, &repository, resolved.as_ref()).await {
            Ok(outcome) => outcome,
            // The registry was read but the result could not be acted on: the
            // project may no longer be deployable, or the queue or database
            // refused. Shown on the source like any other failure.
            Err(error) => self.failed(source, error.to_string(), None).await,
        }
    }

    async fn deferred(&self, source: &sources::Model, wait: Duration) -> ScanOutcome {
        if let Err(error) = self.sources.reschedule_deferred(source, wait).await {
            // The claim's own schedule stands: the scan happens an interval
            // later instead of when the wait ends.
            warn!(source_id = source.id, %error, "Could not reschedule an image source its registry held back");
        }
        ScanOutcome::Deferred
    }

    async fn resolve(
        &self,
        source: &sources::Model,
        repository: &ImageRepository,
    ) -> Result<Option<ResolvedImage>, ScanError> {
        let kind = PolicyKind::from_stored(&source.policy).ok_or_else(|| {
            PolicyError::UnknownStoredPolicy {
                source_id: source.id,
                policy: source.policy.clone(),
            }
        })?;
        let policy = Policy::compile(
            kind,
            source.tag.as_deref(),
            source.semver_range.as_deref(),
            source.tag_pattern.as_deref(),
        )?;
        let access = self.access.access_for(&source.registry_host).await;
        Ok(self.registry.resolve(repository, &access, &policy).await?)
    }

    /// Act on a successful registry read.
    async fn apply(
        &self,
        source: &sources::Model,
        repository: &ImageRepository,
        resolved: Option<&ResolvedImage>,
    ) -> Result<ScanOutcome, ImageAutomationError> {
        let Some(resolved) = resolved else {
            self.sources.record_no_match(source).await?;
            return Ok(ScanOutcome::NoMatchingTag);
        };
        let image_ref = repository.pinned(&resolved.digest);
        match self.sources.decide(source, resolved, &image_ref).await? {
            Decision::Superseded => Ok(ScanOutcome::Superseded),
            Decision::Unchanged => Ok(ScanOutcome::Unchanged),
            Decision::AlreadyRunning => Ok(ScanOutcome::AlreadyRunning),
            Decision::Held { reason } => Ok(ScanOutcome::Held { reason }),
            Decision::PausedAfterRollback { deployment_id } => {
                self.paused_after_rollback(source, deployment_id).await;
                Ok(ScanOutcome::PausedAfterRollback { deployment_id })
            }
            Decision::Deploy(attempt) => {
                self.deploy(source, repository, resolved, image_ref, *attempt)
                    .await
            }
        }
    }

    async fn deploy(
        &self,
        source: &sources::Model,
        repository: &ImageRepository,
        resolved: &ResolvedImage,
        image_ref: String,
        attempt: Attempt,
    ) -> Result<ScanOutcome, ImageAutomationError> {
        let job = Job::DeployImageRequested(DeployImageRequestedJob {
            project_id: source.project_id,
            target_environment_id: Some(source.environment_id),
            image_ref: image_ref.clone(),
            health_check_path: attempt.target.health_check_path.clone(),
            command: attempt.target.command.clone(),
            recovery_of_deployment_id: None,
            // Nobody is behind this deployment, so it carries no authority
            // to deploy a project that holds host Docker access (ADR 045).
            docker_socket_authorized: false,
            image_automation: Some(ImageAutomationTrigger {
                source_id: source.id,
                tag: resolved.tag.clone(),
                digest: resolved.digest.clone(),
                attempt_id: Some(attempt.attempt_id),
            }),
        });
        if let Err(queue_error) = self.queue.send(job).await {
            // Not attempted after all: the next scan must try this digest. If
            // this fails too, the attempt has no deployment and is sent again
            // later like any other lost one.
            if let Err(release_error) = self.sources.release_attempt(&attempt).await {
                error!(
                    source_id = source.id,
                    %release_error,
                    "Could not release an attempted digest after its deployment failed to queue"
                );
            }
            return Err(ImageAutomationError::Queue {
                project_id: source.project_id,
                environment_id: source.environment_id,
                image: image_ref,
                reason: queue_error.to_string(),
            });
        }

        if attempt.resend {
            warn!(
                source_id = source.id,
                project_id = source.project_id,
                environment_id = source.environment_id,
                attempt_id = %attempt.attempt_id,
                digest = %resolved.digest,
                "An image deployment that was queued never started; queued it again"
            );
            return Ok(ScanOutcome::Deployed { image_ref });
        }
        info!(
            source_id = source.id,
            project_id = source.project_id,
            environment_id = source.environment_id,
            attempt_id = %attempt.attempt_id,
            image = %repository.name(),
            tag = %resolved.tag,
            digest = %resolved.digest,
            previous_digest = ?source.last_attempted_digest,
            "Queued a deployment for a new image digest"
        );
        let audit = ImageAutomationDeploymentRequestedAudit {
            project_id: source.project_id,
            environment_id: source.environment_id,
            source_id: source.id,
            image: repository.name(),
            tag: resolved.tag.clone(),
            digest: resolved.digest.clone(),
            previous_digest: source.last_attempted_digest.clone(),
            configured_by: source.configured_by,
        };
        if let Err(audit_error) = self.audit.create_audit_log(&audit).await {
            error!(
                source_id = source.id,
                %audit_error,
                "Failed to create the audit log for an automated image deployment"
            );
        }
        Ok(ScanOutcome::Deployed { image_ref })
    }

    /// The rollback itself pauses the source when it can; this is the case
    /// where it could not, found before anything was deployed.
    async fn paused_after_rollback(&self, source: &sources::Model, rollback_deployment_id: i32) {
        info!(
            source_id = source.id,
            project_id = source.project_id,
            environment_id = source.environment_id,
            rollback_deployment_id,
            "Paused an image source because its environment was rolled back"
        );
        let audit = ImageSourcePausedAfterRollbackAudit {
            project_id: source.project_id,
            environment_id: source.environment_id,
            source_id: source.id,
            rollback_deployment_id,
        };
        if let Err(audit_error) = self.audit.create_audit_log(&audit).await {
            error!(
                source_id = source.id,
                %audit_error,
                "Failed to create the audit log for an image source paused after a rollback"
            );
        }
    }

    async fn registry_failed(&self, source: &sources::Model, error: &RegistryError) -> ScanOutcome {
        let mut wait = None;
        if let Some(retry_after) = error.rate_limited_for() {
            let deferral = retry_after
                .map(Duration::from_secs)
                .unwrap_or(DEFAULT_REGISTRY_DEFERRAL)
                .min(MAX_REGISTRY_DEFERRAL);
            // The limit is per registry, not per repository: every source on
            // the host would hit it too.
            self.host_limits.defer(&source.registry_host, deferral);
            if let Err(defer_error) = self
                .sources
                .defer_registry(&source.registry_host, deferral)
                .await
            {
                warn!(
                    registry_host = %source.registry_host,
                    %defer_error,
                    "Could not defer the other sources of a rate-limited registry"
                );
            }
            wait = Some(deferral);
        }
        self.failed(source, error.to_string(), wait).await
    }

    /// Store a failure with its backoff. `at_least` is a wait the registry
    /// itself asked for.
    async fn failed(
        &self,
        source: &sources::Model,
        message: String,
        at_least: Option<Duration>,
    ) -> ScanOutcome {
        let retry_in = backoff(source.interval_seconds, source.consecutive_failures)
            .max(at_least.unwrap_or_default());
        warn!(
            source_id = source.id,
            project_id = source.project_id,
            environment_id = source.environment_id,
            consecutive_failures = source.consecutive_failures + 1,
            retry_in_seconds = retry_in.as_secs(),
            reason = %message,
            "Image source scan failed"
        );
        if let Err(error) = self
            .sources
            .record_failure(source, &message, retry_in)
            .await
        {
            error!(
                source_id = source.id,
                %error,
                "Could not store an image source scan failure"
            );
        }
        self.notify_repeated_failure(source, &message).await;
        ScanOutcome::Failed { message }
    }

    /// Tell people once that a source keeps failing. It counts as told only
    /// when somebody received it; until then every further failure tries
    /// again, and those are already spaced out by the backoff.
    async fn notify_repeated_failure(&self, source: &sources::Model, message: &str) {
        let failures = source.consecutive_failures.saturating_add(1);
        if failures < NOTIFY_AFTER_FAILURES || source.failure_notified_at.is_some() {
            return;
        }
        let Some(notifications) = &self.notifications else {
            return;
        };
        let (project, environment) = match self.sources.names(source).await {
            Ok(names) => names,
            Err(error) => {
                warn!(source_id = source.id, %error, "Could not name a failing image source");
                return;
            }
        };
        let image = format!("{}/{}", source.registry_host, source.repository);
        let notification = NotificationData {
            id: format!("image-source-failing-{}", source.id),
            title: format!("Image updates of {project} ({environment}) are failing"),
            message: format!(
                "The last {failures} scans of {image} failed, so new images are not deployed to \
                 the {environment} environment of {project}. Last error: {message}"
            ),
            notification_type: NotificationType::Warning,
            priority: NotificationPriority::Normal,
            severity: Some("warning".to_string()),
            timestamp: chrono::Utc::now(),
            metadata: std::collections::HashMap::from([
                ("project_id".to_string(), source.project_id.to_string()),
                (
                    "environment_id".to_string(),
                    source.environment_id.to_string(),
                ),
                ("image".to_string(), image),
            ]),
            bypass_throttling: false,
        };
        let sent = tokio::time::timeout(
            NOTIFY_DEADLINE,
            notifications.send_notification_confirmed(notification),
        )
        .await;
        match sent {
            Ok(Ok(true)) => {
                if let Err(error) = self.sources.record_failure_notified(source).await {
                    warn!(source_id = source.id, %error, "Could not store that a failing image source was notified");
                }
            }
            Ok(Ok(false)) => debug!(
                source_id = source.id,
                "Nobody received the notification about a failing image source"
            ),
            Ok(Err(error)) => {
                warn!(source_id = source.id, %error, "Could not notify about a failing image source");
            }
            Err(_) => warn!(
                source_id = source.id,
                "Notifying about a failing image source timed out"
            ),
        }
    }
}

enum ScanError {
    Registry(RegistryError),
    Policy(PolicyError),
}

impl From<RegistryError> for ScanError {
    fn from(error: RegistryError) -> Self {
        Self::Registry(error)
    }
}

impl From<PolicyError> for ScanError {
    fn from(error: PolicyError) -> Self {
        Self::Policy(error)
    }
}

/// How long to wait after a failure: the source's interval, doubled for each
/// failure that came before it, up to [`MAX_BACKOFF`]. The first failure
/// waits one interval, as a success would.
pub(crate) fn backoff(interval_seconds: i32, failures_before: i32) -> Duration {
    let interval = u64::try_from(interval_seconds).unwrap_or(0).max(1);
    let doublings = u32::try_from(failures_before).unwrap_or(0).min(16);
    Duration::from_secs(interval.saturating_mul(1u64 << doublings)).min(MAX_BACKOFF)
}

#[cfg(test)]
mod tests;
