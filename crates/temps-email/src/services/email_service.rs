// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Email service for sending and managing emails

use chrono::{SubsecRound, Utc};
use sea_orm::{
    sea_query::{Expr, LockType},
    ActiveModelTrait,
    ActiveValue::Set,
    ColumnTrait, Condition, DatabaseConnection, EntityTrait, FromQueryResult, IdenStatic, Iterable,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;
use temps_core::retry::RetryConfig;
use temps_entities::{email_domains, email_idempotency_keys, email_providers, emails};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::attachments::{validate_attachments, EmailAttachment};
use crate::errors::EmailError;
use crate::providers::{EmailProvider, SendEmailRequest as ProviderSendRequest};
use crate::services::{
    attachment_store, DomainService, ProviderService, SuppressionService, TrackingService,
};
use crate::threading::{normalize_in_reply_to, normalize_references};

mod failover;
pub(crate) use failover::recorded_attempts;
use failover::{Answered, Delivery, DeliveryRecord, Hold};
pub use failover::{DeliveryAttempt, DeliveryAttemptOutcome};

/// Trait for rewriting HTML to inject tracking (pixel + click links).
/// Implemented by `temps-email-tracking::HtmlTrackingRewriter`.
pub trait TrackingRewriter: Send + Sync {
    fn rewrite(&self, email_id: &Uuid, html: &str) -> Result<String, String>;
}

/// Service for sending and managing emails
#[derive(Clone)]
pub struct EmailService {
    db: Arc<DatabaseConnection>,
    provider_service: Arc<ProviderService>,
    domain_service: Arc<DomainService>,
    tracking_rewriter: Option<Arc<dyn TrackingRewriter>>,
    tracking_service: Arc<TrackingService>,
    suppression_service: Arc<SuppressionService>,
    large_sends: Arc<Semaphore>,
}

/// Emails with large content sent at the same time. Each holds its files in
/// memory up to four times over (as received, decoded, encoded for the
/// provider, and on its way out), so this bounds them all to about 160 MB.
const MAX_LARGE_SENDS: usize = 4;
/// An email up to this size does not count as one of them.
pub(crate) const SMALL_SEND_BYTES: u64 = 2 * 1024 * 1024;
/// How long an email with large content waits for one of those to finish.
const LARGE_SEND_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// Request to send an email
#[derive(Debug, Clone)]
pub struct SendEmailRequest {
    /// Sender email address (domain will be auto-extracted for lookup)
    pub from: String,
    pub from_name: Option<String>,
    pub to: Vec<String>,
    pub cc: Option<Vec<String>>,
    pub bcc: Option<Vec<String>>,
    pub reply_to: Option<String>,
    pub subject: String,
    pub html: Option<String>,
    pub text: Option<String>,
    pub headers: Option<std::collections::HashMap<String, String>>,
    /// Message id this email answers (`In-Reply-To`)
    pub in_reply_to: Option<String>,
    /// Message ids of the conversation this email continues, oldest first
    /// (`References`)
    pub references: Option<Vec<String>>,
    /// Attached files
    pub attachments: Vec<EmailAttachment>,
    pub tags: Option<Vec<String>>,
    /// Enable open tracking (tracking pixel injection)
    pub track_opens: bool,
    /// Enable click tracking (link rewriting)
    pub track_clicks: bool,
}

/// Response from sending an email
#[derive(Debug, Clone)]
pub struct SendEmailResponse {
    pub id: Uuid,
    pub status: String,
    pub provider_message_id: Option<String>,
}

/// Query options for listing emails
#[derive(Debug, Clone, Default)]
pub struct ListEmailsOptions {
    pub domain_id: Option<i32>,
    pub project_id: Option<i32>,
    pub status: Option<String>,
    pub from_address: Option<String>,
    pub page: Option<u64>,
    pub page_size: Option<u64>,
    /// Projects whose emails the caller may not see. Emails with no project
    /// stay listed.
    pub hidden_project_ids: Vec<i32>,
}

enum IdempotencyDecision {
    New,
    Return(SendEmailResponse),
    /// The email to resume, and the lease this attempt took on its claim.
    Resume {
        email: Box<emails::Model>,
        lease: chrono::DateTime<Utc>,
    },
}

enum DeliveryClaim {
    Acquired(chrono::DateTime<Utc>),
    Return(SendEmailResponse),
}

/// Result of a provider call as observed by Temps.
///
/// A timeout is deliberately distinct from a provider rejection. Once the
/// request has left this process, a timeout cannot prove the provider rejected
/// it; retrying that ambiguous result could deliver the same email twice.
enum ProviderDeliveryOutcome {
    Accepted(crate::providers::SendEmailResponse),
    Rejected(EmailError),
    Unknown(String),
}

#[derive(Debug, FromQueryResult)]
struct EmailStatusCount {
    status: String,
    count: i64,
}

fn classify_provider_result(
    result: Result<crate::providers::SendEmailResponse, EmailError>,
) -> ProviderDeliveryOutcome {
    match result {
        Ok(response) => ProviderDeliveryOutcome::Accepted(response),
        Err(EmailError::ProviderDeliveryUnknown(reason)) => {
            ProviderDeliveryOutcome::Unknown(reason)
        }
        // A deadline that fired after the payload left this process cannot
        // prove the provider refused it, so it is ambiguous in exactly the
        // same way and must never be retried either.
        Err(error @ EmailError::ProviderTimeout { .. }) => {
            ProviderDeliveryOutcome::Unknown(error.to_string())
        }
        Err(error) => ProviderDeliveryOutcome::Rejected(error),
    }
}

// Keep this shorter than the Cloud outbox retry horizon. A process crash after
// the claim commit must become recoverable before the caller exhausts its
// retries, while still preventing concurrent provider calls.
const DELIVERY_LEASE_SECONDS: i64 = 60;
const PROVIDER_SEND_TIMEOUT_SECONDS: u64 = 20;
/// Attempts at saving a provider result before reporting it as unrecorded.
const OUTCOME_WRITE_ATTEMPTS: u32 = 3;

/// Hard ceiling on the entire retry sequence: first attempt + 500 ms delay +
/// second attempt.  Worst case: 2 × 20 s + 0.5 s ≈ 40.5 s, well inside this
/// cap.  The fenced delivery path leases the claim for DELIVERY_LEASE_SECONDS
/// (60 s); 45 s stays safely below that so a timed-out retry cannot let
/// another worker steal the claim mid-send.
const RETRY_OUTER_TIMEOUT_SECS: u64 = 45;

/// `error` of a provider that may have accepted the email in an earlier call.
fn may_have_been_accepted(provider: &dyn EmailProvider, error: EmailError) -> EmailError {
    match error {
        EmailError::SendFailed {
            provider,
            retryable,
            message,
            ..
        } => EmailError::SendFailed {
            provider,
            retryable,
            may_have_accepted: true,
            message,
        },
        other => EmailError::SendFailed {
            provider: provider.provider_type().to_string(),
            retryable: false,
            may_have_accepted: true,
            message: other.to_string(),
        },
    }
}

/// Attempt `provider.send(request)` up to two times when the first attempt
/// yields a retryable rejection.
///
/// # Safety invariant
///
/// `ProviderDeliveryUnknown` is **never** retried.  Once a request has left
/// the process, a transport failure cannot prove the provider did not accept
/// it; retrying that outcome risks delivering the same email twice.
///
/// # Timeout budget
///
/// Each attempt is individually wrapped in `PROVIDER_SEND_TIMEOUT_SECONDS`
/// (20 s) for defense in depth.  The entire sequence — both attempts and the
/// 500 ms inter-attempt delay — is further bounded by `RETRY_OUTER_TIMEOUT_SECS`
/// (45 s).  If the outer deadline fires we return `Unknown` because we cannot
/// know whether an in-flight attempt was accepted.
///
/// Returns the final outcome and the number of provider calls actually made.
async fn send_with_retry(
    provider: &dyn crate::providers::EmailProvider,
    request: &crate::providers::SendEmailRequest,
) -> (ProviderDeliveryOutcome, u32) {
    let inner = async {
        // ── Attempt 1 ───────────────────────────────────────────────────────
        let attempt1 = tokio::time::timeout(
            std::time::Duration::from_secs(PROVIDER_SEND_TIMEOUT_SECONDS),
            provider.send(request),
        )
        .await;

        let first_result = match attempt1 {
            Ok(result) => result,
            Err(_elapsed) => {
                return (
                    ProviderDeliveryOutcome::Unknown(format!(
                        "Provider did not return within {PROVIDER_SEND_TIMEOUT_SECONDS}s (attempt 1)"
                    )),
                    1u32,
                );
            }
        };

        let first_left_open = match first_result {
            Ok(response) => return (ProviderDeliveryOutcome::Accepted(response), 1u32),
            Err(EmailError::ProviderDeliveryUnknown(reason)) => {
                // Ambiguous outcome — never retry.
                return (ProviderDeliveryOutcome::Unknown(reason), 1u32);
            }
            Err(error @ EmailError::ProviderTimeout { .. }) => {
                // The provider's own deadline fired: equally ambiguous.
                return (ProviderDeliveryOutcome::Unknown(error.to_string()), 1u32);
            }
            // Retryable throttle — on to attempt 2.
            Err(EmailError::SendFailed {
                retryable: true,
                may_have_accepted,
                ..
            }) => may_have_accepted,
            Err(err) => {
                // Non-retryable rejection.
                return (ProviderDeliveryOutcome::Rejected(err), 1u32);
            }
        };

        // ── 500 ms back-off ─────────────────────────────────────────────────
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        // ── Attempt 2 ───────────────────────────────────────────────────────
        let attempt2 = tokio::time::timeout(
            std::time::Duration::from_secs(PROVIDER_SEND_TIMEOUT_SECONDS),
            provider.send(request),
        )
        .await;

        let second_result = match attempt2 {
            Ok(result) => result,
            Err(_elapsed) => {
                return (
                    ProviderDeliveryOutcome::Unknown(format!(
                        "Provider did not return within {PROVIDER_SEND_TIMEOUT_SECONDS}s (attempt 2)"
                    )),
                    2u32,
                );
            }
        };

        let outcome = match classify_provider_result(second_result) {
            // Refusing the second call says nothing about the first.
            ProviderDeliveryOutcome::Rejected(error) if first_left_open => {
                ProviderDeliveryOutcome::Rejected(may_have_been_accepted(provider, error))
            }
            outcome => outcome,
        };
        (outcome, 2u32)
    };

    match tokio::time::timeout(
        std::time::Duration::from_secs(RETRY_OUTER_TIMEOUT_SECS),
        inner,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_elapsed) => (
            ProviderDeliveryOutcome::Unknown(format!(
                "Provider retry sequence did not complete within {RETRY_OUTER_TIMEOUT_SECS}s"
            )),
            // We know at least one attempt was started when the outer deadline
            // fired, but we cannot determine how many completed.
            1u32,
        ),
    }
}

/// Validate caller-supplied headers before any authorization or provider work.
///
/// SMTP headers such as `From`, `To`, and `Bcc` are security-sensitive: lettre
/// derives the delivery envelope from them, so allowing callers to replace
/// those values after sender and suppression checks would bypass both checks.
/// Only the Temps-owned `X-Temps-*` metadata namespace is accepted. Generic
/// `X-*` headers are not safe: SMTP gateways such as SendGrid and Mailgun use
/// provider-specific `X-*` headers to change routing and recipient behavior.
fn validate_custom_headers(
    headers: Option<&std::collections::HashMap<String, String>>,
) -> Result<(), EmailError> {
    let Some(headers) = headers else {
        return Ok(());
    };

    for (name, value) in headers {
        let valid_name = name.len() > "X-Temps-".len()
            && name
                .get(.."X-Temps-".len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("X-Temps-"))
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
        if !valid_name {
            return Err(EmailError::Validation(
                "A custom email header is not allowed; only X-Temps-* metadata headers are \
                 accepted (to answer an email, use in_reply_to and references)"
                    .to_string(),
            ));
        }
        if value.bytes().any(|byte| byte == b'\r' || byte == b'\n') {
            return Err(EmailError::Validation(
                "A custom email header contains a line break".to_string(),
            ));
        }
    }

    Ok(())
}

/// Strict bare email syntax check: rejects leading/trailing whitespace and
/// delegates to the shared validator behind `/api/emails/validate`.
fn is_valid_strict_email_address(address: &str) -> bool {
    !address.is_empty()
        && address == address.trim()
        && crate::services::validation::is_valid_email_syntax(address)
}

/// A recipient as the providers take it: a bare address, or a mailbox with a
/// display name (`Some One <someone@example.net>`), parsed the way the SMTP
/// provider parses it. The address inside must pass the same strict check as
/// a bare one, and the whole value must have no surrounding whitespace.
fn is_valid_recipient(value: &str) -> bool {
    if value.is_empty() || value != value.trim() {
        return false;
    }
    if !value.contains('<') {
        return is_valid_strict_email_address(value);
    }
    value
        .parse::<lettre::message::Mailbox>()
        .is_ok_and(|mailbox| is_valid_strict_email_address(mailbox.email.as_ref()))
}

/// Validate every recipient (`to`, `cc`, `bcc`) and optional `reply_to` address
/// before writing audit records, storing the email, or attempting delivery.
///
/// The error names the field and the 1-based position, never the address:
/// a resend validates addresses stored earlier, and its error must not hand
/// them back to whoever asked for the resend.
pub(crate) fn validate_email_recipients(
    to: &[String],
    cc: Option<&[String]>,
    bcc: Option<&[String]>,
    reply_to: Option<&str>,
) -> Result<(), EmailError> {
    if to.is_empty() {
        return Err(EmailError::Validation(
            "At least one recipient is required".to_string(),
        ));
    }

    for (field, addresses) in [("to", Some(to)), ("cc", cc), ("bcc", bcc)] {
        if let Some(addresses) = addresses {
            for (index, address) in addresses.iter().enumerate() {
                if !is_valid_recipient(address) {
                    return Err(EmailError::Validation(format!(
                        "Invalid {field} recipient address at position {}: use an address \
                         like name@example.com or Name <name@example.com>, without \
                         surrounding spaces",
                        index + 1
                    )));
                }
            }
        }
    }

    if let Some(reply_to) = reply_to {
        if !is_valid_recipient(reply_to) {
            return Err(EmailError::Validation(
                "Invalid reply_to address: use an address like name@example.com or \
                 Name <name@example.com>, without surrounding spaces"
                    .to_string(),
            ));
        }
    }

    Ok(())
}

#[cfg(test)]
mod recipient_validation_tests {
    use super::*;

    fn message(result: Result<(), EmailError>) -> String {
        match result {
            Err(EmailError::Validation(message)) => message,
            other => panic!("expected a validation error, got {other:?}"),
        }
    }

    #[test]
    fn display_name_mailboxes_are_accepted_in_every_field() {
        let named = vec!["Some One <someone@example.net>".to_string()];
        assert!(validate_email_recipients(
            &named,
            Some(&["\"Ops, Team\" <ops@example.net>".to_string()]),
            Some(&["<hidden@example.net>".to_string()]),
            Some("Support <support@example.net>"),
        )
        .is_ok());
        assert!(
            validate_email_recipients(&["plain@example.net".to_string()], None, None, None).is_ok()
        );
    }

    #[test]
    fn a_display_name_does_not_excuse_a_malformed_address() {
        for bad in [
            "Some One <not-an-email>",
            "Some One <a@b@example.net>",
            "Some One <someone@example.net",
            " Some One <someone@example.net>",
        ] {
            assert!(
                validate_email_recipients(&[bad.to_string()], None, None, None).is_err(),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn the_error_names_the_field_and_position_but_never_the_address() {
        let hidden = "private@example.net ";
        let text = message(validate_email_recipients(
            &["ok@example.net".to_string()],
            None,
            Some(&["fine@example.net".to_string(), hidden.to_string()]),
            None,
        ));
        assert!(
            text.contains("bcc recipient address at position 2"),
            "{text}"
        );
        assert!(!text.contains("private"), "{text}");

        let text = message(validate_email_recipients(
            &["ok@example.net".to_string()],
            None,
            None,
            Some("secret-reply"),
        ));
        assert!(text.contains("reply_to"), "{text}");
        assert!(!text.contains("secret-reply"), "{text}");
    }
}

impl EmailService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        provider_service: Arc<ProviderService>,
        domain_service: Arc<DomainService>,
        tracking_service: Arc<TrackingService>,
        suppression_service: Arc<SuppressionService>,
    ) -> Self {
        Self {
            db,
            provider_service,
            domain_service,
            tracking_rewriter: None,
            tracking_service,
            suppression_service,
            large_sends: Arc::new(Semaphore::new(MAX_LARGE_SENDS)),
        }
    }

    /// Wait for the right to hold one email with large content in memory.
    /// Take it before reading the content, and keep it until the email has
    /// been handed to the provider.
    pub(crate) async fn large_send_permit(&self) -> Result<OwnedSemaphorePermit, EmailError> {
        match tokio::time::timeout(LARGE_SEND_WAIT, self.large_sends.clone().acquire_owned()).await
        {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(_)) | Err(_) => Err(EmailError::LargeSendsBusy {
                limit: MAX_LARGE_SENDS,
            }),
        }
    }

    /// Set the tracking rewriter for injecting open/click tracking into emails
    pub fn with_tracking_rewriter(mut self, rewriter: Arc<dyn TrackingRewriter>) -> Self {
        self.tracking_rewriter = Some(rewriter);
        self
    }

    /// Send an email
    ///
    /// The flow is:
    /// 1. Extract domain from 'from' email address
    /// 2. Look up domain in database by domain name
    /// 3. Always store the email in the database for visualization
    /// 4. If domain is configured and verified, send via provider and mark as "sent"
    /// 5. If domain is not configured or not verified, mark as "captured" (Mailhog-like behavior)
    pub async fn send(&self, request: SendEmailRequest) -> Result<SendEmailResponse, EmailError> {
        self.send_with_context(request, None, None, History::Full)
            .await
    }

    /// Send an email whose stored copy keeps no recipient and no content.
    ///
    /// For mail that carries a recipient's personal capability links (a
    /// confirmation or unsubscribe link) to someone whose address is personal
    /// data: the message is delivered through the normal pipeline (domain,
    /// suppression list, provider), but the history row that `GET /emails`
    /// shows holds [`WITHHELD_RECIPIENT`] and [`WITHHELD_BODY`] instead, so
    /// neither the address nor a link outlives the send. Such an email is
    /// never tracked and can never be resent.
    pub async fn send_without_history(
        &self,
        request: SendEmailRequest,
    ) -> Result<SendEmailResponse, EmailError> {
        self.send_with_context(request, None, None, History::Withheld)
            .await
    }

    /// Send from a deployment token's project scope.
    ///
    /// The domain must have been explicitly authorized for the project, and a
    /// durable idempotency claim is committed before the provider is called.
    pub async fn send_for_project(
        &self,
        request: SendEmailRequest,
        project_id: i32,
        idempotency_key: String,
    ) -> Result<SendEmailResponse, EmailError> {
        self.send_with_context(
            request,
            Some((project_id, idempotency_key)),
            None,
            History::Full,
        )
        .await
    }

