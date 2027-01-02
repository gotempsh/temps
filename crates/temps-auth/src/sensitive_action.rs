// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use chrono::{Duration, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QuerySelect, Set, TransactionTrait,
};
use std::sync::Arc;
use temps_core::{
    problemdetails::Problem, SensitiveAction, SensitiveActionAuthorizationError,
    SensitiveActionAuthorizer, SensitiveActionDecision, SensitiveActionPrincipal,
};
use thiserror::Error;

use temps_authz::second_person as gate;

use crate::{context::AuthContext, user_service::UserService};

pub const STEP_UP_TTL_MINUTES: i64 = 5;

/// Default policy: interactive browser sessions whose user has **enrolled**
/// MFA need recent verification. Machine credentials (API keys, CLI device
/// tokens, deployment tokens) skip step-up entirely rather than being denied
/// — see "Machine credentials" below. Installations that need a stricter
/// posture for automation can provide a different policy through
/// [`SensitiveActionAuthorizer`].
///
/// # Machine credentials
///
/// API keys, CLI tokens, and deployment tokens are not challenged and are
/// not denied — they pass straight through to [`SensitiveActionDecision::Allow`].
/// This is a deliberate product decision, not an oversight: step-up is an
/// interactive prompt (a passkey, a TOTP code or a recovery code), which has
/// no equivalent a script or CI job can satisfy. Denying these principals outright (the original
/// policy) does not add security for a stolen key — the key already grants
/// whatever `permission_guard!` allows for its scope — it just silently
/// breaks any existing automation that calls a newly-gated endpoint, which
/// is a worse outcome than the exposure being closed. If a stronger posture
/// is needed for machine credentials specifically (e.g. a confirmation
/// header, or short-lived scoped tokens for destructive calls), that is a
/// distinct mechanism to design deliberately, not a side effect of this
/// authorizer's session-based step-up.
///
/// # Users without MFA
///
/// A user who has not enrolled MFA is **allowed through**, not blocked. Step-up
/// is a re-authentication of a factor you already have — asking for one you
/// never enrolled is not a check, it is a dead end. Previously such a user got
/// `RequireVerification { mfa_setup_required: true }`, which on a fresh
/// self-hosted instance meant the first admin could not create an API key or
/// complete a CLI device login at all: every route to a token is gated by
/// `SensitiveAction::CreateApiKey`, and the only way out was to enrol MFA they
/// may not want.
///
/// The tradeoff is explicit and was accepted deliberately: because the gate now
/// applies only to enrolled users, it can be avoided by not enrolling. It is
/// therefore a protection for accounts that opted into MFA — limiting the blast
/// radius of a stolen session cookie for those users — not a barrier an
/// attacker who controls account settings must clear.
///
/// What it is *not* weakened by: a stolen session cannot unenrol to escape the
/// challenge, because turning MFA off, and adding or removing any of its
/// factors, itself requires proving a factor the account already has.
///
/// # Why this is not the loss it looks like — and what would change that
///
/// The gate this replaces was never a control for unenrolled users. Enrolment
/// itself is guarded only by an interactive-session check
/// (`require_self_service_mfa_user`, no `UsersWrite` needed so a User-role
/// account can protect itself): `POST /users/me/mfa/setup` and
/// `/users/me/mfa/verify` ask for no step-up. An attacker holding a stolen session for an unenrolled
/// account could therefore enrol *their own* authenticator and satisfy the old
/// challenge in two calls — while leaving their TOTP secret on the victim's
/// account, which is both a persistence mechanism and a permanent lockout for
/// the real owner. Removing the challenge for those users removes that
/// incentive; it does not remove a barrier the attacker could not already
/// cross.
///
/// **Update:** `POST /users/me/mfa/setup` now requires the caller's current
/// password when the account has one set (see `UserService::setup_mfa`), so
/// the attack this section describes is closed for password-backed accounts
/// — a stolen session alone can no longer self-enrol without also knowing
/// the password. SSO-only accounts (no local password) still skip that
/// check, so the reasoning above still applies to them, and revisiting this
/// policy for password-backed accounts (e.g. requiring step-up before
/// unenrolled principals can act) is a reasonable follow-up now that the
/// premise has changed.
///
/// # Requiring a second factor (`require_mfa_for_sensitive_actions`)
///
/// Off by default. While it is on:
///
/// - a user without a second factor is asked to set one up instead of being
///   let through;
/// - a credential that cannot be asked (API key, CLI token, deployment token)
///   may not do what hands out access or decides who gets it
///   ([`SensitiveAction::grants_access`]), so a stolen key cannot mint another
///   one. It keeps everything else its permissions allow, and an API key may
///   still rotate itself.
///
/// # Always a person with a second factor
///
/// Keeping an encryption key that does not open every stored secret
/// ([`SensitiveAction::KeepEncryptionKey`]) cannot be undone, so it needs both
/// whatever the settings say.
///
/// # Operators who want the stricter posture
///
/// `AppSettings::require_mfa_for_admins` covers both sign-in paths: a
/// password sign-in by an unenrolled admin is refused, and an OIDC sign-in
/// has them enrol before it issues a session. Sessions issued before the
/// setting was turned on are not touched, so an admin holding one keeps
/// `users.mfa_enabled == false` and passes this gate without a challenge
/// until it expires. `AppSettings::require_mfa_for_all_users` closes that
/// window: while it is on, no session of a user without a second factor is
/// accepted, so every session that reaches this gate can be challenged.
pub struct DefaultSensitiveActionAuthorizer {
    db: Arc<sea_orm::DatabaseConnection>,
}

impl DefaultSensitiveActionAuthorizer {
    pub fn new(db: Arc<sea_orm::DatabaseConnection>) -> Self {
        Self { db }
    }

    /// Whether second-person approvals are on: one primary-key read.
    async fn approvals_on(
        &self,
        action: &SensitiveAction,
    ) -> Result<bool, SensitiveActionAuthorizationError> {
        crate::approvals::load_approval_settings(self.db.as_ref())
            .await
            .map(|settings| settings.enabled)
            .map_err(|error| SensitiveActionAuthorizationError {
                action: action.as_str(),
                reason: format!("failed to read the approval settings: {error}"),
            })
    }

    /// Whether the installation requires a second factor for sensitive
    /// actions (`require_mfa_for_sensitive_actions`). A failed read fails the
    /// action rather than skipping the rule.
    async fn second_factor_required(
        &self,
        action: &SensitiveAction,
    ) -> Result<bool, SensitiveActionAuthorizationError> {
        crate::auth_service::get_settings_on(self.db.as_ref())
            .await
            .map(|settings| settings.require_mfa_for_sensitive_actions)
            .map_err(|error| SensitiveActionAuthorizationError {
                action: action.as_str(),
                reason: format!("failed to read require_mfa_for_sensitive_actions: {error}"),
            })
    }

    /// Refuse a credential nobody can ask for a second factor, where one is
    /// required and the action hands out access.
    async fn refuse_without_a_person(
        &self,
        action: &SensitiveAction,
        credential: &str,
    ) -> Result<Option<SensitiveActionDecision>, SensitiveActionAuthorizationError> {
        if !action.grants_access() || !self.second_factor_required(action).await? {
            return Ok(None);
        }
        Ok(Some(SensitiveActionDecision::Deny {
            reason: format!(
                "require_mfa_for_sensitive_actions is on and {credential} has no second factor to ask for"
            ),
        }))
    }
}

