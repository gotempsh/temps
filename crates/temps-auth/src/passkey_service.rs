// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Passkeys (WebAuthn credentials) as a second factor.
//!
//! A passkey sits beside the authenticator app: either, or both, make
//! `users.mfa_enabled` true, and the recovery codes issued with the first of
//! them cover both. This module owns registering, listing, renaming and
//! removing passkeys, and checking an assertion; the sign-in challenge and
//! step-up call [`verify_assertion`] from inside their own transactions.
//!
//! # Relying party
//!
//! A passkey is bound to a hostname (the WebAuthn *relying party ID*), and a
//! browser only runs a ceremony on a secure page whose host is that name or a
//! subdomain of it. Both come from the instance's `external_url` setting, so
//! passkeys need one that is `https://` on a domain name (`http://localhost`
//! is accepted for development). Without it [`resolve_relying_party`] says
//! exactly what is missing, so the console can explain it instead of hiding
//! the feature. Changing the hostname later orphans every passkey, which is
//! why recovery codes are always issued with the first second factor.
//!
//! # Ceremonies
//!
//! Registration and authentication are two requests each. The challenge
//! issued by the first is stored in `user_passkey_ceremonies`, keyed by the
//! session that asked (one per purpose), and deleted by the second before the
//! answer is evaluated. A challenge can therefore be answered once, only by
//! the session it was issued to, and only until it expires.
//!
//! # Locking and throttling
//!
//! Every write to a user's passkeys, and every assertion check, runs under
//! the owning `users` row lock, as [`crate::mfa_guard`] requires. A rejected
//! assertion counts against the same per-user failure counter as a wrong TOTP
//! or recovery code, and is refused without evaluation during a lockout, so
//! passkeys are not a way around the throttle.

use std::sync::Arc;

use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set, SqlErr, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use temps_entities::{user_passkey_ceremonies, user_passkeys, users};
use thiserror::Error;
use tracing::{info, warn};
use webauthn_rs::prelude::{
    CreationChallengeResponse, Passkey, PasskeyAuthentication, PasskeyRegistration,
    PublicKeyCredential, RegisterPublicKeyCredential, RequestChallengeResponse, Url, Uuid,
    Webauthn, WebauthnBuilder,
};

use crate::mfa_guard::{self, GuardState, MfaGuardError, TotpEnrolment};
use crate::user_service::{UserService, UserServiceError};

/// Passkeys one account may hold. Bounds the credential list sent with every
/// challenge and the rows loaded for every assertion.
pub(crate) const MAX_PASSKEYS_PER_USER: u64 = 10;

/// Longest label a passkey may carry, in characters.
pub(crate) const MAX_PASSKEY_NAME_CHARS: usize = 64;

/// How long a challenge may be answered. Matches the pending sign-in
/// challenge and the step-up window, and the WebAuthn recommended timeout.
const CEREMONY_TTL_MINUTES: i64 = 5;

/// Console page where `external_url` is configured.
pub(crate) const PASSKEY_SETUP_PATH: &str = "/settings";

/// Name shown by authenticators next to the account.
const RELYING_PARTY_NAME: &str = "Temps";

/// Why this instance cannot offer passkeys. Each variant names the one thing
/// the operator has to change.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PasskeyUnavailable {
    #[error(
        "This instance has no external URL configured. Passkeys are tied to the console's address, so it has to be set first."
    )]
    ExternalUrlNotSet,
    #[error("The configured external URL '{external_url}' is not a valid URL.")]
    ExternalUrlInvalid { external_url: String },
    #[error(
        "The console is served over plain HTTP at '{origin}'. Browsers only allow passkeys on HTTPS pages (or on localhost)."
    )]
    InsecureOrigin { origin: String },
    #[error(
        "The console is addressed by IP ({host}). Passkeys are tied to a domain name, so the external URL has to use one."
    )]
    IpAddressHost { host: String },
    #[error("The external URL '{external_url}' cannot be used as a passkey origin: {reason}")]
    RelyingPartyRejected {
        external_url: String,
        reason: String,
    },
}

/// The WebAuthn relying party this instance acts as.
#[derive(Debug, Clone)]
pub struct RelyingParty {
    webauthn: Webauthn,
    rp_id: String,
    origin: String,
}

impl RelyingParty {
    /// Hostname passkeys are bound to.
    pub fn rp_id(&self) -> &str {
        &self.rp_id
    }

    /// Page origin a ceremony must come from.
    pub fn origin(&self) -> &str {
        &self.origin
    }
}

fn is_localhost(domain: &str) -> bool {
    domain == "localhost" || domain.ends_with(".localhost")
}

