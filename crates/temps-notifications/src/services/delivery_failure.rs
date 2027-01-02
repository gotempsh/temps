// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a failed send means for the next attempt, read from the error's type
//! and fields and never from its message.
//!
//! One owner retries each kind of destination. Telegram and Temps Cloud make
//! their own attempts with their own waits (Telegram's follow the
//! `retry_after` it is given; Temps Cloud's copy of a security notification
//! is sent again by [`super::cloud_retry`], which does not report through an
//! error), so a failure of theirs is final for the notification and the
//! dispatcher does not start them again. A webhook, a Slack webhook and a
//! mail provider send once per attempt and leave the waiting to the
//! dispatcher.

use crate::delivery::CLOUD_PROVIDER_TYPE;
use crate::error::{NotificationError, RequestFailure};
use crate::security_events::destinations::DeliveryOutcome;
use crate::services::{CloudNotificationError, EmailDeliveryError, WebhookDeliveryError};
use crate::telegram::{TelegramError, TELEGRAM_PROVIDER_TYPE};

const TRY_AGAIN: DeliveryOutcome = DeliveryOutcome::TryAgain { after: None };

/// What an HTTP answer that is not a success means: a server that is busy or
/// broken may accept the same request later, any other refusal will not.
fn answered(status: u16, retry_after: Option<std::time::Duration>) -> DeliveryOutcome {
    match status {
        408 | 425 | 429 | 500..=599 => DeliveryOutcome::TryAgain { after: retry_after },
        _ => DeliveryOutcome::GaveUp,
    }
}

/// What a request that failed means. One that may have left is never sent
/// again on that evidence: the destination may be acting on it.
fn request_failed(failure: RequestFailure) -> DeliveryOutcome {
    match failure {
        RequestFailure::NotSent => TRY_AGAIN,
        RequestFailure::TimedOut | RequestFailure::Interrupted => DeliveryOutcome::TimedOut,
        RequestFailure::Answered {
            status,
            retry_after,
        } => answered(status, retry_after),
    }
}

