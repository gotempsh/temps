// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The audit records of a sign-in that failed or waits for another step, and
//! of a second factor asked for again. A record that cannot be written is
//! logged and never fails the sign-in.

use temps_core::{AuditContext, RequestMetadata};
use tracing::error;

use crate::audit::{
    LoginAudit, LoginFailedAudit, MfaVerificationFailedAudit, PendingLoginStep,
    StepUpVerificationAudit,
};
use crate::state::AuthState;

const MAX_LOGIN_EMAIL_BYTES: usize = 254;

pub(super) fn bounded_audit_identity(identity: &str) -> String {
    let normalized = identity.to_lowercase();
    if normalized.len() <= MAX_LOGIN_EMAIL_BYTES {
        return normalized;
    }

    let mut boundary = MAX_LOGIN_EMAIL_BYTES;
    while !normalized.is_char_boundary(boundary) {
        boundary -= 1;
    }
    normalized[..boundary].to_string()
}

pub(super) async fn record_login_failure(
    state: &AuthState,
    metadata: &RequestMetadata,
    user_id: Option<i32>,
    attempted_email: &str,
    login_method: &'static str,
    reason: &'static str,
) {
    if let Err(error) = state
        .audit_service
        .create_audit_log(&LoginFailedAudit {
            user_id,
            attempted_email: bounded_audit_identity(attempted_email),
            ip_address: Some(metadata.ip_address.to_string()),
            user_agent: metadata.user_agent.as_str().to_string(),
            login_method: login_method.to_string(),
            reason: reason.to_string(),
        })
        .await
    {
        error!(
            user_id,
            reason, "Failed to record login failure audit event: {}", error
        );
    }
}

pub(super) async fn record_mfa_rejection(
    state: &AuthState,
    metadata: &RequestMetadata,
    user_id: Option<i32>,
    reason: &'static str,
) {
    if let Err(error) = state
        .audit_service
        .create_audit_log(&MfaVerificationFailedAudit {
            user_id,
            ip_address: Some(metadata.ip_address.to_string()),
            user_agent: metadata.user_agent.as_str().to_string(),
            reason: reason.to_string(),
        })
        .await
    {
        error!(
            user_id,
            reason, "Failed to record MFA rejection audit event: {}", error
        );
    }
}

pub(super) async fn record_pending_login(
    state: &AuthState,
    metadata: &RequestMetadata,
    user_id: i32,
    login_method: &'static str,
    pending_step: PendingLoginStep,
) {
    if let Err(error) = state
        .audit_service
        .create_audit_log(&LoginAudit {
            context: AuditContext {
                user_id,
                ip_address: Some(metadata.ip_address.to_string()),
                user_agent: metadata.user_agent.as_str().to_string(),
            },
            success: true,
            login_method: login_method.to_string(),
            pending_step: Some(pending_step),
            administrator: None,
        })
        .await
    {
        error!(
            user_id,
            login_method, "Failed to record pending login audit event: {}", error
        );
    }
}

pub(super) async fn record_step_up_verification_audit(
    auth_state: &AuthState,
    metadata: &RequestMetadata,
    user_id: i32,
    session_id: i32,
    success: bool,
    reason: Option<&str>,
) {
    let audit = StepUpVerificationAudit {
        context: AuditContext {
            user_id,
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        success,
        reason: reason.map(str::to_string),
    };
    if let Err(error) = auth_state.audit_service.create_audit_log(&audit).await {
        error!(
            user_id,
            session_id, %error,
            "Failed to record sensitive-action verification audit"
        );
    }
}
