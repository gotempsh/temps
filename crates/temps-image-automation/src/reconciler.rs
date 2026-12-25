// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The loop that turns "the registry serves something new" into a deployment
//! (ADR-140 D3 to D5).
//!
//! A tick claims the sources that are due, scans each one against its
//! registry, and queues a digest-pinned deployment for every source whose
//! registry resolved to a digest it has not attempted yet. Nothing here holds
//! a database connection or a lock across a registry call: the claim is one
//! statement, the scan is network only, and each result is one conditional
//! update.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use temps_core::jobs::JobQueue;
use temps_core::{AuditLogger, DeployImageRequestedJob, ImageAutomationTrigger, Job};
use temps_entities::environment_image_sources as sources;
use tracing::{debug, error, info, warn};

use crate::access::RegistryAccessSource;
use crate::audit::ImageAutomationDeploymentRequestedAudit;
use crate::error::ImageAutomationError;
use crate::image_ref::ImageRepository;
use crate::policy::{Policy, PolicyError, PolicyKind};
use crate::registry::{ImageRegistry, RegistryError, ResolvedImage};
use crate::services::{DeploymentTarget, ImageSourceService, RolloutState};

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
/// Deferral applied to a rate-limited registry that named no wait.
const DEFAULT_REGISTRY_DEFERRAL: Duration = Duration::from_secs(5 * 60);
/// How long an attempt may stay without a deployment before its request is
/// sent a second time. Longer than a queued request normally waits, so the
/// second send is for a request that was lost, not one that is late.
const RESEND_AFTER: Duration = Duration::from_secs(10 * 60);

/// What one scan did, for logs and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanOutcome {
    /// The registry resolved to the digest that was already attempted.
    Unchanged,
    /// The environment already runs the resolved reference and nothing else
    /// is on its way there; recorded as attempted without deploying.
    AlreadyRunning,
    /// The deployment request of an attempt that never got its deployment
    /// was sent a second time.
    Resent { image_ref: String },
    /// A deployment of this pinned reference was queued.
    Deployed { image_ref: String },
    /// The registry was read and no tag qualifies under the policy.
    NoMatchingTag,
    /// Another scan, or a configuration change, got there first.
    Superseded,
    /// The registry asked callers to wait after this source was claimed; it
    /// was not contacted, and is scanned when the wait ends.
    RegistryWaiting,
    /// The scan failed; the message is stored on the source.
    Failed { message: String },
}

pub struct ImageReconciler {
    sources: Arc<ImageSourceService>,
    registry: Arc<dyn ImageRegistry>,
    access: Arc<dyn RegistryAccessSource>,
    queue: Arc<dyn JobQueue>,
    audit: Arc<dyn AuditLogger>,
    /// Registry hosts that asked this process to wait, and until when. The
    /// database keeps the wait for every later claim; this is for the sources
    /// that were already claimed when the registry said so. Holds one entry
    /// per rate-limited host, dropped once its wait is over.
    waiting_hosts: Mutex<HashMap<String, tokio::time::Instant>>,
}

impl ImageReconciler {
    pub fn new(
        sources: Arc<ImageSourceService>,
        registry: Arc<dyn ImageRegistry>,
        access: Arc<dyn RegistryAccessSource>,
        queue: Arc<dyn JobQueue>,
        audit: Arc<dyn AuditLogger>,
    ) -> Self {
        Self {
            sources,
            registry,
            access,
            queue,
            audit,
            waiting_hosts: Mutex::new(HashMap::new()),
        }
    }

    /// How much longer `registry_host` asked this process to wait, if it did
    /// and the wait has not ended.
    fn waiting(&self, registry_host: &str) -> Option<Duration> {
        let mut waiting = self.waiting_hosts.lock().ok()?;
        let now = tokio::time::Instant::now();
        waiting.retain(|_, until| *until > now);
        waiting
            .get(registry_host)
            .map(|until| until.saturating_duration_since(now))
    }

