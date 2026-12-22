// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deleting the webhooks nobody uses, at once where possible and in the
//! background until it works.

use super::providers::{HookProvider, HookRepository, WebhookError};
use super::registrations::{self, Registration};
use super::*;
use chrono::Utc;
use temps_core::notifications::{NotificationData, NotificationPriority, NotificationType};
use temps_entities::git_webhook_registrations::WebhookState;

/// How long a request waits for the provider to delete the webhooks it no
/// longer needs; the worker does the rest.
const REMOVE_NOW_FOR: std::time::Duration = std::time::Duration::from_secs(20);

/// How often the worker looks for webhooks to remove.
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Webhooks the worker claims at a time. They are removed one after another
/// within the lease, so a slow provider cannot fan out.
const BATCH: i64 = 5;

/// Longest one removal may take. [`BATCH`] of them, each with a notice, fit in
/// the lease.
const REMOVE_ONE_FOR: std::time::Duration = std::time::Duration::from_secs(45);

/// Longest telling administrators about one webhook may take.
const NOTICE_FOR: std::time::Duration = std::time::Duration::from_secs(10);

/// When a webhook that would be given up is tried again because no
/// administrator received the notice.
const NOTICE_RETRY: chrono::Duration = chrono::Duration::days(1);

/// Failures after which administrators are told.
const NOTIFY_AFTER: i32 = 6;

/// Failures after which a removal is given up, about three weeks in.
const GIVE_UP_AFTER: i32 = 30;

/// How long a webhook whose creation was never answered may take to appear.
/// Before that, not finding it proves nothing.
const MAY_APPEAR_FOR: chrono::Duration = chrono::Duration::minutes(10);

/// Delay before retry number `attempts`: a minute, doubled each time, at most
/// a day.
fn retry_delay(attempts: i32) -> chrono::Duration {
    let doublings = u32::try_from(attempts.saturating_sub(1))
        .unwrap_or(0)
        .min(11);
    chrono::Duration::minutes((1_i64 << doublings).min(24 * 60))
}

/// What one attempt at removing a webhook found.
#[derive(Debug, PartialEq, Eq)]
enum Removal {
    Gone,
    /// Its creation was never answered and it is not there yet.
    MayStillAppear,
}

/// What is recorded about an attempt that did not remove its webhook.
struct Attempt<'a> {
    state: WebhookState,
    attempts: i32,
    delay: chrono::Duration,
    reason: Option<&'a str>,
    reported_at: Option<chrono::DateTime<Utc>>,
}

impl RepositoryWebhooks {
    /// Remove `rows` now, within [`REMOVE_NOW_FOR`]. Failures are recorded.
    pub(in crate::services::project) async fn remove_now(&self, rows: Vec<Registration>) {
        if rows.is_empty() {
            return;
        }
        let removing = async {
            for row in &rows {
                self.remove(row).await;
            }
        };
        if tokio::time::timeout(REMOVE_NOW_FOR, removing)
            .await
            .is_err()
        {
            warn!(
                project_id = rows[0].project_id,
                "The Git provider is slow to delete unused repository webhooks; continuing in the \
                 background"
            );
        }
    }

    /// Drop the record of a webhook that does not exist.
    pub(super) async fn forget(&self, row: &Registration) {
        if let Err(error) = registrations::forget(self.db.as_ref(), row.id).await {
            // The worker finds it again and sees that the webhook is gone.
            warn!(
                project_id = row.project_id,
                registration_id = row.id,
                %error,
                "Could not drop the record of a removed repository webhook"
            );
        }
    }

    /// One attempt at removing a webhook, with its outcome recorded.
    async fn remove(&self, row: &Registration) {
        let outcome = tokio::time::timeout(REMOVE_ONE_FOR, self.try_remove(row))
            .await
            .unwrap_or_else(|_| {
                Err(WebhookError::RemovalTimedOut {
                    repository: format!("{}/{}", row.repo_owner, row.repo_name),
                    seconds: REMOVE_ONE_FOR.as_secs(),
                })
            });
        let error = match outcome {
            Ok(Removal::Gone) => {
                info!(
                    project_id = row.project_id,
                    registration_id = row.id,
                    provider = %row.provider_type,
                    "Removed a repository webhook that is no longer used"
                );
                return self.forget(row).await;
            }
            Ok(Removal::MayStillAppear) => {
                let attempt = Attempt {
                    state: WebhookState::Removing,
                    attempts: row.attempts,
                    delay: chrono::Duration::minutes(2),
                    reason: None,
                    reported_at: row.reported_at,
                };
                return self.record(row, attempt).await;
            }
            Err(error) => error,
        };
        let attempts = row.attempts.saturating_add(1);
        let give_up = matches!(error, WebhookError::NoAccess { .. }) || attempts >= GIVE_UP_AFTER;
        let reason = error.to_string();
        let mut attempt = Attempt {
            state: WebhookState::Removing,
            attempts,
            delay: retry_delay(attempts),
            reason: Some(&reason),
            reported_at: row.reported_at,
        };
        if give_up || (attempts >= NOTIFY_AFTER && row.reported_at.is_none()) {
            let received = self.tell_administrators(row, &reason, give_up).await;
            if received {
                attempt.reported_at = Some(Utc::now());
            }
            if give_up && received {
                attempt.state = WebhookState::Abandoned;
            } else if give_up {
                // Nothing looks at an abandoned webhook again, so one nobody
                // heard about must not become one.
                attempt.attempts = row.attempts;
                attempt.delay = NOTICE_RETRY;
            }
        }
        warn!(
            project_id = row.project_id,
            registration_id = row.id,
            attempts,
            given_up = attempt.state == WebhookState::Abandoned,
            error = %reason,
            "Could not remove a repository webhook that is no longer used"
        );
        self.record(row, attempt).await;
    }