/// Derive the relying party from the instance's `external_url`.
pub fn resolve_relying_party(
    external_url: Option<&str>,
) -> Result<RelyingParty, PasskeyUnavailable> {
    let raw = external_url.map(str::trim).unwrap_or_default();
    if raw.is_empty() {
        return Err(PasskeyUnavailable::ExternalUrlNotSet);
    }
    // Tolerate a bare host ("console.example.com") as well as a full URL, the
    // same way `AppSettings::console_hostname` does.
    let candidate = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    let invalid = || PasskeyUnavailable::ExternalUrlInvalid {
        external_url: raw.to_string(),
    };
    let url = Url::parse(&candidate).map_err(|_| invalid())?;
    let domain = match url.host() {
        Some(url::Host::Domain(domain)) => domain.trim_end_matches('.').to_ascii_lowercase(),
        Some(host @ (url::Host::Ipv4(_) | url::Host::Ipv6(_))) => {
            return Err(PasskeyUnavailable::IpAddressHost {
                host: host.to_string(),
            });
        }
        None => return Err(invalid()),
    };
    if domain.is_empty() {
        return Err(invalid());
    }
    let origin = url.origin().ascii_serialization();
    match url.scheme() {
        "https" => {}
        "http" if is_localhost(&domain) => {}
        _ => return Err(PasskeyUnavailable::InsecureOrigin { origin }),
    }
    let origin_url = Url::parse(&origin).map_err(|_| invalid())?;

    let rejected =
        |error: webauthn_rs::prelude::WebauthnError| PasskeyUnavailable::RelyingPartyRejected {
            external_url: raw.to_string(),
            reason: error.to_string(),
        };
    let webauthn = WebauthnBuilder::new(&domain, &origin_url)
        .map_err(rejected)?
        .rp_name(RELYING_PARTY_NAME)
        // A development console is often reached on a different loopback
        // port than the API (a dev server proxying to it). Loopback only: on
        // a real hostname the port is part of the origin that is checked.
        .allow_any_port(is_localhost(&domain))
        .build()
        .map_err(rejected)?;

    Ok(RelyingParty {
        webauthn,
        rp_id: domain,
        origin,
    })
}

/// Which half of WebAuthn a stored ceremony belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CeremonyPurpose {
    Register,
    Authenticate,
}

impl CeremonyPurpose {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            CeremonyPurpose::Register => "register",
            CeremonyPurpose::Authenticate => "authenticate",
        }
    }
}

#[derive(Serialize, Deserialize)]
struct RegistrationCeremony {
    state: PasskeyRegistration,
    user_handle: Uuid,
}

#[derive(Serialize, Deserialize)]
struct AuthenticationCeremony {
    state: PasskeyAuthentication,
}

#[derive(Debug, Error)]
pub enum PasskeyError {
    #[error("Passkeys are not available on this instance: {0}")]
    Unavailable(#[from] PasskeyUnavailable),

    #[error("User {user_id} not found")]
    UserNotFound { user_id: i32 },

    #[error("Passkey {passkey_id} not found for user {user_id}")]
    NotFound { passkey_id: i32, user_id: i32 },

    #[error("User {user_id} already has {limit} passkeys, the most one account can hold")]
    LimitReached { user_id: i32, limit: u64 },

    #[error("Passkey name is invalid: {reason}")]
    InvalidName { reason: String },

    #[error("Current password is required to add a first second factor for user {user_id}")]
    CurrentPasswordRequired { user_id: i32 },

    #[error("Current password is incorrect for user {user_id}")]
    InvalidCurrentPassword { user_id: i32 },

    #[error(
        "User {user_id} must re-verify their second factor in session {session_id} before changing it"
    )]
    StepUpRequired { user_id: i32, session_id: i32 },

    #[error(
        "No passkey {purpose} challenge is outstanding for user {user_id} in session {session_id}; it expired or was already used"
    )]
    CeremonyNotFound {
        user_id: i32,
        session_id: i32,
        purpose: &'static str,
    },

    #[error("The passkey offered by user {user_id} could not be registered: {reason}")]
    RegistrationRejected { user_id: i32, reason: String },

    #[error("The passkey offered by user {user_id} is already registered")]
    AlreadyRegistered { user_id: i32 },

    #[error("User {user_id} has no passkeys to verify with")]
    NoPasskeys { user_id: i32 },

    #[error("User {user_id} has no second factor enabled")]
    SecondFactorNotEnabled { user_id: i32 },

    #[error("User {user_id} has no authenticator app to remove")]
    AuthenticatorAppNotEnrolled { user_id: i32 },

    #[error(
        "The {factor} is the only second factor of user {user_id}; turn two-factor authentication off instead of removing it"
    )]
    LastFactor { user_id: i32, factor: &'static str },

    #[error("The second factor of user {user_id} changed during the request; start again")]
    SecondFactorChanged { user_id: i32 },

    #[error(
        "Second-factor verification for user {user_id} is locked for {retry_after_seconds}s after repeated failures"
    )]
    Locked {
        user_id: i32,
        retry_after_seconds: i64,
    },

    #[error("Stored passkey data for user {user_id} is unusable: {reason}")]
    InvalidStoredState { user_id: i32, reason: String },

    #[error("Failed to start a passkey {purpose} challenge for user {user_id}: {reason}")]
    ChallengeFailed {
        user_id: i32,
        purpose: &'static str,
        reason: String,
    },

    #[error("Failed to issue recovery codes for user {user_id}: {reason}")]
    RecoveryCodes { user_id: i32, reason: String },

    #[error("Second-factor guard failed for user {user_id}: {reason}")]
    Guard { user_id: i32, reason: String },

    #[error("Failed to load the instance settings that passkeys depend on: {source}")]
    Settings {
        #[source]
        source: DbErr,
    },

    #[error("Failed to {operation} for user {user_id}: {source}")]
    Database {
        operation: &'static str,
        user_id: i32,
        #[source]
        source: DbErr,
    },
}

impl PasskeyError {
    fn db(operation: &'static str, user_id: i32) -> impl FnOnce(DbErr) -> Self {
        move |source| PasskeyError::Database {
            operation,
            user_id,
            source,
        }
    }

    fn guard(user_id: i32) -> impl FnOnce(MfaGuardError) -> Self {
        move |error| PasskeyError::Guard {
            user_id,
            reason: error.to_string(),
        }
    }

    fn from_user_service(user_id: i32, error: UserServiceError) -> Self {
        match error {
            UserServiceError::CurrentPasswordRequired { user_id } => {
                PasskeyError::CurrentPasswordRequired { user_id }
            }
            UserServiceError::InvalidCurrentPassword { user_id } => {
                PasskeyError::InvalidCurrentPassword { user_id }
            }
            other => PasskeyError::RecoveryCodes {
                user_id,
                reason: other.to_string(),
            },
        }
    }
}

