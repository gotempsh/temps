// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Email service for Temps
//!
//! This crate provides email sending capabilities through multiple providers:
//! - AWS SES
//! - Scaleway Transactional Email
//!
//! Features:
//! - Domain management with DNS verification (SPF, DKIM)
//! - Email sending with storage
//! - Files attached to sent emails
//! - Provider credential encryption

#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "tests read fixture configuration (database/service URLs) from the environment"
    )
)]
pub mod attachments;
mod custom_headers;
pub mod dns;
pub mod errors;
pub mod handlers;
pub mod plugin;
pub mod providers;
pub mod services;
pub mod threading;

// Re-export main types
pub use errors::EmailError;
pub use plugin::EmailPlugin;
pub use providers::{EmailProvider, EmailProviderType};
pub use services::{
    is_valid_email_syntax, DomainService, EmailService, ProviderService, SuppressionReason,
    SuppressionService, TrackingService, TrackingSetupResult, TrackingSetupService,
    ValidateEmailRequest, ValidateEmailResponse, ValidationService,
};
