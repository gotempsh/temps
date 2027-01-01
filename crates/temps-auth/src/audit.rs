// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::Serialize;
use temps_core::{AuditContext, AuditOperation};

/// The step a sign-in stopped at, still to be completed before the account
/// is signed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingLoginStep {
    SecondFactor,
    PasswordChange,
}

// Login audit
#[derive(Debug, Clone, Serialize)]
pub struct LoginAudit {
    pub context: AuditContext,
    pub success: bool,
    pub login_method: String,
    /// Set while the sign-in is not complete, so a reader (the new-network
    /// check of security notifications) does not take it for one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_step: Option<PendingLoginStep>,
    /// Whether the account held an administrator role when it signed in:
    /// the role may be gone by the time the row is read. Absent for a pending
    /// sign-in and when it could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub administrator: Option<bool>,
}

/// A user refused a pending device login, so the CLI that asked gets no key.
/// Identified by its row: neither of the login's codes is recorded.
#[derive(Debug, Clone, Serialize)]
pub struct CliDeviceLoginDeniedAudit {
    pub context: AuditContext,
    pub login_session_id: i32,
    /// What the CLI called itself, and where its request came from.
    pub client_name: Option<String>,
    pub requested_ip: Option<String>,
}

impl AuditOperation for CliDeviceLoginDeniedAudit {
    fn operation_type(&self) -> String {
        "CLI_DEVICE_LOGIN_DENIED".to_string()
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

/// Recorded when a user completes a successful login while at least one
/// other session for their account is already active (non-expired). This is
/// purely observational -- it does NOT block the login (bherila/temps#24) --
/// but gives an auditor/operator a trail to spot suspicious concurrent
/// access (e.g. a stolen session token being used from a second location).
#[derive(Debug, Clone, Serialize)]
pub struct ConcurrentSessionDetectedAudit {
    pub context: AuditContext,
    pub login_method: String,
    /// Number of other active sessions that already existed for this user
    /// at the moment this login completed (not counting the new session).
    pub existing_active_session_count: u64,
}

// User management audits
#[derive(Debug, Clone, Serialize)]
pub struct UserCreatedAudit {
    pub context: AuditContext,
    pub target_user_id: i32,
    pub username: String,
    pub assigned_roles: Vec<String>,
    /// How the account came to exist when no administrator created it:
    /// `oidc_sign_in` for an account created on its first single sign-on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The OIDC provider that signed the account in, for `oidc_sign_in`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UserUpdatedAudit {
    pub context: AuditContext,
    pub target_user_id: i32,
    pub username: String,
    pub new_values: UpdatedFields,
    /// The address before, when the update changed it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_email: Option<String>,
    /// Whether this affects how an administrator reaches the instance: the
    /// account holds an administrator role and its address changed. Absent
    /// when the roles could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub affects_administrator: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdatedFields {
    pub email: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UserDeletedAudit {
    pub context: AuditContext,
    pub target_user_id: i32,
    pub username: String,
    pub email: String,
    pub name: String,
    /// Whether this affects how an administrator reaches the instance: the
    /// account holds an administrator role. Absent when that could not be
    /// read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub affects_administrator: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UserRestoredAudit {
    pub context: AuditContext,
    pub target_user_id: i32,
    pub username: String,
    pub email: String,
    pub name: String,
    /// Whether this affects how an administrator reaches the instance: the
    /// account holds an administrator role. Absent when that could not be
    /// read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub affects_administrator: Option<bool>,
}

// Role management audits
#[derive(Debug, Clone, Serialize)]
pub struct RoleAssignedAudit {
    pub context: AuditContext,
    pub username: String,
    pub target_user_id: i32,
    pub role: String,
    /// How the role was given when no administrator assigned it:
    /// `oidc_sign_in` for a role an OIDC role mapping gave at sign-in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The OIDC provider whose role mapping gave the role, for `oidc_sign_in`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoleRemovedAudit {
    pub context: AuditContext,
    pub username: String,
    pub target_user_id: i32,
    pub role: String,
    /// See [`RoleAssignedAudit::source`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// See [`RoleAssignedAudit::provider_name`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
}

// MFA audits
#[derive(Debug, Clone, Serialize)]
pub struct MfaEnabledAudit {
    pub context: AuditContext,
    pub username: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MfaDisabledAudit {
    pub context: AuditContext,
    pub username: String,
}

/// An account holder started (or restarted) MFA enrollment. The pending
/// secret and recovery codes are never part of the audit payload.
#[derive(Debug, Clone, Serialize)]
pub struct MfaSetupStartedAudit {
    pub context: AuditContext,
    pub username: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MfaVerifiedAudit {
    pub context: AuditContext,
    pub username: String,
    /// See [`LoginAudit::administrator`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub administrator: Option<bool>,
}

/// A passkey registration was started from a verified session. The challenge
/// itself is never part of the audit payload.
#[derive(Debug, Clone, Serialize)]
pub struct PasskeyRegistrationStartedAudit {
    pub context: AuditContext,
    pub username: String,
}

/// A passkey was added as a second factor. Only its label and row ID are
/// recorded, never the credential.
#[derive(Debug, Clone, Serialize)]
pub struct PasskeyRegisteredAudit {
    pub context: AuditContext,
    pub username: String,
    pub passkey_id: i32,
    pub passkey_name: String,
    /// True when this passkey turned two-factor authentication on.
    pub first_factor: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PasskeyRenamedAudit {
    pub context: AuditContext,
    pub username: String,
    pub passkey_id: i32,
    pub passkey_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PasskeyRemovedAudit {
    pub context: AuditContext,
    pub username: String,
    pub passkey_id: i32,
    pub passkey_name: String,
}

/// The authenticator app was removed while another second factor stayed.
#[derive(Debug, Clone, Serialize)]
pub struct AuthenticatorAppRemovedAudit {
    pub context: AuditContext,
    pub username: String,
}

/// Records attempts to elevate an authenticated browser session before a
/// sensitive action. No credential or MFA code is ever serialized.
#[derive(Debug, Clone, Serialize)]
pub struct StepUpVerificationAudit {
    pub context: AuditContext,
    pub success: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogoutAudit {
    pub context: AuditContext,
    pub username: String,
}

// Password reset audit (out-of-band email-link flow)
#[derive(Debug, Clone, Serialize)]
pub struct PasswordResetAudit {
    pub context: AuditContext,
    pub username: String,
}

// An administrator reset another user's password to a generated temporary one.
// `context.user_id` is the acting admin; the temporary password itself is
// never recorded.
#[derive(Debug, Clone, Serialize)]
pub struct AdminPasswordResetAudit {
    pub context: AuditContext,
    pub target_user_id: i32,
    pub username: String,
    /// Whether this affects how an administrator reaches the instance: the
    /// account holds an administrator role. Absent when that could not be
    /// read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub affects_administrator: Option<bool>,
}

// An administrator removed another user's second factor (the user lost both
// their authenticator and recovery codes). `sessions_revoked` records how many
// of the target's sessions ended with it.
#[derive(Debug, Clone, Serialize)]
pub struct AdminMfaResetAudit {
    pub context: AuditContext,
    pub target_user_id: i32,
    pub username: String,
    pub sessions_revoked: u64,
}

// In-app password change for an authenticated user. `other_sessions_revoked`
// reflects whether the operator opted to invalidate every other session on
// submit; useful for auditors trying to reconstruct "did this user lose
// access on every device on date X" after a credential rotation.
#[derive(Debug, Clone, Serialize)]
pub struct PasswordChangedAudit {
    pub context: AuditContext,
    pub username: String,
    pub other_sessions_revoked: bool,
}

// Email verification audit
#[derive(Debug, Clone, Serialize)]
pub struct EmailVerifiedAudit {
    pub context: AuditContext,
    pub username: String,
    pub email: String,
}

// API key creation audit. Custom-permission keys are the highest-impact
// variant -- capturing role_type and the granted permission strings lets an
// auditor spot an over-broad grant after the fact without needing to
// correlate against the key's current (mutable) state.
#[derive(Debug, Clone, Serialize)]
pub struct ApiKeyCreatedAudit {
    pub context: AuditContext,
    pub owner_user_id: i32,
    pub api_key_id: i32,
    pub api_key_name: String,
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    pub role_type: String,
    pub permissions: Option<Vec<String>>,
    /// The source networks the key may be used from; `None`: any address.
    pub allowed_cidrs: Option<Vec<String>>,
}

// API key rotation audit. Rotation invalidates the old secret and mints a new
// one for the same key record -- an auditor needs the key's id/name to tie
// this event to the credential's lifecycle without seeing the secret itself.
#[derive(Debug, Clone, Serialize)]
pub struct ApiKeyRotatedAudit {
    pub context: AuditContext,
    pub api_key_id: i32,
    pub api_key_name: String,
    pub role_type: String,
    pub permissions: Option<Vec<String>>,
    /// The key's expiry after the rotation, which an API key that rotates it
    /// can bring forward to its own.
    pub expires_at: Option<temps_core::UtcDateTime>,
    /// The source networks the key may be used from after the rotation, which
    /// an API key that rotates it can narrow to its own; `None`: any address.
    pub allowed_cidrs: Option<Vec<String>>,
}

// API key update audit. A rename, deactivation or new expiry changes how
// long and whether a credential works; the changed fields and the result tie
// the event to the key without exposing its secret.
#[derive(Debug, Clone, Serialize)]
pub struct ApiKeyUpdatedAudit {
    pub context: AuditContext,
    pub api_key_id: i32,
    pub api_key_name: String,
    /// The fields the request set: `name`, `is_active`, `expires_at`,
    /// `allowed_cidrs`.
    pub changed_fields: Vec<&'static str>,
    pub is_active: bool,
    pub expires_at: Option<temps_core::UtcDateTime>,
    /// The source networks the key may be used from after the change;
    /// `None`: any address.
    pub allowed_cidrs: Option<Vec<String>>,
}

// API key deletion audit. Deleting a key revokes it permanently; the id, name
// and prefix tie the event to the credential without exposing its secret.
#[derive(Debug, Clone, Serialize)]
pub struct ApiKeyDeletedAudit {
    pub context: AuditContext,
    pub api_key_id: i32,
    pub api_key_name: String,
    pub key_prefix: String,
}

// OIDC provider configuration audits. SSO provider config is one of
// the highest-impact settings in the system — it controls who can log
// in and with what role — so every mutation gets a row. The diff-shape
// payloads (PATCH only carries deltas, DELETE only IDs) are
// intentional: an auditor reconstructing "who changed what when"
// shouldn't have to read source to interpret the entry.
#[derive(Debug, Clone, Serialize)]
pub struct OidcProviderCreatedAudit {
    pub context: AuditContext,
    pub provider_id: i32,
    pub name: String,
    pub issuer_url: String,
    pub template: String,
    pub enabled: bool,
    pub jit_provisioning: bool,
    /// Records whether the provider was created with the
    /// `email_verified` claim gate disabled. Worth a dedicated field
    /// in the audit row because it's the single most security-relevant
    /// knob on an OIDC provider — an auditor reviewing "why did a
    /// non-Okta user get an account auto-linked?" should be able to
    /// answer it from this payload alone.
    pub trust_idp_email: bool,
    /// Whether a privileged role from this provider's claims waits for an
    /// administrator's confirmation instead of being granted at sign-in.
    pub confirm_privileged_roles: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct OidcProviderUpdatedAudit {
    pub context: AuditContext,
    pub provider_id: i32,
    pub name: String,
    /// Names of fields included in the PATCH. We do NOT log the new
    /// values (issuer URLs, client IDs) here — the provider row
    /// itself is the source of truth post-change; the audit row just
    /// needs to prove that someone touched it. Critically, this list
    /// reveals whether `client_secret` was rotated, which is the
    /// single most interesting forensic question.
    pub fields_changed: Vec<String>,
    /// Users who must link again because the edit pointed the provider at
    /// another issuer.
    pub identities_unlinked: u64,
    /// Role requests the edit withdrew (provider disabled or re-pointed).
    pub role_requests_withdrawn: u64,
    /// Sessions and sign-in challenges the edit ended, for the same reasons.
    pub sessions_revoked: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct OidcProviderDeletedAudit {
    pub context: AuditContext,
    pub provider_id: i32,
    pub name: String,
    pub issuer_url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct OidcRoleMappingCreatedAudit {
    pub context: AuditContext,
    pub provider_id: i32,
    pub mapping_id: i32,
    pub idp_group: String,
    pub role: String,
    pub priority: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct OidcRoleMappingDeletedAudit {
    pub context: AuditContext,
    pub mapping_id: i32,
}

/// ADR-045 §4: a login that resolved to a real IdP identity but was refused
/// by the instance-side role gate (`admin_only_role_required` on a
/// Cloud-managed provider) or, in a later phase, the WebSocket-upgrade
/// Origin check. Distinct from `LoginAudit { success: false }`, whose
/// meaning is "credentials never resolved to a user at all" -- this row
/// means "resolved, then refused by policy", which is worth its own trail
/// entry precisely because the attempt got further than an ordinary
/// failure.
///
/// `user_id: None` follows the actor-less audit precedent
/// (`temps_cloud::handler::CloudEnrollmentActor::UnattendedBootstrap`): a
/// denied login never resolves to a local user account, so there is no
/// `AuditContext` to attach to.
#[derive(Debug, Clone, Serialize)]
pub struct OidcLoginDeniedAudit {
    pub user_id: Option<i32>,
    pub ip_address: Option<String>,
    pub user_agent: String,
    pub provider_id: i32,
    pub provider_name: String,
    /// e.g. `"insufficient_role"`, `"origin_mismatch"` (ADR-045 §4).
    pub reason: &'static str,
}

// Implement AuditOperation for each struct
impl AuditOperation for LoginAudit {
    fn operation_type(&self) -> String {
        format!("LOGIN_{}", if self.success { "SUCCESS" } else { "FAILURE" })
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

impl AuditOperation for ConcurrentSessionDetectedAudit {
    fn operation_type(&self) -> String {
        "CONCURRENT_SESSION_DETECTED".to_string()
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

impl AuditOperation for UserCreatedAudit {
    fn operation_type(&self) -> String {
        "USER_CREATED".to_string()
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

impl AuditOperation for RoleAssignedAudit {
    fn operation_type(&self) -> String {
        "ROLE_ASSIGNED".to_string()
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

impl AuditOperation for RoleRemovedAudit {
    fn operation_type(&self) -> String {
        "ROLE_REMOVED".to_string()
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

impl AuditOperation for UserUpdatedAudit {
    fn operation_type(&self) -> String {
        "USER_UPDATED".to_string()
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

impl AuditOperation for UserDeletedAudit {
    fn operation_type(&self) -> String {
        "USER_DELETED".to_string()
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

impl AuditOperation for UserRestoredAudit {
    fn operation_type(&self) -> String {
        "USER_RESTORED".to_string()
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

impl AuditOperation for MfaEnabledAudit {
    fn operation_type(&self) -> String {
        "MFA_ENABLED".to_string()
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

impl AuditOperation for MfaSetupStartedAudit {
    fn operation_type(&self) -> String {
        "MFA_SETUP_STARTED".to_string()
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

impl AuditOperation for MfaDisabledAudit {
    fn operation_type(&self) -> String {
        "MFA_DISABLED".to_string()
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

impl AuditOperation for MfaVerifiedAudit {
    fn operation_type(&self) -> String {
        "MFA_VERIFIED".to_string()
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

impl AuditOperation for PasskeyRegistrationStartedAudit {
    fn operation_type(&self) -> String {
        "PASSKEY_REGISTRATION_STARTED".to_string()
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

impl AuditOperation for PasskeyRegisteredAudit {
    fn operation_type(&self) -> String {
        "PASSKEY_REGISTERED".to_string()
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

impl AuditOperation for PasskeyRenamedAudit {
    fn operation_type(&self) -> String {
        "PASSKEY_RENAMED".to_string()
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

impl AuditOperation for PasskeyRemovedAudit {
    fn operation_type(&self) -> String {
        "PASSKEY_REMOVED".to_string()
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

impl AuditOperation for AuthenticatorAppRemovedAudit {
    fn operation_type(&self) -> String {
        "MFA_AUTHENTICATOR_APP_REMOVED".to_string()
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

impl AuditOperation for StepUpVerificationAudit {
    fn operation_type(&self) -> String {
        if self.success {
            "STEP_UP_VERIFICATION_SUCCEEDED".to_string()
        } else {
            "STEP_UP_VERIFICATION_FAILED".to_string()
        }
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

impl AuditOperation for LogoutAudit {
    fn operation_type(&self) -> String {
        "USER_LOGOUT".to_string()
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

impl AuditOperation for PasswordResetAudit {
    fn operation_type(&self) -> String {
        "PASSWORD_RESET".to_string()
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

impl AuditOperation for AdminPasswordResetAudit {
    fn operation_type(&self) -> String {
        "ADMIN_PASSWORD_RESET".to_string()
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

impl AuditOperation for AdminMfaResetAudit {
    fn operation_type(&self) -> String {
        "ADMIN_MFA_RESET".to_string()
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

impl AuditOperation for PasswordChangedAudit {
    fn operation_type(&self) -> String {
        "PASSWORD_CHANGED".to_string()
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

impl AuditOperation for EmailVerifiedAudit {
    fn operation_type(&self) -> String {
        "EMAIL_VERIFIED".to_string()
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

impl AuditOperation for ApiKeyCreatedAudit {
    fn operation_type(&self) -> String {
        "API_KEY_CREATED".to_string()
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

impl AuditOperation for ApiKeyRotatedAudit {
    fn operation_type(&self) -> String {
        "API_KEY_ROTATED".to_string()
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

impl AuditOperation for ApiKeyUpdatedAudit {
    fn operation_type(&self) -> String {
        "API_KEY_UPDATED".to_string()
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

impl AuditOperation for ApiKeyDeletedAudit {
    fn operation_type(&self) -> String {
        "API_KEY_DELETED".to_string()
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

// Shared boilerplate for the five OIDC admin audits below. Each just
// forwards through `self.context` and emits its own operation type.
macro_rules! impl_oidc_audit_op {
    ($ty:ty, $op:literal) => {
        impl AuditOperation for $ty {
            fn operation_type(&self) -> String {
                $op.to_string()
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
    };
}

impl_oidc_audit_op!(OidcProviderCreatedAudit, "OIDC_PROVIDER_CREATED");
impl_oidc_audit_op!(OidcProviderUpdatedAudit, "OIDC_PROVIDER_UPDATED");
impl_oidc_audit_op!(OidcProviderDeletedAudit, "OIDC_PROVIDER_DELETED");
impl_oidc_audit_op!(OidcRoleMappingCreatedAudit, "OIDC_ROLE_MAPPING_CREATED");
impl_oidc_audit_op!(OidcRoleMappingDeletedAudit, "OIDC_ROLE_MAPPING_DELETED");

impl AuditOperation for OidcLoginDeniedAudit {
    fn operation_type(&self) -> String {
        "OIDC_LOGIN_DENIED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        self.user_id
    }

    fn ip_address(&self) -> Option<String> {
        self.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// Aggregated authorization-guard denials. Only stable, server-derived
/// principal metadata is recorded: credential names and secrets are never
/// accepted by this type.
#[derive(Debug, Clone, Serialize)]
pub struct PermissionDeniedAudit {
    pub user_id: Option<i32>,
    pub auth_source: String,
    pub credential_id: Option<i32>,
    /// True when attempts in this aggregate used more than one credential.
    /// In that case `credential_id` is cleared to avoid false attribution.
    pub multiple_credentials: bool,
    pub method: String,
    /// Axum route template (for example `/projects/{project_id}`), or the
    /// fixed value `unmatched`. Never a raw request URI.
    pub route: String,
    pub denial_kind: String,
    pub required_permission: Option<String>,
    pub attempt_count: u64,
    /// True when the aggregate spans multiple IPs or user agents. Singular
    /// origin fields are neutralized when this is set.
    pub multiple_origins: bool,
    /// Identifies the single reserved row summarizing attempts omitted by the
    /// per-window persistence budgets.
    pub suppressed_by_budget: bool,
    pub ip_address: Option<String>,
    /// Persisted through [`AuditOperation::user_agent`] in the dedicated audit
    /// column. Skipping it here avoids duplicating attacker-controlled origin
    /// metadata in the JSON payload.
    #[serde(skip_serializing)]
    pub user_agent: String,
}

impl AuditOperation for PermissionDeniedAudit {
    fn operation_type(&self) -> String {
        "PERMISSION_DENIED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        self.user_id
    }

    fn ip_address(&self) -> Option<String> {
        self.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// Recorded when a login attempt is rejected before a session exists.
///
/// Unlike most audit events the actor may be unknown (an attempt against an
/// email with no account), so this deliberately does not embed an
/// [`AuditContext`]: `user_id` is optional, and for unknown accounts the
/// audit row's user reference stays NULL while `attempted_email` preserves
/// the identity the caller claimed.
#[derive(Debug, Clone, Serialize)]
pub struct LoginFailedAudit {
    /// Account the attempt resolved to, when it resolved at all.
    pub user_id: Option<i32>,
    /// Identity the caller claimed (lowercased email as submitted).
    pub attempted_email: String,
    pub ip_address: Option<String>,
    pub user_agent: String,
    pub login_method: String,
    /// Why the attempt was rejected, e.g. "invalid_credentials",
    /// "mfa_required_for_role", "session_creation_failed", "internal_error".
    pub reason: String,
}

impl AuditOperation for LoginFailedAudit {
    fn operation_type(&self) -> String {
        "LOGIN_FAILURE".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        self.user_id
    }

    fn ip_address(&self) -> Option<String> {
        self.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// Recorded when an MFA challenge verification is rejected (wrong or expired
/// code, or an invalid/expired challenge session). The account is not always
/// resolvable at this point, so the actor is optional like [`LoginFailedAudit`].
#[derive(Debug, Clone, Serialize)]
pub struct MfaVerificationFailedAudit {
    /// Account the challenge belonged to, when it could be resolved.
    pub user_id: Option<i32>,
    pub ip_address: Option<String>,
    pub user_agent: String,
    /// Why verification was rejected, e.g. "invalid_code",
    /// "invalid_or_expired_session", or "missing_session_cookie".
    pub reason: String,
}

impl AuditOperation for MfaVerificationFailedAudit {
    fn operation_type(&self) -> String {
        "MFA_VERIFICATION_FAILED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        self.user_id
    }

    fn ip_address(&self) -> Option<String> {
        self.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

#[cfg(test)]
mod failure_audit_tests {
    use super::*;

    #[test]
    fn test_login_failed_audit_unknown_account_has_no_actor() {
        let audit = LoginFailedAudit {
            user_id: None,
            attempted_email: "nobody@example.com".to_string(),
            ip_address: Some("203.0.113.9".to_string()),
            user_agent: "test-agent".to_string(),
            login_method: "password".to_string(),
            reason: "invalid_credentials".to_string(),
        };
        assert_eq!(audit.operation_type(), "LOGIN_FAILURE");
        assert_eq!(audit.user_id(), None);
        let json = AuditOperation::serialize(&audit).expect("LoginFailedAudit serializes");
        assert!(json.contains("nobody@example.com"));
        assert!(json.contains("invalid_credentials"));
    }

    #[test]
    fn test_login_failed_audit_known_account_keeps_actor() {
        let audit = LoginFailedAudit {
            user_id: Some(7),
            attempted_email: "admin@example.com".to_string(),
            ip_address: None,
            user_agent: "test-agent".to_string(),
            login_method: "password".to_string(),
            reason: "mfa_required_for_role".to_string(),
        };
        assert_eq!(audit.user_id(), Some(7));
    }

    #[test]
    fn test_mfa_verification_failed_audit_shape() {
        let audit = MfaVerificationFailedAudit {
            user_id: None,
            ip_address: Some("203.0.113.9".to_string()),
            user_agent: "test-agent".to_string(),
            reason: "invalid_code".to_string(),
        };
        assert_eq!(audit.operation_type(), "MFA_VERIFICATION_FAILED");
        assert_eq!(audit.user_id(), None);
    }

    #[test]
    fn test_existing_context_audits_keep_known_actor() {
        let audit = LoginAudit {
            context: AuditContext {
                user_id: 42,
                ip_address: None,
                user_agent: "test-agent".to_string(),
            },
            success: true,
            login_method: "password".to_string(),
            pending_step: None,
            administrator: Some(true),
        };
        assert_eq!(audit.user_id(), Some(42));
        // A completed sign-in says who signed in and names no missing step.
        let stored: serde_json::Value =
            serde_json::from_str(&AuditOperation::serialize(&audit).unwrap()).unwrap();
        assert_eq!(stored["administrator"], true);
        assert!(stored.get("pending_step").is_none(), "{stored}");
    }

    #[test]
    fn step_up_audit_never_contains_a_verification_code() {
        let audit = StepUpVerificationAudit {
            context: AuditContext {
                user_id: 42,
                ip_address: Some("203.0.113.9".to_string()),
                user_agent: "test-agent".to_string(),
            },
            success: false,
            reason: Some("invalid_code".to_string()),
        };
        assert_eq!(audit.operation_type(), "STEP_UP_VERIFICATION_FAILED");
        let json = AuditOperation::serialize(&audit).expect("step-up audit serializes");
        assert!(!json.contains("123456"));
        assert!(json.contains("invalid_code"));
    }

    #[test]
    fn permission_denied_audit_supports_machine_principals_and_aggregation() {
        let audit = PermissionDeniedAudit {
            user_id: None,
            auth_source: "deployment_token".to_string(),
            credential_id: Some(17),
            multiple_credentials: false,
            method: "POST".to_string(),
            route: "/projects/{project_id}/deployments".to_string(),
            denial_kind: "cross_project_scope".to_string(),
            required_permission: None,
            attempt_count: 4,
            multiple_origins: false,
            suppressed_by_budget: false,
            ip_address: Some("203.0.113.8".to_string()),
            user_agent: "test-agent".to_string(),
        };

        assert_eq!(audit.operation_type(), "PERMISSION_DENIED");
        assert_eq!(audit.user_id(), None);
        let json = AuditOperation::serialize(&audit).expect("permission denial audit serializes");
        assert!(json.contains("\"attempt_count\":4"));
        assert!(json.contains("\"credential_id\":17"));
        assert!(!json.contains("token_name"));
        assert!(!json.contains("test-agent"));
    }
}