#[async_trait]
impl SensitiveActionAuthorizer for DefaultSensitiveActionAuthorizer {
    async fn authorize(
        &self,
        action: &SensitiveAction,
        principal: &SensitiveActionPrincipal,
    ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
        match action_assurance(action) {
            ActionAssurance::StepUp => {}
            ActionAssurance::PersonWithSecondFactor => match principal {
                SensitiveActionPrincipal::UserSession {
                    mfa_enabled: true, ..
                } => {}
                SensitiveActionPrincipal::UserSession {
                    mfa_enabled: false, ..
                } => {
                    return Ok(SensitiveActionDecision::RequireVerification {
                        mfa_setup_required: true,
                    });
                }
                SensitiveActionPrincipal::ApiKey { .. }
                | SensitiveActionPrincipal::CliToken { .. }
                | SensitiveActionPrincipal::DeploymentToken { .. }
                | SensitiveActionPrincipal::Unattended { .. } => {
                    return Ok(SensitiveActionDecision::Deny {
                        reason: "it cannot be undone, so it needs a person signed in to the \
                                 console with a second factor, not a key or a token"
                            .to_string(),
                    });
                }
            },
            ActionAssurance::SecondPerson => {
                if self.approvals_on(action).await? {
                    return Ok(SensitiveActionDecision::RequireApproval);
                }
                // Off, which is the default, these ask nobody, as before they
                // were routed here. The one exception is
                // `require_mfa_for_sensitive_actions`: a credential nobody can
                // ask is refused what hands out access, and a change to an
                // account goes on to the step-up below.
                if !matches!(principal, SensitiveActionPrincipal::UserSession { .. }) {
                    let refusal = self
                        .refuse_without_a_person(action, "a credential without a person")
                        .await?;
                    return Ok(refusal.unwrap_or(SensitiveActionDecision::Allow));
                }
                if !action.asks_only_when_required() {
                    return Ok(SensitiveActionDecision::Allow);
                }
            }
            ActionAssurance::SecondPersonElseStepUp => {
                // An unattended caller stays refused either way, below.
                if !matches!(principal, SensitiveActionPrincipal::Unattended { .. })
                    && self.approvals_on(action).await?
                {
                    return Ok(SensitiveActionDecision::RequireApproval);
                }
            }
            ActionAssurance::StepUpInPerson => {
                // Whoever issued a key to someone else could otherwise use it
                // to point that account's recovery mail at themselves, and
                // become the second person.
                if is_machine_credential(principal) && self.approvals_on(action).await? {
                    return Ok(SensitiveActionDecision::RequireApproval);
                }
            }
        }

        let (user_id, session_id, mfa_enabled) = match principal {
            SensitiveActionPrincipal::UserSession {
                user_id,
                session_id,
                mfa_enabled,
            } => (user_id, session_id, mfa_enabled),
            // Machine credentials (API keys, CLI device tokens, deployment
            // tokens used by running containers) have no interactive factor
            // to re-verify, so step-up is not "denied" here, it is a no-op —
            // the same reasoning as the unenrolled-user case below, just for
            // a principal that can never enroll one. Their blast radius is
            // already bounded by the key's own scope/permissions, checked by
            // `permission_guard!` in the handler before this runs. Deliberate
            // product decision (not the original default, which denied these
            // outright): interactive step-up doesn't compose with scripted /
            // CI usage, so gating a destructive action here would silently
            // break existing automation rather than add friction to it.
            //
            // The exception is `require_mfa_for_sensitive_actions`, see the
            // type-level docs.
            SensitiveActionPrincipal::ApiKey { user_id, key_id } => {
                let rotates_itself = matches!(
                    action,
                    SensitiveAction::RotateApiKey { api_key_id } if api_key_id == key_id
                );
                if !rotates_itself {
                    if let Some(refusal) = self
                        .refuse_without_a_person(action, &format!("API key {key_id}"))
                        .await?
                    {
                        return Ok(refusal);
                    }
                }
                tracing::info!(
                    user_id = *user_id,
                    key_id = *key_id,
                    action = action.as_str(),
                    step_up = "skipped_machine_principal",
                    "Sensitive action allowed without step-up: API key has no interactive factor to re-verify"
                );
                return Ok(SensitiveActionDecision::Allow);
            }
            SensitiveActionPrincipal::CliToken { user_id } => {
                if let Some(refusal) = self.refuse_without_a_person(action, "a CLI token").await? {
                    return Ok(refusal);
                }
                tracing::info!(
                    user_id = *user_id,
                    action = action.as_str(),
                    step_up = "skipped_machine_principal",
                    "Sensitive action allowed without step-up: CLI token has no interactive factor to re-verify"
                );
                return Ok(SensitiveActionDecision::Allow);
            }
            SensitiveActionPrincipal::DeploymentToken { token_id } => {
                if let Some(refusal) = self
                    .refuse_without_a_person(action, &format!("deployment token {token_id}"))
                    .await?
                {
                    return Ok(refusal);
                }
                tracing::info!(
                    token_id = *token_id,
                    action = action.as_str(),
                    step_up = "skipped_machine_principal",
                    "Sensitive action allowed without step-up: deployment token has no interactive factor to re-verify"
                );
                return Ok(SensitiveActionDecision::Allow);
            }
            // Nobody is there to verify, and unlike a machine credential
            // this caller was refused these actions before it had a
            // principal of its own; it still is.
            SensitiveActionPrincipal::Unattended { user_id, .. } => {
                return Ok(SensitiveActionDecision::Deny {
                    reason: format!(
                        "an unattended caller (user {user_id:?}) cannot verify a second factor"
                    ),
                });
            }
        };

        // No enrolled factor, nothing to re-verify — allow. See the type-level
        // docs for why this is a deliberate policy choice and what it costs.
        //
        // Logged at INFO, not DEBUG: this is the record that the action ran at
        // a *reduced* assurance level. Without it the audit entry for e.g.
        // `create_api_key` is indistinguishable from one where step-up was
        // actually satisfied, and the difference is exactly what an incident
        // responder needs.
        if !mfa_enabled {
            if self.second_factor_required(action).await? {
                return Ok(SensitiveActionDecision::RequireVerification {
                    mfa_setup_required: true,
                });
            }
            tracing::info!(
                user_id = *user_id,
                action = action.as_str(),
                step_up = "skipped_no_mfa",
                "Sensitive action allowed without step-up: user has no MFA enrolled"
            );
            return Ok(SensitiveActionDecision::Allow);
        }

        if action.asks_only_when_required() && !self.second_factor_required(action).await? {
            return Ok(SensitiveActionDecision::Allow);
        }

        let session = temps_entities::sessions::Entity::find_by_id(*session_id)
            .filter(temps_entities::sessions::Column::UserId.eq(*user_id))
            .filter(temps_entities::sessions::Column::ExpiresAt.gt(Utc::now()))
            .filter(temps_entities::sessions::Column::MfaPending.eq(false))
            .one(self.db.as_ref())
            .await
            .map_err(|error| SensitiveActionAuthorizationError {
                action: action.as_str(),
                reason: format!(
                    "failed to load active session {session_id} for user {user_id}: {error}"
                ),
            })?;

        let Some(session) = session else {
            return Ok(SensitiveActionDecision::Deny {
                reason: format!(
                    "Authenticated session {session_id} for user {user_id} is no longer active"
                ),
            });
        };

        if session
            .step_up_expires_at
            .is_some_and(|expires_at| expires_at > Utc::now())
        {
            return Ok(SensitiveActionDecision::Allow);
        }

        Ok(SensitiveActionDecision::RequireVerification {
            mfa_setup_required: false,
        })
    }
}

/// Whether `session_id` is a live, fully authenticated session of `user_id`
/// that completed second-factor verification within the step-up window.
///
/// This is the proof that "someone who holds this account's second factor is
/// at the keyboard right now". Changes to the factors themselves are checked
/// against it directly, under the `users` row lock, rather than only through
/// the pluggable [`SensitiveActionAuthorizer`]: a policy may add to that
/// requirement but must not be able to remove it.
pub(crate) async fn session_has_recent_step_up<C: sea_orm::ConnectionTrait>(
    conn: &C,
    user_id: i32,
    session_id: i32,
) -> Result<bool, sea_orm::DbErr> {
    let now = Utc::now();
    let session = temps_entities::sessions::Entity::find_by_id(session_id)
        .filter(temps_entities::sessions::Column::UserId.eq(user_id))
        .filter(temps_entities::sessions::Column::ExpiresAt.gt(now))
        .filter(temps_entities::sessions::Column::MfaPending.eq(false))
        .one(conn)
        .await?;
    Ok(session
        .and_then(|session| session.step_up_expires_at)
        .is_some_and(|expires_at| expires_at > now))
}

