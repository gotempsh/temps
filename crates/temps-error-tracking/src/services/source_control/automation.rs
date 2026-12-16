// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Issues opened by alert rules. A rule with `open_issue` that fires hands
//! the group to a bounded queue without waiting; one worker opens the issue
//! in the project's repository, once per group, retrying a provider that
//! failed for a reason that can pass.
//!
//! Ingest only offers a job when a rule fires, which is at most once per
//! group per cooldown, never per event. A full queue drops the job, counted
//! in [`IssueAutomationStats::dropped`]; the group keeps its alert and can
//! have its issue opened from the console.
//!
//! An attempt whose outcome is unknown (the provider may have opened the
//! issue but its answer was lost) keeps its durable claim and is not
//! retried. The same worker revisits such claims once they are stale:
//! every [`CLAIM_RECOVERY_INTERVAL`] it takes at most
//! [`CLAIM_RECOVERY_BATCH`] stale claims. On a group with no issue linked
//! it opens the issue again, which links the issue the lost attempt opened
//! when the provider lists it and opens one otherwise. On a group that has
//! an issue linked already (a person can open another), it only looks for
//! the issue the attempt opened and links it; it never opens one. A claim
//! made by an issue opened from the console is finished the same way.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use sea_orm::{DatabaseConnection, EntityTrait};
use temps_core::retry::RetryConfig;
use temps_core::source_control::SourceControlError;
use tokio::sync::mpsc;

use super::{IssueLink, SourceControlService};
use crate::services::types::ErrorTrackingError;

/// Groups waiting for an issue, at most.
pub const AUTO_ISSUE_QUEUE: usize = 256;
/// Tries to open one issue, the first included.
pub const AUTO_ISSUE_ATTEMPTS: u32 = 3;
/// How often stale claims are revisited.
pub const CLAIM_RECOVERY_INTERVAL: Duration = Duration::from_secs(60);
/// Stale claims revisited per pass, at most. Each costs at most a search
/// and one create at the provider, so a pass stays short.
pub const CLAIM_RECOVERY_BATCH: u64 = 16;

/// A group a rule asked an issue for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoIssueJob {
    pub project_id: i32,
    pub group_id: i32,
}

/// What the automation did since the server started.
#[derive(Debug, Default)]
pub struct IssueAutomationStats {
    pub queued: AtomicU64,
    /// Jobs refused because the queue was full or the worker stopped.
    pub dropped: AtomicU64,
    pub opened: AtomicU64,
    /// Groups that already had an issue, or one being opened.
    pub skipped: AtomicU64,
    pub failed: AtomicU64,
}

/// The sending half: ingest offers jobs here.
pub struct IssueAutomation {
    tx: mpsc::Sender<AutoIssueJob>,
    stats: Arc<IssueAutomationStats>,
}

impl IssueAutomation {
    pub fn new(capacity: usize) -> (Self, mpsc::Receiver<AutoIssueJob>) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        (
            Self {
                tx,
                stats: Arc::default(),
            },
            rx,
        )
    }

    /// Queue `job` without waiting; false, and counted, when it is dropped.
    pub fn offer(&self, job: AutoIssueJob) -> bool {
        match self.tx.try_send(job) {
            Ok(()) => {
                self.stats.queued.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(error) => {
                self.stats.dropped.fetch_add(1, Ordering::Relaxed);
                let reason = match error {
                    mpsc::error::TrySendError::Full(_) => "the queue is full",
                    mpsc::error::TrySendError::Closed(_) => "the worker stopped",
                };
                tracing::warn!(
                    project_id = job.project_id,
                    group_id = job.group_id,
                    "Not opening an issue for error group {} of project {}: {reason}",
                    job.group_id,
                    job.project_id
                );
                false
            }
        }
    }

    pub fn stats(&self) -> Arc<IssueAutomationStats> {
        self.stats.clone()
    }
}

/// What opening an issue for a group came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoIssueOutcome {
    Opened(IssueLink),
    /// The group already has an issue linked, or one is being opened.
    Skipped,
}

/// Whether a failure to open an issue can pass on its own, and retrying it
/// cannot open a second issue: the provider failed before it took the
/// request ([`SourceControlError::Provider`] is only that since writes
/// report a possibly applied request as `Ambiguous`), or the repository
/// could not be looked up. A refusal (no repository, no permission, an
/// unsupported provider) does not pass; an ambiguous failure or an issue
/// opened but not linked is never retried, which could open it twice. The
/// durable claim makes the next attempt find such an issue instead.
pub fn is_retryable(error: &ErrorTrackingError) -> bool {
    matches!(
        error,
        ErrorTrackingError::SourceControl {
            source: SourceControlError::Provider { .. } | SourceControlError::Lookup { .. },
            ..
        }
    )
}

/// The console's external URL, which issues link back to; `None` when the
/// server has none set.
async fn console_base_url(db: &DatabaseConnection) -> Option<String> {
    temps_entities::settings::Entity::find_by_id(1)
        .one(db)
        .await
        .ok()
        .flatten()
        .map(|row| temps_config::AppSettings::from_json(row.data))
        .and_then(|settings| settings.external_url)
}

/// The receiving half: opens the issues, one at a time.
pub struct IssueAutomationWorker {
    rx: mpsc::Receiver<AutoIssueJob>,
    service: Arc<SourceControlService>,
    db: Arc<DatabaseConnection>,
    stats: Arc<IssueAutomationStats>,
    retry: RetryConfig,
}

