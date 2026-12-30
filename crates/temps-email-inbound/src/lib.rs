// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Receiving email through AWS SES.
//!
//! A verified sending domain can also receive: guided setup adds one SES
//! receipt rule that stores every message for the domain in the user's S3
//! bucket and notifies an SNS topic. The notification reaches
//! `/api/t/webhook/ses-inbound`; ingest reads the object, stores the parsed
//! mail for the address's project and publishes `email.received`.

pub mod aws;
pub mod error;
pub mod handlers;
pub mod mime;
pub mod notification;
pub mod plugin;
pub mod services;
mod stored;

pub use error::InboundError;

#[cfg(test)]
mod localstack_tests;
pub use plugin::EmailInboundPlugin;
