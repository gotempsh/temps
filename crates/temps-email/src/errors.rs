// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Error types for the email service

use thiserror::Error;

#[derive(Error, Debug)]
pub enum EmailError {
    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),

    #[error("Provider not found: {0}")]
    ProviderNotFound(i32),

    #[error("Domain not found: {0}")]
    DomainNotFound(i32),

    #[error("Email not found: {0}")]
    EmailNotFound(String),

    #[error("Domain not verified: {0}")]
    DomainNotVerified(String),

    #[error("Domain '{domain}' already exists for provider {provider_id}")]
    DomainAlreadyExists { domain: String, provider_id: i32 },

    /// The domain's row was removed from Temps, but the provider-side identity
    /// could not be deleted (network failure, revoked credentials, or the
    /// identity-domain mismatch guard rejecting a stale `provider_identity_id`).
    /// Deliberately not rolled back: an unreachable provider must not strand
    /// the local row forever, but the operator still needs to know a manual
    /// cleanup on the provider's side may be required.
    #[error(
        "Domain '{domain}' was removed from Temps, but the provider-side identity could not be \
         deleted and may still exist: {reason}"
    )]
    ProviderCleanupFailed { domain: String, reason: String },

    #[error("Email domain '{domain}' is not authorized for project {project_id}")]
    DomainNotAuthorized { domain: String, project_id: i32 },

    #[error(
        "Email domain '{domain}' (id {domain_id}) uses a {provider_type} provider, which cannot \
         check that project {project_id} controls it, so the project cannot verify it itself: an \
         administrator who has confirmed the domain's owner verifies it under Settings > Email"
    )]
    DomainControlUnprovable {
        domain_id: i32,
        domain: String,
        project_id: i32,
        provider_type: String,
    },

    #[error(
        "Email domain '{domain}' uses {provider_type} provider {provider_id}, which cannot check \
         who controls a domain, so only an instance administrator may put it into use"
    )]
    DomainTrustNeedsAdministrator {
        domain: String,
        provider_id: i32,
        provider_type: String,
    },

    #[error("Project not found: {0}")]
    ProjectNotFound(i32),

    #[error("Idempotency key '{key}' was reused with a different email payload")]
    IdempotencyConflict { key: String },

    /// The email is not in a state that may be delivered again: it was
    /// already sent, the provider may already have accepted it, it is still
    /// being delivered, or its recipients are suppressed.
    #[error("Email {email_id} cannot be resent (status: {status}): {reason}")]
    NotResendable {
        email_id: uuid::Uuid,
        status: String,
        reason: String,
    },

    /// Too many emails with large content are being sent at once; the caller
    /// should wait and repeat the request.
    #[error(
        "{limit} emails with large content are already being sent; this one was not sent. \
         Try again shortly"
    )]
    LargeSendsBusy { limit: usize },

    /// The background task delivering a console resend ended without a
    /// result (it panicked, or the runtime shut down underneath it).
    #[error("Resend of email {email_id} was interrupted: {reason}")]
    ResendInterrupted {
        email_id: uuid::Uuid,
        reason: String,
    },

    /// The provider was handed the email and accepted it, or may have, but
    /// that result could not be saved. The email is not undelivered, and
    /// sending it again could deliver it twice.
    #[error(
        "Email {email_id} was handed to the provider (outcome: {outcome}) but that result \
         could not be recorded: {reason}"
    )]
    DeliveryOutcomeNotRecorded {
        email_id: uuid::Uuid,
        outcome: String,
        reason: String,
    },

    /// The provider definitively rejected the email, but that result could
    /// not be saved. The email was not delivered, so sending it again is safe.
    #[error(
        "Email {email_id} was rejected by the provider ({rejection}) but that result could not \
         be recorded: {reason}"
    )]
    DeliveryRejectionNotRecorded {
        email_id: uuid::Uuid,
        rejection: String,
        reason: String,
    },

    /// Deleting the record would cascade into the receiving domains set up on
    /// it, deleting the mail they stored and leaving their SES receipt rules
    /// accepting mail for a domain Temps no longer knows. Removing receiving
    /// first runs the cleanup that removes those rules.
    #[error(
        "Cannot delete {resource} {id}: it still receives mail for {receiving_domains}. \
         Remove receiving for that domain first (Email > Receiving), which also removes its \
         AWS receipt rule; this deletion would otherwise delete the mail it stored"
    )]
    ReceivingStillConfigured {
        resource: &'static str,
        id: i32,
        receiving_domains: String,
    },

    #[error("Invalid provider type: {0}")]
    InvalidProviderType(String),

    #[error("Provider error: {0}")]
    ProviderError(String),

    /// The provider request may have been accepted, but no definitive response
    /// reached Temps. Retrying this outcome could deliver a duplicate email.
    #[error("Provider delivery outcome is unknown: {0}")]
    ProviderDeliveryUnknown(String),

    #[error("Encryption error: {0}")]
    Encryption(String),

    #[error("Decryption error: {0}")]
    Decryption(String),

    #[error("Validation error: {0}")]
    Validation(String),

    #[error("Configuration error: {0}")]
    Configuration(String),

    #[error("AWS SES error: {0}")]
    AwsSes(String),

    #[error("Scaleway error: {0}")]
    Scaleway(String),

    #[error("Failed to build Scaleway HTTP client")]
    ScalewayClientBuild {
        #[source]
        source: reqwest::Error,
    },

    #[error("SMTP error: {0}")]
    Smtp(String),

    #[error("Serialization error: {0}")]
    Serialization(String),

    #[error("Tracking rewrite failed for email {email_id}: {reason}")]
    TrackingRewrite { email_id: String, reason: String },

    /// A provider answered that it did not accept the message. `retryable`
    /// distinguishes transient throttles (e.g. TooManyRequestsException, 4xx
    /// SMTP reply codes) from permanent rejections (MessageRejected, 5xx SMTP). Only constructed inside each
    /// provider's `send()` method; never used for domain-verification paths.
    ///
    /// `may_have_accepted` says that the answer does not prove it: an error
    /// inside the provider can come after it took the message, and so can an
    /// earlier try of the same call that got no clear answer. Such a message
    /// is never handed to another provider.
    #[error("Provider '{provider}' send rejected: {message}")]
    SendFailed {
        provider: String,
        retryable: bool,
        may_have_accepted: bool,
        message: String,
    },

    /// The domain's own provider and its fallback providers were tried, and
    /// none accepted the message. `answers` says what each of them answered.
    #[error("No email provider accepted it. {answers}")]
    NoProviderAccepted { answers: String },

    #[error("Provider {provider_id} is not a fallback provider of email domain {domain_id}")]
    FallbackNotFound { domain_id: i32, provider_id: i32 },

    /// The provider's API definitively rejected the supplied credentials during
    /// the read-only verification check that runs before persisting a new or
    /// updated provider. This is a client input error, not an internal failure —
    /// the user typed the wrong key, secret, or project ID.
    #[error("Invalid {provider_type} credentials: {reason}")]
    InvalidCredentials {
        provider_type: String,
        reason: String,
    },

    /// A lightweight credential check could not reach the provider's API,
    /// most likely due to a network or DNS issue on the Temps host. The
    /// credentials themselves may be valid. The operator should verify that
    /// the Temps server can reach the provider's API endpoint.
    #[error("Could not reach {provider_type} to verify credentials: {reason}")]
    ProviderUnreachable {
        provider_type: String,
        reason: String,
    },

    /// An external provider call exceeded its deadline. Kept separate from
    /// `ProviderDeliveryUnknown` so the operator sees how long Temps waited
    /// and on what, but carries the same "may have been accepted" caution:
    /// a deadline that fires after the payload left this process cannot prove
    /// the provider did not take it, so callers must never retry it.
    #[error("{provider} did not respond within {timeout_secs}s while {operation}")]
    ProviderTimeout {
        provider: String,
        operation: String,
        timeout_secs: u64,
    },

    /// The provider has no API to perform this operation at all (e.g. SMTP
    /// has no domain-management API to list registered domains against).
    /// Distinct from `ProviderUnreachable` and other transient failures:
    /// retrying can never succeed, so callers must fall back to a manual
    /// path instead of surfacing this as a retryable error.
    #[error("{provider_type} does not support {operation}")]
    UnsupportedOperation {
        provider_type: String,
        operation: String,
    },
}

impl From<serde_json::Error> for EmailError {
    fn from(err: serde_json::Error) -> Self {
        EmailError::Serialization(err.to_string())
    }
}