    /// Deliver a captured email again, in place.
    ///
    /// Reuses the stored email (same ID, so tracking, history and stats stay
    /// attached) and re-runs the normal pipeline, so the domain, project
    /// authorization, suppression and provider checks all apply again. Only
    /// `captured` emails qualify — never `delivery_unknown`, whose provider
    /// may already have accepted it, and never a capture caused by suppressed
    /// recipients.
    ///
    /// Project emails go through their idempotency claim and the fenced
    /// delivery path, so a console resend cannot race the application's own
    /// retry with the same Idempotency-Key. Other emails are claimed with an
    /// atomic `captured -> queued` transition, so concurrent resends deliver
    /// at most once (see `resend_without_project`).
    pub async fn resend(&self, email_id: Uuid) -> Result<SendEmailResponse, EmailError> {
        // A place for large content is taken before that content is read, and
        // held until the delivery ends, as for a first send. An email that
        // cannot be resent is refused without waiting for one.
        let outline = self.outline(email_id).await?;
        ensure_resendable(&outline.email, Utc::now())?;
        let permit = if outline.is_large() {
            Some(self.large_send_permit().await?)
        } else {
            None
        };
        let email = self.get(email_id).await?;
        // Again: it may have been resent during the wait.
        ensure_resendable(&email, Utc::now())?;
        let mut request = stored_email_request(&email)?;
        request.attachments = attachment_store::load(&self.db, &email).await?;
        // An email recorded before custom headers were restricted can carry
        // one the send pipeline now rejects; every resend of it would fail
        // the same way, so refuse it before claiming the email.
        validate_custom_headers(request.headers.as_ref()).map_err(|error| {
            EmailError::NotResendable {
                email_id,
                status: email.status.clone(),
                reason: format!("its stored headers can no longer be sent: {error}"),
            }
        })?;

        // A capture taken before the sender domain existed in Temps has no
        // domain; attach it now so the delivery counts towards that domain.
        if email.domain_id.is_none() {
            if let Some((_, from_domain)) = email.from_address.rsplit_once('@') {
                if let Some(domain) = self.domain_service.find_by_domain_name(from_domain).await? {
                    emails::Entity::update_many()
                        .col_expr(emails::Column::DomainId, Expr::value(domain.id))
                        .filter(emails::Column::Id.eq(email_id))
                        .filter(emails::Column::DomainId.is_null())
                        .exec(self.db.as_ref())
                        .await?;
                }
            }
        }

        let Some(project_id) = email.project_id else {
            return self.resend_without_project(email, request, permit).await;
        };

        let claim = email_idempotency_keys::Entity::find()
            .filter(email_idempotency_keys::Column::EmailId.eq(email_id))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| EmailError::NotResendable {
                email_id,
                status: email.status.clone(),
                reason: format!("project {project_id} has no delivery claim for it"),
            })?;
        if claim.lease_expires_at > Utc::now() {
            return Err(EmailError::NotResendable {
                email_id,
                status: email.status.clone(),
                reason: "its last delivery attempt is less than a minute old; try again shortly"
                    .to_string(),
            });
        }
        info!(email_id = %email_id, project_id, "Resending captured project email");
        self.send_with_context(
            request,
            Some((project_id, claim.idempotency_key)),
            None,
            History::Full,
        )
        .await
    }

    /// Claim and deliver an email that has no project, so no idempotency
    /// claim to fence it.
    ///
    /// The claim is an atomic `captured -> queued` transition that stamps
    /// `sent_at`, and that pair is the attempt's fencing token (see
    /// `ResendClaim`): every later write of the attempt is conditional on it.
    /// Right before the provider is called the claim moves to `sending` under
    /// a fresh token (`begin_resend_delivery`).
    ///
    /// A claim left `queued` by a crash, restart or stall can be taken over
    /// once it is older than the delivery lease (see `ensure_resendable`).
    /// That is safe because a `queued` claim has never reached the provider,
    /// and an attempt that lost its claim can neither call the provider nor
    /// overwrite what the newer attempt recorded. A claim left `sending` is
    /// never taken over: the provider may already have accepted the email.
    ///
    /// Delivery runs on a detached task, so a client that disconnects
    /// mid-request does not cancel it halfway through, and an attempt that
    /// fails before the provider was contacted, or whose rejection by the
    /// provider could not be saved, puts the email back to `captured`
    /// instead of leaving it stuck (see `release_failed_resend`).
    async fn resend_without_project(
        &self,
        email: emails::Model,
        request: SendEmailRequest,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Result<SendEmailResponse, EmailError> {
        let email_id = email.id;
        let now = Utc::now();
        let claim = ResendClaim {
            status: "queued",
            token: fence_token(now),
        };
        let claimed = emails::Entity::update_many()
            .col_expr(emails::Column::Status, Expr::value(claim.status))
            .col_expr(
                emails::Column::ErrorMessage,
                Expr::value(Option::<String>::None),
            )
            .col_expr(emails::Column::SentAt, Expr::value(claim.token))
            .filter(emails::Column::Id.eq(email_id))
            .filter(emails::Column::ProjectId.is_null())
            .filter(
                Condition::any()
                    .add(
                        Condition::all()
                            .add(emails::Column::Status.eq("captured"))
                            .add(
                                Condition::any()
                                    .add(emails::Column::ErrorMessage.is_null())
                                    .add(
                                        emails::Column::ErrorMessage
                                            .not_like(format!("{SUPPRESSED_RECIPIENTS_ERROR}%")),
                                    ),
                            ),
                    )
                    .add(
                        Condition::all()
                            .add(emails::Column::Status.eq("queued"))
                            .add(emails::Column::SentAt.lt(stale_resend_cutoff(now))),
                    ),
            )
            .exec(self.db.as_ref())
            .await?
            .rows_affected
            == 1;
        if !claimed {
            return Err(self.resend_claim_lost(email_id).await);
        }
        info!(email_id = %email_id, "Resending captured email");

        let service = self.clone();
        let original_error = email.error_message;
        let delivery = tokio::spawn(async move {
            let _permit = permit;
            let attempt = ResendAttempt::new(claim);
            let result = match service.get(email_id).await {
                Ok(queued) => {
                    service
                        .send_with_context(request, None, Some((queued, &attempt)), History::Full)
                        .await
                }
                Err(error) => Err(error),
            };
            if let Err(error) = &result {
                service
                    .release_failed_resend(email_id, &attempt, original_error, error)
                    .await;
            }
            result
        });
        delivery
            .await
            .map_err(|join_error| EmailError::ResendInterrupted {
                email_id,
                reason: join_error.to_string(),
            })?
    }

    /// Return a resend that failed without recording an outcome to
    /// `captured`, so it can be resent again. There are two such failures:
    ///
    /// - It never reached the provider. The email goes back under the reason
    ///   it was captured with, and only the attempt's own `queued` claim is
    ///   touched.
    /// - The provider definitively rejected it, and saving that failed. The
    ///   email goes back under the rejection, through the `sending` claim the
    ///   attempt took before calling the provider.
    ///
    /// A recorded outcome and a claim another resend took over are never
    /// overwritten. Neither is a resend the provider accepted, or may have:
    /// that is not an undelivered capture, and making it resendable would
    /// invite a second delivery.
    async fn release_failed_resend(
        &self,
        email_id: Uuid,
        attempt: &ResendAttempt,
        original_error: Option<String>,
        error: &EmailError,
    ) {
        let (claim, error_message) = match error {
            EmailError::DeliveryOutcomeNotRecorded { .. } => {
                error!(
                    email_id = %email_id,
                    error = %error,
                    "Resend reached the provider but its result was not recorded; keeping the \
                     claim instead of returning the email to captured"
                );
                return;
            }
            EmailError::DeliveryRejectionNotRecorded { rejection, .. } => {
                (attempt.current(), format!("Send failed: {rejection}"))
            }
            _ => (
                attempt.queued,
                original_error.unwrap_or_else(|| format!("Resend failed: {error}")),
            ),
        };
        warn!(email_id = %email_id, error = %error, "Resend failed; returning email to captured");
        let release = RetryConfig::new(OUTCOME_WRITE_ATTEMPTS)
            .with_base_delay(std::time::Duration::from_millis(200))
            .with_max_delay(std::time::Duration::from_secs(1))
            .retry(|| {
                emails::Entity::update_many()
                    .col_expr(emails::Column::Status, Expr::value("captured"))
                    .col_expr(
                        emails::Column::ErrorMessage,
                        Expr::value(error_message.clone()),
                    )
                    .filter(emails::Column::Id.eq(email_id))
                    .filter(emails::Column::Status.eq(claim.status))
                    .filter(emails::Column::SentAt.eq(claim.token))
                    .exec(self.db.as_ref())
            })
            .await;
        if let Err(release_error) = release {
            error!(
                email_id = %email_id,
                claim_status = claim.status,
                error = %release_error,
                "Failed to return email to captured after a failed resend"
            );
        }
    }

    /// Move a resend's claim to `sending` under a fresh token, immediately
    /// before a provider is called, and record the `attempts` made at the email
    /// with it, this one included. An attempt whose claim lapsed and was
    /// taken over fails here, so it never reaches the provider, and the fresh
    /// token dates the provider call rather than the work that preceded it.
    async fn begin_resend_delivery(
        &self,
        email_id: Uuid,
        claim: ResendClaim,
        attempts: serde_json::Value,
    ) -> Result<ResendClaim, EmailError> {
        let sending = ResendClaim {
            status: "sending",
            token: fence_token(Utc::now()),
        };
        let owned = emails::Entity::update_many()
            .col_expr(emails::Column::Status, Expr::value(sending.status))
            .col_expr(emails::Column::SentAt, Expr::value(sending.token))
            .col_expr(emails::Column::DeliveryAttempts, Expr::value(attempts))
            .filter(emails::Column::Id.eq(email_id))
            .filter(emails::Column::Status.eq(claim.status))
            .filter(emails::Column::SentAt.eq(claim.token))
            .exec(self.db.as_ref())
            .await?
            .rows_affected
            == 1;
        if !owned {
            return Err(self.resend_claim_lost(email_id).await);
        }
        Ok(sending)
    }

    /// The refusal for a resend that does not, or no longer, own the email.
    async fn resend_claim_lost(&self, email_id: Uuid) -> EmailError {
        match self.get(email_id).await {
            Ok(current) => EmailError::NotResendable {
                email_id,
                status: current.status,
                reason: "another delivery of this email started first".to_string(),
            },
            Err(error) => error,
        }
    }

    /// Write a state change of an email being delivered. A resend only
    /// writes while it still owns its claim; `Ok(false)` means it does not,
    /// and nothing was written.
    async fn try_save_delivery_state(
        &self,
        active_model: emails::ActiveModel,
        resend_claim: Option<ResendClaim>,
    ) -> Result<bool, sea_orm::DbErr> {
        let Some(claim) = resend_claim else {
            active_model.update(self.db.as_ref()).await?;
            return Ok(true);
        };
        match emails::Entity::update(active_model)
            .filter(emails::Column::Status.eq(claim.status))
            .filter(emails::Column::SentAt.eq(claim.token))
            .exec(self.db.as_ref())
            .await
        {
            Ok(_) => Ok(true),
            Err(sea_orm::DbErr::RecordNotUpdated) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Record why an email was captured instead of handed to the provider.
    async fn save_capture(
        &self,
        email_id: Uuid,
        active_model: emails::ActiveModel,
        resend_claim: Option<ResendClaim>,
    ) -> Result<(), EmailError> {
        if self
            .try_save_delivery_state(active_model, resend_claim)
            .await?
        {
            Ok(())
        } else {
            Err(self.resend_claim_lost(email_id).await)
        }
    }

    /// Capture an email instead of handing it to the provider, and answer
    /// with the state the email is left in. `active_model` carries the
    /// capture: its status, and the reason where there is one.
    ///
    /// A project email is captured only while this attempt still holds
    /// `project_lease` (see `capture_project_email`); any other email follows
    /// its resend claim, if it has one.
    async fn capture(
        &self,
        email_id: Uuid,
        active_model: emails::ActiveModel,
        resend_claim: Option<ResendClaim>,
        project_lease: Option<chrono::DateTime<Utc>>,
    ) -> Result<SendEmailResponse, EmailError> {
        if let Some(lease) = project_lease {
            return self
                .capture_project_email(email_id, lease, active_model)
                .await;
        }
        self.save_capture(email_id, active_model, resend_claim)
            .await?;
        Ok(SendEmailResponse {
            id: email_id,
            status: "captured".to_string(),
            provider_message_id: None,
        })
    }

    /// Capture a project email only while this attempt still holds the lease
    /// it took on the email's idempotency claim, and the email is still
    /// waiting for a delivery.
    ///
    /// A retry with the same Idempotency-Key takes the email over once the
    /// lease lapses, and renews it. An attempt that stalled past its lease
    /// would otherwise write `captured` over the retry's `sent`, and a
    /// captured email can be delivered again. Such an attempt writes nothing
    /// and answers with what the row says now, as a fenced-out delivery does.
    async fn capture_project_email(
        &self,
        email_id: Uuid,
        lease: chrono::DateTime<Utc>,
        active_model: emails::ActiveModel,
    ) -> Result<SendEmailResponse, EmailError> {
        let transaction = self.db.begin().await?;
        let claim = email_idempotency_keys::Entity::find()
            .filter(email_idempotency_keys::Column::EmailId.eq(email_id))
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| {
                EmailError::EmailNotFound(format!("delivery claim for project email {email_id}"))
            })?;
        let current = emails::Entity::find_by_id(email_id)
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| EmailError::EmailNotFound(email_id.to_string()))?;

        if claim.lease_expires_at != lease || !email_delivery_is_retryable(&current) {
            transaction.commit().await?;
            warn!(
                email_id = %email_id,
                status = %current.status,
                "Capture discarded; a newer delivery attempt owns the email"
            );
            return Ok(SendEmailResponse {
                id: current.id,
                status: current.status,
                provider_message_id: current.provider_message_id,
            });
        }

        active_model.update(&transaction).await?;
        transaction.commit().await?;
        Ok(SendEmailResponse {
            id: email_id,
            status: "captured".to_string(),
            provider_message_id: None,
        })
    }

    /// Send an email, record it, and settle what is kept of its files.
    ///
    /// `resend_of` resumes an existing, already-claimed email (see `resend`)
    /// instead of recording a new one; it is only used without a project
    /// context, since project emails resume through their idempotency claim.
    async fn send_with_context(
        &self,
        request: SendEmailRequest,
        project_context: Option<(i32, String)>,
        resend_of: Option<(emails::Model, &ResendAttempt)>,
        history: History,
    ) -> Result<SendEmailResponse, EmailError> {
        let attachments = match history {
            History::Full => request.attachments.clone(),
            History::Withheld => Vec::new(),
        };
        let result = self
            .record_and_deliver(request, project_context, resend_of, history)
            .await;
        if !attachments.is_empty() {
            if let Some((email_id, status)) = outcome_for_files(&result) {
                self.settle_attachments(email_id, status, &attachments)
                    .await;
            }
        }
        result
    }

    /// Keep the files of an email that can be resent, and drop those of one
    /// that was delivered. The email has been dealt with by now, so a failure
    /// here only costs a later resend its files and is not an error of the
    /// send; content left behind goes with the hourly sweep.
    async fn settle_attachments(
        &self,
        email_id: Uuid,
        status: &str,
        attachments: &[EmailAttachment],
    ) {
        let settled = match status {
            "sent" | "delivery_unknown" => attachment_store::discard(self.db.as_ref(), email_id)
                .await
                .map_err(EmailError::from),
            "captured" => self.keep_attachments(email_id, attachments).await,
            _ => Ok(()),
        };
        if let Err(error) = settled {
            warn!(
                email_id = %email_id,
                status,
                %error,
                "Failed to update the kept files of an email"
            );
        }
    }

    async fn keep_attachments(
        &self,
        email_id: Uuid,
        attachments: &[EmailAttachment],
    ) -> Result<(), EmailError> {
        let transaction = self.db.begin().await?;
        // Locked, so a resend cannot deliver the email and drop its files
        // while they are being written here.
        let email = emails::Entity::find_by_id(email_id)
            .lock(LockType::NoKeyUpdate)
            .one(&transaction)
            .await?
            .ok_or_else(|| EmailError::EmailNotFound(email_id.to_string()))?;
        if email.status != "captured" {
            // Another attempt has it by now, and settles the files itself.
            return Ok(());
        }
        // Not every captured email can be resent (see `ensure_resendable`).
        // One that no longer can has no use for files kept earlier, and one
        // past the retention does not get it extended by a resend.
        let now = Utc::now();
        let kept = if ensure_resendable(&email, now).is_ok()
            && !attachment_store::expired(email.created_at, now)
        {
            attachment_store::keep(&transaction, email_id, email.created_at, attachments).await?
        } else {
            attachment_store::discard(&transaction, email_id).await?;
            true
        };
        transaction.commit().await?;
        if !kept {
            warn!(
                email_id = %email_id,
                "The files of a captured email were not kept: the files of earlier captured \
                 emails already use all the space set aside for them"
            );
        }
        Ok(())
    }

    /// The pipeline behind every send, up to the recorded outcome.
    async fn record_and_deliver(
        &self,
        mut request: SendEmailRequest,
        project_context: Option<(i32, String)>,
        resend_of: Option<(emails::Model, &ResendAttempt)>,
        history: History,
    ) -> Result<SendEmailResponse, EmailError> {
        let (resend_of, resend_attempt) = match resend_of {
            Some((email, attempt)) => (Some(email), Some(attempt)),
            None => (None, None),
        };
        let resend_claim = resend_attempt.map(|attempt| attempt.queued);
        debug!("Sending email from {} to {:?}", request.from, request.to);

        validate_custom_headers(request.headers.as_ref())?;
        request.in_reply_to = normalize_in_reply_to(request.in_reply_to.as_deref())?;
        request.references = normalize_references(request.references.as_deref())?;
        validate_attachments(&request.attachments)?;
        validate_email_recipients(
            &request.to,
            request.cc.as_deref(),
            request.bcc.as_deref(),
            request.reply_to.as_deref(),
        )?;

        // Extract domain from 'from' address
        let from_domain = if is_valid_strict_email_address(&request.from) {
            request.from.rsplit_once('@').map(|(_, domain)| domain)
        } else {
            None
        }
        .ok_or_else(|| EmailError::Validation("Invalid from address".to_string()))?;

        // Look up domain by extracted domain name
        let domain = self.domain_service.find_by_domain_name(from_domain).await?;

        // A project may send only from a sender domain granted to it. With
        // no email provider configured at all nothing can be delivered, so
        // the email is captured instead of refused, as an unscoped send is:
        // the application works before email is set up and its messages are
        // readable in the email history. The capture is stored with no
        // domain, and a resend runs this check again, so it can never be
        // delivered from a domain the project has not been granted.
        let mut capture_note = None;
        let domain = if let Some((project_id, _)) = project_context.as_ref() {
            let authorized = match domain.as_ref() {
                Some(domain) => {
                    self.domain_service
                        .is_authorized_for_project(domain.id, *project_id)
                        .await?
                }
                None => false,
            };
            if authorized {
                domain
            } else if self.provider_service.list().await?.is_empty() {
                info!(
                    project_id,
                    sender_domain = %from_domain,
                    "No email provider is configured; capturing the project's email instead of refusing it"
                );
                capture_note = Some(NO_PROVIDER_CAPTURE_NOTE);
                None
            } else {
                return Err(EmailError::DomainNotAuthorized {
                    domain: domain
                        .map(|domain| domain.domain)
                        .unwrap_or_else(|| from_domain.to_string()),
                    project_id: *project_id,
                });
            }
        } else {
            domain
        };

        let payload_hash = project_context
            .as_ref()
            .map(|_| email_payload_hash(&request));
        // The lease this attempt holds on a project email's idempotency
        // claim. It fences the capture writes below: a retry that takes the
        // email over renews the lease, and an attempt that stalled past it
        // must not write over what the retry recorded.
        let mut project_lease = None;
        let resume_email = if let Some(email) = resend_of {
            Some(email)
        } else if let (Some((project_id, idempotency_key)), Some(payload_hash)) =
            (project_context.as_ref(), payload_hash.as_ref())
        {
            match self
                .idempotency_decision(*project_id, idempotency_key, payload_hash)
                .await?
            {
                IdempotencyDecision::Return(existing) => return Ok(existing),
                IdempotencyDecision::Resume { email, lease } => {
                    project_lease = Some(lease);
                    Some(*email)
                }
                IdempotencyDecision::New => None,
            }
        } else {
            None
        };

        // A stale lease resumes with the original stable ID. At-least-once
        // delivery is deliberate: a crash after the provider accepted the
        // email but before status persistence can produce one duplicate, but
        // it cannot silently lose an operational alert forever.
        let email_id = resume_email
            .as_ref()
            .map(|email| email.id)
            .unwrap_or_else(Uuid::new_v4);

        // Apply tracking transformations if enabled. A withheld email is
        // never tracked: its links would be stored for the click redirects.
        let withheld = history == History::Withheld;
        let track_opens = request.track_opens && !withheld;
        let track_clicks = request.track_clicks && !withheld;
        let mut tracked_html = request.html.clone();
        let mut extracted_links = Vec::new();

        if let Some(html) = &request.html {
            if track_opens || track_clicks {
                let transform_result = self
                    .tracking_service
                    .transform_html(email_id, html, track_opens, track_clicks)
                    .await;
                tracked_html = Some(transform_result.html);
                extracted_links = transform_result.links;
            }
        }

        // Create email record - always store for visualization; a withheld
        // email stores a placeholder instead of its recipients and content.
        let stored = StoredCopy::of(&request, tracked_html.clone(), history);
        let email = emails::ActiveModel {
            id: Set(email_id),
            domain_id: Set(domain.as_ref().map(|d| d.id)),
            project_id: Set(project_context.as_ref().map(|(project_id, _)| *project_id)),
            from_address: Set(request.from.clone()),
            from_name: Set(request.from_name.clone()),
            to_addresses: Set(serde_json::to_value(&stored.to)?),
            cc_addresses: Set(stored.cc.as_ref().map(serde_json::to_value).transpose()?),
            bcc_addresses: Set(stored.bcc.as_ref().map(serde_json::to_value).transpose()?),
            reply_to: Set(request.reply_to.clone()),
            subject: Set(request.subject.clone()),
            html_body: Set(stored.html),
            tracked_html_body: Set(stored.tracked_html),
            text_body: Set(stored.text),
            headers: Set(stored
                .headers
                .as_ref()
                .map(serde_json::to_value)
                .transpose()?),
            in_reply_to: Set(stored.in_reply_to),
            reference_ids: Set(stored
                .references
                .as_ref()
                .map(serde_json::to_value)
                .transpose()?),
            attachments: Set(attachment_store::describe(&stored.attachments)?),
            tags: Set(stored.tags.as_ref().map(serde_json::to_value).transpose()?),
            status: Set("queued".to_string()),
            track_opens: Set(track_opens),
            track_clicks: Set(track_clicks),
            open_count: Set(0),
            click_count: Set(0),
            ..Default::default()
        };

        let email_model = if let Some(email) = resume_email {
            email
        } else if let (Some((project_id, idempotency_key)), Some(payload_hash)) =
            (project_context.as_ref(), payload_hash.as_ref())
        {
            let transaction = self.db.begin().await?;
            let email_model = email.insert(&transaction).await?;
            let lease = fence_token(Utc::now() + chrono::Duration::seconds(DELIVERY_LEASE_SECONDS));
            let claim = email_idempotency_keys::ActiveModel {
                project_id: Set(*project_id),
                idempotency_key: Set(idempotency_key.clone()),
                payload_hash: Set(payload_hash.clone()),
                email_id: Set(email_id),
                lease_expires_at: Set(lease),
                ..Default::default()
            };

            if let Err(insert_error) = claim.insert(&transaction).await {
                transaction.rollback().await?;
                match self
                    .idempotency_decision(*project_id, idempotency_key, payload_hash)
                    .await?
                {
                    IdempotencyDecision::Return(existing) => return Ok(existing),
                    IdempotencyDecision::Resume { email, lease } => {
                        project_lease = Some(lease);
                        *email
                    }
                    IdempotencyDecision::New => return Err(insert_error.into()),
                }
            } else {
                transaction.commit().await?;
                project_lease = Some(lease);
                email_model
            }
        } else {
            email.insert(self.db.as_ref()).await?
        };

        // A capture taken before the sender domain existed, or before the
        // project was granted it, has no domain. A retry that resolves one
        // attaches it, so the delivery counts towards that domain; `domain`
        // is only set here for a project that is authorized to use it.
        let email_model = match (email_model.domain_id, domain.as_ref()) {
            (None, Some(domain)) => {
                emails::Entity::update_many()
                    .col_expr(emails::Column::DomainId, Expr::value(domain.id))
                    .filter(emails::Column::Id.eq(email_id))
                    .filter(emails::Column::DomainId.is_null())
                    .exec(self.db.as_ref())
                    .await?;
                emails::Model {
                    domain_id: Some(domain.id),
                    ..email_model
                }
            }
            _ => email_model,
        };

        // Store extracted links for click tracking
        if !extracted_links.is_empty() {
            if let Err(e) = self
                .tracking_service
                .store_links(email_id, &extracted_links)
                .await
            {
                warn!(
                    "Failed to store tracking links for email {}: {}",
                    email_id, e
                );
            }
        }

        // Refuse to send to previously hard-bounced/complained addresses —
        // repeatedly emailing one is exactly what gets a sending domain's
        // reputation downgraded by receiving mail providers. Checked after
        // the row is inserted (still visible for debugging) but before any
        // domain/provider work, since it's independent of both.
        //
        // Checks to/cc/bcc together (a suppressed address left in cc/bcc
        // would otherwise still receive mail), and drops only the
        // suppressed addresses rather than capturing the whole send — a
        // suppressed address mixed into `to` alongside legitimate
        // recipients used to silently deny delivery to everyone on the
        // email, not just the bad address.
        let mut all_recipients: Vec<String> = request.to.clone();
        all_recipients.extend(request.cc.iter().flatten().cloned());
        all_recipients.extend(request.bcc.iter().flatten().cloned());

        let suppressed = match domain.as_ref() {
            Some(domain) => {
                self.suppression_service
                    .suppressed_among(domain.id, &all_recipients)
                    .await?
            }
            None => Vec::new(),
        };

        if !suppressed.is_empty() {
            // Addresses go to `debug!` only — `info!` (and any field
            // persisted where a caller with send+read access could read it
            // back, like `error_message` below) must not let one recipient
            // enumerate another recipient's bounce/complaint history.
            info!(
                "Dropping {} suppressed recipient(s) from email {}",
                suppressed.len(),
                email_id
            );
            debug!(
                "Suppressed recipient(s) dropped from email {}: {:?}",
                email_id, suppressed
            );
        }
        let (to, cc, bcc) =
            filter_suppressed_recipients(request.to, request.cc, request.bcc, &suppressed);

        // Nothing left to send to (either every `to` address was
        // suppressed, or `to` was already empty) — capture instead of
        // sending an email with no primary recipient.
        if to.is_empty() {
            info!(
                "Refusing to send email {} — {} recipient(s) suppressed",
                email_id,
                suppressed.len()
            );
            debug!(
                "Email {} refused — suppressed recipient(s): {:?}",
                email_id, suppressed
            );

            let mut active_model: emails::ActiveModel = email_model.into();
            active_model.status = Set("captured".to_string());
            active_model.error_message = Set(Some(format!(
                "{SUPPRESSED_RECIPIENTS_ERROR} (previous hard bounce or complaint)"
            )));
            active_model.sent_at = Set(Some(Utc::now()));

            return self
                .capture(email_id, active_model, resend_claim, project_lease)
                .await;
        }

        // If no domain configured, capture email without sending (Mailhog-like behavior)
        let domain = match domain {
            Some(d) => d,
            None => {
                info!(
                    "No domain configured for '{}', capturing email without sending (Mailhog mode)",
                    from_domain
                );

                let mut active_model: emails::ActiveModel = email_model.into();
                active_model.status = Set("captured".to_string());
                active_model.error_message = Set(capture_note.map(str::to_string));
                active_model.sent_at = Set(Some(Utc::now()));

                let response = self
                    .capture(email_id, active_model, resend_claim, project_lease)
                    .await?;

                info!(
                    "Email captured (no domain configured), id: {}, from: {}, to: {:?}",
                    email_id, request.from, to
                );

                return Ok(response);
            }
        };

        // Use tracked HTML (with open/click tracking injected) if available

        let provider_request = ProviderSendRequest {
            from: request.from,
            from_name: request.from_name,
            to,
            cc,
            bcc,
            reply_to: request.reply_to,
            subject: request.subject,
            html: tracked_html,
            text: request.text,
            headers: request.headers,
            in_reply_to: request.in_reply_to,
            references: request.references,
            attachments: request.attachments,
        };

        let mut hold = match (resend_attempt, &project_context) {
            (_, Some(_)) => Hold::Project(None),
            (Some(attempt), None) => Hold::Resend(attempt),
            (None, None) => Hold::Nobody,
        };
        let Answered { outcome, record } = match self
            .deliver(&email_model, &domain, &provider_request, &mut hold)
            .await?
        {
            Delivery::Answered(answered) => answered,
            Delivery::TakenOver(state) => return Ok(state),
            Delivery::NotAsked { reason, attempts } => {
                info!(
                    email_id = %email_id,
                    domain = %domain.domain,
                    reason = reason.as_deref().unwrap_or("no provider"),
                    "No provider can send for the domain, capturing email without sending"
                );
                let mut active_model: emails::ActiveModel = email_model.into();
                active_model.status = Set("captured".to_string());
                active_model.sent_at = Set(Some(Utc::now()));
                if let Some(reason) = reason {
                    active_model.error_message = Set(Some(reason));
                }
                if let Some(attempts) = attempts {
                    active_model.delivery_attempts = Set(Some(attempts));
                }
                return self
                    .capture(email_id, active_model, resend_claim, project_lease)
                    .await;
            }
        };
        match hold {
            Hold::Project(Some(token)) => {
                self.finalize_project_email_delivery(email_id, token, outcome, record)
                    .await
            }
            // It is claimed before any provider is asked.
            Hold::Project(None) => Err(EmailError::DeliveryOutcomeNotRecorded {
                email_id,
                outcome: "unknown".to_string(),
                reason: "the delivery had no claim on the email".to_string(),
            }),
            Hold::Resend(attempt) => {
                self.finalize_unfenced_delivery(
                    email_model,
                    outcome,
                    record,
                    Some(attempt.current()),
                )
                .await
            }
            Hold::Nobody => {
                self.finalize_unfenced_delivery(email_model, outcome, record, None)
                    .await
            }
        }
    }

    async fn finalize_unfenced_delivery(
        &self,
        email_model: emails::Model,
        outcome: ProviderDeliveryOutcome,
        record: DeliveryRecord,
        resend_claim: Option<ResendClaim>,
    ) -> Result<SendEmailResponse, EmailError> {
        let email_id = email_model.id;
        let recorded = match outcome {
            ProviderDeliveryOutcome::Accepted(response) => {
                // Update email with success status
                let mut active_model: emails::ActiveModel = email_model.clone().into();
                active_model.status = Set("sent".to_string());
                // A resent email may carry the error of its earlier capture.
                active_model.error_message = Set(None);
                active_model.provider_message_id = Set(Some(response.message_id.clone()));
                active_model.sent_at = Set(Some(Utc::now()));
                record.apply(&mut active_model);

                let saved = self
                    .record_delivery_outcome(active_model, resend_claim)
                    .await
                    .map_err(|db_error| {
                        error!(
                            email_id = %email_id,
                            provider_message_id = %response.message_id,
                            error = %db_error,
                            "Provider accepted the email but the result could not be recorded"
                        );
                        EmailError::DeliveryOutcomeNotRecorded {
                            email_id,
                            outcome: "sent".to_string(),
                            reason: db_error.to_string(),
                        }
                    })?;

                if saved {
                    info!(
                        "Email sent successfully, id: {}, provider_message_id: {}",
                        email_id, response.message_id
                    );
                }

                saved.then(|| SendEmailResponse {
                    id: email_id,
                    status: "sent".to_string(),
                    provider_message_id: Some(response.message_id),
                })
            }
            ProviderDeliveryOutcome::Rejected(e) => {
                // Provider send failed - capture email instead of failing
                info!(
                    "Failed to send email via provider, capturing instead: {}",
                    e
                );

                let mut active_model: emails::ActiveModel = email_model.into();
                active_model.status = Set("captured".to_string());
                active_model.error_message = Set(Some(format!("Send failed: {}", e)));
                active_model.sent_at = Set(Some(Utc::now()));
                record.apply(&mut active_model);

                let saved = self
                    .record_delivery_outcome(active_model, resend_claim)
                    .await
                    .map_err(|db_error| EmailError::DeliveryRejectionNotRecorded {
                        email_id,
                        rejection: e.to_string(),
                        reason: db_error.to_string(),
                    })?;

                saved.then(|| SendEmailResponse {
                    id: email_id,
                    status: "captured".to_string(),
                    provider_message_id: None,
                })
            }
            ProviderDeliveryOutcome::Unknown(reason) => {
                warn!(
                    email_id = %email_id,
                    reason = %reason,
                    "Provider delivery result is unknown; refusing automatic or implied retry"
                );

                let mut active_model: emails::ActiveModel = email_model.into();
                active_model.status = Set("delivery_unknown".to_string());
                active_model.error_message = Set(Some(reason));
                active_model.sent_at = Set(Some(Utc::now()));
                record.apply(&mut active_model);
                let saved = self
                    .record_delivery_outcome(active_model, resend_claim)
                    .await
                    .map_err(|db_error| EmailError::DeliveryOutcomeNotRecorded {
                        email_id,
                        outcome: "delivery_unknown".to_string(),
                        reason: db_error.to_string(),
                    })?;

                saved.then(|| SendEmailResponse {
                    id: email_id,
                    status: "delivery_unknown".to_string(),
                    provider_message_id: None,
                })
            }
        };
        if let Some(response) = recorded {
            return Ok(response);
        }

        // The resend no longer owned the email, so nothing was written:
        // report what the row says now instead of this attempt's result.
        warn!(
            email_id = %email_id,
            "Resend result discarded; the email is no longer owned by this attempt"
        );
        let current = self.get(email_id).await?;
        Ok(SendEmailResponse {
            id: current.id,
            status: current.status,
            provider_message_id: current.provider_message_id,
        })
    }

    /// Save the result of a provider call that has already happened. This
    /// write is the only record of that call, so a transient database failure
    /// is retried before giving up. `Ok(false)` means a resend no longer
    /// owned the email, and nothing was written.
    async fn record_delivery_outcome(
        &self,
        active_model: emails::ActiveModel,
        resend_claim: Option<ResendClaim>,
    ) -> Result<bool, sea_orm::DbErr> {
        RetryConfig::new(OUTCOME_WRITE_ATTEMPTS)
            .with_base_delay(std::time::Duration::from_millis(200))
            .with_max_delay(std::time::Duration::from_secs(1))
            .retry(|| self.try_save_delivery_state(active_model.clone(), resend_claim))
            .await
    }

    /// Atomically move a retryable email into `sending`, record the `attempts`
    /// made at it, the one about to start included, and return a freshly
    /// renewed lease as its fencing token. No external I/O occurs in this
    /// short transaction.
    ///
    /// Claiming and finalization use short row-lock transactions. The provider
    /// call happens after the claim transaction commits, so slow or malicious
    /// providers cannot consume a database-pool connection for their whole
    /// timeout. The lease timestamp is also the fencing token: a stale attempt
    /// cannot overwrite a newer retry's state.
    ///
    /// `fence` is the token of an attempt that goes on to another provider. It
    /// goes on only while it still owns the email. Without one, the email must
    /// be as `email` has it: somebody who tried it since may have left it with
    /// a provider, which decides who may send it now.
    async fn claim_project_email_delivery(
        &self,
        email: &emails::Model,
        fence: Option<chrono::DateTime<Utc>>,
        attempts: serde_json::Value,
    ) -> Result<DeliveryClaim, EmailError> {
        let email_id = email.id;
        let transaction = self.db.begin().await?;
        let claim = email_idempotency_keys::Entity::find()
            .filter(email_idempotency_keys::Column::EmailId.eq(email_id))
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| {
                EmailError::EmailNotFound(format!("delivery claim for project email {email_id}"))
            })?;

        let current = emails::Entity::find_by_id(email_id)
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| EmailError::EmailNotFound(email_id.to_string()))?;

        let may_send = match fence {
            Some(token) => claim.lease_expires_at == token && current.status == "sending",
            None => {
                email_delivery_is_retryable(&current)
                    && current.delivery_attempts == email.delivery_attempts
            }
        };
        if !may_send {
            transaction.commit().await?;
            return Ok(DeliveryClaim::Return(SendEmailResponse {
                id: current.id,
                status: current.status,
                provider_message_id: current.provider_message_id,
            }));
        }

        // Refresh the token at the last possible moment before provider I/O.
        // The original lease may have been consumed by HTML rewriting,
        // suppression checks, or provider setup; this guarantees the entire
        // provider timeout fits inside the new attempt's fence window.
        let attempt_token = Utc::now() + chrono::Duration::seconds(DELIVERY_LEASE_SECONDS);
        let mut active_claim: email_idempotency_keys::ActiveModel = claim.into();
        active_claim.lease_expires_at = Set(attempt_token);
        // PostgreSQL stores TIMESTAMPTZ at microsecond precision. Use the value
        // returned by PostgreSQL as the fence token so finalization never
        // compares it with a higher-precision in-memory timestamp.
        let persisted_claim = active_claim.update(&transaction).await?;
        let attempt_token = persisted_claim.lease_expires_at;

        let mut active: emails::ActiveModel = current.into();
        active.status = Set("sending".to_string());
        active.delivery_attempts = Set(Some(attempts));
        active.update(&transaction).await?;
        transaction.commit().await?;

        Ok(DeliveryClaim::Acquired(attempt_token))
    }

    /// Record what the provider answered. When that fails, the error still
    /// says what the answer was, as for an email without a project: whoever
    /// handles it must be able to tell a delivered email from a refused one.
    async fn finalize_project_email_delivery(
        &self,
        email_id: Uuid,
        attempt_token: chrono::DateTime<Utc>,
        provider_outcome: ProviderDeliveryOutcome,
        record: DeliveryRecord,
    ) -> Result<SendEmailResponse, EmailError> {
        let (outcome, rejection) = match &provider_outcome {
            ProviderDeliveryOutcome::Accepted(_) => ("sent", None),
            ProviderDeliveryOutcome::Unknown(_) => ("delivery_unknown", None),
            ProviderDeliveryOutcome::Rejected(error) => ("captured", Some(error.to_string())),
        };
        self.record_project_email_delivery(email_id, attempt_token, provider_outcome, record)
            .await
            .map_err(|error| {
                error!(
                    email_id = %email_id,
                    outcome,
                    %error,
                    "The provider's answer to a project email could not be recorded"
                );
                let reason = error.to_string();
                match rejection {
                    Some(rejection) => EmailError::DeliveryRejectionNotRecorded {
                        email_id,
                        rejection,
                        reason,
                    },
                    None => EmailError::DeliveryOutcomeNotRecorded {
                        email_id,
                        outcome: outcome.to_string(),
                        reason,
                    },
                }
            })
    }

    /// Persist a provider result only when the attempt still owns the lease it
    /// claimed. A newer retry changes the lease before sending, fencing stale
    /// completions out of the state transition.
    async fn record_project_email_delivery(
        &self,
        email_id: Uuid,
        attempt_token: chrono::DateTime<Utc>,
        provider_outcome: ProviderDeliveryOutcome,
        record: DeliveryRecord,
    ) -> Result<SendEmailResponse, EmailError> {
        let transaction = self.db.begin().await?;
        let claim = email_idempotency_keys::Entity::find()
            .filter(email_idempotency_keys::Column::EmailId.eq(email_id))
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| {
                EmailError::EmailNotFound(format!("delivery claim for project email {email_id}"))
            })?;
        let current = emails::Entity::find_by_id(email_id)
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| EmailError::EmailNotFound(email_id.to_string()))?;

        if claim.lease_expires_at != attempt_token || current.status != "sending" {
            transaction.commit().await?;
            return Ok(SendEmailResponse {
                id: current.id,
                status: current.status,
                provider_message_id: current.provider_message_id,
            });
        }

        let response = match provider_outcome {
            ProviderDeliveryOutcome::Accepted(provider_response) => {
                let mut active: emails::ActiveModel = current.into();
                active.status = Set("sent".to_string());
                // A retried or resent email may carry the error of its
                // earlier capture.
                active.error_message = Set(None);
                active.provider_message_id = Set(Some(provider_response.message_id.clone()));
                active.sent_at = Set(Some(Utc::now()));
                record.apply(&mut active);
                active.update(&transaction).await?;

                SendEmailResponse {
                    id: email_id,
                    status: "sent".to_string(),
                    provider_message_id: Some(provider_response.message_id),
                }
            }
            ProviderDeliveryOutcome::Rejected(error) => {
                info!(
                    email_id = %email_id,
                    error = %error,
                    "Project-scoped provider delivery failed; capturing for retry"
                );
                let mut active: emails::ActiveModel = current.into();
                active.status = Set("captured".to_string());
                active.error_message = Set(Some(format!("Send failed: {error}")));
                active.sent_at = Set(Some(Utc::now()));
                record.apply(&mut active);
                active.update(&transaction).await?;

                SendEmailResponse {
                    id: email_id,
                    status: "captured".to_string(),
                    provider_message_id: None,
                }
            }
            ProviderDeliveryOutcome::Unknown(reason) => {
                warn!(
                    email_id = %email_id,
                    "Project-scoped provider delivery resulted in an unknown outcome; automatic retry disabled"
                );
                let message = format!(
                    "Provider outcome unknown ({reason}); automatic retry disabled to avoid duplicate delivery"
                );
                let mut active: emails::ActiveModel = current.into();
                active.status = Set("delivery_unknown".to_string());
                active.error_message = Set(Some(message));
                active.sent_at = Set(Some(Utc::now()));
                record.apply(&mut active);
                active.update(&transaction).await?;

                SendEmailResponse {
                    id: email_id,
                    status: "delivery_unknown".to_string(),
                    provider_message_id: None,
                }
            }
        };

        transaction.commit().await?;
        Ok(response)
    }

    async fn idempotency_decision(
        &self,
        project_id: i32,
        idempotency_key: &str,
        payload_hash: &str,
    ) -> Result<IdempotencyDecision, EmailError> {
        let Some(claim) =
            email_idempotency_keys::Entity::find_by_id((project_id, idempotency_key.to_string()))
                .one(self.db.as_ref())
                .await?
        else {
            return Ok(IdempotencyDecision::New);
        };

        if claim.payload_hash != payload_hash {
            return Err(EmailError::IdempotencyConflict {
                key: idempotency_key.to_string(),
            });
        }

        let email = emails::Entity::find_by_id(claim.email_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                EmailError::EmailNotFound(format!(
                    "idempotency claim for project {project_id} references {}",
                    claim.email_id
                ))
            })?;
        let now = Utc::now();
        let stale_sending_attempt = email.status == "sending" && claim.lease_expires_at <= now;
        if !email_delivery_is_retryable(&email) && !stale_sending_attempt {
            return Ok(IdempotencyDecision::Return(SendEmailResponse {
                id: email.id,
                status: email.status,
                provider_message_id: email.provider_message_id,
            }));
        }

        let new_lease = fence_token(now + chrono::Duration::seconds(DELIVERY_LEASE_SECONDS));
        let transaction = self.db.begin().await?;
        let acquired = email_idempotency_keys::Entity::update_many()
            .col_expr(
                email_idempotency_keys::Column::LeaseExpiresAt,
                Expr::value(new_lease),
            )
            .filter(email_idempotency_keys::Column::ProjectId.eq(project_id))
            .filter(email_idempotency_keys::Column::IdempotencyKey.eq(idempotency_key.to_string()))
            .filter(email_idempotency_keys::Column::LeaseExpiresAt.lte(now))
            .exec(&transaction)
            .await?
            .rows_affected
            == 1;

        if acquired {
            let mut email = email;
            if email.status == "sending" {
                let reset = emails::Entity::update_many()
                    .col_expr(emails::Column::Status, Expr::value("queued"))
                    .filter(emails::Column::Id.eq(email.id))
                    .filter(emails::Column::Status.eq("sending"))
                    .exec(&transaction)
                    .await?;
                if reset.rows_affected == 1 {
                    email.status = "queued".to_string();
                }
            }
            transaction.commit().await?;
            Ok(IdempotencyDecision::Resume {
                email: Box::new(email),
                lease: new_lease,
            })
        } else {
            transaction.commit().await?;
            Ok(IdempotencyDecision::Return(SendEmailResponse {
                id: email.id,
                status: email.status,
                provider_message_id: email.provider_message_id,
            }))
        }
    }

    /// Get an email by ID
    pub async fn get(&self, id: Uuid) -> Result<emails::Model, EmailError> {
        emails::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| EmailError::EmailNotFound(id.to_string()))
    }

    /// An email without the fields its sender can make large, to decide about
    /// it before loading them.
    pub(crate) async fn outline(&self, id: Uuid) -> Result<EmailOutline, EmailError> {
        use emails::Column::{
            BccAddresses, CcAddresses, Headers, HtmlBody, Subject, Tags, TextBody, ToAddresses,
            TrackedHtmlBody,
        };
        // Of the tags only the one `ensure_resendable` looks for is read.
        let withheld = format!("'[\"{WITHHELD_TAG}\"]'::jsonb");
        let withheld = format!("CASE WHEN tags @> {withheld} THEN {withheld} END");
        let left_out = [
            (HtmlBody, "NULL::text"),
            (TrackedHtmlBody, "NULL::text"),
            (TextBody, "NULL::text"),
            (Subject, "''::text"),
            (ToAddresses, "'[]'::jsonb"),
            (CcAddresses, "NULL::jsonb"),
            (BccAddresses, "NULL::jsonb"),
            (Headers, "NULL::jsonb"),
            (Tags, withheld.as_str()),
        ];
        let mut query =
            emails::Entity::find_by_id(id)
                .select_only()
                .columns(emails::Column::iter().filter(|column| {
                    !left_out
                        .iter()
                        .any(|(left_out, _)| left_out.as_str() == column.as_str())
                }));
        for (column, instead) in left_out {
            query = query.column_as(Expr::cust(instead), column);
        }
        // The tracked HTML is made from `html_body` again for every send.
        let content_bytes = left_out
            .iter()
            .filter(|(column, _)| !matches!(column, TrackedHtmlBody))
            .map(|(column, _)| {
                let column = column.as_str();
                format!("COALESCE(octet_length({column}::text), 0)::bigint")
            })
            .collect::<Vec<_>>()
            .join(" + ");
        query
            .column_as(Expr::cust(content_bytes), "content_bytes")
            .into_model::<EmailOutline>()
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| EmailError::EmailNotFound(id.to_string()))
    }

    /// List emails with optional filtering
    pub async fn list(
        &self,
        options: ListEmailsOptions,
    ) -> Result<(Vec<emails::Model>, u64), EmailError> {
        let page = options.page.unwrap_or(1);
        let page_size = temps_core::pagination::clamp_page_size(options.page_size);

        let mut query = emails::Entity::find().order_by_desc(emails::Column::CreatedAt);

        if let Some(domain_id) = options.domain_id {
            query = query.filter(emails::Column::DomainId.eq(domain_id));
        }

        if let Some(project_id) = options.project_id {
            query = query.filter(emails::Column::ProjectId.eq(project_id));
        }

        if !options.hidden_project_ids.is_empty() {
            query = query.filter(
                Condition::any()
                    .add(emails::Column::ProjectId.is_null())
                    .add(emails::Column::ProjectId.is_not_in(options.hidden_project_ids)),
            );
        }

        if let Some(status) = options.status {
            query = query.filter(emails::Column::Status.eq(status));
        }

        if let Some(from_address) = options.from_address {
            query = query.filter(emails::Column::FromAddress.eq(from_address));
        }

        let paginator = query.paginate(self.db.as_ref(), page_size);
        let total = paginator.num_items().await?;
        let items = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await?;

        Ok((items, total))
    }

    /// Get email count by status
    pub async fn count_by_status(&self, domain_id: Option<i32>) -> Result<EmailStats, EmailError> {
        let mut base_query = emails::Entity::find();

        if let Some(domain_id) = domain_id {
            base_query = base_query.filter(emails::Column::DomainId.eq(domain_id));
        }

        let grouped = base_query
            .select_only()
            .column(emails::Column::Status)
            .column_as(emails::Column::Id.count(), "count")
            .group_by(emails::Column::Status)
            .into_model::<EmailStatusCount>()
            .all(self.db.as_ref())
            .await?;

        let mut counts = BTreeMap::new();
        let mut total = 0_u64;
        for row in grouped {
            let count = u64::try_from(row.count).map_err(|_| {
                EmailError::Database(sea_orm::DbErr::Custom(format!(
                    "Email status aggregate for '{}' returned a negative count: {}",
                    row.status, row.count
                )))
            })?;
            total = total.saturating_add(count);
            counts.insert(row.status, count);
        }

        let count = |status: &str| counts.get(status).copied().unwrap_or_default();
        let sent = count("sent");
        let failed = count("failed");
        let queued = count("queued");
        let captured = count("captured");
        let sending = count("sending");
        let delivery_unknown = count("delivery_unknown");

        Ok(EmailStats {
            total,
            sent,
            failed,
            queued,
            captured,
            sending,
            delivery_unknown,
        })
    }
}