impl IssueAutomationWorker {
    pub fn new(
        rx: mpsc::Receiver<AutoIssueJob>,
        service: Arc<SourceControlService>,
        db: Arc<DatabaseConnection>,
        stats: Arc<IssueAutomationStats>,
    ) -> Self {
        Self {
            rx,
            service,
            db,
            stats,
            retry: RetryConfig::new(AUTO_ISSUE_ATTEMPTS)
                .with_base_delay(Duration::from_secs(2))
                .with_max_delay(Duration::from_secs(30)),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_retry(mut self, retry: RetryConfig) -> Self {
        self.retry = retry;
        self
    }

    pub async fn run(mut self) {
        let mut recovery = tokio::time::interval(CLAIM_RECOVERY_INTERVAL);
        recovery.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                job = self.rx.recv() => match job {
                    Some(job) => self.handle(job).await,
                    None => break,
                },
                _ = recovery.tick() => self.recover_claims().await,
            }
        }
        tracing::debug!("Issue automation worker stopped: its queue closed");
    }

    /// One recovery pass: open the issue of each stale claim left on a
    /// group with no issue linked. A claim that is still fresh is never
    /// touched, so no second create is sent while an attempt may still be
    /// applying. A failure is logged and its claim deferred to a later pass.
    pub(crate) async fn recover_claims(&self) {
        let claims = match self.service.claims_to_recover(CLAIM_RECOVERY_BATCH).await {
            Ok(claims) => claims,
            Err(error) => {
                tracing::warn!(%error, "Could not list the stale claims on opening issues for error groups");
                return;
            }
        };
        if claims.is_empty() {
            return;
        }
        let base_url = console_base_url(&self.db).await;
        for claim in claims {
            let (project_id, group_id) = (claim.project_id, claim.group_id);
            if claim.linked {
                self.recover_on_linked_group(project_id, group_id).await;
                continue;
            }
            match self
                .service
                .auto_open_issue(project_id, group_id, base_url.as_deref())
                .await
            {
                Ok(AutoIssueOutcome::Opened(link)) => {
                    self.stats.opened.fetch_add(1, Ordering::Relaxed);
                    tracing::info!(
                        project_id,
                        group_id,
                        url = %link.url,
                        "Finished opening the issue a stale claim left for error group {group_id}"
                    );
                }
                Ok(AutoIssueOutcome::Skipped) => {
                    tracing::debug!(
                        project_id,
                        group_id,
                        "A stale claim for error group {group_id} needed nothing more"
                    );
                }
                Err(error) => {
                    self.stats.failed.fetch_add(1, Ordering::Relaxed);
                    self.service.defer_claim(project_id, group_id).await;
                    tracing::warn!(
                        project_id,
                        group_id,
                        %error,
                        "Could not finish opening the issue for error group {group_id} of project {project_id}; retrying once its claim is stale again"
                    );
                }
            }
        }
    }

    /// A stale claim on a group that has an issue linked: link the issue
    /// its attempt opened, if any, and never open another.
    async fn recover_on_linked_group(&self, project_id: i32, group_id: i32) {
        match self
            .service
            .recover_claim_on_linked_group(project_id, group_id)
            .await
        {
            Ok(true) => {
                self.stats.opened.fetch_add(1, Ordering::Relaxed);
            }
            Ok(false) => {}
            Err(error) => {
                self.stats.failed.fetch_add(1, Ordering::Relaxed);
                self.service.defer_claim(project_id, group_id).await;
                tracing::warn!(
                    project_id,
                    group_id,
                    %error,
                    "Could not check whether a stale claim's attempt opened an issue for error group {group_id} of project {project_id}; keeping the claim"
                );
            }
        }
    }

    /// Handle the jobs already queued, then return.
    #[cfg(test)]
    pub(crate) async fn drain(&mut self) {
        while let Ok(job) = self.rx.try_recv() {
            self.handle(job).await;
        }
    }

    async fn handle(&self, job: AutoIssueJob) {
        let base_url = console_base_url(&self.db).await;
        let result = self
            .retry
            .retry_if(
                || {
                    self.service
                        .auto_open_issue(job.project_id, job.group_id, base_url.as_deref())
                },
                is_retryable,
            )
            .await;
        match result {
            Ok(AutoIssueOutcome::Opened(link)) => {
                self.stats.opened.fetch_add(1, Ordering::Relaxed);
                tracing::info!(
                    project_id = job.project_id,
                    group_id = job.group_id,
                    url = %link.url,
                    "An alert rule opened an issue for error group {}",
                    job.group_id
                );
            }
            Ok(AutoIssueOutcome::Skipped) => {
                self.stats.skipped.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(
                    project_id = job.project_id,
                    group_id = job.group_id,
                    "Error group {} already has an issue; not opening another",
                    job.group_id
                );
            }
            Err(error) => {
                self.stats.failed.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    project_id = job.project_id,
                    group_id = job.group_id,
                    %error,
                    "An alert rule could not open an issue for error group {} of project {}",
                    job.group_id,
                    job.project_id
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(source: SourceControlError) -> ErrorTrackingError {
        ErrorTrackingError::SourceControl {
            project_id: 1,
            source,
        }
    }

    #[test]
    fn only_failures_before_the_provider_took_the_request_are_retried() {
        assert!(is_retryable(&source(SourceControlError::Provider {
            project_id: 1,
            provider: "github".into(),
            repository: "acme/shop".into(),
            operation: "create an issue",
            reason: "connection refused".into(),
        })));
        assert!(is_retryable(&source(SourceControlError::Lookup {
            project_id: 1,
            reason: "database unavailable".into(),
        })));
        assert!(!is_retryable(&source(SourceControlError::Ambiguous {
            project_id: 1,
            provider: "github".into(),
            repository: "acme/shop".into(),
            operation: "create an issue",
            reason: "operation timed out".into(),
        })));
    }
}
