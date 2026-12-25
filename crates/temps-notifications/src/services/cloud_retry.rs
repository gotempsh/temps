// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The attempts to give Temps Cloud its copy of a security notification.
//!
//! Temps Cloud can be away for longer than a moment: a restart, a deployment
//! or a network path that drops for some seconds. Its copy is therefore sent
//! again for about a minute, and this module is the only place that does:
//!
//! * every attempt is one request
//!   ([`TempsCloudProvider::send_once`]), so the client's own quick attempts
//!   are not made on this path, and the dispatcher is told
//!   [`DeliveryOutcome::StillTrying`], which it does not start again;
//! * the later attempts run in a task of their own. The other destinations
//!   have their answer from the first one, and the events queued behind this
//!   one do not wait. The dispatcher asks [`CloudRetries::settled`] what came
//!   of them, so the event is counted as what it finally was;
//! * it is bounded: [`attempts`] says how many attempts and how far apart,
//!   each has [`ATTEMPT_TIMEOUT`], and at most [`MAX_WAITING`]
//!   notifications wait at once, each a few kilobytes, whether or not the
//!   dispatcher is already asking about them;
//! * only a failure that can pass is tried again: Temps Cloud could not be
//!   reached, said it is busy or failing, or did not answer in time. A
//!   refusal ends it;
//! * nothing is delivered twice. Every attempt carries the same
//!   `source_notification_id` and Temps Cloud keeps one notification for
//!   each, so an attempt whose answer was lost is not repeated by the next;
//! * before every later attempt, whether Temps Cloud still receives security
//!   notifications is read again: nothing is sent to it once an administrator
//!   took that away;
//! * every attempt sends the request that was prepared for the first one, and
//!   only over the link it was prepared for. An instance linked again in the
//!   meantime may belong to another account, and what happened before is not
//!   for that one.
//!
//! What is waiting is in memory, like the queue of events itself: a restart
//! within that minute loses the copy still waiting.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use temps_cloud_protocol::ManagedNotificationRequest;
use temps_core::retry::RetryConfig;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::{CloudNotificationError, TempsCloudProvider};
use crate::security_events::destinations::DeliveryOutcome;
use crate::types::Notification;

/// The first attempt and five more, 2, 4, 8, 16 and 30 seconds apart: the
/// last a minute after the first failed.
fn attempts() -> RetryConfig {
    RetryConfig::new(6)
        .with_base_delay(Duration::from_secs(2))
        .with_max_delay(Duration::from_secs(30))
}

/// Longest one attempt may take. Above the client's own limit for a request,
/// so that normally the client says what went wrong.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(15);

/// Most notifications waiting for a later attempt at once. One more is given
/// up at its first failure, so a long outage during many events cannot grow
/// what is held.
const MAX_WAITING: usize = 32;

/// Whether Temps Cloud still receives security notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StillReceives {
    Yes,
    /// An administrator took it away: the notification is not sent.
    No,
    /// It could not be read now. This attempt is left out; the next asks
    /// again.
    Unknown,
}

/// The later attempts of one notification, which answer whether one of them
/// delivered it. Dropping it stops them.
struct LaterAttempts(JoinHandle<bool>);

impl Drop for LaterAttempts {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The security notifications still being sent to Temps Cloud. Each is
/// stopped when this is dropped, or whoever is asking about it stops asking.
pub(super) struct CloudRetries {
    attempts: RetryConfig,
    attempt_timeout: Duration,
    most_waiting: usize,
    /// One permit for each notification being sent again, held until its
    /// attempts are over.
    room: Arc<Semaphore>,
    /// By notification ID, until somebody asks what came of them.
    waiting: Mutex<HashMap<String, LaterAttempts>>,
}

impl Default for CloudRetries {
    fn default() -> Self {
        Self::new(attempts(), ATTEMPT_TIMEOUT, MAX_WAITING)
    }
}

/// What one request came to.
enum Attempt {
    Accepted,
    /// It may be accepted later.
    NotNow,
    Refused(CloudNotificationError),
}

async fn attempt(
    cloud: &TempsCloudProvider,
    notification_id: &str,
    request: &ManagedNotificationRequest,
    within: Duration,
) -> Attempt {
    match tokio::time::timeout(within, cloud.send_once(notification_id, request)).await {
        Ok(Ok(())) => Attempt::Accepted,
        // No answer in time may mean it arrived. The same source ID makes
        // asking again safe.
        Ok(Err(CloudNotificationError::Unavailable)) | Err(_) => Attempt::NotNow,
        Ok(Err(
            error @ (CloudNotificationError::Delivery
            | CloudNotificationError::LinkReplaced
            | CloudNotificationError::Pseudonymization),
        )) => Attempt::Refused(error),
    }
}

impl CloudRetries {
    pub(super) fn new(
        attempts: RetryConfig,
        attempt_timeout: Duration,
        most_waiting: usize,
    ) -> Self {
        Self {
            attempts,
            attempt_timeout,
            most_waiting,
            room: Arc::new(Semaphore::new(most_waiting)),
            waiting: Mutex::new(HashMap::new()),
        }
    }