fn email_delivery_is_retryable(email: &emails::Model) -> bool {
    delivery_status_is_retryable(&email.status, email.error_message.as_deref())
}

fn delivery_status_is_retryable(status: &str, error_message: Option<&str>) -> bool {
    status == "queued"
        || (status == "captured"
            && !error_message
                .is_some_and(|message| message.starts_with(SUPPRESSED_RECIPIENTS_ERROR)))
}

/// Prefix of the error recorded when every recipient was suppressed.
pub const SUPPRESSED_RECIPIENTS_ERROR: &str = "Recipient(s) suppressed";

/// Recorded on a project email captured because no email provider is
/// configured, so the history says why it was not delivered.
const NO_PROVIDER_CAPTURE_NOTE: &str =
    "No email provider is configured; the email was captured instead of sent";

/// Tag on an email sent with [`EmailService::send_without_history`].
pub const WITHHELD_TAG: &str = "content-withheld";
/// What the history shows instead of a withheld email's recipients.
pub const WITHHELD_RECIPIENT: &str = "[withheld]";
/// What the history shows instead of a withheld email's content.
pub const WITHHELD_BODY: &str =
    "The content of this email was not kept: it carried the recipient's personal links.";

/// What the history row of an email keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum History {
    /// Recipients, content and headers, as sent.
    Full,
    /// Placeholders only; see [`EmailService::send_without_history`].
    Withheld,
}