/// Result of checking a passkey assertion. Rejections are values, not
/// errors, so the caller's transaction commits the failure counter before
/// the rejection is reported (see [`crate::mfa_guard`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AssertionOutcome {
    /// The assertion is valid for this passkey.
    Accepted { passkey_id: i32 },
    /// The assertion is wrong: unknown credential, bad signature, wrong
    /// origin, or a signature counter that went backwards. The failure was
    /// recorded in the transaction; the caller must commit it.
    Rejected,
    /// The session has no challenge to answer: none was started, it expired,
    /// or it was already used. Nothing was evaluated and nothing is counted.
    NoCeremony,
}

/// A passkey registered by [`PasskeyService::finish_registration`].
#[derive(Debug)]
pub struct RegisteredPasskey {
    pub passkey: user_passkeys::Model,
    /// Recovery codes, shown once, when this passkey became the account's
    /// first second factor. `None` when the account already had one and
    /// keeps the codes issued with it.
    pub recovery_codes: Option<Vec<String>>,
}

/// What a user's second factor consists of right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecondFactorStatus {
    pub mfa_enabled: bool,
    /// A confirmed authenticator app is one of the factors.
    pub totp_enabled: bool,
    pub passkey_count: u64,
    pub recovery_codes_remaining: usize,
    /// The account has a local password, which adding a first second factor
    /// asks for again.
    pub has_password: bool,
}

/// Base64url (no padding) form of a credential ID, as stored and as the
/// browser reports it in `PublicKeyCredential.id`.
fn encode_credential_id(raw: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

/// Trim and validate a passkey label.
pub(crate) fn normalize_passkey_name(name: &str) -> Result<String, PasskeyError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(PasskeyError::InvalidName {
            reason: "a name is required".to_string(),
        });
    }
    if trimmed.chars().count() > MAX_PASSKEY_NAME_CHARS {
        return Err(PasskeyError::InvalidName {
            reason: format!("it can be at most {MAX_PASSKEY_NAME_CHARS} characters"),
        });
    }
    if trimmed.chars().any(char::is_control) {
        return Err(PasskeyError::InvalidName {
            reason: "it cannot contain control characters".to_string(),
        });
    }
    Ok(trimmed.to_string())
}

fn decode_passkey(row: &user_passkeys::Model) -> Result<Passkey, PasskeyError> {
    serde_json::from_str(&row.credential).map_err(|error| PasskeyError::InvalidStoredState {
        user_id: row.user_id,
        reason: format!("passkey {} cannot be decoded: {error}", row.id),
    })
}

async fn load_passkeys<C: ConnectionTrait>(
    conn: &C,
    user_id: i32,
) -> Result<Vec<user_passkeys::Model>, PasskeyError> {
    user_passkeys::Entity::find()
        .filter(user_passkeys::Column::UserId.eq(user_id))
        .order_by_desc(user_passkeys::Column::CreatedAt)
        .order_by_desc(user_passkeys::Column::Id)
        // Never more than the per-user cap; the limit keeps a tampered table
        // from turning one assertion into an unbounded read.
        .limit(MAX_PASSKEYS_PER_USER)
        .all(conn)
        .await
        .map_err(PasskeyError::db("load passkeys", user_id))
}

async fn count_passkeys<C: ConnectionTrait>(conn: &C, user_id: i32) -> Result<u64, PasskeyError> {
    user_passkeys::Entity::find()
        .filter(user_passkeys::Column::UserId.eq(user_id))
        .count(conn)
        .await
        .map_err(PasskeyError::db("count passkeys", user_id))
}

/// Whether `user_id` has at least one passkey. Read-only; for deciding which
/// verification methods to offer, never for deciding whether to verify.
pub(crate) async fn has_passkeys<C: ConnectionTrait>(
    conn: &C,
    user_id: i32,
) -> Result<bool, PasskeyError> {
    Ok(count_passkeys(conn, user_id).await? > 0)
}

/// Store `state` as the one outstanding `purpose` ceremony of `session_id`,
/// replacing any earlier one, and drop this user's expired ceremonies.
async fn store_ceremony<C: ConnectionTrait>(
    conn: &C,
    user_id: i32,
    session_id: i32,
    purpose: CeremonyPurpose,
    state: String,
    now: DateTime<Utc>,
) -> Result<(), PasskeyError> {
    user_passkey_ceremonies::Entity::delete_many()
        .filter(user_passkey_ceremonies::Column::UserId.eq(user_id))
        .filter(user_passkey_ceremonies::Column::ExpiresAt.lte(now))
        .exec(conn)
        .await
        .map_err(PasskeyError::db(
            "discard expired passkey challenges",
            user_id,
        ))?;

    let row = user_passkey_ceremonies::ActiveModel {
        user_id: Set(user_id),
        session_id: Set(session_id),
        purpose: Set(purpose.as_str().to_string()),
        state: Set(state),
        expires_at: Set(now + Duration::minutes(CEREMONY_TTL_MINUTES)),
        created_at: Set(now),
        ..Default::default()
    };
    user_passkey_ceremonies::Entity::insert(row)
        .on_conflict(
            OnConflict::columns([
                user_passkey_ceremonies::Column::SessionId,
                user_passkey_ceremonies::Column::Purpose,
            ])
            .update_columns([
                user_passkey_ceremonies::Column::UserId,
                user_passkey_ceremonies::Column::State,
                user_passkey_ceremonies::Column::ExpiresAt,
                user_passkey_ceremonies::Column::CreatedAt,
            ])
            .to_owned(),
        )
        .exec_without_returning(conn)
        .await
        .map_err(PasskeyError::db("store the passkey challenge", user_id))?;
    Ok(())
}