/// What the default policy asks of an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionAssurance {
    /// The acting user re-verifies their own second factor (see
    /// [`DefaultSensitiveActionAuthorizer`]).
    StepUp,
    /// A second person approves it while approvals are on (ADR-136); while
    /// they are off, which is the default, it is allowed as it always was.
    /// Only `require_mfa_for_sensitive_actions` asks more of them.
    SecondPerson,
    /// A second person approves it while approvals are on, whichever
    /// credential asks: it lets an administrator obtain or control another
    /// account, which could then be the second person. While approvals are
    /// off it is [`StepUp`](Self::StepUp), as it always was.
    SecondPersonElseStepUp,
    /// [`StepUp`](Self::StepUp), whatever the settings say: a person who has no
    /// second factor sets one up first, and a machine credential is refused. For
    /// what nobody can undo.
    PersonWithSecondFactor,
    /// [`StepUp`](Self::StepUp) for the account's own browser session. While
    /// approvals are on, a machine credential is refused.
    StepUpInPerson,
}

/// Whether the default policy asks a second person about `action` of
/// `principal` once approvals are on: what a write checks again when nobody
/// was asked (ADR-136 D5).
pub(crate) fn may_need_second_person(
    action: &SensitiveAction,
    principal: &SensitiveActionPrincipal,
) -> bool {
    match action_assurance(action) {
        ActionAssurance::StepUp | ActionAssurance::PersonWithSecondFactor => false,
        ActionAssurance::SecondPerson | ActionAssurance::SecondPersonElseStepUp => true,
        ActionAssurance::StepUpInPerson => is_machine_credential(principal),
    }
}

fn is_machine_credential(principal: &SensitiveActionPrincipal) -> bool {
    matches!(
        principal,
        SensitiveActionPrincipal::ApiKey { .. }
            | SensitiveActionPrincipal::CliToken { .. }
            | SensitiveActionPrincipal::DeploymentToken { .. }
    )
}

/// The default policy's answer for every action. No wildcard: a new action
/// does not compile until it is given one.
fn action_assurance(action: &SensitiveAction) -> ActionAssurance {
    match action {
        SensitiveAction::CreateApiKey
        | SensitiveAction::InstallExternalPlugin { .. }
        | SensitiveAction::ChangeExternalPluginGrants { .. }
        | SensitiveAction::UninstallExternalPlugin { .. }
        | SensitiveAction::RotateApiKey { .. }
        | SensitiveAction::WidenApiKeyNetworks { .. }
        | SensitiveAction::DeleteEnvironment { .. }
        | SensitiveAction::DrainNode { .. }
        | SensitiveAction::RemoveNode { .. }
        | SensitiveAction::EnableWireguardMesh
        | SensitiveAction::DisableWireguardMesh
        | SensitiveAction::DisableOidcProvider { .. }
        | SensitiveAction::CreateNodePairing
        | SensitiveAction::AddNodeOverSsh
        | SensitiveAction::SetWireguardMeshHub
        | SensitiveAction::ChangeClusterComputePool
        | SensitiveAction::ChangeClusterNetworkId
        | SensitiveAction::EvictNodeSandboxes { .. }
        | SensitiveAction::RotateClusterCa
        | SensitiveAction::RestoreExternalService { .. }
        | SensitiveAction::ReplaceServiceDatabase { .. }
        | SensitiveAction::DeleteBackup { .. }
        | SensitiveAction::RollbackPgUpgrade { .. }
        | SensitiveAction::DeleteTeam { .. }
        | SensitiveAction::DeleteDomain { .. }
        | SensitiveAction::DeleteGitProvider { .. }
        | SensitiveAction::ReauthorizeGitConnection
        | SensitiveAction::DeleteGitConnection { .. }
        | SensitiveAction::RotateDeploymentToken { .. }
        | SensitiveAction::DeleteDeploymentToken { .. }
        // Asked only while `require_mfa_for_sensitive_actions` is on. The
        // rules for signing in are not held for a second person (ADR-136 D8).
        | SensitiveAction::CreateDeploymentToken { .. }
        | SensitiveAction::WidenDeploymentToken { .. }
        | SensitiveAction::CreateNodeToken
        | SensitiveAction::AllowDeploymentApiAccess { .. }
        | SensitiveAction::WidenDefaultDeploymentApiAccess
        | SensitiveAction::ChangeConsoleAccess
        | SensitiveAction::RelaxSignInRules
        | SensitiveAction::RetentionRetroactiveApply { .. }
        | SensitiveAction::ClaimDockerSocketSlug { .. }
        | SensitiveAction::ReleaseDockerSocketSlug { .. }
        | SensitiveAction::ChangeDockerSocketHealth { .. }
        | SensitiveAction::ChangeAddressAudience { .. }
        | SensitiveAction::DeleteTailscaleService { .. }
        | SensitiveAction::ChangeTailnetPrincipals { .. }
        | SensitiveAction::PublishEnvironmentHosts { .. }
        | SensitiveAction::AllowContainerCapabilities { .. } => ActionAssurance::StepUp,
        SensitiveAction::KeepEncryptionKey => ActionAssurance::PersonWithSecondFactor,
        SensitiveAction::CreateOidcProvider
        | SensitiveAction::UpdateOidcProvider { .. }
        | SensitiveAction::CreateOidcRoleMapping { .. }
        | SensitiveAction::DeleteOidcRoleMapping { .. }
        | SensitiveAction::AssignRole { .. }
        | SensitiveAction::ResetUserPassword { .. }
        | SensitiveAction::ResetUserMfa { .. }
        | SensitiveAction::ResetUserSsoLink { .. } => ActionAssurance::SecondPersonElseStepUp,
        // Each decides who can sign in as the caller from now on.
        SensitiveAction::UpdateAccountEmail
        | SensitiveAction::AllowOwnSsoLink
        | SensitiveAction::ManageSecondFactors => ActionAssurance::StepUpInPerson,
        SensitiveAction::UpdateComposeSecurityPolicy { .. }
        | SensitiveAction::CreateProject
        | SensitiveAction::ChangeProjectSource { .. }
        | SensitiveAction::ChangeApprovalSettings
        | SensitiveAction::DeployToProtectedEnvironment { .. }
        | SensitiveAction::PromoteToProtectedEnvironment { .. }
        | SensitiveAction::RollbackProtectedEnvironment { .. }
        | SensitiveAction::UnprotectEnvironment { .. }
        | SensitiveAction::CreateUser
        | SensitiveAction::RestoreUser { .. }
        | SensitiveAction::ChangeUserEmail { .. }
        | SensitiveAction::EnableCloudConsoleAccess
        | SensitiveAction::ChangeAccountMailServer
        | SensitiveAction::ChangeExternalUrl => ActionAssurance::SecondPerson,
    }
}

