// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How long a console session lasts, and who needs a second factor to get one.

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

/// The rules for signing in, from settings whose other sections do not all
/// parse; everything else is the default.
///
/// The session lifetime bounds every session issued from here on: reading the
/// 7-day default over an unrelated bad section would hand out sessions far
/// longer than an administrator's limit, so a value that is itself unreadable
/// reads as the shortest lifetime. Nor may such a section switch off the MFA
/// rules.
pub(super) fn readable_sign_in_rules(settings: &serde_json::Value) -> AppSettings {
    let mfa_rule = |name: &str| {
        settings
            .get(name)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or_default()
    };
    AppSettings {
        session_lifetime_hours: match settings.get("session_lifetime_hours") {
            None | Some(serde_json::Value::Null) => default_session_lifetime_hours(),
            Some(hours) => hours
                .as_u64()
                .and_then(|hours| u32::try_from(hours).ok())
                .unwrap_or(SESSION_LIFETIME_HOURS_MIN),
        },
        require_mfa_for_admins: mfa_rule("require_mfa_for_admins"),
        require_mfa_for_all_users: mfa_rule("require_mfa_for_all_users"),
        ..AppSettings::default()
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

    /// Whether somebody needs a second factor to sign in.
    pub fn requires_mfa(&self, is_admin: bool) -> bool {
        self.require_mfa_for_all_users || (self.require_mfa_for_admins && is_admin)
    }

    /// Whether a password alone lets somebody without a second factor set one
    /// up while signing in.
    pub fn enrols_mfa_with_password(&self, is_admin: bool) -> bool {
        self.require_mfa_for_all_users && !self.forbids_mfa_setup_with_password(is_admin)
    }

    /// Whether somebody may never set up a second factor on the strength of
    /// a password alone: an administrator `require_mfa_for_admins` covers. A
    /// stolen administrator password would otherwise claim the factor.
    pub fn forbids_mfa_setup_with_password(&self, is_admin: bool) -> bool {
        self.require_mfa_for_admins && is_admin
    }
}
