// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Requiring a second factor to sign in: what a settings save has to satisfy,
//! and its audit record.

use axum::http::StatusCode;
use temps_config::{AppSettings, SecuritySettingValues};
use temps_core::{
    error_builder::ErrorBuilder, problemdetails::Problem, AuditContext, AuditLogger, AuditOperation,
};
use tracing::error;

/// Who needs a second factor to sign in, and whether it is asked for again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub(crate) struct SecondFactorRules {
    require_mfa_for_all_users: bool,
    require_mfa_for_admins: bool,
    require_mfa_for_sensitive_actions: bool,
    second_factor_awaits_administrator: bool,
}

impl From<SecuritySettingValues> for SecondFactorRules {
    fn from(settings: SecuritySettingValues) -> Self {
        Self {
            require_mfa_for_all_users: settings.require_mfa_for_all_users,
            require_mfa_for_admins: settings.require_mfa_for_admins,
            require_mfa_for_sensitive_actions: settings.require_mfa_for_sensitive_actions,
            second_factor_awaits_administrator: settings.second_factor_awaits_administrator,
        }
    }
}

/// `SECOND_FACTOR_RULES_UPDATED`: `SETTINGS_UPDATED` names no field, and a
/// sign-in rule that was relaxed must not look like any other save.
#[derive(Debug, Clone, serde::Serialize)]
struct SecondFactorRulesUpdatedAudit {
    context: AuditContext,
    previous: SecondFactorRules,
    new: SecondFactorRules,
}

impl AuditOperation for SecondFactorRulesUpdatedAudit {
    fn operation_type(&self) -> String {
        "SECOND_FACTOR_RULES_UPDATED".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }
    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }
    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// Record a change of the rules with both sides; nothing when they are the same.
pub(crate) async fn audit_second_factor_rules(
    audit: &dyn AuditLogger,
    context: AuditContext,
    previous: SecondFactorRules,
    new: SecondFactorRules,
) {
    if previous == new {
        return;
    }
    let record = SecondFactorRulesUpdatedAudit {
        context,
        previous,
        new,
    };
    if let Err(error) = audit.create_audit_log(&record).await {
        error!("Failed to create the second factor rules audit log: {error}");
    }
}

/// Requiring a second factor from everybody ends the sessions of whoever has
/// none. The administrator turning it on needs one already, so that at least
/// one administrator can still sign in without setting anything up.
pub(crate) fn refuse_mfa_rule_by_someone_without_mfa(
    auth: &temps_auth::AuthContext,
    stored: &AppSettings,
    next: &AppSettings,
) -> Result<(), Problem> {
    let turning_on = next.require_mfa_for_all_users && !stored.require_mfa_for_all_users;
    if !turning_on || auth.user.as_ref().is_some_and(|user| user.mfa_enabled) {
        return Ok(());
    }
    Err(own_mfa_required(
        "Requiring a second factor from everybody would sign you out, because your account has \
         none.",
    ))
}

/// The same refusal, from the save itself: no active administrator has one any
/// more, although the request began with one.
pub(crate) fn no_administrator_with_mfa() -> Problem {
    own_mfa_required(
        "Requiring a second factor from everybody would sign every administrator out, because \
         none of them has one.",
    )
}

fn own_mfa_required(reason: &str) -> Problem {
    ErrorBuilder::new(StatusCode::CONFLICT)
        .type_("https://temps.sh/probs/own-mfa-required")
        .title("Set Up Your Own Second Factor First")
        .detail(format!(
            "{reason} Set up two-factor authentication for your account, then turn this on. \
             Nothing was saved."
        ))
        .value("error_code", "OWN_MFA_REQUIRED")
        .value("field", "require_mfa_for_all_users")
        .build()
}
