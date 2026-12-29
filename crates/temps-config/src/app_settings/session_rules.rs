// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How long a console session lasts, who needs a second factor to get one,
//! and when a settings change makes signing in easier.

use super::{AppSettings, DeploymentApiAccess};
use serde::Deserialize;

/// Console session lifetime when none is configured: 7 days.
pub const DEFAULT_SESSION_LIFETIME_HOURS: u32 = 168;
/// Shortest configurable console session: one hour.
pub const SESSION_LIFETIME_HOURS_MIN: u32 = 1;
/// Longest configurable console session: 90 days.
pub const SESSION_LIFETIME_HOURS_MAX: u32 = 90 * 24;

/// Shortest configurable idle limit for a console session. A session's last
/// use is recorded to the minute, so a shorter one could end a session in use.
pub const SESSION_IDLE_MINUTES_MIN: u32 = 5;
/// Longest configurable idle limit: 7 days.
pub const SESSION_IDLE_MINUTES_MAX: u32 = 7 * 24 * 60;

/// Full access for the deployments of a new project, as every project had before
/// there was a choice. The trigger on `projects` reads a missing default the
/// same way.
pub(super) fn default_deployment_api_access() -> DeploymentApiAccess {
    DeploymentApiAccess::Full
}

pub(super) fn default_session_lifetime_hours() -> u32 {
    DEFAULT_SESSION_LIFETIME_HOURS
}

/// The idle limit in settings whose other sections do not all parse. A limit
/// that is itself unreadable is the shortest one.
fn readable_idle_limit(settings: &serde_json::Value) -> Option<u32> {
    match settings.get("session_idle_minutes") {
        None | Some(serde_json::Value::Null) => None,
        Some(minutes) => Some(
            minutes
                .as_u64()
                .and_then(|minutes| u32::try_from(minutes).ok())
                .unwrap_or(SESSION_IDLE_MINUTES_MIN),
        ),
    }
}

/// The rules for signing in, from settings whose other sections do not all
/// parse; everything else is the default.
///
/// The session lifetime bounds every session issued from here on: reading the
/// 7-day default over an unrelated bad section would hand out sessions far
/// longer than an administrator's limit, so a value that is itself unreadable
/// reads as the shortest lifetime. Nor may such a section switch off the MFA
/// rules, or widen what new projects' deployments may do in the Temps API.
pub(super) fn readable_sign_in_rules(settings: &serde_json::Value) -> AppSettings {
    let mfa_rule = |name: &str| {
        settings
            .get(name)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or_default()
    };
    AppSettings {
        // A choice that is itself unreadable is the closed one, as the
        // trigger on `projects` reads it.
        default_deployment_api_access: match settings.get("default_deployment_api_access") {
            None | Some(serde_json::Value::Null) => default_deployment_api_access(),
            Some(access) => {
                DeploymentApiAccess::deserialize(access).unwrap_or(DeploymentApiAccess::NoToken)
            }
        },
        session_lifetime_hours: match settings.get("session_lifetime_hours") {
            None | Some(serde_json::Value::Null) => default_session_lifetime_hours(),
            Some(hours) => hours
                .as_u64()
                .and_then(|hours| u32::try_from(hours).ok())
                .unwrap_or(SESSION_LIFETIME_HOURS_MIN),
        },
        require_mfa_for_admins: mfa_rule("require_mfa_for_admins"),
        require_mfa_for_all_users: mfa_rule("require_mfa_for_all_users"),
        require_mfa_for_sensitive_actions: mfa_rule("require_mfa_for_sensitive_actions"),
        second_factor_awaits_administrator: mfa_rule("second_factor_awaits_administrator"),
        session_idle_minutes: readable_idle_limit(settings),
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

    /// Refuse an idle limit outside its allowed range, naming it.
    pub fn validate_session_idle(&self) -> Result<(), String> {
        match self.session_idle_minutes {
            Some(minutes)
                if !(SESSION_IDLE_MINUTES_MIN..=SESSION_IDLE_MINUTES_MAX).contains(&minutes) =>
            {
                Err(format!(
                    "session_idle_minutes must be between {SESSION_IDLE_MINUTES_MIN} and \
                     {SESSION_IDLE_MINUTES_MAX}, or null for no limit; got {minutes}"
                ))
            }
            Some(_) | None => Ok(()),
        }
    }

    /// Whether `next` makes signing in, or staying signed in, easier than
    /// these settings do: a second factor is no longer required somewhere, or
    /// a console session may last longer.
    pub fn sign_in_rules_relaxed_by(&self, next: &Self) -> bool {
        let turned_off = |before: bool, after: bool| before && !after;
        let idle = |settings: &Self| settings.session_idle_minutes.unwrap_or(u32::MAX);
        turned_off(self.require_mfa_for_admins, next.require_mfa_for_admins)
            || turned_off(
                self.require_mfa_for_all_users,
                next.require_mfa_for_all_users,
            )
            || turned_off(
                self.require_mfa_for_sensitive_actions,
                next.require_mfa_for_sensitive_actions,
            )
            || turned_off(
                self.second_factor_awaits_administrator,
                next.second_factor_awaits_administrator || next.require_mfa_for_sensitive_actions,
            )
            || next.effective_session_lifetime_hours() > self.effective_session_lifetime_hours()
            || idle(next) > idle(self)
    }

    /// Make `second_factor_awaits_administrator` what a save over `stored`
    /// leaves of it. A save ends the wait, by turning the rule on or by saying
    /// that it stays off, and never starts it: an older read says it waits.
    pub fn settle_awaited_second_factor_rule(&mut self, stored: &Self) {
        self.second_factor_awaits_administrator &=
            stored.second_factor_awaits_administrator && !self.require_mfa_for_sensitive_actions;
    }

    /// Leave the rule on where these settings were read while it still waited
    /// and it is on in `stored` by now. Such a save is about something else and
    /// would turn the rule off without anybody asking. The settings API never
    /// gets here with one: it compares what it read with the stored settings.
    pub fn keep_started_second_factor_rule(&mut self, stored: &Self) {
        self.require_mfa_for_sensitive_actions |= self.second_factor_awaits_administrator
            && !stored.second_factor_awaits_administrator
            && stored.require_mfa_for_sensitive_actions;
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
