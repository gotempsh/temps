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
//! * it is bounded: [`LATER_ATTEMPTS`] says how many attempts and how far
//!   apart, each has [`ATTEMPT_TIMEOUT`], and at most [`MAX_WAITING`]
//!   notifications wait at once, each a few kilobytes;
//! * only a failure that can pass is tried again: Temps Cloud could not be
//!   reached, said it is busy or failing, or did not answer in time. A
//!   refusal ends it;
//! * nothing is delivered twice. Every attempt carries the same
//!   `source_notification_id` and Temps Cloud keeps one notification for
//!   each, so an attempt whose answer was lost is not repeated by the next;
//! * before every later attempt, whether Temps Cloud still receives security
//!   notifications is read again: nothing is sent to it once an administrator
//!   took that away.
//!
//! What is waiting is in memory, like the queue of events itself: a restart
//! within that minute loses the copy still waiting.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::{CloudNotificationError, TempsCloudProvider};
use crate::security_events::destinations::DeliveryOutcome;
use crate::types::Notification;

/// How long each attempt after the first waits for the one before it. Five
/// more attempts, the last a minute after the first failed.
const LATER_ATTEMPTS: [Duration; 5] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(30),
];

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

/// The security notifications still being sent to Temps Cloud. Dropping it
/// stops them.
pub(super) struct CloudRetries {
    waits: Vec<Duration>,
    attempt_timeout: Duration,
    most_waiting: usize,
    /// By notification ID: the later attempts, which answer whether one of
    /// them delivered.
    waiting: Mutex<HashMap<String, JoinHandle<bool>>>,
}

impl Drop for CloudRetries {
    fn drop(&mut self) {
        let waiting = self
            .waiting
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        for later in waiting.values() {
            later.abort();
        }
    }
}

impl Default for CloudRetries {
    fn default() -> Self {
        Self::new(LATER_ATTEMPTS.to_vec(), ATTEMPT_TIMEOUT, MAX_WAITING)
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
    notification: &Notification,
    within: Duration,
) -> Attempt {
    match tokio::time::timeout(within, cloud.send_once(notification)).await {
        Ok(Ok(())) => Attempt::Accepted,
        // No answer in time may mean it arrived. The same source ID makes
        // asking again safe.
        Ok(Err(CloudNotificationError::Unavailable)) | Err(_) => Attempt::NotNow,
        Ok(Err(
            error @ (CloudNotificationError::Delivery | CloudNotificationError::Pseudonymization),
        )) => Attempt::Refused(error),
    }
}

impl CloudRetries {
    pub(super) fn new(
        waits: Vec<Duration>,
        attempt_timeout: Duration,
        most_waiting: usize,
    ) -> Self {
        Self {
            waits,
            attempt_timeout,
            most_waiting,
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
        match attempt(cloud, notification, within.min(self.attempt_timeout)).await {
            Attempt::Accepted => return DeliveryOutcome::Accepted,
            Attempt::Refused(error) => {
                warn!(
                    notification_id = %notification.id,
                    %error,
                    "Temps Cloud refused a security notification; it is not sent again"
                );
                return DeliveryOutcome::GaveUp;
            }
            Attempt::NotNow => {}
        }
        if self.waits.is_empty() {
            return DeliveryOutcome::GaveUp;
        }
        let later = later_attempts(
            self.waits.clone(),
            self.attempt_timeout,
            cloud.clone(),
            notification.clone(),
            still_receives,
        );
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        if waiting.len() >= self.most_waiting {
            // Done, and nobody asked what came of them.
            waiting.retain(|_, later| !later.is_finished());
        }
        if waiting.len() >= self.most_waiting {
            warn!(
                notification_id = %notification.id,
                waiting = waiting.len(),
                "Temps Cloud could not take a security notification and too many are already waiting for it; this one is not sent again"
            );
            return DeliveryOutcome::GaveUp;
        }
        waiting.insert(notification.id.clone(), tokio::spawn(later));
        warn!(
            notification_id = %notification.id,
            later_attempts = self.waits.len(),
            within_secs = self.waits.iter().sum::<Duration>().as_secs(),
            "Temps Cloud could not take a security notification; it is sent again"
        );
        DeliveryOutcome::StillTrying
    }

    /// Wait for the later attempts of notification `notification_id` and
    /// answer whether one of them delivered it. `None` when it has none:
    /// they were never started, or this was already asked.
    pub(super) async fn settled(&self, notification_id: &str) -> Option<bool> {
        let later = self
            .waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(notification_id)?;
        Some(later.await.unwrap_or(false))
    }
}

async fn later_attempts<F, Fut>(
    waits: Vec<Duration>,
    attempt_timeout: Duration,
    cloud: TempsCloudProvider,
    notification: Notification,
    still_receives: F,
) -> bool
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = StillReceives> + Send + 'static,
{
    let first_failed = Instant::now();
    let attempts = waits.len() + 1;
    for (made, wait) in waits.into_iter().enumerate() {
        tokio::time::sleep(wait).await;
        match still_receives().await {
            StillReceives::Yes => {}
            StillReceives::Unknown => continue,
            StillReceives::No => {
                info!(
                    notification_id = %notification.id,
                    "Temps Cloud no longer receives security notifications; the one waiting for it is not sent"
                );
                return false;
            }
        }
        match attempt(&cloud, &notification, attempt_timeout).await {
            Attempt::Accepted => {
                info!(
                    notification_id = %notification.id,
                    attempt = made + 2,
                    after_secs = first_failed.elapsed().as_secs(),
                    "Temps Cloud accepted a security notification it could not take at first"
                );
                return true;
            }
            Attempt::Refused(error) => {
                warn!(
                    notification_id = %notification.id,
                    attempt = made + 2,
                    %error,
                    "Temps Cloud refused a security notification; it is not sent again"
                );
                return false;
            }
            Attempt::NotNow => {}
        }
    }
    warn!(
        notification_id = %notification.id,
        attempts,
        after_secs = first_failed.elapsed().as_secs(),
        "Temps Cloud accepted a security notification in none of the attempts; it is not sent again"
    );
    false
}

#[cfg(test)]
mod tests;