#[derive(Debug, Error)]
pub enum StepUpError {
    #[error("Sensitive-action verification requires an authenticated browser session")]
    SessionRequired,
    #[error("User {user_id} must configure MFA before sensitive actions can be verified")]
    MfaNotConfigured { user_id: i32 },
    #[error("MFA code is invalid for user {user_id}")]
    InvalidCode { user_id: i32 },
    #[error("Passkey assertion is invalid for user {user_id}")]
    InvalidPasskey { user_id: i32 },
    #[error(
        "No passkey challenge is outstanding for user {user_id} in session {session_id}; it expired or was already used"
    )]
    PasskeyChallengeMissing { user_id: i32, session_id: i32 },
    #[error(
        "Second-factor verification for user {user_id} is locked for {retry_after_seconds}s after repeated failures"
    )]
    LockedOut {
        user_id: i32,
        retry_after_seconds: i64,
    },
    #[error("User {user_id} was not found while verifying a sensitive action")]
    UserNotFound { user_id: i32 },
    #[error("Session {session_id} for user {user_id} is invalid or expired")]
    SessionNotFound { user_id: i32, session_id: i32 },
    #[error("The stored second factor of user {user_id} cannot be read: {reason}")]
    SecretUnreadable { user_id: i32, reason: String },
    #[error("Failed to verify MFA for user {user_id}: {reason}")]
    Verification { user_id: i32, reason: String },
    #[error("Failed to {operation} for user {user_id}, session {session_id:?}: {reason}")]
    Database {
        operation: &'static str,
        user_id: i32,
        session_id: Option<i32>,
        reason: String,
    },
}

/// Verifies a user's configured MFA method (a code, or a passkey) and
/// elevates only the current browser session for a short, bounded window.
pub struct StepUpService {
    db: Arc<sea_orm::DatabaseConnection>,
    user_service: Arc<UserService>,
}

impl StepUpService {
    pub fn new(db: Arc<sea_orm::DatabaseConnection>, user_service: Arc<UserService>) -> Self {
        Self { db, user_service }
    }

    pub async fn verify_and_elevate(
        &self,
        user_id: i32,
        session_id: i32,
        code: &str,
    ) -> Result<chrono::DateTime<Utc>, StepUpError> {
        let transaction = self
            .db
            .begin()
            .await
            .map_err(|error| StepUpError::Database {
                operation: "begin atomic verification",
                user_id,
                session_id: Some(session_id),
                reason: error.to_string(),
            })?;

        let valid = self
            .user_service
            .verify_mfa_code_in_transaction(&transaction, user_id, code)
            .await
            .map_err(|error| match error {
                crate::user_service::UserServiceError::MfaNotSetup(_) => {
                    StepUpError::MfaNotConfigured { user_id }
                }
                crate::user_service::UserServiceError::NotFound(_) => {
                    StepUpError::UserNotFound { user_id }
                }
                crate::user_service::UserServiceError::MfaLocked {
                    retry_after_seconds,
                    ..
                } => StepUpError::LockedOut {
                    user_id,
                    retry_after_seconds,
                },
                crate::user_service::UserServiceError::Database { reason } => {
                    StepUpError::Database {
                        operation: "verify MFA",
                        user_id,
                        session_id: Some(session_id),
                        reason,
                    }
                }
                crate::user_service::UserServiceError::MfaSecretUnreadable { user_id, reason } => {
                    StepUpError::SecretUnreadable { user_id, reason }
                }
                other => StepUpError::Verification {
                    user_id,
                    reason: other.to_string(),
                },
            })?;
        if !valid {
            // The rejection was recorded against the user's failure counter
            // inside this transaction; commit it so the per-user throttle
            // sees it. Rolling back here would make every guess free.
            transaction
                .commit()
                .await
                .map_err(|error| StepUpError::Database {
                    operation: "commit the rejected verification",
                    user_id,
                    session_id: Some(session_id),
                    reason: error.to_string(),
                })?;
            return Err(StepUpError::InvalidCode { user_id });
        }

        self.elevate_and_commit(transaction, user_id, session_id)
            .await
    }

    /// Step up with a passkey: check `credential` against the challenge
    /// issued to this session and, when it is valid, elevate the session.
    ///
    /// Shares the per-user failure counter and lockout with code
    /// verification. A rejected assertion is committed before it is
    /// reported, exactly like a wrong code.
    pub async fn verify_passkey_and_elevate(
        &self,
        relying_party: &crate::passkey_service::RelyingParty,
        user_id: i32,
        session_id: i32,
        credential: &webauthn_rs::prelude::PublicKeyCredential,
    ) -> Result<chrono::DateTime<Utc>, StepUpError> {
        use crate::passkey_service::{AssertionOutcome, PasskeyError};

        let database = |operation: &'static str| {
            move |error: sea_orm::DbErr| StepUpError::Database {
                operation,
                user_id,
                session_id: Some(session_id),
                reason: error.to_string(),
            }
        };
        let transaction = self
            .db
            .begin()
            .await
            .map_err(database("begin atomic verification"))?;

        // The assertion check, the failure counter and the elevation below
        // all rely on this exclusive row lock.
        let user = temps_entities::users::Entity::find_by_id(user_id)
            .filter(temps_entities::users::Column::DeletedAt.is_null())
            .lock_exclusive()
            .one(&transaction)
            .await
            .map_err(database("lock the user"))?
            .ok_or(StepUpError::UserNotFound { user_id })?;
        if !user.mfa_enabled {
            return Err(StepUpError::MfaNotConfigured { user_id });
        }

        let now = Utc::now();
        let guard = crate::mfa_guard::load_guard(&transaction, user_id)
            .await
            .map_err(|error| StepUpError::Verification {
                user_id,
                reason: error.to_string(),
            })?;
        if let Some(retry_after_seconds) = guard.lockout_remaining_seconds(now) {
            return Err(StepUpError::LockedOut {
                user_id,
                retry_after_seconds,
            });
        }

        let outcome = crate::passkey_service::verify_assertion(
            &transaction,
            relying_party,
            user_id,
            session_id,
            &guard,
            credential,
            now,
        )
        .await
        .map_err(|error| match error {
            PasskeyError::Database {
                operation, source, ..
            } => StepUpError::Database {
                operation,
                user_id,
                session_id: Some(session_id),
                reason: source.to_string(),
            },
            other => StepUpError::Verification {
                user_id,
                reason: other.to_string(),
            },
        })?;
        match outcome {
            AssertionOutcome::Accepted { .. } => {}
            AssertionOutcome::Rejected => {
                // The rejection was recorded against the user's failure
                // counter inside this transaction; commit it so the per-user
                // throttle sees it.
                transaction
                    .commit()
                    .await
                    .map_err(database("commit the rejected verification"))?;
                return Err(StepUpError::InvalidPasskey { user_id });
            }
            AssertionOutcome::NoCeremony => {
                return Err(StepUpError::PasskeyChallengeMissing {
                    user_id,
                    session_id,
                });
            }
        }

        self.elevate_and_commit(transaction, user_id, session_id)
            .await
    }

    /// Mark `session_id` as recently verified and commit `transaction`, which
    /// already holds the accepted factor. One commit, so a spent recovery
    /// code or passkey counter and the elevation it bought cannot come apart.
    async fn elevate_and_commit(
        &self,
        transaction: sea_orm::DatabaseTransaction,
        user_id: i32,
        session_id: i32,
    ) -> Result<chrono::DateTime<Utc>, StepUpError> {
        let session = temps_entities::sessions::Entity::find_by_id(session_id)
            .filter(temps_entities::sessions::Column::UserId.eq(user_id))
            .filter(temps_entities::sessions::Column::ExpiresAt.gt(Utc::now()))
            .filter(temps_entities::sessions::Column::MfaPending.eq(false))
            .one(&transaction)
            .await
            .map_err(|error| StepUpError::Database {
                operation: "load the active session",
                user_id,
                session_id: Some(session_id),
                reason: error.to_string(),
            })?
            .ok_or(StepUpError::SessionNotFound {
                user_id,
                session_id,
            })?;

        let expires_at = Utc::now() + Duration::minutes(STEP_UP_TTL_MINUTES);
        let mut session_update: temps_entities::sessions::ActiveModel = session.into();
        session_update.step_up_expires_at = Set(Some(expires_at));
        session_update
            .update(&transaction)
            .await
            .map_err(|error| StepUpError::Database {
                operation: "persist the elevated session",
                user_id,
                session_id: Some(session_id),
                reason: error.to_string(),
            })?;
        transaction
            .commit()
            .await
            .map_err(|error| StepUpError::Database {
                operation: "commit atomic verification",
                user_id,
                session_id: Some(session_id),
                reason: error.to_string(),
            })?;

        Ok(expires_at)
    }
}