/// The fields of an email's history row that a withheld email replaces.
struct StoredCopy {
    to: Vec<String>,
    cc: Option<Vec<String>>,
    bcc: Option<Vec<String>>,
    html: Option<String>,
    tracked_html: Option<String>,
    text: Option<String>,
    headers: Option<std::collections::HashMap<String, String>>,
    in_reply_to: Option<String>,
    references: Option<Vec<String>>,
    attachments: Vec<EmailAttachment>,
    tags: Option<Vec<String>>,
}

impl StoredCopy {
    fn of(request: &SendEmailRequest, tracked_html: Option<String>, history: History) -> Self {
        match history {
            History::Full => Self {
                to: request.to.clone(),
                cc: request.cc.clone(),
                bcc: request.bcc.clone(),
                html: request.html.clone(),
                tracked_html,
                text: request.text.clone(),
                headers: request.headers.clone(),
                in_reply_to: request.in_reply_to.clone(),
                references: request.references.clone(),
                attachments: request.attachments.clone(),
                tags: request.tags.clone(),
            },
            History::Withheld => {
                let mut tags = request.tags.clone().unwrap_or_default();
                tags.push(WITHHELD_TAG.to_string());
                Self {
                    to: vec![WITHHELD_RECIPIENT.to_string()],
                    cc: None,
                    bcc: None,
                    html: None,
                    tracked_html: None,
                    text: Some(WITHHELD_BODY.to_string()),
                    headers: None,
                    in_reply_to: None,
                    references: None,
                    attachments: Vec::new(),
                    tags: Some(tags),
                }
            }
        }
    }
}

/// A non-project resend claim (`queued`, stamped with `sent_at`) older than
/// this was abandoned by a crash, restart or stall and may be taken over.
fn stale_resend_cutoff(now: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
    now - chrono::Duration::seconds(DELIVERY_LEASE_SECONDS)
}

/// An email as [`EmailService::outline`] reads it: its texts, subject,
/// recipients and headers are left empty.
#[derive(Debug, FromQueryResult)]
pub(crate) struct EmailOutline {
    #[sea_orm(nested)]
    pub email: emails::Model,
    /// Size of what was left out and a resend sends.
    pub content_bytes: i64,
}

impl EmailOutline {
    /// Whether sending it again takes one of the places for large content.
    fn is_large(&self) -> bool {
        self.email.attachments.is_some() || self.content_bytes > SMALL_SEND_BYTES as i64
    }
}

/// The email and the status that decide what happens to its files. A delivery
/// that could not be recorded was a delivery all the same.
fn outcome_for_files(result: &Result<SendEmailResponse, EmailError>) -> Option<(Uuid, &str)> {
    match result {
        Ok(response) => Some((response.id, &response.status)),
        Err(EmailError::DeliveryOutcomeNotRecorded {
            email_id, outcome, ..
        }) => Some((*email_id, outcome)),
        Err(_) => None,
    }
}

/// Ownership of an email being resent without a project. `token` is the
/// `sent_at` stamped together with `status`, and the pair is a fencing token:
/// every write of the resend is conditional on both, so an attempt whose
/// claim was taken over can neither deliver nor overwrite the newer attempt.
#[derive(Debug, Clone, Copy)]
struct ResendClaim {
    status: &'static str,
    token: chrono::DateTime<Utc>,
}

/// The claims one resend attempt holds: the `queued` one it starts with and,
/// each time it is about to call a provider, the `sending` one that replaces
/// the one before.
struct ResendAttempt {
    queued: ResendClaim,
    sending: std::sync::Mutex<Option<ResendClaim>>,
}

impl ResendAttempt {
    fn new(queued: ResendClaim) -> Self {
        Self {
            queued,
            sending: std::sync::Mutex::new(None),
        }
    }

    /// The claim it holds now.
    fn current(&self) -> ResendClaim {
        let sending = self
            .sending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sending.unwrap_or(self.queued)
    }

    /// `sending` replaced the claim it held.
    fn replace(&self, sending: ResendClaim) {
        *self
            .sending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sending);
    }
}

/// PostgreSQL stores TIMESTAMPTZ at microsecond precision; a token must
/// compare equal to its stored value.
fn fence_token(now: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
    now.trunc_subsecs(6)
}

fn ensure_resendable(email: &emails::Model, now: chrono::DateTime<Utc>) -> Result<(), EmailError> {
    let withheld = email.tags.as_ref().is_some_and(|tags| {
        tags.as_array()
            .is_some_and(|tags| tags.iter().any(|tag| tag.as_str() == Some(WITHHELD_TAG)))
    });
    if withheld {
        return Err(EmailError::NotResendable {
            email_id: email.id,
            status: email.status.clone(),
            reason: "its recipients and content were not kept, so it cannot be sent again"
                .to_string(),
        });
    }
    let reason = match email.status.as_str() {
        // A first send left `queued` has no `sent_at`; only an abandoned
        // resend claim of an email without a project carries one.
        "queued"
            if email.project_id.is_none()
                && email
                    .sent_at
                    .is_some_and(|started| started < stale_resend_cutoff(now)) =>
        {
            return Ok(())
        }
        "captured"
            if email
                .error_message
                .as_deref()
                .is_some_and(|message| message.starts_with(SUPPRESSED_RECIPIENTS_ERROR)) =>
        {
            "its recipients are suppressed after a hard bounce or complaint, and mailing them \
             again would hurt the sending domain's reputation"
        }
        "captured" => return Ok(()),
        "sent" => "it was already delivered",
        "delivery_unknown" => {
            "the provider may already have accepted it, so resending could deliver it twice"
        }
        // A resend that reached the provider and never recorded a result.
        "sending"
            if email.project_id.is_none()
                && email
                    .sent_at
                    .is_some_and(|started| started < stale_resend_cutoff(now)) =>
        {
            "its last delivery was interrupted after the provider was contacted, so the \
             provider may already have accepted it and resending could deliver it twice"
        }
        "queued" | "sending" => "it is still being delivered",
        _ => "only captured emails can be resent",
    };
    Err(EmailError::NotResendable {
        email_id: email.id,
        status: email.status.clone(),
        reason: reason.to_string(),
    })
}

/// Rebuild the send request an email was recorded from, without its files.
fn stored_email_request(email: &emails::Model) -> Result<SendEmailRequest, EmailError> {
    let addresses =
        |value: &serde_json::Value| serde_json::from_value::<Vec<String>>(value.clone());
    Ok(SendEmailRequest {
        from: email.from_address.clone(),
        from_name: email.from_name.clone(),
        to: addresses(&email.to_addresses)?,
        cc: email.cc_addresses.as_ref().map(addresses).transpose()?,
        bcc: email.bcc_addresses.as_ref().map(addresses).transpose()?,
        reply_to: email.reply_to.clone(),
        subject: email.subject.clone(),
        html: email.html_body.clone(),
        text: email.text_body.clone(),
        headers: email
            .headers
            .as_ref()
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()?,
        in_reply_to: email.in_reply_to.clone(),
        references: email.reference_ids.as_ref().map(addresses).transpose()?,
        attachments: Vec::new(),
        tags: email.tags.as_ref().map(addresses).transpose()?,
        track_opens: email.track_opens,
        track_clicks: email.track_clicks,
    })
}

fn email_payload_hash(request: &SendEmailRequest) -> String {
    let headers = request.headers.as_ref().map(|headers| {
        headers
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<BTreeMap<_, _>>()
    });
    let mut payload = serde_json::json!({
        "from": request.from,
        "from_name": request.from_name,
        "to": request.to,
        "cc": request.cc,
        "bcc": request.bcc,
        "reply_to": request.reply_to,
        "subject": request.subject,
        "html": request.html,
        "text": request.text,
        "headers": headers,
        "tags": request.tags,
        "track_opens": request.track_opens,
        "track_clicks": request.track_clicks,
    });
    // Added only when set: a key claimed by a version without these fields
    // must still match the same request repeated after an upgrade.
    if let Some(in_reply_to) = &request.in_reply_to {
        payload["in_reply_to"] = serde_json::json!(in_reply_to);
    }
    if let Some(references) = &request.references {
        payload["references"] = serde_json::json!(references);
    }
    if !request.attachments.is_empty() {
        payload["attachments"] = request
            .attachments
            .iter()
            .map(|file| {
                serde_json::json!({
                    "filename": file.filename(),
                    "content_type": file.content_type(),
                    "content_id": file.content_id(),
                    "sha256": file.sha256(),
                })
            })
            .collect();
    }
    let mut hasher = Sha256::new();
    hasher.update(payload.to_string().as_bytes());
    hex::encode(hasher.finalize())
}

/// Email statistics
#[derive(Debug, Clone)]
pub struct EmailStats {
    pub total: u64,
    pub sent: u64,
    pub failed: u64,
    pub queued: u64,
    pub captured: u64,
    pub sending: u64,
    pub delivery_unknown: u64,
}