    fn wait_for(&self, registry_host: &str, wait: Duration) {
        if let Ok(mut waiting) = self.waiting_hosts.lock() {
            let until = tokio::time::Instant::now() + wait;
            let entry = waiting.entry(registry_host.to_string()).or_insert(until);
            *entry = (*entry).max(until);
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
                .for_each_concurrent(SCAN_CONCURRENCY, |source| async move {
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
        // Claimed before another source of the batch was told to wait, or
        // added to the registry during its wait: scanned when the wait ends
        // rather than one interval after this claim.
        if let Some(remaining) = self.waiting(&source.registry_host) {
            if let Err(error) = self.sources.wait_out_registry(source, remaining).await {
                warn!(
                    source_id = source.id,
                    %error,
                    "Could not schedule an image source for the end of its registry's wait"
                );
            }
            return ScanOutcome::RegistryWaiting;
        }
        let repository = ImageRepository::from_parts(&source.registry_host, &source.repository);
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

        match self.apply(source, &repository, resolved.as_ref()).await {
            Ok(outcome) => outcome,
            // The registry was read but the result could not be acted on: the
            // project may no longer be deployable, or the queue or database
            // refused. Shown on the source like any other failure.
            Err(error) => self.failed(source, error.to_string(), None).await,
        }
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
        let access = self.access.access_for(source.project_id, repository).await;
        Ok(self.registry.resolve(repository, &access, &policy).await?)
    }

    /// Decide what a successful registry read means for the environment.
    async fn apply(
        &self,
        source: &sources::Model,
        repository: &ImageRepository,
        resolved: Option<&ResolvedImage>,
    ) -> Result<ScanOutcome, ImageAutomationError> {
        // Checked on every scan, not only when the source was saved: the
        // project may have been moved outside Temps or granted host Docker
        // access since. Before anything is recorded, so that such a scan is
        // shown as failed with that reason whatever the registry answered,
        // and a project that cannot be deployed records no attempt.
        self.sources.deployment_target(source).await?;

        let Some(resolved) = resolved else {
            return Ok(if self.sources.record_seen(source, None).await? {
                ScanOutcome::NoMatchingTag
            } else {
                ScanOutcome::Superseded
            });
        };
        if source.last_attempted_digest.as_deref() == Some(resolved.digest.as_str()) {
            if !self.sources.record_seen(source, Some(resolved)).await? {
                return Ok(ScanOutcome::Superseded);
            }
            // The attempt exists and its deployment never did: its request
            // was lost on the way. Sent once more, under the same number.
            if let Some(attempt) = source.last_attempt_seq {
                if source.last_attempt_settled_at.is_none()
                    && source.last_attempt_resent_at.is_none()
                    && self.sources.claim_resend(source, RESEND_AFTER).await?
                {
                    return self
                        .request_deployment(source, repository, resolved, attempt, true)
                        .await;
                }
            }
            return Ok(ScanOutcome::Unchanged);
        }

        // The compare-and-set is the decision: only the scan that still
        // holds the source's claim records an attempt, and it gets its number.
        let Some(attempt) = self.sources.mark_attempted(source, resolved).await? else {
            return Ok(ScanOutcome::Superseded);
        };
        self.request_deployment(source, repository, resolved, attempt, false)
            .await
    }

    /// Ask for the deployment of an attempt that is recorded, unless the
    /// environment already runs it with nothing else on the way.
    async fn request_deployment(
        &self,
        source: &sources::Model,
        repository: &ImageRepository,
        resolved: &ResolvedImage,
        attempt: i64,
        resend: bool,
    ) -> Result<ScanOutcome, ImageAutomationError> {
        let image_ref = repository.pinned(&resolved.digest);
        let undo = |reason: &'static str| async move {
            let undone = if resend {
                self.sources.release_resend(source, attempt).await
            } else {
                self.sources.release_attempt(source, attempt).await
            };
            if let Err(release_error) = undone {
                error!(
                    source_id = source.id,
                    attempt,
                    reason,
                    %release_error,
                    "Could not release an attempted digest whose deployment was not asked for; \
                     request a sync with redeploy to deploy it"
                );
            }
        };

        let (target, rollout) = match self.target_and_rollout(source).await {
            Ok(read) => read,
            Err(error) => {
                undo("the environment could not be read").await;
                return Err(error);
            }
        };
        // "Already running" is the end state only when nothing else is on
        // its way. If the tag moved to another image and back while that
        // image's deployment was still pulling or waiting for approval, the
        // environment would end up on it: this one has to be deployed over
        // it, which cancels it the way any newer deployment does.
        if rollout.current_image.as_deref() == Some(image_ref.as_str()) && !rollout.outstanding {
            self.sources.record_requested(source, attempt, true).await?;
            return Ok(ScanOutcome::AlreadyRunning);
        }

        // Released, so the digest is deployed by the first scan after
        // approvals or the protection are turned off.
        if let Err(error) = self.sources.refuse_unapproved(source, &image_ref).await {
            undo("the environment needs a second person, or that could not be read").await;
            return Err(error);
        }
        // Released too, so the digest is deployed once it may be.
        if let Err(error) = self.sources.refuse_disallowed(source, &image_ref).await {
            undo("the image may not be deployed there").await;
            return Err(error);
        }

        let job = Job::DeployImageRequested(DeployImageRequestedJob {
            project_id: source.project_id,
            target_environment_id: Some(source.environment_id),
            image_ref: image_ref.clone(),
            health_check_path: target.health_check_path,
            command: target.command,
            recovery_of_deployment_id: None,
            continues_deployment_id: None,
            // Nobody is behind this deployment, so it carries no authority
            // to deploy a project that holds host Docker access (ADR 045).
            docker_socket_authorized: false,
            image_automation: Some(ImageAutomationTrigger {
                source_id: source.id,
                tag: resolved.tag.clone(),
                digest: resolved.digest.clone(),
                attempt,
            }),
        });
        if let Err(queue_error) = self.queue.send(job).await {
            // Not attempted after all: the next scan must try this digest.
            undo("the queue refused the request").await;
            return Err(ImageAutomationError::Queue {
                project_id: source.project_id,
                environment_id: source.environment_id,
                image: image_ref,
                reason: queue_error.to_string(),
            });
        }
        if let Err(error) = self.sources.record_requested(source, attempt, false).await {
            // The request is queued; only the scan's status is stale.
            warn!(
                source_id = source.id,
                %error,
                "Could not store that an image deployment was asked for"
            );
        }

        info!(
            source_id = source.id,
            project_id = source.project_id,
            environment_id = source.environment_id,
            image = %repository.name(),
            tag = %resolved.tag,
            digest = %resolved.digest,
            attempt,
            resend,
            previous_digest = ?source.last_attempted_digest,
            "Queued a deployment for an image digest"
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
        Ok(if resend {
            ScanOutcome::Resent { image_ref }
        } else {
            ScanOutcome::Deployed { image_ref }
        })
    }

    async fn target_and_rollout(
        &self,
        source: &sources::Model,
    ) -> Result<(DeploymentTarget, RolloutState), ImageAutomationError> {
        Ok((
            self.sources.deployment_target(source).await?,
            self.sources.rollout_state(source).await?,
        ))
    }

    async fn registry_failed(&self, source: &sources::Model, error: &RegistryError) -> ScanOutcome {
        let mut wait = None;
        if let Some(retry_after) = error.rate_limited_for() {
            let deferral = retry_after
                .map(Duration::from_secs)
                .unwrap_or(DEFAULT_REGISTRY_DEFERRAL)
                .min(MAX_REGISTRY_DEFERRAL);
            // The limit is per registry, not per repository: every source on
            // the host would hit it too. Only while this scan still holds its
            // claim: an answer that arrives after a newer scan of the source
            // is older than what that scan was told.
            match self.sources.defer_registry(source, deferral).await {
                Ok(true) => self.wait_for(&source.registry_host, deferral),
                Ok(false) => {}
                Err(defer_error) => {
                    // The registry did say so; this process at least waits.
                    self.wait_for(&source.registry_host, deferral);
                    warn!(
                        registry_host = %source.registry_host,
                        %defer_error,
                        "Could not defer the other sources of a rate-limited registry"
                    );
                }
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
        match self
            .sources
            .record_failure(source, &message, retry_in)
            .await
        {
            Ok(true) => ScanOutcome::Failed { message },
            // A newer scan holds the source: what it finds is what counts.
            Ok(false) => ScanOutcome::Superseded,
            Err(error) => {
                error!(
                    source_id = source.id,
                    %error,
                    "Could not store an image source scan failure"
                );
                ScanOutcome::Failed { message }
            }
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