/// Enforce the active sensitive-action policy and map its stable decisions to
/// Problem Details responses shared by every guarded endpoint.
pub async fn require_sensitive_action(
    authorizer: &dyn SensitiveActionAuthorizer,
    auth: &AuthContext,
    action: SensitiveAction,
) -> Result<(), Problem> {
    let action_name = action.as_str();
    let principal = auth
        .sensitive_action_principal()
        .ok_or_else(|| gate::session_required_problem(action_name))?;

    match authorizer.authorize(&action, &principal).await {
        Ok(SensitiveActionDecision::Allow) => Ok(()),
        Ok(SensitiveActionDecision::RequireVerification { mfa_setup_required }) => Err(
            gate::verification_required_problem(action_name, mfa_setup_required),
        ),
        Ok(SensitiveActionDecision::Deny { reason }) => {
            Err(gate::denied_problem(action_name, &reason))
        }
        // This caller has no request to hold for a second person, so it
        // cannot ask for the approval the policy wants. Running the action
        // would skip that approval; refuse it. An action that can wait for
        // approval goes through `ApprovalGate::require` instead.
        Ok(SensitiveActionDecision::RequireApproval) => {
            Err(gate::approval_not_available_problem(action_name))
        }
        Err(error) => Err(gate::authorization_failed_problem(action_name, &error)),
    }
}