/// Drop suppressed addresses from `to`/`cc`/`bcc`. `suppressed` is the
/// (already-normalized) output of `SuppressionService::suppressed_among`.
///
/// Filters each list independently rather than rejecting the whole send —
/// a suppressed address mixed into `to` alongside legitimate recipients
/// must not deny delivery to everyone on the email, just to itself.
fn filter_suppressed_recipients(
    to: Vec<String>,
    cc: Option<Vec<String>>,
    bcc: Option<Vec<String>>,
    suppressed: &[String],
) -> (Vec<String>, Option<Vec<String>>, Option<Vec<String>>) {
    if suppressed.is_empty() {
        return (to, cc, bcc);
    }

    let suppressed_set: std::collections::HashSet<&str> =
        suppressed.iter().map(String::as_str).collect();
    let keep =
        |addr: &String| !suppressed_set.contains(SuppressionService::normalize(addr).as_str());

    (
        to.into_iter().filter(&keep).collect(),
        cc.map(|list| list.into_iter().filter(&keep).collect()),
        bcc.map(|list| list.into_iter().filter(&keep).collect()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ses_test_endpoint;
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    #[test]
    fn ambiguous_provider_transport_error_is_never_retryable() {
        let outcome = classify_provider_result(Err(EmailError::ProviderDeliveryUnknown(
            "connection closed while reading provider response".to_string(),
        )));

        assert!(matches!(
            outcome,
            ProviderDeliveryOutcome::Unknown(reason)
                if reason.contains("connection closed while reading provider response")
        ));
    }
    use crate::providers::{EmailProviderType, MockEmailProvider, MockSendResult, SesCredentials};
    use crate::services::provider_service::{CreateProviderRequest, ProviderCredentials};
    use crate::services::TrackingService;
    use temps_core::EncryptionService;
    use temps_test_utils::TestDatabase;

    fn test_provider_send_request() -> ProviderSendRequest {
        ProviderSendRequest {
            from: "sender@example.test".to_string(),
            from_name: None,
            to: vec!["recipient@example.test".to_string()],
            cc: None,
            bcc: None,
            reply_to: None,
            subject: "retry unit test".to_string(),
            html: None,
            text: Some("body".to_string()),
            headers: None,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
        }
    }

    // ── send_with_retry unit tests (no database needed) ─────────────────────

    #[tokio::test]
    async fn send_with_retry_success_on_first_attempt_returns_one_attempt() {
        let provider = MockEmailProvider::new();
        let request = test_provider_send_request();

        let (outcome, attempts) = send_with_retry(&provider, &request).await;

        assert!(matches!(outcome, ProviderDeliveryOutcome::Accepted(_)));
        assert_eq!(attempts, 1, "no retry needed when first attempt succeeds");
    }

    #[tokio::test]
    async fn send_with_retry_non_retryable_rejection_stops_after_one_attempt() {
        let provider = MockEmailProvider::new()
            .with_scripted_responses([MockSendResult::Fail { retryable: false }]);
        let request = test_provider_send_request();

        let (outcome, attempts) = send_with_retry(&provider, &request).await;

        assert!(
            matches!(outcome, ProviderDeliveryOutcome::Rejected(_)),
            "non-retryable rejection must not retry"
        );
        assert_eq!(
            attempts, 1,
            "non-retryable rejection must not make a second call"
        );
        assert_eq!(provider.send_call_count(), 1);
    }

    #[tokio::test]
    async fn send_with_retry_unknown_outcome_stops_immediately_without_retry() {
        let provider = MockEmailProvider::new().with_scripted_responses([MockSendResult::Unknown]);
        let request = test_provider_send_request();

        let (outcome, attempts) = send_with_retry(&provider, &request).await;

        assert!(
            matches!(outcome, ProviderDeliveryOutcome::Unknown(_)),
            "unknown outcome must never be retried"
        );
        assert_eq!(
            attempts, 1,
            "ProviderDeliveryUnknown must abort after one attempt"
        );
        assert_eq!(provider.send_call_count(), 1);
    }

    #[tokio::test]
    async fn send_with_retry_retryable_failure_then_success_returns_two_attempts_and_accepted() {
        let provider = MockEmailProvider::new().with_scripted_responses([
            MockSendResult::Fail { retryable: true },
            MockSendResult::Succeed,
        ]);
        let request = test_provider_send_request();

        let (outcome, attempts) = send_with_retry(&provider, &request).await;

        assert!(
            matches!(outcome, ProviderDeliveryOutcome::Accepted(_)),
            "second attempt succeeds"
        );
        assert_eq!(attempts, 2, "retry path must record both attempts");
        assert_eq!(provider.send_call_count(), 2);
    }

    #[tokio::test]
    async fn send_with_retry_two_retryable_failures_returns_two_attempts_and_rejected() {
        let provider = MockEmailProvider::new().with_scripted_responses([
            MockSendResult::Fail { retryable: true },
            MockSendResult::Fail { retryable: true },
        ]);
        let request = test_provider_send_request();

        let (outcome, attempts) = send_with_retry(&provider, &request).await;

        assert!(
            matches!(outcome, ProviderDeliveryOutcome::Rejected(_)),
            "exhausted retries must yield a final Rejected outcome"
        );
        assert_eq!(attempts, 2, "both attempts must be counted");
        assert_eq!(provider.send_call_count(), 2);
    }

    /// Refusing the second call does not take back what the first may have done.
    #[tokio::test]
    async fn a_refusal_after_an_unclear_answer_is_not_a_clear_refusal() {
        for (second, calls) in [
            (MockSendResult::Fail { retryable: false }, 2),
            (MockSendResult::Fail { retryable: true }, 2),
        ] {
            let provider = MockEmailProvider::new()
                .with_scripted_responses([MockSendResult::FailUnclear { retryable: true }, second]);
            let (outcome, made) = send_with_retry(&provider, &test_provider_send_request()).await;
            assert_eq!(made, calls);
            assert!(matches!(
                outcome,
                ProviderDeliveryOutcome::Rejected(EmailError::SendFailed {
                    may_have_accepted: true,
                    ..
                })
            ));
        }
    }

    fn test_send_request(subject: &str) -> SendEmailRequest {
        SendEmailRequest {
            from: "sender@test-pending.example.com".to_string(),
            from_name: Some("Test Sender".to_string()),
            to: vec!["recipient@test.com".to_string()],
            cc: None,
            bcc: None,
            reply_to: None,
            subject: subject.to_string(),
            html: Some("<p>Test</p>".to_string()),
            text: Some("Test".to_string()),
            headers: None,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
            tags: None,
            track_opens: false,
            track_clicks: false,
        }
    }

    // Helper to create a test encryption service
    fn create_test_encryption_service() -> Arc<EncryptionService> {
        let key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        Arc::new(EncryptionService::new(key).unwrap())
    }

    fn record(provider_id: Option<i32>, attempt_count: i32) -> DeliveryRecord {
        DeliveryRecord {
            provider_id,
            attempt_count: Some(attempt_count),
            attempts: None,
        }
    }

    /// What sending a project email to one provider does.
    async fn send_project_email_with_fence(
        service: &EmailService,
        email_id: Uuid,
        provider: &dyn EmailProvider,
        request: &ProviderSendRequest,
    ) -> Result<SendEmailResponse, EmailError> {
        let email = service.get(email_id).await?;
        let claim = service
            .claim_project_email_delivery(&email, None, serde_json::json!([]))
            .await?;
        let token = match claim {
            DeliveryClaim::Acquired(token) => token,
            DeliveryClaim::Return(state) => return Ok(state),
        };
        let (outcome, attempts) = send_with_retry(provider, request).await;
        service
            .finalize_project_email_delivery(
                email_id,
                token,
                outcome,
                record(None, attempts as i32),
            )
            .await
    }

    // Helper to setup test environment with real database
    pub(super) async fn setup_test_env(
    ) -> Option<(TestDatabase, EmailService, ProviderService, DomainService)> {
        let db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) => {
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) {
                    eprintln!("Skipping Docker-dependent email test: {error}");
                    return None;
                }
                panic!("Email test database or migrations failed: {error}");
            }
        };
        let encryption_service = create_test_encryption_service();
        let provider_service = ProviderService::new(db.db.clone(), encryption_service);
        let domain_service = DomainService::new(db.db.clone(), Arc::new(provider_service.clone()));
        let server_config = Arc::new(temps_config::ServerConfig {
            address: "0.0.0.0:3000".to_string(),
            database_url: "postgres://localhost/test".to_string(),
            tls_address: None,
            console_address: "0.0.0.0:3001".to_string(),
            console_admin_address: None,
            console_ingress_address: None,
            admin_allowed_ips: Vec::new(),
            admin_allowed_hosts: Vec::new(),
            admin_trust_forwarded_for: false,
            data_dir: std::path::PathBuf::from("/tmp/temps-test"),
            auth_secret: "test-secret".to_string(),
            encryption_key: "test-encryption-key-32bytes!!!!!".to_string(),
            api_base_url: "http://localhost:3000".to_string(),
            postgres_max_connections: None,
            postgres_min_connections: None,
            postgres_connect_timeout_secs: None,
            postgres_acquire_timeout_secs: None,
            postgres_idle_timeout_secs: None,
            postgres_max_lifetime_secs: None,
            clickhouse_url: None,
            clickhouse_database: None,
            clickhouse_user: None,
            clickhouse_password: None,
            docker_extra_networks: Vec::new(),
        });
        let config_service = Arc::new(temps_config::ConfigService::new(
            server_config,
            db.db.clone(),
        ));
        let tracking_service = Arc::new(TrackingService::with_base_url(
            db.db.clone(),
            config_service,
            "http://localhost:3000".to_string(),
        ));
        let suppression_service = Arc::new(SuppressionService::new(db.db.clone()));
        let email_service = EmailService::new(
            db.db.clone(),
            Arc::new(provider_service.clone()),
            Arc::new(domain_service.clone()),
            tracking_service,
            suppression_service,
        );
        Some((db, email_service, provider_service, domain_service))
    }

    // Helper to create a test provider
    async fn create_test_provider(
        service: &ProviderService,
    ) -> temps_entities::email_providers::Model {
        let request = CreateProviderRequest {
            name: format!("Test Provider {}", uuid::Uuid::new_v4()),
            provider_type: EmailProviderType::Ses,
            region: "us-east-1".to_string(),
            credentials: ProviderCredentials::Ses(SesCredentials {
                access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
                endpoint_url: Some(ses_test_endpoint()),
            }),
        };
        service.create(request).await.unwrap()
    }

    // Helper to create a test domain directly in database (bypasses provider's create_identity)
    // This is needed for integration tests because we don't have valid AWS/Scaleway credentials
    async fn create_test_domain(
        db: &Arc<sea_orm::DatabaseConnection>,
        provider_id: i32,
        domain_name: &str,
    ) -> temps_entities::email_domains::Model {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set};
        use temps_entities::email_domains;

        let domain = email_domains::ActiveModel {
            provider_id: Set(provider_id),
            domain: Set(domain_name.to_string()),
            status: Set("pending".to_string()),
            spf_record_name: Set(Some(domain_name.to_string())),
            spf_record_value: Set(Some("v=spf1 include:mock.example.com ~all".to_string())),
            dkim_selector: Set(Some("mock".to_string())),
            dkim_record_name: Set(Some(format!("mock._domainkey.{}", domain_name))),
            dkim_record_value: Set(Some("v=DKIM1; k=rsa; p=MOCKPUBLICKEY".to_string())),
            mx_record_name: Set(Some(domain_name.to_string())),
            mx_record_value: Set(Some("feedback-smtp.mock.example.com".to_string())),
            mx_record_priority: Set(Some(10)),
            provider_identity_id: Set(Some(format!("mock-identity-{}", domain_name))),
            ..Default::default()
        };

        domain.insert(db.as_ref()).await.unwrap()
    }

    // ============================================
    // Unit Tests (No database required)
    // ============================================

    #[test]
    fn test_send_email_request_builder() {
        let request = SendEmailRequest {
            from: "sender@example.com".to_string(),
            from_name: Some("Sender Name".to_string()),
            to: vec!["recipient@example.com".to_string()],
            cc: Some(vec!["cc@example.com".to_string()]),
            bcc: Some(vec!["bcc@example.com".to_string()]),
            reply_to: Some("reply@example.com".to_string()),
            subject: "Test Subject".to_string(),
            html: Some("<h1>Hello</h1>".to_string()),
            text: Some("Hello".to_string()),
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
            headers: Some(std::collections::HashMap::from([(
                "X-Temps-Custom".to_string(),
                "value".to_string(),
            )])),
            tags: Some(vec!["tag1".to_string(), "tag2".to_string()]),
            track_opens: false,
            track_clicks: false,
        };

        assert_eq!(request.from, "sender@example.com");
        assert_eq!(request.from_name, Some("Sender Name".to_string()));
        assert_eq!(request.to, vec!["recipient@example.com".to_string()]);
        assert_eq!(request.subject, "Test Subject");
        assert!(request.html.is_some());
        assert!(request.text.is_some());
        assert!(request.headers.is_some());
        assert_eq!(request.tags.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn test_send_email_response() {
        let response = SendEmailResponse {
            id: Uuid::new_v4(),
            status: "sent".to_string(),
            provider_message_id: Some("msg-123".to_string()),
        };

        assert_eq!(response.status, "sent");
        assert!(response.provider_message_id.is_some());
    }

    #[test]
    fn test_list_emails_options_default() {
        let options = ListEmailsOptions::default();

        assert!(options.domain_id.is_none());
        assert!(options.project_id.is_none());
        assert!(options.status.is_none());
        assert!(options.from_address.is_none());
        assert!(options.page.is_none());
        assert!(options.page_size.is_none());
    }

    #[test]
    fn test_list_emails_options_with_filters() {
        let options = ListEmailsOptions {
            domain_id: Some(1),
            project_id: Some(100),
            status: Some("sent".to_string()),
            from_address: Some("sender@example.com".to_string()),
            page: Some(1),
            page_size: Some(20),
            ..Default::default()
        };

        assert_eq!(options.domain_id, Some(1));
        assert_eq!(options.project_id, Some(100));
        assert_eq!(options.status, Some("sent".to_string()));
        assert_eq!(options.from_address, Some("sender@example.com".to_string()));
        assert_eq!(options.page, Some(1));
        assert_eq!(options.page_size, Some(20));
    }

    #[test]
    fn test_email_stats() {
        let stats = EmailStats {
            total: 100,
            sent: 70,
            failed: 10,
            queued: 5,
            captured: 15,
            sending: 0,
            delivery_unknown: 0,
        };

        assert_eq!(stats.total, 100);
        assert_eq!(stats.sent, 70);
        assert_eq!(stats.failed, 10);
        assert_eq!(stats.queued, 5);
        assert_eq!(stats.captured, 15);
    }

    #[test]
    fn test_from_address_domain_extraction() {
        let from = "sender@example.com";
        let domain = from.split('@').nth(1);
        assert_eq!(domain, Some("example.com"));

        let invalid_from = "invalid-email";
        let domain = invalid_from.split('@').nth(1);
        assert!(domain.is_none());
    }

    #[test]
    fn filter_suppressed_recipients_passes_through_when_nothing_suppressed() {
        let (to, cc, bcc) = filter_suppressed_recipients(
            vec!["a@example.com".to_string()],
            Some(vec!["b@example.com".to_string()]),
            None,
            &[],
        );
        assert_eq!(to, vec!["a@example.com"]);
        assert_eq!(cc, Some(vec!["b@example.com".to_string()]));
        assert_eq!(bcc, None);
    }

    #[test]
    fn filter_suppressed_recipients_drops_only_the_suppressed_cc_address() {
        // A suppressed address in `cc` used to be invisible to the check
        // entirely — it must be dropped from the send, and it must not take
        // the legitimate `to` recipient down with it.
        let (to, cc, bcc) = filter_suppressed_recipients(
            vec!["good@example.com".to_string()],
            Some(vec![
                "bad@example.com".to_string(),
                "also-good@example.com".to_string(),
            ]),
            None,
            &["bad@example.com".to_string()],
        );
        assert_eq!(to, vec!["good@example.com"]);
        assert_eq!(cc, Some(vec!["also-good@example.com".to_string()]));
        assert_eq!(bcc, None);
    }

    #[test]
    fn filter_suppressed_recipients_keeps_other_to_addresses() {
        // One suppressed address mixed into `to` used to capture the whole
        // send — the other `to` recipients must still get the email.
        let (to, cc, bcc) = filter_suppressed_recipients(
            vec![
                "bad@example.com".to_string(),
                "good@example.com".to_string(),
            ],
            None,
            None,
            &["bad@example.com".to_string()],
        );
        assert_eq!(to, vec!["good@example.com"]);
        assert_eq!(cc, None);
        assert_eq!(bcc, None);
    }

    #[test]
    fn filter_suppressed_recipients_matches_case_and_whitespace_insensitively() {
        // `suppressed_among` returns normalized (trimmed/lowercased) forms
        // from the DB — the filter must normalize candidates the same way,
        // not compare raw strings.
        let (to, _, _) = filter_suppressed_recipients(
            vec![
                "  Bad@Example.COM  ".to_string(),
                "good@example.com".to_string(),
            ],
            None,
            None,
            &["bad@example.com".to_string()],
        );
        assert_eq!(to, vec!["good@example.com"]);
    }

    #[test]
    fn filter_suppressed_recipients_drops_a_suppressed_address_written_with_a_display_name() {
        let (to, cc, bcc) = filter_suppressed_recipients(
            vec![
                "Some One <Blocked@Example.net>".to_string(),
                "good@example.com".to_string(),
            ],
            Some(vec!["Copy <blocked@example.net>".to_string()]),
            Some(vec!["\"One, Some\" <blocked@example.net>".to_string()]),
            &["blocked@example.net".to_string()],
        );
        assert_eq!(to, vec!["good@example.com"]);
        assert_eq!(cc, Some(vec![]));
        assert_eq!(bcc, Some(vec![]));
    }

    #[test]
    fn filter_suppressed_recipients_empties_to_when_all_suppressed() {
        let (to, _, _) = filter_suppressed_recipients(
            vec!["bad@example.com".to_string()],
            None,
            None,
            &["bad@example.com".to_string()],
        );
        assert!(to.is_empty());
    }

    #[test]
    fn test_list_emails_options_builder() {
        // Test that list options can be constructed with various filters
        let options = ListEmailsOptions {
            domain_id: Some(1),
            project_id: Some(100),
            status: Some("sent".to_string()),
            from_address: Some("sender@example.com".to_string()),
            page: Some(2),
            page_size: Some(50),
            ..Default::default()
        };

        assert_eq!(options.domain_id, Some(1));
        assert_eq!(options.project_id, Some(100));
        assert_eq!(options.status, Some("sent".to_string()));
        assert_eq!(options.page, Some(2));
        assert_eq!(options.page_size, Some(50));
    }

    #[test]
    fn test_email_stats_struct() {
        // Test EmailStats struct construction
        let stats = EmailStats {
            total: 100,
            sent: 70,
            failed: 10,
            queued: 5,
            captured: 15,
            sending: 0,
            delivery_unknown: 0,
        };

        assert_eq!(stats.total, 100);
        assert_eq!(stats.sent, 70);
        assert_eq!(stats.failed, 10);
        assert_eq!(stats.queued, 5);
        assert_eq!(stats.captured, 15);
        // Verify counts add up
        assert_eq!(
            stats.sent + stats.failed + stats.queued + stats.captured,
            stats.total
        );
    }

    #[test]
    fn test_page_size_clamping() {
        // Test that page size is clamped to max 100
        let options = ListEmailsOptions {
            domain_id: None,
            project_id: None,
            status: None,
            from_address: None,
            page: Some(1),
            page_size: Some(200), // Exceeds max
            ..Default::default()
        };

        // The clamping happens in the list() method, not here
        // but we test the options struct accepts any value
        assert_eq!(options.page_size, Some(200));
    }

    #[test]
    fn test_invalid_from_address_no_at() {
        let from = "invalid-email-no-at";
        let domain = from.split('@').nth(1);
        assert!(domain.is_none());
    }

    #[test]
    fn test_from_address_with_subdomain() {
        let from = "sender@mail.example.com";
        let domain = from.split('@').nth(1);
        assert_eq!(domain, Some("mail.example.com"));
    }

    #[test]
    fn idempotency_hash_is_stable_across_header_insertion_order() {
        let mut first = test_send_request("same payload");
        first.headers = Some(std::collections::HashMap::from([
            ("X-Temps-B".to_string(), "2".to_string()),
            ("X-Temps-A".to_string(), "1".to_string()),
        ]));
        let mut second = test_send_request("same payload");
        second.headers = Some(std::collections::HashMap::from([
            ("X-Temps-A".to_string(), "1".to_string()),
            ("X-Temps-B".to_string(), "2".to_string()),
        ]));

        assert_eq!(email_payload_hash(&first), email_payload_hash(&second));
    }

    /// A claim written before `in_reply_to`, `references` and `attachments`
    /// existed must still match the same request repeated after an upgrade.
    #[test]
    fn idempotency_hash_of_an_email_without_the_newer_fields_never_changes() {
        let request = test_send_request("stable");
        let payload = serde_json::json!({
            "from": request.from,
            "from_name": request.from_name,
            "to": request.to,
            "cc": null,
            "bcc": null,
            "reply_to": null,
            "subject": request.subject,
            "html": request.html,
            "text": request.text,
            "headers": null,
            "tags": null,
            "track_opens": false,
            "track_clicks": false,
        });
        assert_eq!(
            email_payload_hash(&request),
            hex::encode(Sha256::digest(payload.to_string().as_bytes()))
        );
    }

    #[test]
    fn idempotency_hash_covers_the_message_being_answered() {
        let plain = test_send_request("reply");
        let mut answering = plain.clone();
        answering.in_reply_to = Some("<a@example.com>".to_string());
        let mut referencing = plain.clone();
        referencing.references = Some(vec!["<a@example.com>".to_string()]);
        let hashes: std::collections::BTreeSet<_> = [&plain, &answering, &referencing]
            .map(email_payload_hash)
            .into();
        assert_eq!(hashes.len(), 3);
    }

    #[test]
    fn idempotency_hash_covers_the_attached_files() {
        let with = |name: &str, kind: &str, id: Option<&str>, content: &'static str| {
            let mut request = test_send_request("files");
            request.attachments =
                vec![EmailAttachment::new(1, name, kind, id, content.into()).unwrap()];
            email_payload_hash(&request)
        };
        let hash = with("a.txt", "text/plain", None, "one");
        assert_eq!(hash, with("a.txt", "text/plain", None, "one"));
        for other in [
            email_payload_hash(&test_send_request("files")),
            with("b.txt", "text/plain", None, "one"),
            with("a.txt", "text/csv", None, "one"),
            with("a.txt", "text/plain", Some("a"), "one"),
            with("a.txt", "text/plain", None, "two"),
        ] {
            assert_ne!(hash, other);
        }
    }

    #[test]
    fn custom_headers_reject_envelope_and_routing_overrides() {
        for protected in [
            "From",
            "to",
            "CC",
            "bcc",
            "Reply-To",
            "Subject",
            "X-SMTPAPI",
            "X-Mailgun-Recipient-Variables",
            "X-SES-CONFIGURATION-SET",
        ] {
            let headers = std::collections::HashMap::from([(
                protected.to_string(),
                "attacker@example.test".to_string(),
            )]);
            assert!(matches!(
                validate_custom_headers(Some(&headers)),
                Err(EmailError::Validation(_))
            ));
        }
    }

    #[test]
    fn custom_headers_allow_only_single_line_x_metadata() {
        let accepted = std::collections::HashMap::from([
            ("X-Temps-Trace-Id".to_string(), "trace-123".to_string()),
            ("x-temps-campaign".to_string(), "welcome".to_string()),
        ]);
        assert!(validate_custom_headers(Some(&accepted)).is_ok());

        let newline = std::collections::HashMap::from([(
            "X-Temps-Trace-Id".to_string(),
            "trace-123\r\nBcc: attacker@example.test".to_string(),
        )]);
        assert!(matches!(
            validate_custom_headers(Some(&newline)),
            Err(EmailError::Validation(_))
        ));
    }

    #[test]
    fn ambiguous_provider_outcome_is_never_retryable() {
        assert!(!delivery_status_is_retryable("delivery_unknown", None));
        assert!(delivery_status_is_retryable("queued", None));
        assert!(delivery_status_is_retryable(
            "captured",
            Some("Send failed: provider rejected request")
        ));
    }

    // ============================================
    // Integration Tests (Require Docker)
    // ============================================

    #[tokio::test]
    async fn test_list_emails_empty() {
        let Some((_db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        let options = ListEmailsOptions::default();
        let (emails, total) = email_service.list(options).await.unwrap();

        assert!(emails.is_empty());
        assert_eq!(total, 0);
    }

    #[tokio::test]
    async fn test_get_email_not_found() {
        let Some((_db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        let email_id = Uuid::new_v4();
        let result = email_service.get(email_id).await;

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), EmailError::EmailNotFound(_)));
    }

    #[tokio::test]
    async fn test_count_by_status_empty() {
        let Some((_db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        let stats = email_service.count_by_status(None).await.unwrap();

        assert_eq!(stats.total, 0);
        assert_eq!(stats.sent, 0);
        assert_eq!(stats.failed, 0);
        assert_eq!(stats.queued, 0);
        assert_eq!(stats.captured, 0);
        assert_eq!(stats.sending, 0);
        assert_eq!(stats.delivery_unknown, 0);
    }

    #[tokio::test]
    async fn unfenced_delivery_ambiguity_is_persisted_as_terminal() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        let email = emails::ActiveModel {
            id: Set(Uuid::new_v4()),
            domain_id: Set(None),
            project_id: Set(None),
            from_address: Set("sender@example.test".to_string()),
            to_addresses: Set(serde_json::json!(["recipient@example.test"])),
            subject: Set("ambiguous unfenced delivery".to_string()),
            status: Set("queued".to_string()),
            track_opens: Set(false),
            track_clicks: Set(false),
            open_count: Set(0),
            click_count: Set(0),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let response = email_service
            .finalize_unfenced_delivery(
                email.clone(),
                ProviderDeliveryOutcome::Unknown(
                    "provider disconnected after request upload".to_string(),
                ),
                DeliveryRecord::default(),
                None,
            )
            .await
            .unwrap();

        assert_eq!(response.status, "delivery_unknown");
        let persisted = emails::Entity::find_by_id(email.id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.status, "delivery_unknown");
        assert!(persisted
            .error_message
            .as_deref()
            .is_some_and(|reason| reason.contains("disconnected")));
    }

    #[tokio::test]
    async fn count_by_status_uses_one_consistent_grouped_snapshot_and_domain_filter() {
        let Some((db, email_service, provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let provider = create_test_provider(&provider_service).await;
        let first_domain = create_test_domain(
            &db.db,
            provider.id,
            &format!("stats-a-{}.example.test", Uuid::new_v4()),
        )
        .await;
        let second_domain = create_test_domain(
            &db.db,
            provider.id,
            &format!("stats-b-{}.example.test", Uuid::new_v4()),
        )
        .await;

        for status in [
            "sent",
            "failed",
            "queued",
            "captured",
            "sending",
            "delivery_unknown",
        ] {
            emails::ActiveModel {
                id: Set(Uuid::new_v4()),
                domain_id: Set(Some(first_domain.id)),
                project_id: Set(None),
                from_address: Set(format!("sender@{}", first_domain.domain)),
                to_addresses: Set(serde_json::json!(["recipient@example.test"])),
                subject: Set(format!("status {status}")),
                status: Set(status.to_string()),
                track_opens: Set(false),
                track_clicks: Set(false),
                open_count: Set(0),
                click_count: Set(0),
                ..Default::default()
            }
            .insert(db.db.as_ref())
            .await
            .unwrap();
        }
        emails::ActiveModel {
            id: Set(Uuid::new_v4()),
            domain_id: Set(Some(second_domain.id)),
            project_id: Set(None),
            from_address: Set(format!("sender@{}", second_domain.domain)),
            to_addresses: Set(serde_json::json!(["recipient@example.test"])),
            subject: Set("other domain".to_string()),
            status: Set("sent".to_string()),
            track_opens: Set(false),
            track_clicks: Set(false),
            open_count: Set(0),
            click_count: Set(0),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let scoped = email_service
            .count_by_status(Some(first_domain.id))
            .await
            .unwrap();
        assert_eq!(scoped.total, 6);
        assert_eq!(scoped.sent, 1);
        assert_eq!(scoped.failed, 1);
        assert_eq!(scoped.queued, 1);
        assert_eq!(scoped.captured, 1);
        assert_eq!(scoped.sending, 1);
        assert_eq!(scoped.delivery_unknown, 1);

        let all = email_service.count_by_status(None).await.unwrap();
        assert_eq!(all.total, 7);
        assert_eq!(all.sent, 2);
    }

    #[tokio::test]
    async fn test_send_email_domain_not_verified() {
        let Some((db, email_service, provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        // Create a provider and domain (domain will be in pending status by default)
        let provider = create_test_provider(&provider_service).await;
        let _domain = create_test_domain(&db.db, provider.id, "test-pending.example.com").await;

        // Try to send email - should be captured because domain is not verified
        let request = SendEmailRequest {
            from: "sender@test-pending.example.com".to_string(),
            from_name: None,
            to: vec!["recipient@test.com".to_string()],
            cc: None,
            bcc: None,
            reply_to: None,
            subject: "Test".to_string(),
            html: Some("<p>Test</p>".to_string()),
            text: None,
            headers: None,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
            tags: None,
            track_opens: false,
            track_clicks: false,
        };

        let result = email_service.send(request).await;

        // Email should be captured (not an error), since domain exists but is not verified
        assert!(result.is_ok());
        let response = result.unwrap();
        assert_eq!(response.status, "captured");
    }

    /// With no email provider configured, a project's send is captured
    /// instead of refused, and the capture records why. Once a provider
    /// exists the grant is required again: neither a new send nor a resend of
    /// the capture can deliver from a domain the project was not granted.
    #[tokio::test]
    async fn project_send_without_any_provider_is_captured_and_never_delivered() {
        let Some((db, email_service, provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let project_slug = format!("email-capture-{}", Uuid::new_v4());
        let project_id: i32 = db
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "INSERT INTO projects \
                     (name,repo_name,repo_owner,directory,main_branch,preset,created_at,updated_at,slug) \
                     VALUES ('Email Capture','email-capture','tests','.','main','python',now(),now(),'{project_slug}') \
                     RETURNING id"
                ),
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "id")
            .unwrap();

        let captured = email_service
            .send_for_project(
                test_send_request("before setup"),
                project_id,
                "capture-1".into(),
            )
            .await
            .unwrap();
        assert_eq!(captured.status, "captured");
        let stored = email_service.get(captured.id).await.unwrap();
        assert_eq!(stored.project_id, Some(project_id));
        assert_eq!(stored.domain_id, None);
        assert_eq!(
            stored.error_message.as_deref(),
            Some(NO_PROVIDER_CAPTURE_NOTE)
        );

        // A provider and a verified sender domain now exist, but the project
        // was never granted the domain.
        let provider = create_test_provider(&provider_service).await;
        let domain = create_test_domain(&db.db, provider.id, "test-pending.example.com").await;
        temps_entities::email_domains::Entity::update_many()
            .col_expr(
                temps_entities::email_domains::Column::Status,
                Expr::value("verified"),
            )
            .filter(temps_entities::email_domains::Column::Id.eq(domain.id))
            .exec(db.db.as_ref())
            .await
            .unwrap();

        let refused = email_service
            .send_for_project(
                test_send_request("after setup"),
                project_id,
                "capture-2".into(),
            )
            .await;
        assert!(
            matches!(refused, Err(EmailError::DomainNotAuthorized { project_id: id, .. }) if id == project_id),
            "{refused:?}"
        );

        email_idempotency_keys::Entity::update_many()
            .col_expr(
                email_idempotency_keys::Column::LeaseExpiresAt,
                Expr::value(Utc::now() - chrono::Duration::seconds(1)),
            )
            .filter(email_idempotency_keys::Column::EmailId.eq(captured.id))
            .exec(db.db.as_ref())
            .await
            .unwrap();
        let resend = email_service.resend(captured.id).await;
        assert!(
            matches!(resend, Err(EmailError::DomainNotAuthorized { .. })),
            "{resend:?}"
        );
        let after = email_service.get(captured.id).await.unwrap();
        assert_eq!(after.status, "captured");
        assert_eq!(after.provider_message_id, None);
    }

    #[tokio::test]
    async fn deployment_send_requires_domain_grant_and_replays_without_a_second_email() {
        let Some((db, email_service, provider_service, domain_service)) = setup_test_env().await
        else {
            return;
        };
        let provider = create_test_provider(&provider_service).await;
        let domain = create_test_domain(&db.db, provider.id, "test-pending.example.com").await;
        let project_slug = format!("email-project-{}", Uuid::new_v4());
        let project_row = db
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "INSERT INTO projects \
                     (name,repo_name,repo_owner,directory,main_branch,preset,created_at,updated_at,slug) \
                     VALUES ('Email Test','email-test','tests','.','main','python',now(),now(),'{project_slug}') \
                     RETURNING id"
                ),
            ))
            .await
            .unwrap()
            .unwrap();
        let project_id: i32 = project_row.try_get("", "id").unwrap();

        let denied = email_service
            .send_for_project(test_send_request("first"), project_id, "delivery-1".into())
            .await;
        assert!(matches!(
            denied,
            Err(EmailError::DomainNotAuthorized { .. })
        ));

        domain_service
            .authorize_project(domain.id, project_id)
            .await
            .unwrap();
        let first = email_service
            .send_for_project(test_send_request("first"), project_id, "delivery-1".into())
            .await
            .unwrap();
        let replay = email_service
            .send_for_project(test_send_request("first"), project_id, "delivery-1".into())
            .await
            .unwrap();
        assert_eq!(first.id, replay.id);
        assert_eq!(first.status, "captured");

        // `captured` is retryable for deployment sends unless the recipient is
        // permanently suppressed. Once the short delivery lease expires, the
        // same request resumes the same email instead of being suppressed
        // forever by its idempotency claim.
        email_idempotency_keys::Entity::update_many()
            .col_expr(
                email_idempotency_keys::Column::LeaseExpiresAt,
                Expr::value(Utc::now() - chrono::Duration::seconds(1)),
            )
            .filter(email_idempotency_keys::Column::ProjectId.eq(project_id))
            .filter(email_idempotency_keys::Column::IdempotencyKey.eq("delivery-1"))
            .exec(db.db.as_ref())
            .await
            .unwrap();
        let resumed = email_service
            .send_for_project(test_send_request("first"), project_id, "delivery-1".into())
            .await
            .unwrap();
        assert_eq!(first.id, resumed.id);
        assert_eq!(resumed.status, "captured");

        let email_count = emails::Entity::find()
            .filter(emails::Column::ProjectId.eq(project_id))
            .count(db.db.as_ref())
            .await
            .unwrap();
        assert_eq!(email_count, 1, "an HTTP retry must not enqueue twice");

        let conflict = email_service
            .send_for_project(
                test_send_request("different"),
                project_id,
                "delivery-1".into(),
            )
            .await;
        assert!(matches!(
            conflict,
            Err(EmailError::IdempotencyConflict { .. })
        ));
    }

    /// A project row for a test that sends through the project path.
    pub(super) async fn insert_test_project(db: &TestDatabase, label: &str) -> i32 {
        let slug = format!("{label}-{}", Uuid::new_v4());
        db.db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "INSERT INTO projects \
                     (name,repo_name,repo_owner,directory,main_branch,preset,created_at,updated_at,slug) \
                     VALUES ('{label}','{label}','tests','.','main','python',now(),now(),'{slug}') \
                     RETURNING id"
                ),
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "id")
            .unwrap()
    }

    /// An attempt that stalls before it records its capture loses the email
    /// to a retry with the same Idempotency-Key once its lease lapses. When
    /// it resumes, its capture must not replace what the retry recorded:
    /// `captured` over `sent` would let the email be delivered a second time.
    #[tokio::test]
    async fn a_capture_that_stalled_past_its_lease_leaves_the_newer_attempt_alone() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let project_id = insert_test_project(&db, "email-stalled-capture").await;

        // The first attempt records the email, takes its lease and stalls.
        let email_id = Uuid::new_v4();
        let stalled_lease = fence_token(Utc::now() - chrono::Duration::seconds(1));
        let queued = emails::ActiveModel {
            id: Set(email_id),
            domain_id: Set(None),
            project_id: Set(Some(project_id)),
            from_address: Set("sender@example.test".to_string()),
            to_addresses: Set(serde_json::json!(["recipient@example.test"])),
            subject: Set("stalled capture".to_string()),
            status: Set("queued".to_string()),
            track_opens: Set(false),
            track_clicks: Set(false),
            open_count: Set(0),
            click_count: Set(0),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        email_idempotency_keys::ActiveModel {
            project_id: Set(project_id),
            idempotency_key: Set("stalled-capture".to_string()),
            payload_hash: Set("fixture-payload-hash".to_string()),
            email_id: Set(email_id),
            lease_expires_at: Set(stalled_lease),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        let stalled_capture = || {
            let mut capture: emails::ActiveModel = queued.clone().into();
            capture.status = Set("captured".to_string());
            capture.error_message = Set(Some(NO_PROVIDER_CAPTURE_NOTE.to_string()));
            capture.sent_at = Set(Some(Utc::now()));
            capture
        };

        // A retry with the same key takes the email over and renews the lease.
        let retry = email_service
            .idempotency_decision(project_id, "stalled-capture", "fixture-payload-hash")
            .await
            .unwrap();
        assert!(matches!(retry, IdempotencyDecision::Resume { .. }));

        // The stalled attempt no longer holds the lease: nothing is written,
        // and it answers with the retry's row.
        let answered = email_service
            .capture(email_id, stalled_capture(), None, Some(stalled_lease))
            .await
            .unwrap();
        assert_eq!(answered.status, "queued");
        let stored = email_service.get(email_id).await.unwrap();
        assert_eq!(stored.status, "queued");
        assert_eq!(stored.error_message, None);

        // The retry delivers the email.
        let attempt_token = match email_service
            .claim_project_email_delivery(
                &email_service.get(email_id).await.unwrap(),
                None,
                serde_json::json!([]),
            )
            .await
            .unwrap()
        {
            DeliveryClaim::Acquired(token) => token,
            DeliveryClaim::Return(_) => panic!("the retry must acquire the delivery"),
        };
        let delivered = email_service
            .finalize_project_email_delivery(
                email_id,
                attempt_token,
                ProviderDeliveryOutcome::Accepted(crate::providers::SendEmailResponse {
                    message_id: "newer-delivery".to_string(),
                }),
                record(None, 1),
            )
            .await
            .unwrap();
        assert_eq!(delivered.status, "sent");

        // The stalled attempt resumes only now. `sent` stays `sent`.
        let answered = email_service
            .capture(email_id, stalled_capture(), None, Some(stalled_lease))
            .await
            .unwrap();
        assert_eq!(answered.status, "sent");
        assert_eq!(
            answered.provider_message_id.as_deref(),
            Some("newer-delivery")
        );
        let stored = email_service.get(email_id).await.unwrap();
        assert_eq!(stored.status, "sent");
        assert_eq!(stored.error_message, None);
        assert_eq!(
            stored.provider_message_id.as_deref(),
            Some("newer-delivery")
        );

        // So the same request is answered with that delivery, never resumed.
        let replay = email_service
            .idempotency_decision(project_id, "stalled-capture", "fixture-payload-hash")
            .await
            .unwrap();
        assert!(
            matches!(replay, IdempotencyDecision::Return(response) if response.status == "sent")
        );
    }

    /// The attempt that holds the lease records its capture.
    #[tokio::test]
    async fn a_capture_by_the_attempt_that_holds_the_lease_is_recorded() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let project_id = insert_test_project(&db, "email-owned-capture").await;

        let email_id = Uuid::new_v4();
        let lease = fence_token(Utc::now() + chrono::Duration::seconds(DELIVERY_LEASE_SECONDS));
        let queued = emails::ActiveModel {
            id: Set(email_id),
            domain_id: Set(None),
            project_id: Set(Some(project_id)),
            from_address: Set("sender@example.test".to_string()),
            to_addresses: Set(serde_json::json!(["recipient@example.test"])),
            subject: Set("owned capture".to_string()),
            status: Set("queued".to_string()),
            track_opens: Set(false),
            track_clicks: Set(false),
            open_count: Set(0),
            click_count: Set(0),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        email_idempotency_keys::ActiveModel {
            project_id: Set(project_id),
            idempotency_key: Set("owned-capture".to_string()),
            payload_hash: Set("fixture-payload-hash".to_string()),
            email_id: Set(email_id),
            lease_expires_at: Set(lease),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let mut capture: emails::ActiveModel = queued.into();
        capture.status = Set("captured".to_string());
        capture.error_message = Set(Some(NO_PROVIDER_CAPTURE_NOTE.to_string()));
        capture.sent_at = Set(Some(Utc::now()));
        let answered = email_service
            .capture(email_id, capture, None, Some(lease))
            .await
            .unwrap();

        assert_eq!(answered.status, "captured");
        let stored = email_service.get(email_id).await.unwrap();
        assert_eq!(stored.status, "captured");
        assert_eq!(
            stored.error_message.as_deref(),
            Some(NO_PROVIDER_CAPTURE_NOTE)
        );
    }

    /// A capture taken before the project had a sender domain is stored with
    /// none. Retrying the same request once the domain exists and is granted
    /// attaches it, so the email shows in that domain's history and counts.
    #[tokio::test]
    async fn a_retried_project_capture_takes_the_sender_domain_granted_since() {
        let Some((db, email_service, provider_service, domain_service)) = setup_test_env().await
        else {
            return;
        };
        let project_id = insert_test_project(&db, "email-attach-domain").await;

        let captured = email_service
            .send_for_project(
                test_send_request("before the domain"),
                project_id,
                "attach-1".into(),
            )
            .await
            .unwrap();
        assert_eq!(captured.status, "captured");
        assert_eq!(
            email_service.get(captured.id).await.unwrap().domain_id,
            None
        );

        let provider = create_test_provider(&provider_service).await;
        let domain = create_test_domain(&db.db, provider.id, "test-pending.example.com").await;
        domain_service
            .authorize_project(domain.id, project_id)
            .await
            .unwrap();
        email_idempotency_keys::Entity::update_many()
            .col_expr(
                email_idempotency_keys::Column::LeaseExpiresAt,
                Expr::value(Utc::now() - chrono::Duration::seconds(1)),
            )
            .filter(email_idempotency_keys::Column::EmailId.eq(captured.id))
            .exec(db.db.as_ref())
            .await
            .unwrap();

        let retried = email_service
            .send_for_project(
                test_send_request("before the domain"),
                project_id,
                "attach-1".into(),
            )
            .await
            .unwrap();

        assert_eq!(retried.id, captured.id);
        assert_eq!(
            email_service.get(captured.id).await.unwrap().domain_id,
            Some(domain.id)
        );
    }

    #[tokio::test]
    async fn stale_delivery_lease_resumes_after_crash_without_creating_a_second_email() {
        let Some((db, email_service, provider_service, domain_service)) = setup_test_env().await
        else {
            return;
        };
        let provider = create_test_provider(&provider_service).await;
        let domain = create_test_domain(&db.db, provider.id, "test-pending.example.com").await;
        let project_slug = format!("email-resume-{}", Uuid::new_v4());
        let project_row = db
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "INSERT INTO projects \
                     (name,repo_name,repo_owner,directory,main_branch,preset,created_at,updated_at,slug) \
                     VALUES ('Email Resume','email-resume','tests','.','main','python',now(),now(),'{project_slug}') \
                     RETURNING id"
                ),
            ))
            .await
            .unwrap()
            .unwrap();
        let project_id: i32 = project_row.try_get("", "id").unwrap();
        domain_service
            .authorize_project(domain.id, project_id)
            .await
            .unwrap();

        let request = test_send_request("resume after crash");
        let email_id = Uuid::new_v4();
        emails::ActiveModel {
            id: Set(email_id),
            domain_id: Set(Some(domain.id)),
            project_id: Set(Some(project_id)),
            from_address: Set(request.from.clone()),
            from_name: Set(request.from_name.clone()),
            to_addresses: Set(serde_json::to_value(&request.to).unwrap()),
            subject: Set(request.subject.clone()),
            html_body: Set(request.html.clone()),
            text_body: Set(request.text.clone()),
            status: Set("sending".to_string()),
            track_opens: Set(false),
            track_clicks: Set(false),
            open_count: Set(0),
            click_count: Set(0),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        email_idempotency_keys::ActiveModel {
            project_id: Set(project_id),
            idempotency_key: Set("crashed-delivery".to_string()),
            payload_hash: Set(email_payload_hash(&request)),
            email_id: Set(email_id),
            lease_expires_at: Set(Utc::now() - chrono::Duration::seconds(1)),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let resumed = email_service
            .send_for_project(request, project_id, "crashed-delivery".into())
            .await
            .unwrap();

        assert_eq!(resumed.id, email_id);
        assert_eq!(resumed.status, "captured");
        assert_eq!(
            emails::Entity::find()
                .filter(emails::Column::ProjectId.eq(project_id))
                .count(db.db.as_ref())
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn concurrent_project_delivery_is_fenced_to_one_provider_call() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        let project_slug = format!("email-fence-{}", Uuid::new_v4());
        let project_row = db
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "INSERT INTO projects \
                     (name,repo_name,repo_owner,directory,main_branch,preset,created_at,updated_at,slug) \
                     VALUES ('Email Fence','email-fence','tests','.','main','python',now(),now(),'{project_slug}') \
                     RETURNING id"
                ),
            ))
            .await
            .unwrap()
            .unwrap();
        let project_id: i32 = project_row.try_get("", "id").unwrap();
        let email_id = Uuid::new_v4();
        emails::ActiveModel {
            id: Set(email_id),
            domain_id: Set(None),
            project_id: Set(Some(project_id)),
            from_address: Set("sender@example.test".to_string()),
            to_addresses: Set(serde_json::json!(["recipient@example.test"])),
            subject: Set("fenced delivery".to_string()),
            status: Set("queued".to_string()),
            track_opens: Set(false),
            track_clicks: Set(false),
            open_count: Set(0),
            click_count: Set(0),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        email_idempotency_keys::ActiveModel {
            project_id: Set(project_id),
            idempotency_key: Set("fenced-delivery".to_string()),
            payload_hash: Set("fixture-payload-hash".to_string()),
            email_id: Set(email_id),
            lease_expires_at: Set(Utc::now() - chrono::Duration::seconds(1)),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let provider =
            MockEmailProvider::new().with_send_delay(std::time::Duration::from_millis(200));
        let request = ProviderSendRequest {
            from: "sender@example.test".to_string(),
            from_name: None,
            to: vec!["recipient@example.test".to_string()],
            cc: None,
            bcc: None,
            reply_to: None,
            subject: "fenced delivery".to_string(),
            html: None,
            text: Some("body".to_string()),
            headers: None,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
        };

        let first = send_project_email_with_fence(&email_service, email_id, &provider, &request);
        let second = async {
            while provider.send_call_count() == 0 {
                tokio::task::yield_now().await;
            }
            send_project_email_with_fence(&email_service, email_id, &provider, &request).await
        };
        let (first, second) = tokio::join!(first, second);

        assert_eq!(first.unwrap().status, "sent");
        assert!(matches!(
            second.unwrap().status.as_str(),
            "sending" | "sent"
        ));
        assert_eq!(
            provider.send_call_count(),
            1,
            "a concurrent retry must not call the provider twice"
        );
    }

    #[tokio::test]
    async fn ambiguous_provider_timeout_is_terminal_to_prevent_duplicate_delivery() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        let project_slug = format!("email-timeout-{}", Uuid::new_v4());
        let project_row = db
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "INSERT INTO projects \
                     (name,repo_name,repo_owner,directory,main_branch,preset,created_at,updated_at,slug) \
                     VALUES ('Email Timeout','email-timeout','tests','.','main','python',now(),now(),'{project_slug}') \
                     RETURNING id"
                ),
            ))
            .await
            .unwrap()
            .unwrap();
        let project_id: i32 = project_row.try_get("", "id").unwrap();
        let email_id = Uuid::new_v4();
        emails::ActiveModel {
            id: Set(email_id),
            project_id: Set(Some(project_id)),
            from_address: Set("sender@example.test".to_string()),
            to_addresses: Set(serde_json::json!(["recipient@example.test"])),
            subject: Set("ambiguous provider timeout".to_string()),
            status: Set("queued".to_string()),
            track_opens: Set(false),
            track_clicks: Set(false),
            open_count: Set(0),
            click_count: Set(0),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        email_idempotency_keys::ActiveModel {
            project_id: Set(project_id),
            idempotency_key: Set("ambiguous-timeout".to_string()),
            payload_hash: Set("fixture-payload-hash".to_string()),
            email_id: Set(email_id),
            lease_expires_at: Set(Utc::now() - chrono::Duration::seconds(1)),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let attempt_token = match email_service
            .claim_project_email_delivery(
                &email_service.get(email_id).await.unwrap(),
                None,
                serde_json::json!([]),
            )
            .await
            .unwrap()
        {
            DeliveryClaim::Acquired(token) => token,
            DeliveryClaim::Return(_) => panic!("new queued delivery must acquire its lease"),
        };
        let response = email_service
            .finalize_project_email_delivery(
                email_id,
                attempt_token,
                ProviderDeliveryOutcome::Unknown("test timeout".to_string()),
                DeliveryRecord::default(),
            )
            .await
            .unwrap();
        assert_eq!(response.status, "delivery_unknown");

        let stored = emails::Entity::find_by_id(email_id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, "delivery_unknown");
        assert!(stored
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("avoid duplicate delivery")));
        assert!(!email_delivery_is_retryable(&stored));

        let replay = email_service
            .idempotency_decision(project_id, "ambiguous-timeout", "fixture-payload-hash")
            .await
            .unwrap();
        assert!(matches!(replay, IdempotencyDecision::Return(_)));
    }

    #[tokio::test]
    async fn test_send_email_no_domain_configured() {
        let Some((_db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        // Try to send email from a domain that doesn't exist - should be captured
        let request = SendEmailRequest {
            from: "sender@unconfigured-domain.com".to_string(),
            from_name: None,
            to: vec!["recipient@test.com".to_string()],
            cc: None,
            bcc: None,
            reply_to: None,
            subject: "Test".to_string(),
            html: Some("<p>Test</p>".to_string()),
            text: None,
            headers: None,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
            tags: None,
            track_opens: false,
            track_clicks: false,
        };

        let result = email_service.send(request).await;

        // Email should be captured (Mailhog mode), not an error
        assert!(result.is_ok());
        let response = result.unwrap();
        assert_eq!(response.status, "captured");
    }

    async fn kept_files(db: &TestDatabase, email_id: Uuid) -> u64 {
        use temps_entities::email_attachment_contents;
        email_attachment_contents::Entity::find()
            .filter(email_attachment_contents::Column::EmailId.eq(email_id))
            .count(db.db.as_ref())
            .await
            .expect("count kept files")
    }

    #[tokio::test]
    async fn a_captured_email_keeps_its_files_for_a_resend_until_they_are_deleted() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let mut request = test_send_request("with files");
        request.attachments = vec![
            EmailAttachment::new(1, "a.txt", "text/plain", None, "one".into()).unwrap(),
            EmailAttachment::new(2, "b.png", "image/png", Some("b"), "three".into()).unwrap(),
        ];
        let sent = email_service.send(request.clone()).await.expect("captured");
        assert_eq!(sent.status, "captured");

        let stored = email_service.get(sent.id).await.expect("history row");
        assert_eq!(
            attachment_store::load(db.db.as_ref(), &stored)
                .await
                .expect("kept files"),
            request.attachments
        );
        let described = attachment_store::described(&stored).expect("described files");
        assert_eq!(
            described
                .iter()
                .map(|f| (f.filename.as_str(), f.size_bytes))
                .collect::<Vec<_>>(),
            [("a.txt", 3), ("b.png", 5)]
        );

        // Captured again: the files stay for the next attempt.
        let again = email_service.resend(sent.id).await.expect("resend");
        assert_eq!(again.status, "captured");
        assert_eq!(kept_files(&db, sent.id).await, 2);

        db.db
            .execute(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "UPDATE email_attachment_contents \
                     SET created_at = now() - interval '8 days' WHERE email_id = '{}'",
                    sent.id
                ),
            ))
            .await
            .expect("age the files");
        assert_eq!(
            attachment_store::sweep(db.db.as_ref())
                .await
                .expect("sweep"),
            2
        );
        let refused = email_service
            .resend(sent.id)
            .await
            .expect_err("files are gone");
        assert!(
            matches!(refused, EmailError::NotResendable { .. })
                && refused.to_string().contains("attached files are gone"),
            "{refused}"
        );
        assert_eq!(
            email_service
                .get(sent.id)
                .await
                .expect("history row")
                .status,
            "captured",
            "a refused resend must not touch the email"
        );
    }

    /// A resend holds its files in memory until the provider has them.
    #[tokio::test]
    async fn a_resend_with_files_keeps_its_place_until_the_delivery_ends() {
        use sea_orm::TransactionTrait;
        let Some((db, email_service, provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let provider = create_test_provider(&provider_service).await;
        create_test_domain(&db.db, provider.id, "test-pending.example.com").await;
        let mut request = test_send_request("with files");
        request.attachments =
            vec![EmailAttachment::new(1, "a.txt", "text/plain", None, "one".into()).unwrap()];
        let sent = email_service.send(request).await.expect("captured");
        // Attaches the domain, so the next resend only asks for it while
        // delivering.
        email_service.resend(sent.id).await.expect("resend");
        assert_eq!(email_service.large_sends.available_permits(), 4);

        // Delivery stops where it looks up the sender's domain.
        let blocker = db.db.begin().await.expect("transaction");
        blocker
            .execute_unprepared("LOCK TABLE email_domains IN ACCESS EXCLUSIVE MODE")
            .await
            .expect("lock");
        let resend = tokio::spawn({
            let service = email_service.clone();
            async move { service.resend(sent.id).await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while email_service.get(sent.id).await.expect("row").status != "queued" {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the resend was claimed");
        assert_eq!(email_service.large_sends.available_permits(), 3);

        blocker.rollback().await.expect("unlock");
        let resent = resend.await.expect("task").expect("resend");
        assert_eq!(resent.status, "captured");
        assert_eq!(email_service.large_sends.available_permits(), 4);
    }

    /// One resend captured the email again; before it keeps the files,
    /// another delivers the email and drops them.
    #[tokio::test]
    async fn files_are_not_kept_once_another_resend_delivered_the_email() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let email_id = insert_email(&db.db, "captured", None).await;

        let delivering = db.db.begin().await.expect("transaction");
        emails::Entity::update_many()
            .col_expr(emails::Column::Status, Expr::value("sent"))
            .filter(emails::Column::Id.eq(email_id))
            .exec(&delivering)
            .await
            .expect("deliver");
        let mut captured_again = tokio::spawn({
            let service = email_service.clone();
            async move {
                let files =
                    [EmailAttachment::new(1, "a.txt", "text/plain", None, "one".into()).unwrap()];
                service
                    .settle_attachments(email_id, "captured", &files)
                    .await;
            }
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut captured_again)
                .await
                .is_err(),
            "the files were settled without waiting for the delivery"
        );
        delivering.commit().await.expect("commit");
        captured_again.await.expect("task");
        assert_eq!(kept_files(&db, email_id).await, 0);
    }

    /// The hourly sweep deletes the files while a resend holds them in
    /// memory; the resend is captured again and writes them back.
    #[tokio::test]
    async fn a_resend_that_overlaps_the_sweep_does_not_extend_the_retention() {
        use temps_entities::email_attachment_contents;
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let files = [EmailAttachment::new(1, "a.txt", "text/plain", None, "one".into()).unwrap()];
        for (age_days, kept) in [(attachment_store::KEPT_DAYS - 1, 1), (8, 0)] {
            let email_id = insert_email(&db.db, "captured", None).await;
            let recorded_at = fence_token(Utc::now() - chrono::Duration::days(age_days));
            emails::Entity::update_many()
                .col_expr(emails::Column::CreatedAt, Expr::value(recorded_at))
                .filter(emails::Column::Id.eq(email_id))
                .exec(db.db.as_ref())
                .await
                .expect("age the email");

            // Nothing is kept any more by the time the resend settles.
            email_service
                .settle_attachments(email_id, "captured", &files)
                .await;

            let rows = email_attachment_contents::Entity::find()
                .filter(email_attachment_contents::Column::EmailId.eq(email_id))
                .all(db.db.as_ref())
                .await
                .expect("kept files");
            assert_eq!(rows.len(), kept, "email of {age_days} days");
            for row in rows {
                assert_eq!(row.created_at, recorded_at, "the retention started again");
            }
        }
    }

    /// The provider answered about a project email and the answer cannot be
    /// saved. Its files go if it may have been delivered, and stay if not.
    #[tokio::test]
    async fn a_project_delivery_that_could_not_be_recorded_still_settles_the_files() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let project_id = insert_test_project(&db, "email-unrecorded").await;
        db.db
            .execute_unprepared(
                "CREATE FUNCTION refuse_outcome() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN RAISE EXCEPTION 'disk full'; END $$; \
                 CREATE TRIGGER refuse_outcome BEFORE UPDATE ON emails FOR EACH ROW \
                 WHEN (OLD.status = 'sending') EXECUTE FUNCTION refuse_outcome();",
            )
            .await
            .expect("trigger");
        let files = [EmailAttachment::new(1, "a.txt", "text/plain", None, "one".into()).unwrap()];
        let accepted = ProviderDeliveryOutcome::Accepted(crate::providers::SendEmailResponse {
            message_id: "provider-message-1".to_string(),
        });
        let unknown = ProviderDeliveryOutcome::Unknown("provider timed out".to_string());
        let rejected = ProviderDeliveryOutcome::Rejected(EmailError::SendFailed {
            provider: "mock".to_string(),
            retryable: false,
            may_have_accepted: false,
            message: "mailbox unavailable".to_string(),
        });

        for (answer, delivered) in [
            (accepted, Some("sent")),
            (unknown, Some("delivery_unknown")),
            (rejected, None),
        ] {
            let email_id = insert_email(&db.db, "captured", None).await;
            emails::Entity::update_many()
                .col_expr(emails::Column::ProjectId, Expr::value(project_id))
                .filter(emails::Column::Id.eq(email_id))
                .exec(db.db.as_ref())
                .await
                .expect("project");
            email_idempotency_keys::ActiveModel {
                project_id: Set(project_id),
                idempotency_key: Set(email_id.to_string()),
                payload_hash: Set("fixture-payload-hash".to_string()),
                email_id: Set(email_id),
                lease_expires_at: Set(Utc::now() - chrono::Duration::seconds(1)),
                ..Default::default()
            }
            .insert(db.db.as_ref())
            .await
            .expect("claim");
            email_service
                .settle_attachments(email_id, "captured", &files)
                .await;
            assert_eq!(kept_files(&db, email_id).await, 1);
            let DeliveryClaim::Acquired(token) = email_service
                .claim_project_email_delivery(
                    &email_service.get(email_id).await.unwrap(),
                    None,
                    serde_json::json!([]),
                )
                .await
                .expect("claim the delivery")
            else {
                panic!("a captured email must be claimable");
            };

            let result = email_service
                .finalize_project_email_delivery(email_id, token, answer, record(None, 1))
                .await;

            let outcome = outcome_for_files(&result);
            assert_eq!(outcome, delivered.map(|status| (email_id, status)));
            match delivered {
                Some(status) => {
                    email_service
                        .settle_attachments(email_id, status, &files)
                        .await;
                    assert_eq!(kept_files(&db, email_id).await, 0, "{status}");
                }
                None => {
                    assert!(
                        matches!(
                            &result,
                            Err(EmailError::DeliveryRejectionNotRecorded { rejection, .. })
                                if rejection.contains("mailbox unavailable")
                        ),
                        "{result:?}"
                    );
                    assert_eq!(kept_files(&db, email_id).await, 1);
                }
            }
        }
    }

    #[test]
    fn files_are_dropped_after_a_delivery_that_could_not_be_recorded() {
        let email_id = Uuid::new_v4();
        for outcome in ["sent", "delivery_unknown"] {
            let result = Err(EmailError::DeliveryOutcomeNotRecorded {
                email_id,
                outcome: outcome.to_string(),
                reason: "connection reset".to_string(),
            });
            assert_eq!(outcome_for_files(&result), Some((email_id, outcome)));
        }
        // Not delivered, so a resend still needs them.
        let rejected = Err(EmailError::DeliveryRejectionNotRecorded {
            email_id,
            rejection: "mailbox unavailable".to_string(),
            reason: "connection reset".to_string(),
        });
        assert_eq!(outcome_for_files(&rejected), None);
    }

    /// A long text costs as much memory as a file of its size.
    #[tokio::test]
    async fn a_resend_with_a_large_body_or_files_takes_a_place() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let email_id = insert_email(&db.db, "captured", None).await;
        // Leaves some room for the subject and the recipients, which count too.
        let half = "x".repeat(SMALL_SEND_BYTES as usize / 2 - 512);
        let more = "y".repeat(1024);
        for (html, text, files, large) in [
            (None, None, None, false),
            (Some(half.clone()), Some(half.clone()), None, false),
            (
                Some(half.clone()),
                Some(format!("{half}{more}")),
                None,
                true,
            ),
            (None, None, Some(serde_json::json!([])), true),
        ] {
            emails::Entity::update_many()
                .col_expr(emails::Column::HtmlBody, Expr::value(html))
                .col_expr(emails::Column::TextBody, Expr::value(text))
                .col_expr(emails::Column::Attachments, Expr::value(files))
                .filter(emails::Column::Id.eq(email_id))
                .exec(db.db.as_ref())
                .await
                .expect("content");
            let email = email_service.get(email_id).await.expect("email");
            let outline = email_service.outline(email_id).await.expect("outline");
            assert_eq!(outline.is_large(), large);
            assert_eq!(outline.email, without_content(email));
        }
        assert!(matches!(
            email_service.outline(Uuid::new_v4()).await,
            Err(EmailError::EmailNotFound(_))
        ));
    }

    /// What [`EmailService::outline`] reads of `email`.
    fn without_content(email: emails::Model) -> emails::Model {
        emails::Model {
            to_addresses: serde_json::json!([]),
            cc_addresses: None,
            bcc_addresses: None,
            subject: String::new(),
            html_body: None,
            tracked_html_body: None,
            text_body: None,
            headers: None,
            tags: None,
            ..email
        }
    }

    /// Any field a sender fills in can be as long as the request allows, not
    /// only the texts.
    #[tokio::test]
    async fn a_resend_with_another_large_field_takes_a_place_too() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let long = "x".repeat(SMALL_SEND_BYTES as usize + 1);
        for (column, value) in [
            (emails::Column::Subject, Expr::value(long.clone())),
            (
                emails::Column::Headers,
                Expr::value(serde_json::json!({ "X-Temps-Note": long })),
            ),
            (emails::Column::Tags, Expr::value(serde_json::json!([long]))),
            (
                emails::Column::ToAddresses,
                Expr::value(serde_json::json!([format!("{long} <a@example.com>")])),
            ),
        ] {
            let email_id = insert_email(&db.db, "captured", None).await;
            emails::Entity::update_many()
                .col_expr(column, value)
                .filter(emails::Column::Id.eq(email_id))
                .exec(db.db.as_ref())
                .await
                .expect("content");
            let email = email_service.get(email_id).await.expect("email");
            let outline = email_service.outline(email_id).await.expect("outline");
            assert!(outline.is_large(), "{column:?} is not counted");
            assert_eq!(outline.email, without_content(email), "{column:?} is read");
        }

        // The one tag that decides whether an email can be resent is kept.
        let withheld = insert_email(&db.db, "captured", None).await;
        emails::Entity::update_many()
            .col_expr(
                emails::Column::Tags,
                Expr::value(serde_json::json!(["other", WITHHELD_TAG])),
            )
            .filter(emails::Column::Id.eq(withheld))
            .exec(db.db.as_ref())
            .await
            .expect("tags");
        let outline = email_service.outline(withheld).await.expect("outline");
        assert_eq!(outline.email.tags, Some(serde_json::json!([WITHHELD_TAG])));
        assert!(ensure_resendable(&outline.email, Utc::now()).is_err());
    }

    #[tokio::test]
    async fn only_an_email_that_can_be_resent_keeps_its_files() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let files = [EmailAttachment::new(1, "a.txt", "text/plain", None, "one".into()).unwrap()];

        // Its recipients and content are withheld, so its files are too.
        let mut request = test_send_request("withheld");
        request.attachments = files.to_vec();
        let withheld = email_service
            .send_without_history(request)
            .await
            .expect("captured");
        assert_eq!(kept_files(&db, withheld.id).await, 0);
        let stored = email_service.get(withheld.id).await.expect("history row");
        assert_eq!(stored.attachments, None);

        // Delivered since: the sweep takes what was left behind, whatever
        // its age, and leaves the files of another email alone.
        let delivered = insert_email(&db.db, "sent", None).await;
        let captured = insert_email(&db.db, "captured", None).await;
        let suppressed = insert_email(&db.db, "captured", Some(SUPPRESSED_RECIPIENTS_ERROR)).await;
        for email_id in [delivered, captured, suppressed] {
            let transaction = db.db.begin().await.expect("transaction");
            assert!(
                attachment_store::keep(&transaction, email_id, Utc::now(), &files)
                    .await
                    .expect("keep")
            );
            transaction.commit().await.expect("commit");
        }
        assert_eq!(
            attachment_store::sweep(db.db.as_ref())
                .await
                .expect("sweep"),
            1
        );
        assert_eq!(kept_files(&db, delivered).await, 0);
        assert_eq!(kept_files(&db, captured).await, 1);
        assert_eq!(kept_files(&db, suppressed).await, 1);

        // Its recipient was suppressed since, or it was delivered.
        for (id, status) in [(suppressed, "captured"), (captured, "sent")] {
            email_service.settle_attachments(id, status, &files).await;
            assert_eq!(kept_files(&db, id).await, 0, "{status}");
        }
    }

    #[tokio::test]
    async fn an_email_sent_without_history_keeps_no_recipient_or_link_and_cannot_be_resent() {
        let Some((_db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let link = "https://status.example.test/unsubscribe/0123456789abcdef";
        let request = SendEmailRequest {
            from: "status@unconfigured-domain.com".to_string(),
            from_name: Some("Example status".to_string()),
            to: vec!["subscriber@test.com".to_string()],
            cc: None,
            bcc: None,
            reply_to: None,
            subject: "Incident update".to_string(),
            html: Some(format!("<a href=\"{link}\">Unsubscribe</a>")),
            text: Some(format!("Unsubscribe: {link}")),
            headers: None,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
            tags: Some(vec!["status-page".to_string()]),
            track_opens: true,
            track_clicks: true,
        };

        let response = email_service
            .send_without_history(request)
            .await
            .expect("send");
        let stored = email_service.get(response.id).await.expect("history row");
        let row = serde_json::to_string(&(
            &stored.to_addresses,
            &stored.html_body,
            &stored.tracked_html_body,
            &stored.text_body,
        ))
        .expect("row json");
        assert!(!row.contains("subscriber@test.com"), "{row}");
        assert!(!row.contains("unsubscribe/"), "{row}");
        assert_eq!(stored.to_addresses, serde_json::json!([WITHHELD_RECIPIENT]));
        assert_eq!(stored.text_body.as_deref(), Some(WITHHELD_BODY));
        assert!(!stored.track_opens && !stored.track_clicks);
        assert_eq!(
            stored.tags,
            Some(serde_json::json!(["status-page", WITHHELD_TAG]))
        );

        let resend = email_service.resend(response.id).await;
        assert!(
            matches!(resend, Err(EmailError::NotResendable { .. })),
            "{resend:?}"
        );
    }

    #[tokio::test]
    async fn test_list_emails_with_filters() {
        let Some((_db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        // Test filtering by domain_id
        let options = ListEmailsOptions {
            domain_id: Some(999),
            ..Default::default()
        };
        let (emails, total) = email_service.list(options).await.unwrap();

        assert!(emails.is_empty());
        assert_eq!(total, 0);

        // Test filtering by status
        let options = ListEmailsOptions {
            status: Some("sent".to_string()),
            ..Default::default()
        };
        let (emails, total) = email_service.list(options).await.unwrap();

        assert!(emails.is_empty());
        assert_eq!(total, 0);
    }

    /// Emails addressed to a domain whose provider is inactive must be
    /// captured without any provider call.
    #[tokio::test]
    async fn inactive_provider_captures_without_calling_send() {
        let Some((db, email_service, provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        // Create a provider and immediately deactivate it.
        let provider = create_test_provider(&provider_service).await;
        db.db
            .execute(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "UPDATE email_providers SET is_active = false WHERE id = {}",
                    provider.id
                ),
            ))
            .await
            .unwrap();

        // Create a verified domain pointing at the inactive provider.
        let domain_name = format!("inactive-provider-{}.example.test", uuid::Uuid::new_v4());
        let domain = create_test_domain(&db.db, provider.id, &domain_name).await;
        db.db
            .execute(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "UPDATE email_domains SET status = 'verified' WHERE id = {}",
                    domain.id
                ),
            ))
            .await
            .unwrap();

        let request = SendEmailRequest {
            from: format!("sender@{domain_name}"),
            from_name: None,
            to: vec!["recipient@example.test".to_string()],
            cc: None,
            bcc: None,
            reply_to: None,
            subject: "inactive provider test".to_string(),
            html: None,
            text: Some("body".to_string()),
            headers: None,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
            tags: None,
            track_opens: false,
            track_clicks: false,
        };

        let response = email_service.send(request).await.unwrap();
        assert_eq!(
            response.status, "captured",
            "emails must be captured when the provider is inactive"
        );
    }

    /// A retryable error on the first attempt followed by success on the second
    /// must record `status = sent` and `attempt_count = 2`.
    #[tokio::test]
    async fn retryable_error_then_success_records_attempt_count_two() {
        let Some((db, email_service, provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        // We test send_with_retry directly (unit style, no real provider I/O)
        // and then verify the persisted attempt_count via finalize_unfenced_delivery.
        let provider = create_test_provider(&provider_service).await;
        let domain_name = format!("retry-success-{}.example.test", uuid::Uuid::new_v4());
        let domain = create_test_domain(&db.db, provider.id, &domain_name).await;
        db.db
            .execute(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "UPDATE email_domains SET status = 'verified' WHERE id = {}",
                    domain.id
                ),
            ))
            .await
            .unwrap();

        // Insert an email row directly so we can call finalize_unfenced_delivery.
        let email_id = uuid::Uuid::new_v4();
        emails::ActiveModel {
            id: Set(email_id),
            from_address: Set(format!("sender@{domain_name}")),
            to_addresses: Set(serde_json::json!(["recipient@example.test"])),
            subject: Set("retry attempt count test".to_string()),
            status: Set("queued".to_string()),
            track_opens: Set(false),
            track_clicks: Set(false),
            open_count: Set(0),
            click_count: Set(0),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let email_model = emails::Entity::find_by_id(email_id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();

        // Use a scripted mock so we don't need a live provider.
        let mock = MockEmailProvider::new().with_scripted_responses([
            MockSendResult::Fail { retryable: true },
            MockSendResult::Succeed,
        ]);
        let (outcome, attempt_count) = send_with_retry(&mock, &test_provider_send_request()).await;
        assert!(matches!(outcome, ProviderDeliveryOutcome::Accepted(_)));
        assert_eq!(attempt_count, 2);

        email_service
            .finalize_unfenced_delivery(
                email_model,
                outcome,
                record(Some(provider.id), attempt_count as i32),
                None,
            )
            .await
            .unwrap();

        let stored = emails::Entity::find_by_id(email_id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, "sent");
        assert_eq!(stored.attempt_count, Some(2));
        assert_eq!(stored.provider_id, Some(provider.id));
    }

    /// A non-retryable rejection on the first attempt must record
    /// `status = captured` and `attempt_count = 1`.
    #[tokio::test]
    async fn non_retryable_rejection_records_attempt_count_one() {
        let Some((db, email_service, provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        let provider = create_test_provider(&provider_service).await;
        let domain_name = format!("non-retry-reject-{}.example.test", uuid::Uuid::new_v4());
        let domain = create_test_domain(&db.db, provider.id, &domain_name).await;
        db.db
            .execute(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "UPDATE email_domains SET status = 'verified' WHERE id = {}",
                    domain.id
                ),
            ))
            .await
            .unwrap();

        let email_id = uuid::Uuid::new_v4();
        emails::ActiveModel {
            id: Set(email_id),
            from_address: Set(format!("sender@{domain_name}")),
            to_addresses: Set(serde_json::json!(["recipient@example.test"])),
            subject: Set("non-retryable rejection test".to_string()),
            status: Set("queued".to_string()),
            track_opens: Set(false),
            track_clicks: Set(false),
            open_count: Set(0),
            click_count: Set(0),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let email_model = emails::Entity::find_by_id(email_id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();

        let mock = MockEmailProvider::new()
            .with_scripted_responses([MockSendResult::Fail { retryable: false }]);
        let (outcome, attempt_count) = send_with_retry(&mock, &test_provider_send_request()).await;
        assert!(matches!(outcome, ProviderDeliveryOutcome::Rejected(_)));
        assert_eq!(attempt_count, 1);

        email_service
            .finalize_unfenced_delivery(
                email_model,
                outcome,
                record(Some(provider.id), attempt_count as i32),
                None,
            )
            .await
            .unwrap();

        let stored = emails::Entity::find_by_id(email_id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, "captured");
        assert_eq!(stored.attempt_count, Some(1));
        assert_eq!(stored.provider_id, Some(provider.id));
    }

    /// `ProviderDeliveryUnknown` must produce `delivery_unknown` and
    /// `attempt_count = 1`; the provider must not be called twice.
    #[tokio::test]
    async fn delivery_unknown_records_attempt_count_one_and_is_not_retried() {
        let Some((db, email_service, provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        let provider = create_test_provider(&provider_service).await;
        let domain_name = format!("unknown-outcome-{}.example.test", uuid::Uuid::new_v4());
        let domain = create_test_domain(&db.db, provider.id, &domain_name).await;
        db.db
            .execute(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "UPDATE email_domains SET status = 'verified' WHERE id = {}",
                    domain.id
                ),
            ))
            .await
            .unwrap();

        let email_id = uuid::Uuid::new_v4();
        emails::ActiveModel {
            id: Set(email_id),
            from_address: Set(format!("sender@{domain_name}")),
            to_addresses: Set(serde_json::json!(["recipient@example.test"])),
            subject: Set("delivery unknown test".to_string()),
            status: Set("queued".to_string()),
            track_opens: Set(false),
            track_clicks: Set(false),
            open_count: Set(0),
            click_count: Set(0),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let email_model = emails::Entity::find_by_id(email_id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();

        let mock = MockEmailProvider::new().with_scripted_responses([MockSendResult::Unknown]);
        let (outcome, attempt_count) = send_with_retry(&mock, &test_provider_send_request()).await;
        assert!(matches!(outcome, ProviderDeliveryOutcome::Unknown(_)));
        assert_eq!(attempt_count, 1);
        assert_eq!(
            mock.send_call_count(),
            1,
            "unknown outcome must never retry"
        );

        email_service
            .finalize_unfenced_delivery(
                email_model,
                outcome,
                record(Some(provider.id), attempt_count as i32),
                None,
            )
            .await
            .unwrap();

        let stored = emails::Entity::find_by_id(email_id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, "delivery_unknown");
        assert_eq!(stored.attempt_count, Some(1));
    }

    // ============================================
    // Resend
    // ============================================

    async fn insert_email(
        db: &Arc<sea_orm::DatabaseConnection>,
        status: &str,
        error_message: Option<&str>,
    ) -> Uuid {
        let email_id = Uuid::new_v4();
        emails::ActiveModel {
            id: Set(email_id),
            from_address: Set("sender@test-pending.example.com".to_string()),
            to_addresses: Set(serde_json::json!(["recipient@test.com"])),
            subject: Set(format!("resend {status}")),
            text_body: Set(Some("body".to_string())),
            status: Set(status.to_string()),
            error_message: Set(error_message.map(str::to_string)),
            track_opens: Set(false),
            track_clicks: Set(false),
            open_count: Set(0),
            click_count: Set(0),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        email_id
    }

    #[tokio::test]
    async fn resend_refuses_emails_that_must_not_be_delivered_again() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        let suppressed =
            format!("{SUPPRESSED_RECIPIENTS_ERROR} (previous hard bounce or complaint)");
        for (status, error_message) in [
            ("sent", None),
            ("delivery_unknown", Some("Provider outcome unknown")),
            ("sending", None),
            ("queued", None),
            ("captured", Some(suppressed.as_str())),
        ] {
            let email_id = insert_email(&db.db, status, error_message).await;

            let result = email_service.resend(email_id).await;

            assert!(
                matches!(
                    &result,
                    Err(EmailError::NotResendable { email_id: id, status: s, .. })
                        if *id == email_id && s == status
                ),
                "{status} must not be resendable, got {result:?}"
            );
            let stored = email_service.get(email_id).await.unwrap();
            assert_eq!(
                stored.status, status,
                "a refused resend must not touch the email"
            );
        }

        let missing = email_service.resend(Uuid::new_v4()).await;
        assert!(matches!(missing, Err(EmailError::EmailNotFound(_))));
    }

    #[tokio::test]
    async fn resend_recaptures_in_place_while_the_domain_is_still_pending() {
        let Some((db, email_service, provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let provider = create_test_provider(&provider_service).await;
        let domain = create_test_domain(&db.db, provider.id, "test-pending.example.com").await;

        let first = email_service
            .send(test_send_request("captured first"))
            .await
            .unwrap();
        assert_eq!(first.status, "captured");

        let resent = email_service.resend(first.id).await.unwrap();

        assert_eq!(resent.id, first.id, "a resend must reuse the same email");
        assert_eq!(resent.status, "captured");
        let stored = email_service.get(first.id).await.unwrap();
        assert_eq!(stored.domain_id, Some(domain.id));
        assert!(stored
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("not verified")));
        let count = emails::Entity::find().count(db.db.as_ref()).await.unwrap();
        assert_eq!(count, 1, "a resend must not record a second email");
    }

    #[tokio::test]
    async fn resend_refuses_an_email_whose_stored_headers_can_no_longer_be_sent() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let email_id = insert_email(&db.db, "captured", Some("Domain not verified")).await;
        // Recorded before custom headers were restricted to X-Temps-*.
        emails::Entity::update_many()
            .col_expr(
                emails::Column::Headers,
                Expr::value(serde_json::json!({ "List-Unsubscribe": "<https://example.com/u>" })),
            )
            .filter(emails::Column::Id.eq(email_id))
            .exec(db.db.as_ref())
            .await
            .unwrap();

        let result = email_service.resend(email_id).await;

        assert!(
            matches!(
                &result,
                Err(EmailError::NotResendable { email_id: id, reason, .. })
                    if *id == email_id && reason.contains("headers")
            ),
            "got {result:?}"
        );
        let stored = email_service.get(email_id).await.unwrap();
        assert_eq!(
            stored.status, "captured",
            "a refused resend must not claim the email"
        );
        assert_eq!(stored.error_message.as_deref(), Some("Domain not verified"));
    }

    /// Insert an email holding a live resend claim, exactly as
    /// `resend_without_project` leaves it.
    async fn insert_claimed_email(db: &Arc<sea_orm::DatabaseConnection>) -> (Uuid, ResendClaim) {
        let email_id = insert_email(db, "queued", None).await;
        let claim = ResendClaim {
            status: "queued",
            token: fence_token(Utc::now()),
        };
        emails::Entity::update_many()
            .col_expr(emails::Column::SentAt, Expr::value(claim.token))
            .filter(emails::Column::Id.eq(email_id))
            .exec(db.as_ref())
            .await
            .unwrap();
        (email_id, claim)
    }

    #[tokio::test]
    async fn a_failed_resend_returns_its_claim_to_captured_with_the_original_reason() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let failure = EmailError::Validation("simulated delivery failure".to_string());

        let (claimed, claim) = insert_claimed_email(&db.db).await;
        email_service
            .release_failed_resend(
                claimed,
                &ResendAttempt::new(claim),
                Some("Domain not verified".to_string()),
                &failure,
            )
            .await;
        let stored = email_service.get(claimed).await.unwrap();
        assert_eq!(
            stored.status, "captured",
            "a failed resend must not strand the email in queued"
        );
        assert_eq!(
            stored.error_message.as_deref(),
            Some("Domain not verified"),
            "the original capture reason must survive a failed resend"
        );
        assert!(
            ensure_resendable(&stored, Utc::now()).is_ok(),
            "the email must stay resendable"
        );

        // Without an original reason, the failure itself is recorded.
        let (unexplained, claim) = insert_claimed_email(&db.db).await;
        email_service
            .release_failed_resend(unexplained, &ResendAttempt::new(claim), None, &failure)
            .await;
        let stored = email_service.get(unexplained).await.unwrap();
        assert_eq!(stored.status, "captured");
        assert!(stored
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("simulated delivery failure")));

        // An outcome that was already recorded is never overwritten.
        let (sent, claim) = insert_claimed_email(&db.db).await;
        emails::Entity::update_many()
            .col_expr(emails::Column::Status, Expr::value("sent"))
            .filter(emails::Column::Id.eq(sent))
            .exec(db.db.as_ref())
            .await
            .unwrap();
        email_service
            .release_failed_resend(
                sent,
                &ResendAttempt::new(claim),
                Some("Domain not verified".to_string()),
                &failure,
            )
            .await;
        let stored = email_service.get(sent).await.unwrap();
        assert_eq!(stored.status, "sent");
        assert_eq!(stored.error_message, None);
    }

    #[tokio::test]
    async fn a_resend_whose_claim_was_taken_over_neither_delivers_nor_overwrites() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let failure = EmailError::Validation("simulated delivery failure".to_string());
        let accepted = || {
            ProviderDeliveryOutcome::Accepted(crate::providers::SendEmailResponse {
                message_id: "provider-message-1".to_string(),
            })
        };

        // A first resend stalls past its lease, and a second one takes over.
        let (email_id, stalled) = insert_claimed_email(&db.db).await;
        let owner = ResendClaim {
            status: "queued",
            token: stalled.token + chrono::Duration::seconds(DELIVERY_LEASE_SECONDS + 1),
        };
        emails::Entity::update_many()
            .col_expr(emails::Column::SentAt, Expr::value(owner.token))
            .filter(emails::Column::Id.eq(email_id))
            .exec(db.db.as_ref())
            .await
            .unwrap();

        // The stalled attempt can no longer reach the provider...
        let refused = email_service
            .begin_resend_delivery(email_id, stalled, serde_json::json!([]))
            .await;
        assert!(
            matches!(refused, Err(EmailError::NotResendable { .. })),
            "a resend that lost its claim must not start delivery, got {refused:?}"
        );
        // ...record a capture...
        let mut capture: emails::ActiveModel = email_service.get(email_id).await.unwrap().into();
        capture.status = Set("captured".to_string());
        capture.error_message = Set(Some("Domain not verified".to_string()));
        let refused = email_service
            .save_capture(email_id, capture, Some(stalled))
            .await;
        assert!(
            matches!(refused, Err(EmailError::NotResendable { .. })),
            "a resend that lost its claim must not record a capture, got {refused:?}"
        );
        // ...or release the claim it no longer owns.
        email_service
            .release_failed_resend(email_id, &ResendAttempt::new(stalled), None, &failure)
            .await;
        let stored = email_service.get(email_id).await.unwrap();
        assert_eq!(stored.status, "queued");
        assert_eq!(stored.sent_at, Some(owner.token));
        assert_eq!(stored.error_message, None);

        // The owner moves on to the provider under a fresh token.
        let sending = email_service
            .begin_resend_delivery(email_id, owner, serde_json::json!([]))
            .await
            .unwrap();
        let model = email_service.get(email_id).await.unwrap();
        assert_eq!(model.status, "sending");
        assert_eq!(model.sent_at, Some(sending.token));

        // A result arriving under any other token is discarded.
        let outdated = ResendClaim {
            status: "sending",
            token: stalled.token,
        };
        let response = email_service
            .finalize_unfenced_delivery(model.clone(), accepted(), record(None, 1), Some(outdated))
            .await
            .unwrap();
        assert_eq!(response.status, "sending");
        let stored = email_service.get(email_id).await.unwrap();
        assert_eq!(stored.status, "sending");
        assert_eq!(stored.provider_message_id, None);

        // The owner's own result is recorded.
        let response = email_service
            .finalize_unfenced_delivery(model, accepted(), record(None, 1), Some(sending))
            .await
            .unwrap();
        assert_eq!(response.status, "sent");
        let stored = email_service.get(email_id).await.unwrap();
        assert_eq!(stored.status, "sent");
        assert_eq!(
            stored.provider_message_id.as_deref(),
            Some("provider-message-1")
        );
    }

    #[tokio::test]
    async fn a_rejected_resend_whose_result_could_not_be_saved_returns_to_captured() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let rejected = |email_id| EmailError::DeliveryRejectionNotRecorded {
            email_id,
            rejection: "mailbox unavailable".to_string(),
            reason: "connection reset".to_string(),
        };

        // The provider rejected the email after the claim moved to `sending`.
        let (email_id, claim) = insert_claimed_email(&db.db).await;
        let attempt = ResendAttempt::new(claim);
        let sending = email_service
            .begin_resend_delivery(email_id, claim, serde_json::json!([]))
            .await
            .unwrap();
        attempt.replace(sending);
        email_service
            .release_failed_resend(
                email_id,
                &attempt,
                Some("Domain not verified".to_string()),
                &rejected(email_id),
            )
            .await;
        let stored = email_service.get(email_id).await.unwrap();
        assert_eq!(
            stored.status, "captured",
            "an email the provider rejected must not stay stuck in sending"
        );
        assert_eq!(
            stored.error_message.as_deref(),
            Some("Send failed: mailbox unavailable")
        );
        assert!(
            ensure_resendable(&stored, Utc::now()).is_ok(),
            "an undelivered email must stay resendable"
        );

        // Any other failure after the provider was contacted leaves a
        // `sending` claim alone: only a definite rejection is known to be
        // undelivered.
        let (email_id, claim) = insert_claimed_email(&db.db).await;
        let attempt = ResendAttempt::new(claim);
        let sending = email_service
            .begin_resend_delivery(email_id, claim, serde_json::json!([]))
            .await
            .unwrap();
        attempt.replace(sending);
        for failure in [
            EmailError::Validation("simulated delivery failure".to_string()),
            EmailError::DeliveryOutcomeNotRecorded {
                email_id,
                outcome: "sent".to_string(),
                reason: "connection reset".to_string(),
            },
        ] {
            email_service
                .release_failed_resend(email_id, &attempt, None, &failure)
                .await;
            let stored = email_service.get(email_id).await.unwrap();
            assert_eq!(stored.status, "sending", "released by {failure:?}");
            assert_eq!(stored.error_message, None);
        }

        // The rejection is reported as such when it cannot be saved.
        let vanished = insert_email(&db.db, "queued", None).await;
        let model = email_service.get(vanished).await.unwrap();
        emails::Entity::delete_by_id(vanished)
            .exec(db.db.as_ref())
            .await
            .unwrap();
        let error = email_service
            .finalize_unfenced_delivery(
                model,
                ProviderDeliveryOutcome::Rejected(EmailError::SendFailed {
                    provider: "mock".to_string(),
                    retryable: false,
                    may_have_accepted: false,
                    message: "mailbox unavailable".to_string(),
                }),
                record(None, 1),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                EmailError::DeliveryRejectionNotRecorded { email_id, rejection, .. }
                    if *email_id == vanished && rejection.contains("mailbox unavailable")
            ),
            "an unsaved rejection must be reported as such, got {error:?}"
        );
    }

    #[tokio::test]
    async fn a_resend_interrupted_after_reaching_the_provider_is_never_taken_over() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        // The provider was being called when the process died, long ago.
        let (email_id, claim) = insert_claimed_email(&db.db).await;
        email_service
            .begin_resend_delivery(email_id, claim, serde_json::json!([]))
            .await
            .unwrap();
        emails::Entity::update_many()
            .col_expr(
                emails::Column::SentAt,
                Expr::value(Utc::now() - chrono::Duration::seconds(DELIVERY_LEASE_SECONDS + 1)),
            )
            .filter(emails::Column::Id.eq(email_id))
            .exec(db.db.as_ref())
            .await
            .unwrap();

        let refused = email_service.resend(email_id).await;
        assert!(
            matches!(
                &refused,
                Err(EmailError::NotResendable { status, reason, .. })
                    if status == "sending" && reason.contains("interrupted after the provider")
            ),
            "an email the provider may hold must not be resent, got {refused:?}"
        );
        assert_eq!(email_service.get(email_id).await.unwrap().status, "sending");
    }

    #[tokio::test]
    async fn a_resend_the_provider_may_have_accepted_is_never_returned_to_captured() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };

        // The provider answered, but the result cannot be saved: the row is
        // gone, so every attempt at the write fails.
        for (outcome, expected) in [
            (
                ProviderDeliveryOutcome::Accepted(crate::providers::SendEmailResponse {
                    message_id: "provider-message-1".to_string(),
                }),
                "sent",
            ),
            (
                ProviderDeliveryOutcome::Unknown("provider timed out".to_string()),
                "delivery_unknown",
            ),
        ] {
            let vanished = insert_email(&db.db, "queued", None).await;
            let model = email_service.get(vanished).await.unwrap();
            emails::Entity::delete_by_id(vanished)
                .exec(db.db.as_ref())
                .await
                .unwrap();
            let error = email_service
                .finalize_unfenced_delivery(model, outcome, record(None, 1), None)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    &error,
                    EmailError::DeliveryOutcomeNotRecorded { email_id, outcome, .. }
                        if *email_id == vanished && outcome == expected
                ),
                "an unsaved '{expected}' result must be reported as such, got {error:?}"
            );
        }

        // A live resend claim whose delivery ended that way keeps its claim.
        let (claimed, claim) = insert_claimed_email(&db.db).await;
        let unrecorded = EmailError::DeliveryOutcomeNotRecorded {
            email_id: claimed,
            outcome: "sent".to_string(),
            reason: "connection reset".to_string(),
        };
        email_service
            .release_failed_resend(
                claimed,
                &ResendAttempt::new(claim),
                Some("Domain not verified".to_string()),
                &unrecorded,
            )
            .await;
        let stored = email_service.get(claimed).await.unwrap();
        assert_eq!(
            stored.status, "queued",
            "an email the provider accepted must not reappear as an undelivered capture"
        );
        assert_eq!(stored.error_message, None);
        assert!(
            matches!(
                email_service.resend(claimed).await,
                Err(EmailError::NotResendable { .. })
            ),
            "it must not be resendable while its claim is live"
        );
    }

    #[tokio::test]
    async fn resend_recovers_a_claim_abandoned_by_a_crash_once_its_lease_lapses() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let set_started = |email_id: Uuid, started: chrono::DateTime<Utc>| {
            let db = db.db.clone();
            async move {
                emails::Entity::update_many()
                    .col_expr(emails::Column::SentAt, Expr::value(started))
                    .filter(emails::Column::Id.eq(email_id))
                    .exec(db.as_ref())
                    .await
                    .unwrap();
            }
        };

        let in_flight = insert_email(&db.db, "queued", None).await;
        set_started(in_flight, Utc::now()).await;
        let refused = email_service.resend(in_flight).await;
        assert!(
            matches!(refused, Err(EmailError::NotResendable { .. })),
            "a resend still inside its lease must not be stolen, got {refused:?}"
        );

        let abandoned = insert_email(&db.db, "queued", None).await;
        set_started(
            abandoned,
            Utc::now() - chrono::Duration::seconds(DELIVERY_LEASE_SECONDS + 1),
        )
        .await;
        let resent = email_service.resend(abandoned).await.unwrap();
        assert_eq!(resent.id, abandoned);
        assert_eq!(resent.status, "captured");
        assert_eq!(
            email_service.get(abandoned).await.unwrap().status,
            "captured"
        );
    }

    #[tokio::test]
    async fn resend_attaches_the_domain_to_a_capture_taken_before_it_existed() {
        let Some((db, email_service, provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let first = email_service
            .send(test_send_request("before the domain"))
            .await
            .unwrap();
        assert_eq!(first.status, "captured");
        assert_eq!(email_service.get(first.id).await.unwrap().domain_id, None);

        let provider = create_test_provider(&provider_service).await;
        let domain = create_test_domain(&db.db, provider.id, "test-pending.example.com").await;
        email_service.resend(first.id).await.unwrap();

        let stored = email_service.get(first.id).await.unwrap();
        assert_eq!(stored.domain_id, Some(domain.id));
    }

    #[tokio::test]
    async fn resend_of_a_project_email_reuses_its_claim_and_respects_the_live_lease() {
        let Some((db, email_service, provider_service, domain_service)) = setup_test_env().await
        else {
            return;
        };
        let provider = create_test_provider(&provider_service).await;
        let domain = create_test_domain(&db.db, provider.id, "test-pending.example.com").await;
        let project_slug = format!("email-project-{}", Uuid::new_v4());
        let project_row = db
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "INSERT INTO projects \
                     (name,repo_name,repo_owner,directory,main_branch,preset,created_at,updated_at,slug) \
                     VALUES ('Email Test','email-test','tests','.','main','python',now(),now(),'{project_slug}') \
                     RETURNING id"
                ),
            ))
            .await
            .unwrap()
            .unwrap();
        let project_id: i32 = project_row.try_get("", "id").unwrap();
        domain_service
            .authorize_project(domain.id, project_id)
            .await
            .unwrap();

        // Every optional field set, so rebuilding the request from the stored
        // email must reproduce the exact idempotency payload hash.
        let mut request = test_send_request("project resend");
        request.cc = Some(vec!["cc@test.com".to_string()]);
        request.reply_to = Some("reply@test.com".to_string());
        request.headers = Some(
            [
                ("X-Temps-B".to_string(), "2".to_string()),
                ("X-Temps-A".to_string(), "1".to_string()),
            ]
            .into_iter()
            .collect(),
        );
        request.tags = Some(vec!["welcome".to_string()]);
        request.in_reply_to = Some("second@example.net".to_string());
        request.references = Some(vec![
            "<first@example.net>".to_string(),
            "second@example.net".to_string(),
        ]);
        let first = email_service
            .send_for_project(request, project_id, "resend-1".into())
            .await
            .unwrap();
        assert_eq!(first.status, "captured");
        let stored = email_service.get(first.id).await.unwrap();
        assert_eq!(stored.in_reply_to.as_deref(), Some("<second@example.net>"));
        assert_eq!(
            stored.reference_ids,
            Some(serde_json::json!([
                "<first@example.net>",
                "<second@example.net>"
            ]))
        );

        let too_soon = email_service.resend(first.id).await;
        assert!(
            matches!(too_soon, Err(EmailError::NotResendable { ref reason, .. }) if reason.contains("try again")),
            "a live delivery lease must not be stolen, got {too_soon:?}"
        );

        email_idempotency_keys::Entity::update_many()
            .col_expr(
                email_idempotency_keys::Column::LeaseExpiresAt,
                Expr::value(Utc::now() - chrono::Duration::seconds(1)),
            )
            .filter(email_idempotency_keys::Column::ProjectId.eq(project_id))
            .exec(db.db.as_ref())
            .await
            .unwrap();
        let resent = email_service.resend(first.id).await.unwrap();

        assert_eq!(resent.id, first.id);
        assert_eq!(resent.status, "captured");
        let count = emails::Entity::find()
            .filter(emails::Column::ProjectId.eq(project_id))
            .count(db.db.as_ref())
            .await
            .unwrap();
        assert_eq!(count, 1, "a resend must not record a second email");
    }

    #[tokio::test]
    async fn successful_delivery_clears_the_error_of_an_earlier_capture() {
        let Some((db, email_service, _provider_service, _domain_service)) = setup_test_env().await
        else {
            return;
        };
        let email_id = insert_email(&db.db, "queued", Some("Domain 'x' not verified")).await;
        let email_model = email_service.get(email_id).await.unwrap();

        let mock = MockEmailProvider::new().with_scripted_responses([MockSendResult::Succeed]);
        let (outcome, attempts) = send_with_retry(&mock, &test_provider_send_request()).await;
        email_service
            .finalize_unfenced_delivery(email_model, outcome, record(None, attempts as i32), None)
            .await
            .unwrap();

        let stored = email_service.get(email_id).await.unwrap();
        assert_eq!(stored.status, "sent");
        assert_eq!(stored.error_message, None);
    }
}