    /// Send `notification` to Temps Cloud now, `within` at most, and keep
    /// trying in the background when it cannot take it. `still_receives` is
    /// asked before every later attempt.
    pub(super) async fn send<F, Fut>(
        &self,
        cloud: &TempsCloudProvider,
        notification: &Notification,
        within: Duration,
        still_receives: F,
    ) -> DeliveryOutcome
    where
        F: Fn() -> Fut + Send + 'static,
        Fut: Future<Output = StillReceives> + Send + 'static,
    {
        let give_up = |error: CloudNotificationError| {
            warn!(
                notification_id = %notification.id,
                %error,
                "a security notification was not sent to Temps Cloud; it is not tried again"
            );
            DeliveryOutcome::GaveUp
        };
        let request = match cloud.request(notification) {
            Ok(request) => request,
            Err(error) => return give_up(error),
        };
        let first = within.min(self.attempt_timeout);
        match attempt(cloud, &notification.id, &request, first).await {
            Attempt::Accepted => return DeliveryOutcome::Accepted,
            Attempt::Refused(error) => return give_up(error),
            Attempt::NotNow => {}
        }
        let later_attempts = self.attempts.max_attempts.saturating_sub(1);
        if later_attempts == 0 {
            return DeliveryOutcome::GaveUp;
        }
        let Ok(room) = self.room.clone().try_acquire_owned() else {
            warn!(
                notification_id = %notification.id,
                waiting = self.most_waiting,
                "Temps Cloud could not take a security notification and too many are already waiting for it; this one is not sent again"
            );
            return DeliveryOutcome::GaveUp;
        };
        let later = make_later_attempts(
            self.attempts.clone(),
            self.attempt_timeout,
            cloud.clone(),
            notification.id.clone(),
            request,
            still_receives,
        );
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        if waiting.len() >= self.most_waiting {
            // Done, and nobody asked what came of them.
            waiting.retain(|_, later| !later.0.is_finished());
        }
        let later = tokio::spawn(async move {
            let _room = room;
            later.await
        });
        waiting.insert(notification.id.clone(), LaterAttempts(later));
        warn!(
            notification_id = %notification.id,
            later_attempts,
            within_secs = (0..later_attempts)
                .map(|made| self.attempts.compute_delay(made))
                .sum::<Duration>()
                .as_secs(),
            "Temps Cloud could not take a security notification; it is sent again"
        );
        DeliveryOutcome::StillTrying
    }

    /// Wait for the later attempts of notification `notification_id` and
    /// answer whether one of them delivered it. `None` when it has none:
    /// they were never started, or this was already asked. The attempts stop
    /// when the answer is no longer waited for.
    pub(super) async fn settled(&self, notification_id: &str) -> Option<bool> {
        let mut later = self
            .waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(notification_id)?;
        Some((&mut later.0).await.unwrap_or(false))
    }
}

async fn make_later_attempts<F, Fut>(
    attempts: RetryConfig,
    attempt_timeout: Duration,
    cloud: TempsCloudProvider,
    notification_id: String,
    request: ManagedNotificationRequest,
    still_receives: F,
) -> bool
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = StillReceives> + Send + 'static,
{
    let first_failed = Instant::now();
    for made in 0..attempts.max_attempts.saturating_sub(1) {
        tokio::time::sleep(attempts.compute_delay(made)).await;
        match still_receives().await {
            StillReceives::Yes => {}
            StillReceives::Unknown => continue,
            StillReceives::No => {
                info!(
                    notification_id = %notification_id,
                    "Temps Cloud no longer receives security notifications; the one waiting for it is not sent"
                );
                return false;
            }
        }
        match attempt(&cloud, &notification_id, &request, attempt_timeout).await {
            Attempt::Accepted => {
                info!(
                    notification_id = %notification_id,
                    attempt = made + 2,
                    after_secs = first_failed.elapsed().as_secs(),
                    "Temps Cloud accepted a security notification it could not take at first"
                );
                return true;
            }
            Attempt::Refused(error) => {
                warn!(
                    notification_id = %notification_id,
                    attempt = made + 2,
                    %error,
                    "a security notification waiting for Temps Cloud was not sent; it is not tried again"
                );
                return false;
            }
            Attempt::NotNow => {}
        }
    }
    warn!(
        notification_id = %notification_id,
        attempts = attempts.max_attempts,
        after_secs = first_failed.elapsed().as_secs(),
        "Temps Cloud accepted a security notification in none of the attempts; it is not sent again"
    );
    false
}

#[cfg(test)]
pub(super) mod tests;