/// What `error`, returned by a send, means for the destination it was for.
pub(super) fn outcome_of(error: &NotificationError) -> DeliveryOutcome {
    match error {
        // Sent once per attempt: the dispatcher decides about the next.
        NotificationError::Webhook(WebhookDeliveryError::Request { failure, .. })
        | NotificationError::CloudflareRequest { failure, .. } => request_failed(*failure),
        NotificationError::WebhookRejected {
            status,
            retry_after,
            ..
        }
        | NotificationError::CloudflareRejected {
            status,
            retry_after,
            ..
        } => answered(*status, *retry_after),
        // The host did not resolve or is not allowed; nothing was sent, and a
        // name that failed to resolve may resolve next time.
        NotificationError::Webhook(WebhookDeliveryError::InvalidUrl { .. }) => TRY_AGAIN,
        NotificationError::Webhook(
            WebhookDeliveryError::NotSlackWebhook { .. }
            | WebhookDeliveryError::NoResolvablePort { .. }
            | WebhookDeliveryError::ClientBuild { .. },
        ) => DeliveryOutcome::GaveUp,

        // Any of them ran out of time. One that may have the message is not sent
        // it again; one that does not is, unless it makes its own attempts.
        NotificationError::DeliveryTimeout(timeout)
        | NotificationError::Webhook(WebhookDeliveryError::TimedOut(timeout))
        | NotificationError::Telegram(TelegramError::TimedOut(timeout)) => {
            if timeout.may_have_been_delivered {
                DeliveryOutcome::TimedOut
            } else if [TELEGRAM_PROVIDER_TYPE, CLOUD_PROVIDER_TYPE]
                .contains(&timeout.provider_type.as_str())
            {
                DeliveryOutcome::GaveUp
            } else {
                TRY_AGAIN
            }
        }

        // Telegram made its own attempts. A request that may have arrived is
        // the one failure that is not known to be one.
        NotificationError::Telegram(TelegramError::Request {
            failure: RequestFailure::TimedOut | RequestFailure::Interrupted,
            ..
        }) => DeliveryOutcome::TimedOut,
        NotificationError::Telegram(
            TelegramError::Request {
                failure: RequestFailure::NotSent | RequestFailure::Answered { .. },
                ..
            }
            | TelegramError::InvalidConfig { .. }
            | TelegramError::ClientBuild { .. }
            | TelegramError::Rejected { .. }
            | TelegramError::InvalidResponse { .. },
        ) => DeliveryOutcome::GaveUp,
        // So did the Temps Cloud client, for a message sent outside
        // `cloud_retry`: whatever the failure, nobody here sends it again.
        NotificationError::Cloud(
            CloudNotificationError::Unavailable
            | CloudNotificationError::Delivery
            | CloudNotificationError::LinkReplaced
            | CloudNotificationError::Pseudonymization,
        ) => DeliveryOutcome::GaveUp,

        // The mail server took the message for nobody: it may be briefly
        // down, or over a limit that passes.
        NotificationError::EmailDelivery(EmailDeliveryError::AllRecipientsFailed {
            may_pass: true,
            ..
        })
        | NotificationError::SmtpSend { .. }
        | NotificationError::TransactionalUndelivered => TRY_AGAIN,
        // Or it refused every recipient for good, or none of them is an
        // address: the same message is refused the same way next time.
        NotificationError::EmailDelivery(EmailDeliveryError::AllRecipientsFailed {
            may_pass: false,
            ..
        }) => DeliveryOutcome::GaveUp,
        NotificationError::EmailDelivery(EmailDeliveryError::PartialDelivery { .. }) => {
            DeliveryOutcome::Partly
        }
        NotificationError::EmailDelivery(EmailDeliveryError::NoRecipients { .. })
        | NotificationError::CloudflareNoRecipients
        | NotificationError::NoTransactionalRecipient => DeliveryOutcome::NoRecipient,

        // The database did not answer before anything was sent.
        NotificationError::Database { .. }
        | NotificationError::ProviderDatabase { .. }
        | NotificationError::ProjectLookup { .. }
        | NotificationError::ScanLookup { .. }
        | NotificationError::DigestProjectQuery { .. }
        | NotificationError::DigestFunnelQuery { .. } => TRY_AGAIN,

        NotificationError::DigestSend { source }
        | NotificationError::VulnerabilitySend { source, .. } => outcome_of(source),

        // What is stored cannot be sent with until somebody changes it.
        NotificationError::ProviderNotFound { .. }
        | NotificationError::ProviderTypeMismatch { .. }
        | NotificationError::ProviderInUse { .. }
        | NotificationError::ProviderProjectsChanged { .. }
        | NotificationError::UnsupportedProviderType { .. }
        | NotificationError::ProjectNotFound { .. }
        | NotificationError::ScanNotFound { .. }
        | NotificationError::AdminRoleNotFound
        | NotificationError::ProviderResolution { .. }
        | NotificationError::Routing(_)
        | NotificationError::ConfigDecryption { .. }
        | NotificationError::ConfigParse { .. }
        | NotificationError::ConfigSerialization { .. }
        | NotificationError::ConfigEncryption { .. }
        | NotificationError::ConfigMerge(_)
        | NotificationError::InvalidProviderConfig(_)
        | NotificationError::MetadataSerialization { .. }
        | NotificationError::CloudflareFieldEmpty { .. }
        | NotificationError::CloudflareNoRecipientsConfigured
        | NotificationError::HttpClientBuild { .. }
        | NotificationError::InvalidSlackWebhook
        | NotificationError::InvalidWebhookMethod { .. }
        | NotificationError::EmailProviderNotInitialized
        // Of a provider change, never of a send.
        | NotificationError::Clearance(_)
        | NotificationError::InvalidSender { .. }
        | NotificationError::EmailBuild { .. }
        | NotificationError::SmtpTransport { .. }
        | NotificationError::InvalidRecipient { .. } => DeliveryOutcome::GaveUp,
    }
}

/// Whether `error`, returned by a send or by reading a destination's settings,
/// is a refusal that stays until somebody changes something: a credential that
/// is not accepted, an address nobody has, settings that cannot be used. For a
/// sender that tries all destinations again later, whichever makes attempts of
/// its own.
pub(super) fn refused_for_good(error: &NotificationError) -> bool {
    match error {
        // It was not refused: it was not reached, or did not answer in time.
        NotificationError::DeliveryTimeout(_)
        | NotificationError::Webhook(WebhookDeliveryError::TimedOut(_))
        | NotificationError::Telegram(
            TelegramError::TimedOut(_)
            | TelegramError::Request {
                failure: RequestFailure::NotSent,
                ..
            },
        )
        | NotificationError::Cloud(CloudNotificationError::Unavailable) => false,
        // Telegram's attempts are over, which says nothing of hours later.
        NotificationError::Telegram(
            TelegramError::Rejected { status, .. }
            | TelegramError::InvalidResponse { status, .. }
            | TelegramError::Request {
                failure: RequestFailure::Answered { status, .. },
                ..
            },
        ) => *status >= 400 && answered(*status, None) == DeliveryOutcome::GaveUp,
        // Not `NoRecipient`: the administrators it also writes to may only
        // have been unreadable this time.
        _ => outcome_of(error) == DeliveryOutcome::GaveUp,
    }
}

#[cfg(test)]
mod tests;