#[cfg(test)]
mod second_factor_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use sea_orm::{DatabaseBackend, MockDatabase};

    struct FixedDecisionAuthorizer(SensitiveActionDecision);

    #[async_trait]
    impl SensitiveActionAuthorizer for FixedDecisionAuthorizer {
        async fn authorize(
            &self,
            _action: &SensitiveAction,
            _principal: &SensitiveActionPrincipal,
        ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
            Ok(self.0.clone())
        }
    }

    fn authorizer_with_sessions(
        sessions: Vec<temps_entities::sessions::Model>,
    ) -> DefaultSensitiveActionAuthorizer {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([sessions])
            .into_connection();
        DefaultSensitiveActionAuthorizer::new(Arc::new(db))
    }

    /// An authorizer that reads `require_mfa_for_sensitive_actions` once for
    /// each of `reads` calls. `None` is an installation without stored
    /// settings.
    pub(super) fn authorizer_with_rule(
        rule: Option<bool>,
        reads: usize,
    ) -> DefaultSensitiveActionAuthorizer {
        let mut db = MockDatabase::new(DatabaseBackend::Postgres);
        for _ in 0..reads {
            db = db.append_query_results([rule_row(rule)]);
        }
        DefaultSensitiveActionAuthorizer::new(Arc::new(db.into_connection()))
    }

    fn rule_row(rule: Option<bool>) -> Vec<temps_entities::settings::Model> {
        rule.map(|rule| temps_entities::settings::Model {
            id: 1,
            data: serde_json::json!({ "require_mfa_for_sensitive_actions": rule }),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        })
        .into_iter()
        .collect()
    }

    /// An authorizer for one action that reads the approval settings and then
    /// the second factor rule.
    pub(super) fn authorizer_with_both(
        approvals: Option<bool>,
        rule: Option<bool>,
    ) -> DefaultSensitiveActionAuthorizer {
        let approvals: Vec<_> = approvals.map(approval_settings_row).into_iter().collect();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([approvals])
            .append_query_results([rule_row(rule)]);
        DefaultSensitiveActionAuthorizer::new(Arc::new(db.into_connection()))
    }

    pub(super) fn browser_principal(mfa_enabled: bool) -> SensitiveActionPrincipal {
        SensitiveActionPrincipal::UserSession {
            user_id: 7,
            session_id: 11,
            mfa_enabled,
        }
    }

    pub(super) fn session(
        step_up_expires_at: Option<chrono::DateTime<Utc>>,
    ) -> temps_entities::sessions::Model {
        temps_entities::sessions::Model {
            id: 11,
            user_id: 7,
            session_token: "redacted".to_string(),
            expires_at: Utc::now() + Duration::days(1),
            mfa_pending: false,
            step_up_expires_at,
            mfa_pending_origin: None,
            mfa_failed_attempts: 0,
            created_at: None,
            last_seen_at: Utc::now(),
        }
    }

    fn user(mfa_enabled: bool) -> temps_entities::users::Model {
        let now = Utc::now();
        temps_entities::users::Model {
            id: 7,
            name: "Sensitive Action User".to_string(),
            email: "sensitive-action@example.com".to_string(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            // Stored as a current enrolment stores it, so a successful
            // verification does not also re-encrypt a legacy plaintext seed.
            mfa_secret: mfa_enabled.then(|| {
                crate::mfa_guard::test_support::sealed("JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP")
            }),
            mfa_enabled,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn guard_upsert() -> sea_orm::MockExecResult {
        sea_orm::MockExecResult {
            last_insert_id: 7,
            rows_affected: 1,
        }
    }

    fn current_totp_code() -> String {
        let secret = base32::RFC4648
            .decode("JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP")
            .expect("test MFA secret is valid base32");
        // In totp-rs 6.0.0: Secret::Raw is gone (Secret is now a struct, not an
        // enum). Raw bytes become Secret via From<Vec<u8>>. TOTP::new is gone;
        // use Builder. generate_current() returns Token (Display), not Result.
        totp_rs::Builder::new()
            .with_algorithm(totp_rs::Algorithm::SHA1)
            .with_digits(6)
            .with_skew(1)
            .with_step_duration(30)
            .with_secret(secret)
            .build_noncompliant()
            .generate_current()
            .to_string()
    }

    #[tokio::test]
    async fn recently_elevated_session_is_allowed() {
        let authorizer =
            authorizer_with_sessions(vec![session(Some(Utc::now() + Duration::minutes(1)))]);
        let decision = authorizer
            .authorize(&SensitiveAction::CreateApiKey, &browser_principal(true))
            .await
            .unwrap();
        assert_eq!(decision, SensitiveActionDecision::Allow);
    }

    #[tokio::test]
    async fn health_probe_socket_write_requires_recent_verification_for_enrolled_admin() {
        let action = SensitiveAction::ChangeDockerSocketHealth { project_id: 3 };
        let authorizer =
            authorizer_with_sessions(vec![session(Some(Utc::now() - Duration::seconds(1)))]);
        assert_eq!(
            authorizer
                .authorize(&action, &browser_principal(true))
                .await
                .unwrap(),
            SensitiveActionDecision::RequireVerification {
                mfa_setup_required: false
            }
        );
        let authorizer =
            authorizer_with_sessions(vec![session(Some(Utc::now() + Duration::minutes(1)))]);
        assert_eq!(
            authorizer
                .authorize(&action, &browser_principal(true))
                .await
                .unwrap(),
            SensitiveActionDecision::Allow
        );
    }

    #[tokio::test]
    async fn expired_elevation_requires_verification() {
        let authorizer =
            authorizer_with_sessions(vec![session(Some(Utc::now() - Duration::seconds(1)))]);
        let decision = authorizer
            .authorize(&SensitiveAction::CreateApiKey, &browser_principal(true))
            .await
            .unwrap();
        assert_eq!(
            decision,
            SensitiveActionDecision::RequireVerification {
                mfa_setup_required: false
            }
        );
    }

    #[tokio::test]
    async fn unenrolled_session_is_allowed_without_step_up() {
        // Step-up re-verifies a factor you already have. Demanding one from a
        // user who never enrolled is a dead end, not a check — and it made the
        // first admin of a fresh self-hosted instance unable to create an API
        // key or complete a CLI device login at all.
        let authorizer = authorizer_with_rule(None, 1);
        let decision = authorizer
            .authorize(&SensitiveAction::CreateApiKey, &browser_principal(false))
            .await
            .unwrap();
        assert_eq!(decision, SensitiveActionDecision::Allow);
    }

    #[tokio::test]
    async fn unenrolled_session_is_allowed_for_every_action_kind() {
        // The policy is per-principal, not per-action: nothing should
        // reintroduce the dead end for one action but not another.
        let authorizer = authorizer_with_rule(None, 2);
        for action in [
            SensitiveAction::CreateApiKey,
            SensitiveAction::DeleteEnvironment {
                project_id: 3,
                environment_id: 7,
            },
        ] {
            let decision = authorizer
                .authorize(&action, &browser_principal(false))
                .await
                .unwrap();
            assert_eq!(
                decision,
                SensitiveActionDecision::Allow,
                "action {} must not demand step-up from an unenrolled user",
                action.as_str()
            );
        }
    }

    #[tokio::test]
    async fn enrolled_session_without_recent_elevation_still_requires_verification() {
        // The other half of the contract: opting into MFA must still buy you
        // the protection. A user WITH a factor and no recent elevation is
        // challenged exactly as before.
        let authorizer = authorizer_with_sessions(vec![session(None)]);
        let decision = authorizer
            .authorize(&SensitiveAction::CreateApiKey, &browser_principal(true))
            .await
            .unwrap();
        assert_eq!(
            decision,
            SensitiveActionDecision::RequireVerification {
                mfa_setup_required: false
            }
        );
    }

    #[tokio::test]
    async fn machine_principals_bypass_step_up() {
        // Machine credentials have no interactive factor to re-verify, and
        // denying them outright silently breaks any automation (e.g. the
        // CLI) that legitimately calls a gated endpoint with a scoped key.
        // See the "Machine credentials" section of the type-level docs.
        let authorizer = authorizer_with_sessions(vec![]);
        for principal in [
            SensitiveActionPrincipal::ApiKey {
                user_id: 7,
                key_id: 9,
            },
            SensitiveActionPrincipal::CliToken { user_id: 7 },
            SensitiveActionPrincipal::DeploymentToken { token_id: 9 },
        ] {
            let decision = authorizer
                .authorize(
                    &SensitiveAction::DeleteEnvironment {
                        project_id: 3,
                        environment_id: 4,
                    },
                    &principal,
                )
                .await
                .unwrap();
            assert_eq!(
                decision,
                SensitiveActionDecision::Allow,
                "principal {:?} must bypass step-up, not be denied",
                principal
            );
        }
    }

    /// The actions a second person approves while approvals are on.
    pub(super) fn second_person_actions() -> Vec<SensitiveAction> {
        vec![
            SensitiveAction::UpdateComposeSecurityPolicy { project_id: 3 },
            SensitiveAction::CreateProject,
            SensitiveAction::ChangeProjectSource { project_id: 3 },
            SensitiveAction::ChangeApprovalSettings,
            SensitiveAction::DeployToProtectedEnvironment {
                project_id: 3,
                environment_id: 4,
            },
            SensitiveAction::PromoteToProtectedEnvironment {
                project_id: 3,
                environment_id: 4,
            },
            SensitiveAction::RollbackProtectedEnvironment {
                project_id: 3,
                environment_id: 4,
            },
            SensitiveAction::UnprotectEnvironment {
                project_id: 3,
                environment_id: 4,
            },
            SensitiveAction::CreateUser,
            SensitiveAction::RestoreUser { user_id: 8 },
            SensitiveAction::ChangeUserEmail { user_id: 8 },
            SensitiveAction::EnableCloudConsoleAccess,
            SensitiveAction::ChangeAccountMailServer,
            SensitiveAction::ChangeExternalUrl,
        ]
    }

    /// The actions that give an administrator another account, or control of
    /// one: held while approvals are on, step-up otherwise.
    fn account_control_actions() -> Vec<SensitiveAction> {
        vec![
            SensitiveAction::AssignRole { user_id: 8 },
            SensitiveAction::ResetUserPassword { user_id: 8 },
            SensitiveAction::ResetUserMfa { user_id: 8 },
            SensitiveAction::ResetUserSsoLink { user_id: 8 },
            SensitiveAction::CreateOidcProvider,
            SensitiveAction::UpdateOidcProvider { provider_id: 2 },
            SensitiveAction::CreateOidcRoleMapping { provider_id: 2 },
            SensitiveAction::DeleteOidcRoleMapping { mapping_id: 5 },
        ]
    }

    fn attended_principals() -> Vec<SensitiveActionPrincipal> {
        every_principal()
            .into_iter()
            .filter(|principal| !matches!(principal, SensitiveActionPrincipal::Unattended { .. }))
            .collect()
    }

    pub(super) fn every_principal() -> Vec<SensitiveActionPrincipal> {
        vec![
            browser_principal(true),
            browser_principal(false),
            SensitiveActionPrincipal::ApiKey {
                user_id: 7,
                key_id: 9,
            },
            SensitiveActionPrincipal::CliToken { user_id: 7 },
            SensitiveActionPrincipal::DeploymentToken { token_id: 9 },
            SensitiveActionPrincipal::Unattended {
                user_id: Some(7),
                key_id: Some(9),
            },
            SensitiveActionPrincipal::Unattended {
                user_id: None,
                key_id: None,
            },
        ]
    }

    fn approval_settings_row(enabled: bool) -> temps_entities::approval_settings::Model {
        let now = Utc::now();
        temps_entities::approval_settings::Model {
            id: temps_entities::approval_settings::SETTINGS_ROW_ID,
            enabled,
            approver_mfa_min_age_hours: 24,
            request_ttl_hours: 24,
            updated_by: Some(1),
            created_at: now,
            updated_at: now,
        }
    }

    /// An authorizer whose database answers one settings read per ask and
    /// nothing else. A policy that went on to read the session, to challenge
    /// for a second factor, would get a database error instead of a row.
    fn authorizer_with_approval_settings(
        settings: Option<bool>,
        asks: usize,
    ) -> DefaultSensitiveActionAuthorizer {
        let mut db = MockDatabase::new(DatabaseBackend::Postgres);
        for _ in 0..asks {
            db = db.append_query_results([settings
                .map(approval_settings_row)
                .into_iter()
                .collect::<Vec<_>>()]);
        }
        DefaultSensitiveActionAuthorizer::new(Arc::new(db.into_connection()))
    }

    #[tokio::test]
    async fn second_person_actions_are_allowed_for_everyone_while_approvals_are_off() {
        // Off is the default, both as a saved row and as no row at all. These
        // actions ran without a challenge before they were routed here, for
        // an enrolled browser session as much as for an API key.
        for settings in [None, Some(false)] {
            for action in second_person_actions() {
                for principal in every_principal() {
                    let decision = authorizer_with_both(settings, None)
                        .authorize(&action, &principal)
                        .await
                        .unwrap();
                    assert_eq!(
                        decision,
                        SensitiveActionDecision::Allow,
                        "{} by {principal:?} with settings {settings:?}",
                        action.as_str()
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn second_person_actions_need_approval_from_everyone_while_approvals_are_on() {
        // No principal is exempt: a machine credential that could act alone
        // would be the way round the second person.
        let asks = second_person_actions().len() * every_principal().len();
        let authorizer = authorizer_with_approval_settings(Some(true), asks);
        for action in second_person_actions() {
            for principal in every_principal() {
                let decision = authorizer.authorize(&action, &principal).await.unwrap();
                assert_eq!(
                    decision,
                    SensitiveActionDecision::RequireApproval,
                    "{} by {principal:?}",
                    action.as_str()
                );
            }
        }
    }

    #[tokio::test]
    async fn account_control_needs_a_second_person_from_every_credential_while_approvals_are_on() {
        // An API key skips step-up; it must not skip this. Otherwise one
        // administrator makes, or takes over, the account that approves.
        let asks = account_control_actions().len() * attended_principals().len();
        let authorizer = authorizer_with_approval_settings(Some(true), asks);
        for action in account_control_actions() {
            for principal in attended_principals() {
                assert_eq!(
                    authorizer.authorize(&action, &principal).await.unwrap(),
                    SensitiveActionDecision::RequireApproval,
                    "{} by {principal:?}",
                    action.as_str()
                );
            }
        }
    }

    #[tokio::test]
    async fn disabling_an_identity_provider_asks_for_step_up_and_never_a_second_person() {
        let action = SensitiveAction::DisableOidcProvider { provider_id: 2 };
        // Only the session is there to read: asking whether approvals are on
        // would get a database error.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![session(None)]])
            .into_connection();
        assert_eq!(
            DefaultSensitiveActionAuthorizer::new(Arc::new(db))
                .authorize(&action, &browser_principal(true))
                .await
                .unwrap(),
            SensitiveActionDecision::RequireVerification {
                mfa_setup_required: false
            }
        );
        let nothing_to_read = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        assert_eq!(
            DefaultSensitiveActionAuthorizer::new(Arc::new(nothing_to_read))
                .authorize(
                    &action,
                    &SensitiveActionPrincipal::ApiKey {
                        user_id: 7,
                        key_id: 9,
                    },
                )
                .await
                .unwrap(),
            SensitiveActionDecision::Allow
        );
    }

    #[tokio::test]
    async fn account_control_keeps_its_step_up_while_approvals_are_off() {
        for settings in [None, Some(false)] {
            for action in account_control_actions() {
                let settings_row = || {
                    settings
                        .map(approval_settings_row)
                        .into_iter()
                        .collect::<Vec<_>>()
                };
                // An enrolled browser session is challenged, as before.
                let db = MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([settings_row()])
                    .append_query_results([vec![session(None)]])
                    .into_connection();
                assert_eq!(
                    DefaultSensitiveActionAuthorizer::new(Arc::new(db))
                        .authorize(&action, &browser_principal(true))
                        .await
                        .unwrap(),
                    SensitiveActionDecision::RequireVerification {
                        mfa_setup_required: false
                    },
                    "{}",
                    action.as_str()
                );
                // Everyone with nothing to verify passes, as before.
                for principal in attended_principals().into_iter().skip(1) {
                    assert_eq!(
                        authorizer_with_both(settings, None)
                            .authorize(&action, &principal)
                            .await
                            .unwrap(),
                        SensitiveActionDecision::Allow,
                        "{} by {principal:?}",
                        action.as_str()
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn how_an_account_is_signed_in_to_is_not_changed_with_a_key_while_approvals_are_on() {
        // A key names its owner, but whoever issued it holds it too.
        let machines = || attended_principals().into_iter().skip(2);
        for action in [
            SensitiveAction::UpdateAccountEmail,
            SensitiveAction::AllowOwnSsoLink,
            SensitiveAction::ManageSecondFactors,
        ] {
            for (enabled, expected) in [
                (true, SensitiveActionDecision::RequireApproval),
                (false, SensitiveActionDecision::Allow),
            ] {
                for principal in machines() {
                    assert_eq!(
                        authorizer_with_both(Some(enabled), None)
                            .authorize(&action, &principal)
                            .await
                            .unwrap(),
                        expected,
                        "{} {principal:?}",
                        action.as_str()
                    );
                }
            }
            // The owner's own session verifies their factor and reads no setting.
            let authorizer = authorizer_with_sessions(vec![session(None)]);
            assert_eq!(
                authorizer
                    .authorize(&action, &browser_principal(true))
                    .await
                    .unwrap(),
                SensitiveActionDecision::RequireVerification {
                    mfa_setup_required: false
                },
                "{}",
                action.as_str()
            );
        }
    }

    #[tokio::test]
    async fn unreadable_approval_settings_fail_the_check_instead_of_allowing() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
            .into_connection();
        let authorizer = DefaultSensitiveActionAuthorizer::new(Arc::new(db));

        let error = authorizer
            .authorize(&SensitiveAction::CreateProject, &browser_principal(false))
            .await
            .expect_err("an unreadable setting must not read as off");

        assert_eq!(error.action, "create_project");
        assert!(
            error.reason.contains("approval settings"),
            "{}",
            error.reason
        );
    }

    #[tokio::test]
    async fn step_up_actions_never_ask_for_a_second_person() {
        // The settings are not read at all for these: the mock database holds
        // only the session, so an extra read would take that row and the
        // decision below would come out as a denial.
        let authorizer =
            authorizer_with_sessions(vec![session(Some(Utc::now() + Duration::minutes(1)))]);
        let decision = authorizer
            .authorize(&SensitiveAction::CreateApiKey, &browser_principal(true))
            .await
            .unwrap();
        assert_eq!(decision, SensitiveActionDecision::Allow);
    }

    #[tokio::test]
    async fn an_unattended_caller_is_denied_step_up_actions() {
        let authorizer = authorizer_with_sessions(vec![]);
        for user_id in [Some(7), None] {
            let decision = authorizer
                .authorize(
                    &SensitiveAction::DeleteEnvironment {
                        project_id: 3,
                        environment_id: 4,
                    },
                    &SensitiveActionPrincipal::Unattended {
                        user_id,
                        key_id: None,
                    },
                )
                .await
                .unwrap();
            assert!(
                matches!(decision, SensitiveActionDecision::Deny { .. }),
                "unattended caller {user_id:?} got {decision:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_caller_that_cannot_hold_a_request_is_refused_when_approval_is_required() {
        let auth = AuthContext::new_persisted_session(user(true), crate::Role::Admin, 11);
        let error = require_sensitive_action(
            &FixedDecisionAuthorizer(SensitiveActionDecision::RequireApproval),
            &auth,
            SensitiveAction::CreateProject,
        )
        .await
        .expect_err("an action that needs approval must not run here");

        assert_eq!(error.status_code, StatusCode::FORBIDDEN);
        assert_eq!(
            error.body.get("error_code"),
            Some(&serde_json::json!("APPROVAL_NOT_AVAILABLE"))
        );
        assert_eq!(
            error.body.get("action"),
            Some(&serde_json::json!("create_project"))
        );
    }

    #[tokio::test]
    async fn verification_decision_maps_to_actionable_428_problem() {
        let auth = AuthContext::new_persisted_session(user(true), crate::Role::Admin, 11);
        let error = require_sensitive_action(
            &FixedDecisionAuthorizer(SensitiveActionDecision::RequireVerification {
                mfa_setup_required: false,
            }),
            &auth,
            SensitiveAction::CreateApiKey,
        )
        .await
        .expect_err("verification must interrupt the mutation");

        assert_eq!(error.status_code, StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(
            error.body.get("error_code"),
            Some(&serde_json::json!("STEP_UP_REQUIRED"))
        );
        assert_eq!(
            error.body.get("action"),
            Some(&serde_json::json!("create_api_key"))
        );
        assert_eq!(
            error.body.get("mfa_setup_required"),
            Some(&serde_json::json!(false))
        );
    }

    #[tokio::test]
    async fn policy_denial_does_not_disclose_implementation_reason() {
        let auth = AuthContext::new_persisted_session(user(true), crate::Role::Admin, 11);
        let error = require_sensitive_action(
            &FixedDecisionAuthorizer(SensitiveActionDecision::Deny {
                reason: "private policy detail".to_string(),
            }),
            &auth,
            SensitiveAction::CreateApiKey,
        )
        .await
        .expect_err("denied policy must interrupt the mutation");

        assert_eq!(error.status_code, StatusCode::FORBIDDEN);
        assert!(!format!("{:?}", error.body).contains("private policy detail"));
    }

    #[tokio::test]
    async fn verification_elevates_only_the_selected_session() {
        let test_user = user(true);
        let active_session = session(None);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![test_user]])
            .append_query_results([Vec::<temps_entities::user_mfa_guards::Model>::new()])
            .append_query_results([vec![active_session]])
            .append_query_results([vec![session(Some(
                Utc::now() + Duration::minutes(STEP_UP_TTL_MINUTES),
            ))]])
            .append_exec_results([guard_upsert()])
            .into_connection();
        let db = Arc::new(db);
        let service = StepUpService::new(
            db.clone(),
            Arc::new(UserService::new(
                db.clone(),
                crate::mfa_guard::test_support::encryption(),
            )),
        );

        let expires_at = service
            .verify_and_elevate(7, 11, &current_totp_code())
            .await
            .expect("valid MFA should elevate the active session");

        assert!(expires_at > Utc::now() + Duration::minutes(4));

        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service released the database")
            .into_transaction_log();
        assert_eq!(log.len(), 1, "verification and elevation must be atomic");
        let statements = log[0].statements();
        assert!(
            statements
                .iter()
                .any(|statement| statement.sql.contains("FOR UPDATE")),
            "the MFA user row must remain locked until elevation commits"
        );
        assert!(statements.iter().any(|statement| {
            statement.sql.starts_with("UPDATE \"sessions\"")
                && statement.sql.contains("step_up_expires_at")
        }));
    }

    #[tokio::test]
    async fn verification_requires_mfa_enrollment() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![user(false)]])
            .into_connection();
        let db = Arc::new(db);
        let service = StepUpService::new(
            db.clone(),
            Arc::new(UserService::new(
                db,
                crate::mfa_guard::test_support::encryption(),
            )),
        );

        let result = service.verify_and_elevate(7, 11, "123456").await;
        assert!(matches!(
            result,
            Err(StepUpError::MfaNotConfigured { user_id: 7 })
        ));
    }

    #[tokio::test]
    async fn invalid_code_does_not_elevate_the_session() {
        let test_user = user(true);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![test_user]])
            .append_query_results([Vec::<temps_entities::user_mfa_guards::Model>::new()])
            .append_exec_results([guard_upsert()])
            .into_connection();
        let db = Arc::new(db);
        let service = StepUpService::new(
            db.clone(),
            Arc::new(UserService::new(
                db.clone(),
                crate::mfa_guard::test_support::encryption(),
            )),
        );

        let result = service.verify_and_elevate(7, 11, "not-a-code").await;
        assert!(matches!(
            result,
            Err(StepUpError::InvalidCode { user_id: 7 })
        ));

        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service released the database")
            .into_transaction_log();
        let statements = log[0].statements();
        assert!(
            statements
                .iter()
                .any(|statement| statement.sql.contains("\"user_mfa_guards\"")
                    && statement.sql.contains("failed_attempts")),
            "a wrong code must be recorded against the per-user throttle"
        );
        assert!(
            !statements
                .iter()
                .any(|statement| statement.sql.starts_with("UPDATE \"sessions\"")),
            "a wrong code must not elevate"
        );
    }

    #[tokio::test]
    async fn expired_session_is_rejected_without_committing_elevation() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![user(true)]])
            .append_query_results([Vec::<temps_entities::user_mfa_guards::Model>::new()])
            .append_query_results([Vec::<temps_entities::sessions::Model>::new()])
            .append_exec_results([guard_upsert()])
            .into_connection();
        let db = Arc::new(db);
        let service = StepUpService::new(
            db.clone(),
            Arc::new(UserService::new(
                db,
                crate::mfa_guard::test_support::encryption(),
            )),
        );

        let result = service
            .verify_and_elevate(7, 11, &current_totp_code())
            .await;
        assert!(matches!(
            result,
            Err(StepUpError::SessionNotFound {
                user_id: 7,
                session_id: 11
            })
        ));
    }

    // ---- DB-backed: replay and per-user throttling on step-up ----

    const STEP_UP_SECRET: &str = "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP";

    async fn step_up_env() -> Option<(temps_test_utils::TestDatabase, StepUpService, i32, i32)> {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return None;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let user = temps_entities::users::ActiveModel {
            email: Set("step-up@example.com".to_string()),
            name: Set("Step Up".to_string()),
            email_verified: Set(true),
            mfa_enabled: Set(true),
            mfa_secret: Set(Some(STEP_UP_SECRET.to_string())),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        let session = temps_entities::sessions::ActiveModel {
            user_id: Set(user.id),
            session_token: Set("step-up-session".to_string()),
            expires_at: Set(Utc::now() + Duration::days(1)),
            mfa_pending: Set(false),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        let service = StepUpService::new(
            db.db.clone(),
            Arc::new(UserService::new(
                db.db.clone(),
                crate::mfa_guard::test_support::encryption(),
            )),
        );
        Some((db, service, user.id, session.id))
    }

    fn step_up_wrong_code() -> String {
        let totp = crate::mfa_guard::build_totp(0, STEP_UP_SECRET).unwrap();
        let now = Utc::now().timestamp() as u64;
        (0..1_000_000)
            .map(|n| format!("{n:06}"))
            .find(|candidate| totp.check(candidate, now).is_none())
            .unwrap()
    }

    #[tokio::test]
    async fn step_up_code_cannot_be_replayed() {
        let Some((_db, service, user_id, session_id)) = step_up_env().await else {
            return;
        };
        let code = current_totp_code();
        service
            .verify_and_elevate(user_id, session_id, &code)
            .await
            .expect("a fresh code elevates");
        let replay = service.verify_and_elevate(user_id, session_id, &code).await;
        assert!(
            matches!(replay, Err(StepUpError::InvalidCode { .. })),
            "the same TOTP code must not elevate twice: {replay:?}"
        );
    }

    /// The server runs with another key file than the one the secret was sealed
    /// with. No code can be right, and the answer says what helps.
    #[tokio::test]
    async fn a_second_factor_the_key_does_not_open_is_not_a_failed_code() {
        let Some((db, service, user_id, session_id)) = step_up_env().await else {
            return;
        };
        let original = temps_core::EncryptionService::new(&"9".repeat(64)).unwrap();
        temps_entities::users::ActiveModel {
            id: Set(user_id),
            mfa_secret: Set(Some(format!(
                "{}{}",
                crate::mfa_guard::MFA_SECRET_ENCRYPTED_PREFIX,
                original.encrypt_string(STEP_UP_SECRET).unwrap()
            ))),
            ..Default::default()
        }
        .update(db.db.as_ref())
        .await
        .unwrap();
        let refused = service
            .verify_and_elevate(user_id, session_id, &current_totp_code())
            .await;
        assert!(
            matches!(refused, Err(StepUpError::SecretUnreadable { user_id: of, .. }) if of == user_id),
            "{refused:?}"
        );
        let answer = crate::handlers::second_factor_unreadable();
        assert_eq!(answer.status_code, StatusCode::CONFLICT);
        let body = serde_json::to_string(&answer.body).unwrap();
        for command in ["temps encryption-key keep", "--clear-mfa"] {
            assert!(body.contains(command), "{command}: {body}");
        }
    }

    #[tokio::test]
    async fn step_up_failures_are_persisted_and_lock_the_user() {
        let Some((db, service, user_id, session_id)) = step_up_env().await else {
            return;
        };
        let wrong = step_up_wrong_code();
        for attempt in 1..=crate::mfa_guard::USER_LOCKOUT_THRESHOLD {
            let result = service
                .verify_and_elevate(user_id, session_id, &wrong)
                .await;
            assert!(
                matches!(result, Err(StepUpError::InvalidCode { .. })),
                "attempt {attempt}: {result:?}"
            );
        }
        let guard = temps_entities::user_mfa_guards::Entity::find_by_id(user_id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .expect("failures must be committed, not rolled back");
        assert_eq!(
            guard.failed_attempts,
            crate::mfa_guard::USER_LOCKOUT_THRESHOLD
        );

        let locked = service
            .verify_and_elevate(user_id, session_id, &current_totp_code())
            .await;
        assert!(
            matches!(locked, Err(StepUpError::LockedOut { retry_after_seconds, .. }) if retry_after_seconds > 0),
            "a correct code must be refused while locked: {locked:?}"
        );
    }
}
