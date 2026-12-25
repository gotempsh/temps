// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How long an outbound notification may take, and what a delivery that ran
//! out of time reports.
//!
//! Every provider bounds its own steps (resolving, connecting, one request,
//! one SMTP message). [`BoundedProvider`] adds a limit on the whole delivery
//! and the provider's id, so a destination that stops answering always ends in
//! a [`DeliveryTimeout`] instead of holding whoever waits for it.
//!
//! A timeout is a failed delivery and follows the retry rules of its caller.
//! It does not always mean that nothing was delivered: a destination can accept
//! a message and go silent before saying so.
//! [`DeliveryTimeout::may_have_been_delivered`] tells the two apart. Alerts and
//! transactional email are sent again in both cases, because a duplicate is
//! better than an alert or a password reset nobody receives. Security
//! notifications, and Telegram, which retries inside one delivery, are sent
//! again only when nothing was sent.

use crate::error::{NotificationError, Result};
use crate::services::NotificationProvider;
use crate::types::Notification;
use async_trait::async_trait;
use sea_orm::DatabaseConnection;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tracing::error;

/// Longest a delivery through one provider may take, whatever its type. The
/// limits below end a stalled delivery sooner; this one covers what they do
/// not.
pub(crate) const DELIVERY_TIMEOUT: Duration = Duration::from_secs(180);

/// Longest a provider that sends one message per recipient spends on all of
/// them. Shorter than [`DELIVERY_TIMEOUT`], so the recipients already served
/// are counted before the whole delivery is given up.
pub(crate) const RECIPIENTS_TIMEOUT: Duration = Duration::from_secs(150);

/// Longest reading the administrators' addresses may take before an email goes
/// to its other recipients only. Fits in [`DELIVERY_TIMEOUT`] together with
/// [`RECIPIENTS_TIMEOUT`], so a stalled database is never reported as a message
/// that may have been delivered.
pub(crate) const ADMIN_LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);

/// Longest recording that a notification was accepted may take, which holds
/// back its repeats. The last send can end first, so whoever waits for the
/// notification may wait this much longer for a stalled database.
pub(crate) const HOLD_REPEATS_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest a delivery through Temps Cloud may take. Its client makes up to
/// three attempts of 10 seconds each, under one id Cloud accepts only once.
pub(crate) const CLOUD_DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);

/// What a timeout calls Temps Cloud, which is not a stored provider.
pub(crate) const CLOUD_PROVIDER_TYPE: &str = "Temps Cloud";

/// Most providers one notification is sent through at the same time. Each one
/// can hold a connection and a database query, so the number an operator
/// configures must not decide how many are open at once. Any others start as
/// soon as one of these ends, so they wait only when this many stall together.
pub(crate) const MAX_CONCURRENT_DELIVERIES: usize = 16;

/// Longest a destination's host name may take to resolve. A provider set to
/// give up sooner does; see [`HttpLimits::resolve`].
pub(crate) const RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);

/// Limits of one HTTP request to a provider.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HttpLimits {
    /// TCP connect and TLS handshake.
    pub connect: Duration,
    /// The whole request, connecting and reading the answer included.
    pub request: Duration,
}

impl HttpLimits {
    /// `request` for the whole request, and less to connect: a destination that
    /// was never connected to must be told from one that has the request and
    /// did not answer, because only the first can be sent it again safely.
    pub fn with_request(request: Duration) -> Self {
        Self {
            connect: (request / 2).min(Duration::from_secs(10)),
            request,
        }
    }

    /// How long the host name may take to resolve, which happens before the
    /// request and is not covered by its limit.
    pub fn resolve(&self) -> Duration {
        self.connect.min(RESOLVE_TIMEOUT)
    }

    /// A client whose requests keep to these limits.
    pub fn client_builder(&self) -> reqwest::ClientBuilder {
        temps_core::http_client::client_builder()
            .connect_timeout(self.connect)
            .timeout(self.request)
    }

    /// Which limit a request that timed out ran into.
    pub fn exceeded(&self, error: &reqwest::Error) -> Duration {
        if error.is_connect() {
            self.connect.min(self.request)
        } else {
            self.request
        }
    }
}

impl Default for HttpLimits {
    fn default() -> Self {
        Self::with_request(Duration::from_secs(30))
    }
}