/// Remove and return the outstanding `purpose` ceremony of `session_id`.
/// `None` when there is none, it belongs to another user, or it expired (an
/// expired row is removed as well). Single use: after this returns `Some`
/// the challenge cannot be answered again.
async fn take_ceremony<C: ConnectionTrait>(
    conn: &C,
    user_id: i32,
    session_id: i32,
    purpose: CeremonyPurpose,
    now: DateTime<Utc>,
) -> Result<Option<user_passkey_ceremonies::Model>, PasskeyError> {
    let row = user_passkey_ceremonies::Entity::find()
        .filter(user_passkey_ceremonies::Column::SessionId.eq(session_id))
        .filter(user_passkey_ceremonies::Column::Purpose.eq(purpose.as_str()))
        .filter(user_passkey_ceremonies::Column::UserId.eq(user_id))
        .one(conn)
        .await
        .map_err(PasskeyError::db("load the passkey challenge", user_id))?;
    let Some(row) = row else {
        return Ok(None);
    };
    user_passkey_ceremonies::Entity::delete_by_id(row.id)
        .exec(conn)
        .await
        .map_err(PasskeyError::db("consume the passkey challenge", user_id))?;
    Ok((row.expires_at > now).then_some(row))
}

/// Issue an authentication challenge for `user_id`, to be answered from
/// `session_id` (a signed-in session for step-up, or the pending sign-in
/// challenge). Refused during a second-factor lockout, so the browser is
/// never asked for a passkey whose assertion would not be evaluated.
pub(crate) async fn start_authentication<C: ConnectionTrait>(
    conn: &C,
    relying_party: &RelyingParty,
    user_id: i32,
    session_id: i32,
) -> Result<RequestChallengeResponse, PasskeyError> {
    let now = Utc::now();
    let guard = mfa_guard::load_guard(conn, user_id)
        .await
        .map_err(PasskeyError::guard(user_id))?;
    if let Some(retry_after_seconds) = guard.lockout_remaining_seconds(now) {
        return Err(PasskeyError::Locked {
            user_id,
            retry_after_seconds,
        });
    }

    let rows = load_passkeys(conn, user_id).await?;
    if rows.is_empty() {
        return Err(PasskeyError::NoPasskeys { user_id });
    }
    let passkeys = rows
        .iter()
        .map(decode_passkey)
        .collect::<Result<Vec<_>, _>>()?;

    let (challenge, state) = relying_party
        .webauthn
        .start_passkey_authentication(&passkeys)
        .map_err(|error| PasskeyError::ChallengeFailed {
            user_id,
            purpose: CeremonyPurpose::Authenticate.as_str(),
            reason: error.to_string(),
        })?;
    let state = serde_json::to_string(&AuthenticationCeremony { state }).map_err(|error| {
        PasskeyError::InvalidStoredState {
            user_id,
            reason: format!("authentication challenge cannot be encoded: {error}"),
        }
    })?;
    store_ceremony(
        conn,
        user_id,
        session_id,
        CeremonyPurpose::Authenticate,
        state,
        now,
    )
    .await?;
    Ok(challenge)
}

/// Check a passkey assertion against the challenge outstanding for
/// `session_id`.
///
/// The caller holds the `users` row lock for `user_id` in `conn`'s
/// transaction, has loaded `guard` under it, and has already refused the
/// request if the user is locked out. On [`AssertionOutcome::Accepted`] the
/// failure counter is cleared and the passkey's counter, backup state and
/// last-used time are updated; on [`AssertionOutcome::Rejected`] the failure
/// is recorded. Both must be committed by the caller.
pub(crate) async fn verify_assertion<C: ConnectionTrait>(
    conn: &C,
    relying_party: &RelyingParty,
    user_id: i32,
    session_id: i32,
    guard: &GuardState,
    credential: &PublicKeyCredential,
    now: DateTime<Utc>,
) -> Result<AssertionOutcome, PasskeyError> {
    let Some(ceremony) = take_ceremony(
        conn,
        user_id,
        session_id,
        CeremonyPurpose::Authenticate,
        now,
    )
    .await?
    else {
        return Ok(AssertionOutcome::NoCeremony);
    };
    let ceremony: AuthenticationCeremony =
        serde_json::from_str(&ceremony.state).map_err(|error| {
            PasskeyError::InvalidStoredState {
                user_id,
                reason: format!("authentication challenge cannot be decoded: {error}"),
            }
        })?;

    // Match against the passkeys as they are now, not as they were when the
    // challenge was issued: one removed in between must not verify.
    let offered = encode_credential_id(credential.get_credential_id());
    let row = user_passkeys::Entity::find()
        .filter(user_passkeys::Column::UserId.eq(user_id))
        .filter(user_passkeys::Column::CredentialId.eq(&offered))
        .one(conn)
        .await
        .map_err(PasskeyError::db("load the asserted passkey", user_id))?;
    let Some(row) = row else {
        warn!(
            user_id,
            session_id, "Passkey assertion rejected: the credential is not registered to this user"
        );
        mfa_guard::record_failure(conn, user_id, guard, now)
            .await
            .map_err(PasskeyError::guard(user_id))?;
        return Ok(AssertionOutcome::Rejected);
    };

    let result = match relying_party
        .webauthn
        .finish_passkey_authentication(credential, &ceremony.state)
    {
        Ok(result) => result,
        Err(error) => {
            warn!(
                user_id,
                session_id,
                passkey_id = row.id,
                %error,
                "Passkey assertion rejected"
            );
            mfa_guard::record_failure(conn, user_id, guard, now)
                .await
                .map_err(PasskeyError::guard(user_id))?;
            return Ok(AssertionOutcome::Rejected);
        }
    };

    let passkey_id = row.id;
    let mut passkey = decode_passkey(&row)?;
    let mut update: user_passkeys::ActiveModel = row.into();
    if passkey.update_credential(&result) == Some(true) {
        update.credential = Set(serde_json::to_string(&passkey).map_err(|error| {
            PasskeyError::InvalidStoredState {
                user_id,
                reason: format!("passkey {passkey_id} cannot be encoded: {error}"),
            }
        })?);
    }
    update.last_used_at = Set(Some(now));
    update
        .update(conn)
        .await
        .map_err(PasskeyError::db("record the passkey use", user_id))?;

    mfa_guard::record_passkey_success(conn, user_id, guard, now)
        .await
        .map_err(PasskeyError::guard(user_id))?;
    Ok(AssertionOutcome::Accepted { passkey_id })
}

