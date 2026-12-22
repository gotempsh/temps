// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How long a console session lasts: the range, the default, and what a
//! stored value reads as.

use super::AppSettings;

/// Console session lifetime when none is configured: 7 days.
pub const DEFAULT_SESSION_LIFETIME_HOURS: u32 = 168;
/// Shortest configurable console session: one hour.
pub const SESSION_LIFETIME_HOURS_MIN: u32 = 1;
/// Longest configurable console session: 90 days.
pub const SESSION_LIFETIME_HOURS_MAX: u32 = 90 * 24;

pub(super) fn default_session_lifetime_hours() -> u32 {
    DEFAULT_SESSION_LIFETIME_HOURS
}

/// The lifetime in a settings document that does not parse as a whole.
///
/// It bounds every session issued from here on: reading the 7-day default
/// over an unrelated bad section would hand out sessions far longer than an
/// administrator's limit. A value that is itself unreadable reads as the
/// shortest lifetime.
pub(super) fn stored_hours(document: &serde_json::Value) -> u32 {
    match document.get("session_lifetime_hours") {
        None | Some(serde_json::Value::Null) => DEFAULT_SESSION_LIFETIME_HOURS,
        Some(hours) => hours
            .as_u64()
            .and_then(|hours| u32::try_from(hours).ok())
            .unwrap_or(SESSION_LIFETIME_HOURS_MIN),
    }
}

impl AppSettings {
    /// [`AppSettings::session_lifetime_hours`] within its allowed range, so a
    /// hand-edited row cannot issue sessions that never expire or expire at
    /// once.
    pub fn effective_session_lifetime_hours(&self) -> u32 {
        self.session_lifetime_hours
            .clamp(SESSION_LIFETIME_HOURS_MIN, SESSION_LIFETIME_HOURS_MAX)
    }

    /// Refuse a session lifetime outside its allowed range, naming it.
    pub fn validate_session_lifetime(&self) -> Result<(), String> {
        if (SESSION_LIFETIME_HOURS_MIN..=SESSION_LIFETIME_HOURS_MAX)
            .contains(&self.session_lifetime_hours)
        {
            Ok(())
        } else {
            Err(format!(
                "session_lifetime_hours must be between {SESSION_LIFETIME_HOURS_MIN} and \
                 {SESSION_LIFETIME_HOURS_MAX}; got {}",
                self.session_lifetime_hours
            ))
        }
    }
}