/// A delivery that did not finish in time. Names the provider and where it was
/// sending to (a host, never a URL path or a credential).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{} timed out after {limit:?} while {activity} {destination}; {}",
    provider_label(.provider_type, *.provider_id),
    if *.may_have_been_delivered {
        "the destination may already have accepted the message, so sending it again can deliver \
         it twice"
    } else {
        "the message was not sent"
    }
)]
pub struct DeliveryTimeout {
    /// `None` for Temps Cloud, which is not a stored provider, and for a
    /// provider built without its database row.
    pub provider_id: Option<i32>,
    pub provider_type: String,
    /// What was going on, e.g. `connecting to`.
    pub activity: &'static str,
    pub destination: String,
    /// The limit that was reached.
    pub limit: Duration,
    /// Whether the destination could have accepted the message before it went
    /// silent. `false` only when it certainly did not.
    pub may_have_been_delivered: bool,
}

fn provider_label(provider_type: &str, provider_id: Option<i32>) -> String {
    match provider_id {
        Some(id) => format!("{provider_type} notification provider {id}"),
        None => format!("{provider_type} notification provider"),
    }
}

impl DeliveryTimeout {
    /// The timeout behind a failed HTTP request, or `None` when it failed for
    /// another reason. A request that never connected was certainly not
    /// delivered; any other one may have been.
    pub(crate) fn from_request(
        provider_type: &str,
        destination: String,
        limits: HttpLimits,
        error: &reqwest::Error,
    ) -> Option<Self> {
        error.is_timeout().then(|| {
            let connecting = error.is_connect();
            Self {
                provider_id: None,
                provider_type: provider_type.to_string(),
                activity: if connecting {
                    "connecting to"
                } else {
                    "waiting for"
                },
                destination,
                limit: limits.exceeded(error),
                may_have_been_delivered: !connecting,
            }
        })
    }
}

/// A step that ran out of time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Elapsed {
    /// The limit that was reached: the step's own, or the whole deadline's.
    pub limit: Duration,
    /// `false` when no time was left to begin the step.
    pub started: bool,
}

/// The time left for an operation made of several steps.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Deadline {
    ends: Instant,
    limit: Duration,
}

impl Deadline {
    pub fn after(limit: Duration) -> Self {
        Self {
            ends: Instant::now() + limit,
            limit,
        }
    }

    pub fn limit(&self) -> Duration {
        self.limit
    }

    pub fn remaining(&self) -> Duration {
        self.ends.saturating_duration_since(Instant::now())
    }

    /// Run one step for at most `limit`, and never past the deadline.
    pub async fn run<F: Future>(
        &self,
        limit: Duration,
        step: F,
    ) -> std::result::Result<F::Output, Elapsed> {
        let remaining = self.remaining();
        if remaining.is_zero() {
            return Err(Elapsed {
                limit: self.limit,
                started: false,
            });
        }
        let (allowed, limit) = if remaining < limit {
            (remaining, self.limit)
        } else {
            (limit, limit)
        };
        tokio::time::timeout(allowed, step)
            .await
            .map_err(|_| Elapsed {
                limit,
                started: true,
            })
    }
}

/// A provider with a limit on each whole delivery, and with its id in every
/// timeout it reports.
pub(crate) struct BoundedProvider {
    pub provider_id: Option<i32>,
    pub provider_type: String,
    pub limit: Duration,
    pub inner: Box<dyn NotificationProvider>,
}

impl BoundedProvider {
    async fn bounded<T>(&self, delivery: impl Future<Output = Result<T>>) -> Result<T> {
        let result = match tokio::time::timeout(self.limit, delivery).await {
            Ok(result) => result,
            Err(_) => Err(DeliveryTimeout {
                provider_id: None,
                provider_type: self.provider_type.clone(),
                activity: "delivering to",
                destination: "its destination".to_string(),
                limit: self.limit,
                may_have_been_delivered: true,
            }
            .into()),
        };
        match self.provider_id {
            Some(id) => result.map_err(|error| error.for_provider(id)),
            None => result,
        }
    }
}

#[async_trait]
impl NotificationProvider for BoundedProvider {
    async fn initialize(&mut self, db: Arc<DatabaseConnection>) -> Result<()> {
        self.inner.initialize(db).await
    }

    async fn send(&self, notification: &Notification) -> Result<()> {
        self.bounded(self.inner.send(notification)).await
    }

    async fn send_test(&self, notification: &Notification) -> Result<String> {
        self.bounded(self.inner.send_test(notification)).await
    }

    async fn health_check(&self) -> Result<bool> {
        match self.bounded(self.inner.health_check()).await {
            // A provider that does not answer is unhealthy, not an error.
            Err(NotificationError::DeliveryTimeout(timeout)) => {
                error!("Provider health check failed: {}", timeout);
                Ok(false)
            }
            result => result,
        }
    }
}

#[cfg(test)]
mod tests;