    async fn record(&self, row: &Registration, attempt: Attempt<'_>) {
        if let Err(error) = registrations::record_attempt(
            self.db.as_ref(),
            row.id,
            attempt.state,
            attempt.attempts,
            Utc::now() + attempt.delay,
            attempt.reason,
            attempt.reported_at,
        )
        .await
        {
            // The row keeps its lease and is tried again when that ends.
            error!(
                project_id = row.project_id,
                registration_id = row.id,
                %error,
                "Could not record the removal of a repository webhook"
            );
        }
    }

    async fn try_remove(&self, row: &Registration) -> Result<Removal, WebhookError> {
        let repository = HookRepository {
            owner: &row.repo_owner,
            name: &row.repo_name,
        };
        let provider =
            HookProvider::parse(&row.provider_type).ok_or_else(|| WebhookError::NoAccess {
                repository: repository.to_string(),
                reason: format!("unknown provider '{}'", row.provider_type),
            })?;
        let access = self
            .access(row.project_id, row.connection_id, provider, repository)
            .await?;
        if let Some(hook_id) = &row.hook_id {
            access.delete(repository, hook_id).await?;
            return Ok(Removal::Gone);
        }
        let Some(marker) = &row.url_marker else {
            // The table refuses a row with neither.
            return Ok(Removal::Gone);
        };
        let found = access.find(repository, marker).await?;
        for hook_id in &found {
            access.delete(repository, hook_id).await?;
        }
        if found.is_empty() && Utc::now() - row.created_at < MAY_APPEAR_FOR {
            return Ok(Removal::MayStillAppear);
        }
        Ok(Removal::Gone)
    }

    /// Tell administrators about a webhook they may have to delete by hand.
    /// `false` when nobody received it.
    async fn tell_administrators(&self, row: &Registration, reason: &str, gave_up: bool) -> bool {
        let provider = HookProvider::parse(&row.provider_type)
            .map_or(row.provider_type.as_str(), |provider| provider.label());
        let next = if gave_up {
            "Temps stopped trying. Delete it in the repository's webhook settings"
        } else {
            "Temps keeps trying. Check that the Git connection still has access to the \
             repository's webhooks, or delete it in the repository's webhook settings"
        };
        let hook = row
            .hook_id
            .as_deref()
            .map_or_else(String::new, |hook_id| format!(" {hook_id}"));
        let message = format!(
            "The {provider} webhook{hook} on {}/{} is no longer used by project {} but could not \
             be removed: {reason}. {next}. Until then the repository sends events that Temps \
             ignores.",
            row.repo_owner, row.repo_name, row.project_id,
        );
        let Some(notifications) = self.notifications.get() else {
            error!(
                project_id = row.project_id,
                registration_id = row.id,
                message,
                "No notification service to report an unused repository webhook"
            );
            return false;
        };
        let notification = NotificationData {
            title: "Unused repository webhook could not be removed".to_string(),
            message,
            notification_type: NotificationType::Warning,
            priority: NotificationPriority::Normal,
            metadata: std::collections::HashMap::from([
                ("project_id".to_string(), row.project_id.to_string()),
                ("webhook_registration_id".to_string(), row.id.to_string()),
            ]),
            // Notifications with one title are otherwise merged into the first,
            // which would hide every other webhook. Each webhook is reported
            // at most twice.
            bypass_throttling: true,
            ..NotificationData::default()
        };
        let sending = async {
            // Without a destination, sending only adds to the history.
            if notifications.is_configured().await? {
                notifications
                    .send_notification_confirmed(notification)
                    .await
            } else {
                Ok(false)
            }
        };
        let failure = match tokio::time::timeout(NOTICE_FOR, sending).await {
            Ok(Ok(true)) => return true,
            Ok(Ok(false)) => "no notification destination received it".to_string(),
            Ok(Err(error)) => error.to_string(),
            Err(_) => format!("not sent within {} seconds", NOTICE_FOR.as_secs()),
        };
        error!(
            project_id = row.project_id,
            registration_id = row.id,
            error = failure,
            "Could not report an unused repository webhook; trying again later"
        );
        false
    }

    /// Remove every webhook that is due. Returns how many were tried.
    pub(super) async fn remove_due(&self) -> Result<usize, sea_orm::DbErr> {
        let mut tried = 0;
        loop {
            let due = registrations::claim_due(self.db.as_ref(), BATCH).await?;
            if due.is_empty() {
                return Ok(tried);
            }
            tried += due.len();
            for row in &due {
                self.remove(row).await;
            }
        }
    }

    /// Run the worker for as long as the process does. Several control planes
    /// may run it: a claimed webhook is reserved for one of them.
    fn spawn_worker(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(POLL_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                if let Err(error) = self.remove_due().await {
                    error!(%error, "Could not read the repository webhooks to remove; retrying later");
                }
            }
        })
    }
}

impl ProjectService {
    /// Start removing unused repository webhooks in the background, reporting
    /// the ones that cannot be removed to `notifications`.
    pub fn start_webhook_removal(&self, notifications: Option<Arc<dyn NotificationService>>) {
        if let Some(notifications) = notifications {
            let _ = self.webhooks.notifications.set(notifications);
        }
        self.webhooks.clone().spawn_worker();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_back_off_from_a_minute_to_a_day() {
        assert_eq!(retry_delay(1), chrono::Duration::minutes(1));
        assert_eq!(retry_delay(2), chrono::Duration::minutes(2));
        assert_eq!(retry_delay(6), chrono::Duration::minutes(32));
        assert_eq!(retry_delay(GIVE_UP_AFTER), chrono::Duration::days(1));
        assert_eq!(retry_delay(i32::MAX), chrono::Duration::days(1));
    }
}