/// Registers and manages the passkeys of signed-in users.
pub struct PasskeyService {
    db: Arc<DatabaseConnection>,
    user_service: Arc<UserService>,
}

impl PasskeyService {
    pub fn new(db: Arc<DatabaseConnection>, user_service: Arc<UserService>) -> Self {
        Self { db, user_service }
    }

    /// The relying party this instance acts as, or why it cannot offer
    /// passkeys. Read from settings on every call: `external_url` can change
    /// at runtime, and a stale origin would reject every ceremony.
    pub async fn relying_party(&self) -> Result<RelyingParty, PasskeyError> {
        let record = temps_entities::settings::Entity::find_by_id(1)
            .one(self.db.as_ref())
            .await
            .map_err(|source| PasskeyError::Settings { source })?;
        let settings = record
            .map(|record| temps_config::AppSettings::from_json(record.data))
            .unwrap_or_default();
        Ok(resolve_relying_party(settings.external_url.as_deref())?)
    }

    /// What `user_id`'s second factor consists of.
    pub async fn status(&self, user_id: i32) -> Result<SecondFactorStatus, PasskeyError> {
        let user = users::Entity::find_by_id(user_id)
            .filter(users::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(PasskeyError::db("load the user", user_id))?
            .ok_or(PasskeyError::UserNotFound { user_id })?;
        let passkey_count = count_passkeys(self.db.as_ref(), user_id).await?;
        let recovery_codes_remaining = match user.mfa_recovery_codes.as_deref() {
            // Only meaningful while a factor is enabled: a pending first
            // enrolment already stored its codes.
            Some(stored) if user.mfa_enabled => serde_json::from_str::<Vec<String>>(stored)
                .map(|codes| codes.len())
                .map_err(|error| PasskeyError::InvalidStoredState {
                    user_id,
                    reason: format!("recovery codes cannot be decoded: {error}"),
                })?,
            _ => 0,
        };
        Ok(SecondFactorStatus {
            mfa_enabled: user.mfa_enabled,
            totp_enabled: mfa_guard::totp_enrolment(&user) == TotpEnrolment::Confirmed,
            passkey_count,
            recovery_codes_remaining,
            has_password: user.password_hash.is_some(),
        })
    }

    /// The user's passkeys, newest first. At most
    /// [`MAX_PASSKEYS_PER_USER`], so the list is not paginated.
    pub async fn list(&self, user_id: i32) -> Result<Vec<user_passkeys::Model>, PasskeyError> {
        load_passkeys(self.db.as_ref(), user_id).await
    }

    /// Start registering a passkey from `session_id`.
    ///
    /// What the caller must prove depends on the account, mirroring
    /// authenticator-app setup:
    ///
    /// - **No second factor yet.** The current password, when the account
    ///   has one.
    /// - **Already has one.** The session must have been verified with it
    ///   recently, or [`PasskeyError::StepUpRequired`] is returned.
    pub async fn start_registration(
        &self,
        relying_party: &RelyingParty,
        user_id: i32,
        session_id: i32,
        current_password: Option<&str>,
    ) -> Result<CreationChallengeResponse, PasskeyError> {
        // Argon2 runs before the row lock is taken, never under it.
        let initial = users::Entity::find_by_id(user_id)
            .filter(users::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(PasskeyError::db("load the user", user_id))?
            .ok_or(PasskeyError::UserNotFound { user_id })?;
        let password_checked = !initial.mfa_enabled;
        if password_checked {
            self.user_service
                .verify_current_password_for_second_factor(&initial, current_password)
                .await
                .map_err(|error| PasskeyError::from_user_service(user_id, error))?;
        }

        let transaction = self
            .db
            .begin()
            .await
            .map_err(PasskeyError::db("begin passkey registration", user_id))?;
        let user = users::Entity::find_by_id(user_id)
            .filter(users::Column::DeletedAt.is_null())
            .lock_exclusive()
            .one(&transaction)
            .await
            .map_err(PasskeyError::db("lock the user", user_id))?
            .ok_or(PasskeyError::UserNotFound { user_id })?;
        if user.mfa_enabled {
            if !crate::sensitive_action::session_has_recent_step_up(
                &transaction,
                user_id,
                session_id,
            )
            .await
            .map_err(PasskeyError::db("check the session elevation", user_id))?
            {
                return Err(PasskeyError::StepUpRequired {
                    user_id,
                    session_id,
                });
            }
        } else if !password_checked || user.password_hash != initial.password_hash {
            // The account lost its second factor, or its password changed,
            // between the check above and this lock.
            return Err(PasskeyError::SecondFactorChanged { user_id });
        }

        let existing = load_passkeys(&transaction, user_id).await?;
        if existing.len() as u64 >= MAX_PASSKEYS_PER_USER {
            return Err(PasskeyError::LimitReached {
                user_id,
                limit: MAX_PASSKEYS_PER_USER,
            });
        }
        // One handle per user, so an authenticator keeps a single entry for
        // the account however many passkeys it is asked to create.
        let user_handle = existing
            .first()
            .map(|passkey| passkey.user_handle)
            .unwrap_or_else(Uuid::new_v4);
        let exclude = existing
            .iter()
            .map(|row| decode_passkey(row).map(|passkey| passkey.cred_id().clone()))
            .collect::<Result<Vec<_>, _>>()?;

        let (challenge, state) = relying_party
            .webauthn
            .start_passkey_registration(user_handle, &user.email, &user.name, Some(exclude))
            .map_err(|error| PasskeyError::ChallengeFailed {
                user_id,
                purpose: CeremonyPurpose::Register.as_str(),
                reason: error.to_string(),
            })?;
        let state = serde_json::to_string(&RegistrationCeremony { state, user_handle }).map_err(
            |error| PasskeyError::InvalidStoredState {
                user_id,
                reason: format!("registration challenge cannot be encoded: {error}"),
            },
        )?;
        store_ceremony(
            &transaction,
            user_id,
            session_id,
            CeremonyPurpose::Register,
            state,
            Utc::now(),
        )
        .await?;
        transaction.commit().await.map_err(PasskeyError::db(
            "commit the registration challenge",
            user_id,
        ))?;
        Ok(challenge)
    }

    /// Finish registering a passkey: check the authenticator's answer to the
    /// challenge [`Self::start_registration`] issued to `session_id` and
    /// store the credential under `name`.
    ///
    /// When this is the account's first second factor, MFA is turned on, a
    /// set of recovery codes is issued and returned once, any authenticator
    /// app enrolment that was never confirmed is discarded, and every other
    /// session of the user is revoked: a session established before the
    /// second factor existed must not keep working as if it had passed it.
    pub async fn finish_registration(
        &self,
        relying_party: &RelyingParty,
        user_id: i32,
        session_id: i32,
        name: &str,
        credential: &RegisterPublicKeyCredential,
    ) -> Result<RegisteredPasskey, PasskeyError> {
        let name = normalize_passkey_name(name)?;

        // Hashing the recovery codes is Argon2 work: do it before taking the
        // row lock, and only when it looks like they will be needed.
        let initial = users::Entity::find_by_id(user_id)
            .filter(users::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(PasskeyError::db("load the user", user_id))?
            .ok_or(PasskeyError::UserNotFound { user_id })?;
        let recovery_codes = if initial.mfa_enabled {
            None
        } else {
            Some(
                self.user_service
                    .issue_recovery_code_set(user_id)
                    .await
                    .map_err(|error| PasskeyError::from_user_service(user_id, error))?,
            )
        };

        let transaction = self
            .db
            .begin()
            .await
            .map_err(PasskeyError::db("begin passkey registration", user_id))?;
        let user = users::Entity::find_by_id(user_id)
            .filter(users::Column::DeletedAt.is_null())
            .lock_exclusive()
            .one(&transaction)
            .await
            .map_err(PasskeyError::db("lock the user", user_id))?
            .ok_or(PasskeyError::UserNotFound { user_id })?;

        let now = Utc::now();
        let ceremony = take_ceremony(
            &transaction,
            user_id,
            session_id,
            CeremonyPurpose::Register,
            now,
        )
        .await?
        .ok_or(PasskeyError::CeremonyNotFound {
            user_id,
            session_id,
            purpose: CeremonyPurpose::Register.as_str(),
        })?;
        let ceremony: RegistrationCeremony =
            serde_json::from_str(&ceremony.state).map_err(|error| {
                PasskeyError::InvalidStoredState {
                    user_id,
                    reason: format!("registration challenge cannot be decoded: {error}"),
                }
            })?;

        let passkey = relying_party
            .webauthn
            .finish_passkey_registration(credential, &ceremony.state)
            .map_err(|error| PasskeyError::RegistrationRejected {
                user_id,
                reason: error.to_string(),
            })?;

        if count_passkeys(&transaction, user_id).await? >= MAX_PASSKEYS_PER_USER {
            return Err(PasskeyError::LimitReached {
                user_id,
                limit: MAX_PASSKEYS_PER_USER,
            });
        }

        let first_factor = !user.mfa_enabled;
        let recovery_codes = match (first_factor, recovery_codes) {
            (true, Some(codes)) => Some(codes),
            (false, _) => None,
            // MFA was turned off between the check above and this lock, so
            // no recovery codes were prepared for what is now a first factor.
            (true, None) => return Err(PasskeyError::SecondFactorChanged { user_id }),
        };

        let row = user_passkeys::ActiveModel {
            user_id: Set(user_id),
            name: Set(name),
            credential_id: Set(encode_credential_id(passkey.cred_id().as_ref())),
            credential: Set(serde_json::to_string(&passkey).map_err(|error| {
                PasskeyError::InvalidStoredState {
                    user_id,
                    reason: format!("new passkey cannot be encoded: {error}"),
                }
            })?),
            user_handle: Set(ceremony.user_handle),
            created_at: Set(now),
            last_used_at: Set(None),
            ..Default::default()
        };
        let stored = row.insert(&transaction).await.map_err(|error| {
            if matches!(error.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) {
                PasskeyError::AlreadyRegistered { user_id }
            } else {
                PasskeyError::Database {
                    operation: "store the passkey",
                    user_id,
                    source: error,
                }
            }
        })?;

        let mut shown_codes = None;
        if let Some(codes) = recovery_codes {
            let discard_pending_totp = mfa_guard::totp_enrolment(&user) == TotpEnrolment::Pending;
            let mut user_update: users::ActiveModel = user.into();
            user_update.mfa_enabled = Set(true);
            user_update.mfa_recovery_codes =
                Set(Some(serde_json::to_string(&codes.hashed).map_err(
                    |error| PasskeyError::RecoveryCodes {
                        user_id,
                        reason: format!("recovery codes cannot be encoded: {error}"),
                    },
                )?));
            if discard_pending_totp {
                // An authenticator-app enrolment that was started but never
                // confirmed must not become a usable factor just because the
                // account now has MFA. Its recovery codes are replaced above.
                user_update.mfa_secret = Set(None);
            }
            user_update
                .update(&transaction)
                .await
                .map_err(PasskeyError::db("enable MFA for the user", user_id))?;
            let revoked = crate::user_service::revoke_sessions_except(
                &transaction,
                user_id,
                Some(session_id),
            )
            .await
            .map_err(PasskeyError::db(
                "revoke sessions and ingress login grants that predate MFA enrolment",
                user_id,
            ))?;
            info!(
                user_id,
                passkey_id = stored.id,
                revoked_sessions = revoked.sessions,
                revoked_ingress_grants = revoked.ingress_grants,
                "MFA enabled with a passkey; other sessions and ingress login grants revoked"
            );
            shown_codes = Some(codes.display);
        } else {
            info!(user_id, passkey_id = stored.id, "Passkey added");
        }

        transaction
            .commit()
            .await
            .map_err(PasskeyError::db("commit the new passkey", user_id))?;
        Ok(RegisteredPasskey {
            passkey: stored,
            recovery_codes: shown_codes,
        })
    }

    /// Change the label of one of the user's passkeys.
    pub async fn rename(
        &self,
        user_id: i32,
        passkey_id: i32,
        name: &str,
    ) -> Result<user_passkeys::Model, PasskeyError> {
        let name = normalize_passkey_name(name)?;
        let row = user_passkeys::Entity::find_by_id(passkey_id)
            .filter(user_passkeys::Column::UserId.eq(user_id))
            .one(self.db.as_ref())
            .await
            .map_err(PasskeyError::db("load the passkey", user_id))?
            .ok_or(PasskeyError::NotFound {
                passkey_id,
                user_id,
            })?;
        let mut update: user_passkeys::ActiveModel = row.into();
        update.name = Set(name);
        update
            .update(self.db.as_ref())
            .await
            .map_err(PasskeyError::db("rename the passkey", user_id))
    }

    /// Remove one of the user's passkeys, from a session that was verified
    /// with their second factor recently.
    ///
    /// The last remaining factor cannot be removed this way
    /// ([`PasskeyError::LastFactor`]): turning MFA off is a separate,
    /// deliberate action that also retires the recovery codes.
    pub async fn remove(
        &self,
        user_id: i32,
        session_id: i32,
        passkey_id: i32,
    ) -> Result<user_passkeys::Model, PasskeyError> {
        let transaction = self
            .db
            .begin()
            .await
            .map_err(PasskeyError::db("begin passkey removal", user_id))?;
        let user = self
            .lock_enrolled_user(&transaction, user_id, session_id)
            .await?;

        let row = user_passkeys::Entity::find_by_id(passkey_id)
            .filter(user_passkeys::Column::UserId.eq(user_id))
            .one(&transaction)
            .await
            .map_err(PasskeyError::db("load the passkey", user_id))?
            .ok_or(PasskeyError::NotFound {
                passkey_id,
                user_id,
            })?;
        let remaining = count_passkeys(&transaction, user_id)
            .await?
            .saturating_sub(1);
        if remaining == 0 && mfa_guard::totp_enrolment(&user) != TotpEnrolment::Confirmed {
            return Err(PasskeyError::LastFactor {
                user_id,
                factor: "passkey",
            });
        }

        user_passkeys::Entity::delete_by_id(row.id)
            .exec(&transaction)
            .await
            .map_err(PasskeyError::db("delete the passkey", user_id))?;
        transaction
            .commit()
            .await
            .map_err(PasskeyError::db("commit the passkey removal", user_id))?;
        info!(user_id, passkey_id, "Passkey removed");
        Ok(row)
    }

    /// Remove the user's authenticator app while keeping their passkeys, from
    /// a session that was verified with their second factor recently. Also
    /// cancels an authenticator-app enrolment that was never confirmed.
    ///
    /// Like [`Self::remove`], this never removes the last remaining factor.
    pub async fn remove_authenticator_app(
        &self,
        user_id: i32,
        session_id: i32,
    ) -> Result<(), PasskeyError> {
        let transaction = self
            .db
            .begin()
            .await
            .map_err(PasskeyError::db("begin authenticator app removal", user_id))?;
        let user = self
            .lock_enrolled_user(&transaction, user_id, session_id)
            .await?;

        match mfa_guard::totp_enrolment(&user) {
            TotpEnrolment::None => {
                return Err(PasskeyError::AuthenticatorAppNotEnrolled { user_id });
            }
            TotpEnrolment::Pending => {}
            TotpEnrolment::Confirmed => {
                if count_passkeys(&transaction, user_id).await? == 0 {
                    return Err(PasskeyError::LastFactor {
                        user_id,
                        factor: "authenticator app",
                    });
                }
            }
        }

        let mut user_update: users::ActiveModel = user.into();
        user_update.mfa_secret = Set(None);
        user_update
            .update(&transaction)
            .await
            .map_err(PasskeyError::db("remove the authenticator app", user_id))?;
        // The accepted-step watermark belonged to the removed seed.
        mfa_guard::forget_totp_step(&transaction, user_id)
            .await
            .map_err(PasskeyError::guard(user_id))?;
        transaction.commit().await.map_err(PasskeyError::db(
            "commit the authenticator app removal",
            user_id,
        ))?;
        info!(user_id, "Authenticator app removed; passkeys kept");
        Ok(())
    }

    /// Lock `user_id` for a change to an enrolled account's factors, which
    /// requires MFA to be on and `session_id` to hold a current elevation.
    async fn lock_enrolled_user(
        &self,
        transaction: &sea_orm::DatabaseTransaction,
        user_id: i32,
        session_id: i32,
    ) -> Result<users::Model, PasskeyError> {
        let user = users::Entity::find_by_id(user_id)
            .filter(users::Column::DeletedAt.is_null())
            .lock_exclusive()
            .one(transaction)
            .await
            .map_err(PasskeyError::db("lock the user", user_id))?
            .ok_or(PasskeyError::UserNotFound { user_id })?;
        if !user.mfa_enabled {
            return Err(PasskeyError::SecondFactorNotEnabled { user_id });
        }
        if !crate::sensitive_action::session_has_recent_step_up(transaction, user_id, session_id)
            .await
            .map_err(PasskeyError::db("check the session elevation", user_id))?
        {
            return Err(PasskeyError::StepUpRequired {
                user_id,
                session_id,
            });
        }
        Ok(user)
    }

    /// Issue an authentication challenge to a signed-in session, for
    /// step-up.
    pub async fn start_session_authentication(
        &self,
        relying_party: &RelyingParty,
        user_id: i32,
        session_id: i32,
    ) -> Result<RequestChallengeResponse, PasskeyError> {
        start_authentication(self.db.as_ref(), relying_party, user_id, session_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_https_domain_is_a_usable_relying_party() {
        let relying_party =
            resolve_relying_party(Some("https://Console.Example.test/some/path")).unwrap();
        assert_eq!(relying_party.rp_id(), "console.example.test");
        assert_eq!(relying_party.origin(), "https://console.example.test");
    }

    #[test]
    fn a_non_default_port_stays_part_of_the_origin() {
        let relying_party =
            resolve_relying_party(Some("https://console.example.test:8443")).unwrap();
        assert_eq!(relying_party.rp_id(), "console.example.test");
        assert_eq!(relying_party.origin(), "https://console.example.test:8443");
    }

    #[test]
    fn a_bare_hostname_is_read_as_https() {
        let relying_party = resolve_relying_party(Some("  console.example.test  ")).unwrap();
        assert_eq!(relying_party.origin(), "https://console.example.test");
    }

    #[test]
    fn plain_http_is_accepted_on_localhost_only() {
        let relying_party = resolve_relying_party(Some("http://localhost:3000")).unwrap();
        assert_eq!(relying_party.rp_id(), "localhost");

        assert_eq!(
            resolve_relying_party(Some("http://console.example.test")).unwrap_err(),
            PasskeyUnavailable::InsecureOrigin {
                origin: "http://console.example.test".to_string()
            }
        );
    }

    #[test]
    fn a_missing_or_blank_external_url_is_reported_as_not_set() {
        assert_eq!(
            resolve_relying_party(None).unwrap_err(),
            PasskeyUnavailable::ExternalUrlNotSet
        );
        assert_eq!(
            resolve_relying_party(Some("   ")).unwrap_err(),
            PasskeyUnavailable::ExternalUrlNotSet
        );
    }

    #[test]
    fn an_ip_address_cannot_be_a_relying_party() {
        assert_eq!(
            resolve_relying_party(Some("https://203.0.113.10")).unwrap_err(),
            PasskeyUnavailable::IpAddressHost {
                host: "203.0.113.10".to_string()
            }
        );
        assert!(matches!(
            resolve_relying_party(Some("http://[2001:db8::1]:3000")).unwrap_err(),
            PasskeyUnavailable::IpAddressHost { .. }
        ));
    }

    #[test]
    fn an_unparseable_external_url_is_named_in_the_reason() {
        let error = resolve_relying_party(Some("https://")).unwrap_err();
        assert_eq!(
            error,
            PasskeyUnavailable::ExternalUrlInvalid {
                external_url: "https://".to_string()
            }
        );
        assert!(error.to_string().contains("https://"));
    }

    #[test]
    fn passkey_names_are_trimmed() {
        assert_eq!(
            normalize_passkey_name("  MacBook Touch ID ").unwrap(),
            "MacBook Touch ID"
        );
    }

    #[test]
    fn empty_overlong_and_control_character_names_are_refused() {
        for name in ["", "   ", "line\nbreak"] {
            assert!(
                matches!(
                    normalize_passkey_name(name),
                    Err(PasskeyError::InvalidName { .. })
                ),
                "{name:?} must be refused"
            );
        }
        let longest = "k".repeat(MAX_PASSKEY_NAME_CHARS);
        assert_eq!(normalize_passkey_name(&longest).unwrap(), longest);
        assert!(matches!(
            normalize_passkey_name(&"k".repeat(MAX_PASSKEY_NAME_CHARS + 1)),
            Err(PasskeyError::InvalidName { .. })
        ));
    }

    #[test]
    fn the_name_limit_counts_characters_not_bytes() {
        let name = "é".repeat(MAX_PASSKEY_NAME_CHARS);
        assert_eq!(normalize_passkey_name(&name).unwrap(), name);
    }

    #[test]
    fn credential_ids_are_stored_in_the_form_browsers_report() {
        // Base64url without padding, as in `PublicKeyCredential.id`.
        assert_eq!(encode_credential_id(&[0xfb, 0xff, 0xfe]), "-__-");
        assert_eq!(encode_credential_id(&[0x01]), "AQ");
    }
}
