// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The SNS endpoint SES receipt notifications arrive on.
//!
//! Unauthenticated by design: a request is accepted only when its topic is
//! bound to a receiving domain and its SNS signature verifies against an
//! AWS signing certificate. A receipt notification is stored before the
//! answer is 200 and processed off the request path; when it cannot be
//! stored, or the signing certificate cannot be fetched right now, the
//! answer is 503 so SNS retries later.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use temps_email_tracking::errors::EmailTrackingError;
use temps_email_tracking::sns::SnsMessage;
use tracing::{error, info, warn};

use super::InboundAppState;

/// The answer for a notification whose signature did not verify: 503 when
/// the signing certificate was unavailable (SNS retries), 403 otherwise
/// (SNS treats it as permanent).
pub(crate) fn verification_failure_status(error: &EmailTrackingError) -> StatusCode {
    match error {
        EmailTrackingError::SnsCertUnavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::FORBIDDEN,
    }
}

/// Receive an SES receipt notification (SNS)
///
/// Called by Amazon SNS, not by users. Confirms the subscription of a topic
/// bound to a receiving domain and queues receipt notifications.
#[utoipa::path(
    tag = "Email Inbound",
    post,
    path = "/t/webhook/ses-inbound",
    request_body(content = String, content_type = "text/plain", description = "SNS envelope"),
    responses(
        (status = 200, description = "Accepted"),
        (status = 400, description = "Not an SNS envelope"),
        (status = 403, description = "Unknown topic or invalid signature"),
        (status = 503, description = "Not stored, or the signing certificate is unavailable; SNS retries")
    )
)]
pub async fn ses_inbound_webhook(
    State(state): State<Arc<InboundAppState>>,
    body: String,
) -> Response {
    let message: SnsMessage = match serde_json::from_str(&body) {
        Ok(m) => m,
        Err(e) => {
            warn!(error = %e, "Inbound SES webhook: body is not an SNS envelope");
            return StatusCode::BAD_REQUEST.into_response();
        }
    };
    let topic_arn = match state.sns_verifier.validate_topic(&message) {
        Ok(topic) => topic.to_string(),
        Err(e) => {
            warn!(error = %e, "Inbound SES webhook: invalid topic");
            return StatusCode::FORBIDDEN.into_response();
        }
    };
    match state.setup_service.domain_for_topic(&topic_arn).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            warn!(topic_arn = %topic_arn, "Inbound SES webhook: topic is not bound to a receiving domain");
            return StatusCode::FORBIDDEN.into_response();
        }
        Err(e) => {
            error!(topic_arn = %topic_arn, error = %e, "Inbound SES webhook: topic lookup failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    if let Err(e) = state.sns_verifier.verify_signature(&message).await {
        warn!(topic_arn = %topic_arn, error = %e, "Inbound SES webhook: signature verification failed");
        return verification_failure_status(&e).into_response();
    }

    match message.message_type.as_str() {
        "SubscriptionConfirmation" => {
            if let Err(e) = state.sns_verifier.confirm_subscription(&message).await {
                error!(topic_arn = %topic_arn, error = %e, "Inbound SES webhook: subscription confirmation failed");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            if let Err(e) = state
                .setup_service
                .mark_subscription_confirmed(&topic_arn)
                .await
            {
                // The confirmation itself succeeded against AWS.
                error!(topic_arn = %topic_arn, error = %e, "Inbound SES webhook: could not record the confirmation");
            }
            info!(topic_arn = %topic_arn, "Inbound SES webhook: subscription confirmed");
            StatusCode::OK.into_response()
        }
        "Notification" => match state
            .ingest_queue
            .accept(&topic_arn, &message.message_id, &message.message)
            .await
        {
            Ok(()) => StatusCode::OK.into_response(),
            Err(e) => {
                error!(topic_arn = %topic_arn, error = %e, "Inbound SES webhook: could not store the receipt");
                StatusCode::SERVICE_UNAVAILABLE.into_response()
            }
        },
        other => {
            info!(topic_arn = %topic_arn, message_type = other, "Inbound SES webhook: ignored SNS message");
            StatusCode::OK.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unavailable_certificate_is_retried_and_a_bad_signature_is_refused() {
        let unavailable = EmailTrackingError::SnsCertUnavailable {
            url: "https://sns.us-east-1.amazonaws.com/c.pem".into(),
            reason: "timed out".into(),
        };
        assert_eq!(
            verification_failure_status(&unavailable),
            StatusCode::SERVICE_UNAVAILABLE
        );
        let forged = EmailTrackingError::SnsValidation("Signature does not verify".into());
        assert_eq!(verification_failure_status(&forged), StatusCode::FORBIDDEN);
    }
}
