// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A new installation asks for a second factor before sensitive actions as
//! soon as an administrator has one.

use serde::Serialize;
use temps_core::{AuditContext, AuditOperation};
use tracing::{error, info};

use crate::state::AuthState;

/// `SECOND_FACTOR_RULE_TURNED_ON`: the rule of a new installation that waited
/// for an administrator with a second factor is on. `context` names whose
/// request found one, who may be somebody else. Nobody saved it, so it does not
/// look like a save.
#[derive(Debug, Clone, Serialize)]
struct SecondFactorRuleTurnedOnAudit {
    context: AuditContext,
}

impl AuditOperation for SecondFactorRuleTurnedOnAudit {
    fn operation_type(&self) -> String {
        "SECOND_FACTOR_RULE_TURNED_ON".to_string()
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

/// After what can make somebody an administrator with a second factor: they set
/// one up or signed in with it, or were given a role or restored. A failure is
/// logged and not returned: what they did holds, and the next sign-in with a
/// second factor tries again.
pub(crate) async fn turn_on(state: &AuthState, context: AuditContext) {
    match state
        .user_service
        .turn_on_awaited_second_factor_rule()
        .await
    {
        Ok(false) => {}
        Ok(true) => {
            info!(
                user_id = context.user_id,
                "An administrator has a second factor: it is now required before sensitive actions"
            );
            let user_id = context.user_id;
            let audit = SecondFactorRuleTurnedOnAudit { context };
            if let Err(error) = state.audit_service.create_audit_log(&audit).await {
                error!(
                    user_id,
                    "Failed to create the audit log of the second factor rule that turned on: \
                     {error}"
                );
            }
        }
        Err(error) => error!(
            user_id = context.user_id,
            "Failed to turn on the second factor rule that waits for an administrator: {error}"
        ),
    }
}
