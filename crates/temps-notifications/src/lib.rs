// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! notifications services and utilities

pub mod digest;
pub mod error;
pub mod plugin;
pub mod routing;
pub mod security_events;
pub mod services;
pub mod telegram;
pub mod vulnerability_notifications;
pub use digest::{DigestSections, DigestService, WeeklyDigestData};
pub use error::NotificationError;
pub use handlers::{configure_routes, NotificationProvidersApiDoc};
pub use plugin::NotificationsPlugin;
pub use routing::*;
pub use services::*;
pub use services::{
    NotificationPreferences, NotificationPreferencesService, NotificationProvider,
    NotificationService,
};
pub use telegram::{TelegramError, TelegramProvider, TELEGRAM_PROVIDER_TYPE};
pub use vulnerability_notifications::VulnerabilityNotificationHandler;
mod handlers;
pub mod types;
