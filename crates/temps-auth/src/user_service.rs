// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::avatar::generate_avatar_data_url;
use base64::Engine;
use chrono::Utc;
use qrcode::QrCode;
use rand::RngExt;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;
use temps_core::{Clearance, UtcDateTime};
use temps_entities::approval_settings::confirm;
use temps_entities::types::RoleType;
use temps_entities::user_sign_in_networks;
use thiserror::Error;
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};
use totp_rs::{Algorithm, Builder};
use tracing::{debug, error, info, warn};

const MAX_USER_EMAIL_BYTES: usize = 254;
const MAX_USER_NAME_CHARS: usize = 100;
const MAX_CONCURRENT_MFA_SETUPS: usize = 2;

pub(crate) fn normalize_user_email(email: &str) -> Option<String> {
    let normalized = email.trim().to_lowercase();
    if normalized.is_empty()
        || normalized.len() > MAX_USER_EMAIL_BYTES
        || normalized.chars().any(char::is_whitespace)
        || normalized.chars().any(char::is_control)
    {
        return None;
    }

    let (local, domain) = normalized.split_once('@')?;
    if local.is_empty()
        || local.len() > 64
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || domain.is_empty()
        || domain.contains('@')
        || domain.starts_with('.')
        || domain.ends_with('.')
    {
        return None;
    }

    let labels: Vec<_> = domain.split('.').collect();
    if labels.len() < 2
        || labels.iter().any(|label| {
            label.is_empty()
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '-')
        })
    {
        return None;
    }

    Some(normalized)
}

/// Who the account belongs to. An approval of "make this account an
/// administrator" is for the person it named then, not for whoever signs in
/// with it by the time it runs.
pub(crate) fn owner_fingerprint(user: &temps_entities::users::Model) -> String {
    temps_core::state_fingerprint(&(
        user.id,
        &user.name,
        &user.email,
        user.deleted_at,
        user.oidc_provider_id,
        &user.oidc_subject,
    ))
}

const DELETED_EMAIL_PREFIX: &str = "deleted_";

/// The email a soft-deleted user is stored under:
/// `deleted_<unix seconds>_<original email>`. Rewriting it frees the original
/// address (`users.email` is unique) while keeping it recoverable by
/// [`original_email_of_deleted_user`].
///
/// Every email a deleted user is given goes through here: the delete itself
/// and an administrator's edit of the deleted account
/// ([`update_user`](UserService::update_user)). A deleted row therefore always
/// carries exactly one layer, and restore never has to guess from an
/// address's contents whether the delete wrote it.
fn deleted_user_email(deleted_at_unix: i64, email: &str) -> String {
    format!("{DELETED_EMAIL_PREFIX}{deleted_at_unix}_{email}")
}

/// The email a soft-deleted user held before deletion, read back from the
/// value [`delete_user`](UserService::delete_user) stored.
///
/// `deleted_at_unix` is the row's `deleted_at` in unix seconds. Every value
/// [`deleted_user_email`] writes carries exactly those seconds (the delete
/// stamps both from one clock reading, and an edit of the deleted account
/// reuses `deleted_at`), so a `deleted_<digits>_` layer is removed only when
/// its digits match: that is the proof the delete wrote it. Exactly one
/// layer is removed. Any other stored value was written by an older release,
/// which let an administrator set a plain address on a deleted account, and
/// is kept as it is when it is a usable address, even one shaped like
/// `deleted_<digits>_<email>`. Either way the address is normalized as every
/// address written now is (an older release stored `Alice@example.test` as
/// given, and sign-in looks the lowercase form up). Anything that is not a
/// usable address is `None`: the original cannot be told apart, and guessing
/// could hand the account an address that is not its own.
fn original_email_of_deleted_user(stored: &str, deleted_at_unix: i64) -> Option<String> {
    if let Some((timestamp, original)) = stored
        .strip_prefix(DELETED_EMAIL_PREFIX)
        .and_then(|rest| rest.split_once('_'))
    {
        if timestamp == deleted_at_unix.to_string() {
            return normalize_user_email(original);
        }
    }
    normalize_user_email(stored)
}

/// Result of [`clear_mfa_enrollment`].
#[derive(Debug, Clone)]
pub struct ClearedMfaEnrollment {
    /// The user row as it stands after the reset.
    pub user: temps_entities::users::Model,
    /// Number of sessions (signed-in, pending sign-in challenges and
    /// step-up grants) that were revoked.
    pub sessions_revoked: u64,
}

/// Remove a user's second factor entirely so they can sign in with their
/// password alone and enroll again.
///
/// Clears the TOTP secret (including one from an unfinished enrollment), every
/// passkey, the recovery codes and `mfa_enabled`, drops the user's second-factor guard
/// state (replay watermark, failure counter and any lockout, all of which
/// describe the removed factor), and deletes every session of the user:
/// signed-in sessions, sign-in challenges still waiting for a code, and with
/// them any step-up grant and the Temps-login ingress grants minted from them.
///
/// This is the recovery path for a user who lost both their authenticator
/// and their recovery codes. It deliberately does not take a code: callers
/// are an administrator acting on another account (`UserService::admin_reset_mfa`)
/// or an operator with database access (`temps reset-admin-password --clear-mfa`).
/// The caller must run it inside a transaction holding the `users` row lock
/// (`SELECT ... FOR UPDATE`), the same lock every second-factor check takes.
pub async fn clear_mfa_enrollment<C: sea_orm::ConnectionTrait>(
    conn: &C,
    user: temps_entities::users::Model,
) -> Result<ClearedMfaEnrollment, sea_orm::DbErr> {
    let user_id = user.id;
    let mut user_update: temps_entities::users::ActiveModel = user.into();
    user_update.mfa_secret = Set(None);
    user_update.mfa_enabled = Set(false);
    user_update.mfa_recovery_codes = Set(None);
    user_update.updated_at = Set(Utc::now());
    let user = user_update.update(conn).await?;

    temps_entities::user_mfa_guards::Entity::delete_many()
        .filter(temps_entities::user_mfa_guards::Column::UserId.eq(user_id))
        .exec(conn)
        .await?;
    delete_passkeys(conn, user_id).await?;

    let revoked = revoke_sessions_except(conn, user_id, None).await?;

    Ok(ClearedMfaEnrollment {
        user,
        sessions_revoked: revoked.sessions,
    })
}

// First add the custom error type at the top of the file
#[derive(Error, Debug)]
pub enum UserServiceError {
    #[error("Database connection error: {0}")]
    DatabaseConnection(String),

    #[error("Database error: {reason}")]
    Database { reason: String },

    #[error("User not found: {0}")]
    NotFound(String),

    #[error("Role not found: {0}")]
    RoleNotFound(String),

    #[error("MFA error: {0}")]
    Mfa(String),

    /// No code can be checked against it, so trying another one does not help.
    #[error("The stored second factor of user {user_id} cannot be read: {reason}")]
    MfaSecretUnreadable { user_id: i32, reason: String },

    #[error("Invalid MFA code")]
    InvalidMfaCode,

    #[error("MFA not set up for user {0}")]
    MfaNotSetup(i32),

    #[error("MFA is already enabled for user {0}")]
    MfaAlreadyEnabled(i32),

    #[error("User {0} is already deleted")]
    AlreadyDeleted(i32),

    #[error("User {0} is not deleted")]
    NotDeleted(i32),

    #[error("Cannot restore user {user_id}: their email {email} is now used by another account")]
    RestoreEmailTaken { user_id: i32, email: String },

    #[error(
        "Cannot restore user {user_id}: the original email cannot be recovered from the stored value {stored_email}"
    )]
    RestoreEmailUnrecoverable { user_id: i32, stored_email: String },

    #[error("Role {0} already assigned to user {1}")]
    RoleAlreadyAssigned(String, i32),

    #[error("Role {0} not assigned to user {1}")]
    RoleNotAssigned(String, i32),

    #[error("Validation error: {0}")]
    Validation(String),

    /// What the second-person gate answered no longer holds at the write.
    #[error(transparent)]
    Clearance(#[from] temps_core::ClearanceRefused),

    #[error("A user with email {email} already exists")]
    EmailTaken { email: String },

    /// The requested address is free, but a deleted account stores it as
    /// `deleted_<unix seconds>_<email>`, and another account already holds
    /// exactly that value as its own address.
    #[error(
        "Cannot set email {email} on deleted user {user_id}: a deleted account stores it as \
         {stored_email}, which another account already uses as its address"
    )]
    DeletedEmailEncodingTaken {
        user_id: i32,
        email: String,
        stored_email: String,
    },

    #[error("Encryption error: {0}")]
    Encryption(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("Current password is required to enroll MFA for user {user_id}")]
    CurrentPasswordRequired { user_id: i32 },

    #[error("Current password is incorrect for user {user_id}")]
    InvalidCurrentPassword { user_id: i32 },

    #[error("Cannot reset the password of deleted user {user_id}")]
    PasswordResetOnDeletedUser { user_id: i32 },

    #[error("Cannot reset the MFA of deleted user {user_id}")]
    MfaResetOnDeletedUser { user_id: i32 },

    #[error("User {user_id} has no MFA enrolled, so there is nothing to reset")]
    MfaNotEnrolled { user_id: i32 },

    #[error("Session {session_id} of user {user_id} not found or already ended")]
    SessionNotFound { user_id: i32, session_id: i32 },

    #[error(
        "The single sign-on challenge of user {user_id} ended before their second factor could be prepared; sign in again"
    )]
    SsoChallengeEnded { user_id: i32 },

    #[error(
        "Administrator {user_id} may not set up a second factor with a password alone on this instance"
    )]
    PasswordMfaSetupForbidden { user_id: i32 },

    #[error(
        "Administrator {user_id} may not turn off their second factor while this instance requires one from everybody and from administrators before they sign in: they would be signed out and could not set one up again with a password"
    )]
    MfaNeededToSignIn { user_id: i32 },

    #[error(
        "The second factor of user {user_id} was not removed: they are the only administrator who has one, and this instance requires one from everybody and from administrators before they sign in, so no administrator could sign in"
    )]
    LastAdministratorWithMfa { user_id: i32 },

    #[error(
        "Second-factor verification for user {user_id} is locked for {retry_after_seconds}s after repeated failures"
    )]
    MfaLocked {
        user_id: i32,
        retry_after_seconds: i64,
    },

    #[error(
        "User {user_id} must re-verify their second factor in this session before changing it"
    )]
    StepUpRequired { user_id: i32 },

    #[error("The second factor of user {user_id} changed during the request; start again")]
    SecondFactorChanged { user_id: i32 },

    #[error(
        "Failed to revoke the ingress login grants of user {user_id} while {operation}: {reason}"
    )]
    IngressGrantRevocation {
        user_id: i32,
        operation: &'static str,
        reason: String,
    },

    #[error("Internal error: {0}")]
    Internal(String),
}

impl From<sea_orm::DbErr> for UserServiceError {
    fn from(error: sea_orm::DbErr) -> Self {
        match error {
            sea_orm::DbErr::RecordNotFound(_) => {
                UserServiceError::NotFound("Record not found".to_string())
            }
            _ => UserServiceError::Database {
                reason: error.to_string(),
            },
        }
    }
}

impl From<crate::mfa_guard::MfaGuardError> for UserServiceError {
    fn from(error: crate::mfa_guard::MfaGuardError) -> Self {
        match error {
            crate::mfa_guard::MfaGuardError::Database { .. } => UserServiceError::Database {
                reason: error.to_string(),
            },
            crate::mfa_guard::MfaGuardError::InvalidSecret { user_id, reason } => {
                UserServiceError::MfaSecretUnreadable { user_id, reason }
            }
            crate::mfa_guard::MfaGuardError::InvalidRecoveryCodes { .. } => {
                UserServiceError::Mfa(error.to_string())
            }
            crate::mfa_guard::MfaGuardError::VerifierUnavailable { .. }
            | crate::mfa_guard::MfaGuardError::SecretEncryption { .. } => {
                UserServiceError::Internal(error.to_string())
            }
        }
    }
}

/// The role a browser session for `user_id` is granted right now: `Admin`
/// while the user holds the `admin` role, `User` otherwise.
///
/// This is the single definition of "what the owner currently holds". The
/// session middleware uses it on every request, and API-key validation uses
/// it as the ceiling a key's stored scope is intersected with, so a key can
/// never grant more than a fresh sign-in by its owner would. Read from the
/// database on every call; nothing caches it, so a role removal takes effect
/// on the very next request.
pub async fn current_session_role<C: sea_orm::ConnectionTrait>(
    conn: &C,
    user_id: i32,
) -> Result<crate::permissions::Role, sea_orm::DbErr> {
    use sea_orm::{JoinType, PaginatorTrait, RelationTrait};
    let admin_grants = temps_entities::user_roles::Entity::find()
        .join(
            JoinType::InnerJoin,
            temps_entities::user_roles::Relation::Role.def(),
        )
        .filter(temps_entities::user_roles::Column::UserId.eq(user_id))
        .filter(temps_entities::roles::Column::Name.eq(RoleType::Admin.as_str()))
        .count(conn)
        .await?;
    Ok(if admin_grants > 0 {
        crate::permissions::Role::Admin
    } else {
        crate::permissions::Role::User
    })
}

/// Names of the stored roles that administer the instance. A single sign-on
/// neither links an identity to an account that holds one nor grants one
/// without a decision by someone already signed in.
pub(crate) const PRIVILEGED_ROLE_NAMES: [&str; 2] = ["admin", "platform_admin"];

/// Whether `user_id` currently holds any of [`PRIVILEGED_ROLE_NAMES`]. One
/// joined query, read from the database on every call like
/// [`current_session_role`].
pub(crate) async fn holds_privileged_role<C: sea_orm::ConnectionTrait>(
    conn: &C,
    user_id: i32,
) -> Result<bool, sea_orm::DbErr> {
    use sea_orm::{JoinType, PaginatorTrait, RelationTrait};
    let grants = temps_entities::user_roles::Entity::find()
        .join(
            JoinType::InnerJoin,
            temps_entities::user_roles::Relation::Role.def(),
        )
        .filter(temps_entities::user_roles::Column::UserId.eq(user_id))
        .filter(temps_entities::roles::Column::Name.is_in(PRIVILEGED_ROLE_NAMES))
        .count(conn)
        .await?;
    Ok(grants > 0)
}

/// Hold off every other change that takes an administrator away until this
/// transaction ends: an SSO role sync, an administrator removing the role,
/// or deleting a user. Without it two administrators losing the role at the
/// same moment would each see the other still holding it.
///
/// Taken on the `admin` role's row, after the user's row, by all of them. The
/// weaker `NO KEY UPDATE` strength does not hold up granting the role, whose
/// foreign key check only needs the key to stay.
pub(crate) async fn lock_admin_removals<C: sea_orm::ConnectionTrait>(
    txn: &C,
) -> Result<(), sea_orm::DbErr> {
    temps_entities::roles::Entity::find()
        .filter(temps_entities::roles::Column::Name.eq(RoleType::Admin.as_str()))
        .lock(sea_orm::sea_query::LockType::NoKeyUpdate)
        .one(txn)
        .await?;
    Ok(())
}

/// Whether anyone other than `user_id` is an active administrator: holds the
/// `admin` role and is not deleted. Takes [`lock_admin_removals`] first, so
/// the answer holds until the transaction ends.
pub(crate) async fn another_active_admin<C: sea_orm::ConnectionTrait>(
    txn: &C,
    user_id: i32,
) -> Result<bool, sea_orm::DbErr> {
    use sea_orm::{JoinType, PaginatorTrait, RelationTrait};
    lock_admin_removals(txn).await?;
    let others = temps_entities::user_roles::Entity::find()
        .join(
            JoinType::InnerJoin,
            temps_entities::user_roles::Relation::Role.def(),
        )
        .join(
            JoinType::InnerJoin,
            temps_entities::user_roles::Relation::User.def(),
        )
        .filter(temps_entities::roles::Column::Name.eq(RoleType::Admin.as_str()))
        .filter(temps_entities::user_roles::Column::UserId.ne(user_id))
        .filter(temps_entities::users::Column::DeletedAt.is_null())
        .count(txn)
        .await?;
    Ok(others > 0)
}

/// What re-authenticates the caller of an MFA enrolment.
#[derive(Clone, Copy)]
enum MfaSetupReauth<'a> {
    /// The account's current password, when it has one.
    CurrentPassword(Option<&'a str>),
    /// A pending sign-in challenge opened by single sign-on, keyed by its
    /// token. The caller checks it first; setup checks again that it is
    /// still live under the lock it writes under.
    SsoSignInChallenge(&'a str),
}

// Add a new struct for MFA setup data
#[derive(Debug, Serialize)]
pub struct MfaSetupData {
    pub secret_key: String,
    pub qr_code: String,
    pub recovery_codes: Vec<String>,
}

struct MfaSetupCandidate {
    secret_key: String,
    qr_code: String,
    /// `None` when the account already has a second factor and keeps its
    /// existing recovery codes.
    recovery_codes: Option<RecoveryCodeSet>,
}

const TEMPORARY_PASSWORD_LENGTH: usize = 20;
// Visually ambiguous characters (0/O, 1/l/I) are omitted: the password is read
// off a screen and handed to someone else.
const TEMPORARY_PASSWORD_UPPER: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
const TEMPORARY_PASSWORD_LOWER: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
const TEMPORARY_PASSWORD_DIGITS: &[u8] = b"23456789";
const TEMPORARY_PASSWORD_SYMBOLS: &[u8] = b"!@#$%^&*-_=+";

/// Generate a temporary password that always satisfies
/// [`crate::auth_service::validate_password_complexity`]: one character from
/// every required class, the rest drawn from all of them, then shuffled so the
/// class positions are not predictable.
fn generate_temporary_password() -> String {
    let classes = [
        TEMPORARY_PASSWORD_UPPER,
        TEMPORARY_PASSWORD_LOWER,
        TEMPORARY_PASSWORD_DIGITS,
        TEMPORARY_PASSWORD_SYMBOLS,
    ];
    let all: Vec<u8> = classes.concat();
    let mut rng = rand::rng();

    let mut chars: Vec<u8> = classes
        .iter()
        .map(|class| class[rng.random_range(0..class.len())])
        .collect();
    while chars.len() < TEMPORARY_PASSWORD_LENGTH {
        chars.push(all[rng.random_range(0..all.len())]);
    }
    for i in (1..chars.len()).rev() {
        chars.swap(i, rng.random_range(0..=i));
    }

    chars.into_iter().map(char::from).collect()
}

/// A fresh set of recovery codes: what the user is shown once, and the hashes
/// that are stored.
pub(crate) struct RecoveryCodeSet {
    /// Codes grouped for reading off a screen (`XXXXX-XXXXX`).
    pub display: Vec<String>,
    /// Argon2 hashes of the canonical (ungrouped) codes, in the same order.
    pub hashed: Vec<String>,
}

/// Recovery codes issued with an account's first second factor.
const RECOVERY_CODES_PER_SET: usize = 8;

/// Generate and hash a recovery-code set. CPU-bound (one Argon2 hash per
/// code): run it on the blocking pool.
fn generate_recovery_code_set() -> Result<RecoveryCodeSet, UserServiceError> {
    use argon2::Argon2;
    use argon2::PasswordHasher;

    // Each code is shown grouped (`XXXXX-XXXXX`) but hashed in canonical
    // form, which is what `mfa_guard::normalize_recovery_code` reduces the
    // typed code to before comparing.
    let (display, canonical_codes): (Vec<String>, Vec<String>) = (0..RECOVERY_CODES_PER_SET)
        .map(|_| crate::mfa_guard::generate_recovery_code())
        .unzip();

    let argon2 = Argon2::default();
    let hashed = canonical_codes
        .iter()
        .map(|code| {
            argon2
                .hash_password(code.as_bytes())
                .map(|hash| hash.to_string())
                .map_err(|error| {
                    UserServiceError::Mfa(format!("Failed to hash MFA recovery code: {}", error))
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RecoveryCodeSet { display, hashed })
}

/// Re-authenticate `user` with their current password before a new second
/// factor is bound to the account. Accounts with no password set (SSO-only)
/// have nothing to re-verify and pass.
///
/// A stolen session alone must not be able to enrol the attacker's own
/// factor, which would both satisfy later challenges and lock the owner out.
pub(crate) fn verify_current_password(
    user: &temps_entities::users::Model,
    current_password: Option<&str>,
) -> Result<(), UserServiceError> {
    let user_id = user.id;
    let Some(hash) = &user.password_hash else {
        return Ok(());
    };
    let provided = current_password
        .filter(|p| !p.is_empty())
        .ok_or(UserServiceError::CurrentPasswordRequired { user_id })?;
    // Only Argon2 hashes are acceptable. A legacy bcrypt row would already
    // have been migrated at login, so this path should never be reached in
    // practice; treat it as a mismatch to be safe.
    if !hash.starts_with("$argon2") {
        warn!(
            user_id,
            "Second-factor enrollment blocked: unsupported password hash format"
        );
        return Err(UserServiceError::InvalidCurrentPassword { user_id });
    }
    use argon2::PasswordVerifier;
    let parsed = argon2::PasswordHash::new(hash)
        .map_err(|_| UserServiceError::InvalidCurrentPassword { user_id })?;
    if argon2::Argon2::default()
        .verify_password(provided.as_bytes(), &parsed)
        .is_err()
    {
        warn!(
            user_id,
            "Second-factor enrollment blocked: current password mismatch"
        );
        return Err(UserServiceError::InvalidCurrentPassword { user_id });
    }
    Ok(())
}

fn generate_mfa_setup_candidate(
    email: &str,
    with_recovery_codes: bool,
) -> Result<MfaSetupCandidate, UserServiceError> {
    let secret: Vec<u8> = (0..20).map(|_| rand::rng().random::<u8>()).collect();
    let secret_key = base32::RFC4648.encode(&secret);
    // An account that already has a second factor keeps the recovery codes
    // issued with it; only a first factor comes with a new set.
    let recovery_codes = if with_recovery_codes {
        Some(generate_recovery_code_set()?)
    } else {
        None
    };

    // Validate that the generated secret can produce a well-formed TOTP.
    // In totp-rs 6.0.0 Secret is a struct (From<Vec<u8>>) and Builder replaces
    // TOTP::new. Use `build()` (not `build_noncompliant()`) so this validation
    // actually enforces RFC digit/secret-length checks instead of always passing.
    Builder::new()
        .with_algorithm(Algorithm::SHA1)
        .with_digits(6)
        .with_skew(1)
        .with_step_duration(30)
        .with_secret(secret.clone())
        .build()
        .map_err(|error| UserServiceError::Mfa(format!("Failed to create TOTP: {}", error)))?;

    let otp_auth_url = format!(
        "otpauth://totp/Temps:{}?secret={}&issuer=Temps&algorithm=SHA1&digits=6&period=30",
        email, secret_key
    );
    let qr = QrCode::new(otp_auth_url)
        .map_err(|error| UserServiceError::Mfa(format!("Failed to generate QR code: {}", error)))?;
    // Include the white quiet zone so the QR code scans on dark backgrounds.
    let qr_image = qr.render::<image::Luma<u8>>().quiet_zone(true).build();
    let mut bytes = Vec::new();
    qr_image
        .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
        .map_err(|error| {
            UserServiceError::Mfa(format!("Failed to encode MFA QR code: {}", error))
        })?;
    let qr_code = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    );

    Ok(MfaSetupCandidate {
        secret_key,
        qr_code,
        recovery_codes,
    })
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ServiceUser {
    pub id: i32,
    pub name: String,
    pub email: String,
    pub image: String,
    pub mfa_enabled: bool,
    pub email_verified: bool,
    pub must_change_password: bool,
    pub deleted_at: Option<UtcDateTime>,
    pub created_at: UtcDateTime,
    pub updated_at: UtcDateTime,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ServiceRole {
    pub id: i32,
    pub name: String,
    pub created_at: UtcDateTime,
    pub updated_at: UtcDateTime,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct UserWithRoles {
    pub user: ServiceUser,
    pub roles: Vec<ServiceRole>,
}

impl From<temps_entities::users::Model> for ServiceUser {
    fn from(db_user: temps_entities::users::Model) -> Self {
        Self {
            id: db_user.id,
            name: db_user.name.clone(),
            email: db_user.email,
            image: generate_avatar_data_url(&db_user.name),
            mfa_enabled: db_user.mfa_enabled,
            email_verified: db_user.email_verified,
            must_change_password: db_user.must_change_password,
            deleted_at: db_user.deleted_at,
            created_at: db_user.created_at,
            updated_at: db_user.updated_at,
        }
    }
}

impl From<temps_entities::roles::Model> for ServiceRole {
    fn from(db_role: temps_entities::roles::Model) -> Self {
        Self {
            id: db_role.id,
            name: db_role.name,
            created_at: db_role.created_at,
            updated_at: db_role.updated_at,
        }
    }
}

/// An account after an update, with what the update replaced.
#[derive(Debug)]
pub struct UpdatedUser {
    pub user: UserWithRoles,
    /// The address before, when the update changed it.
    pub previous_email: Option<String>,
}

pub struct UserService {
    db: Arc<DatabaseConnection>,
    encryption_service: Arc<temps_core::EncryptionService>,
    mfa_setup_global: Arc<Semaphore>,
    mfa_setup_users: Arc<Mutex<HashMap<i32, Arc<Mutex<()>>>>>,
}

struct MfaSetupPermit {
    _user: OwnedMutexGuard<()>,
    _global: OwnedSemaphorePermit,
}

async fn run_mfa_setup_blocking<T, F>(
    permit: MfaSetupPermit,
    work: F,
) -> Result<(MfaSetupPermit, T), UserServiceError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, UserServiceError> + Send + 'static,
{
    let (permit, result) = tokio::task::spawn_blocking(move || (permit, work()))
        .await
        .map_err(|error| {
            UserServiceError::Internal(format!("MFA setup worker failed: {}", error))
        })?;
    Ok((permit, result?))
}

/// What [`revoke_sessions_except`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RevokedAccess {
    /// Console sessions (full or pending) deleted.
    pub sessions: u64,
    /// Temps-login ingress grants revoked.
    pub ingress_grants: u64,
}

/// Delete every session (full or pending) for `user_id` except `keep`, and
/// revoke every live Temps-login ingress grant the user holds.
///
/// The grants go too because each was minted from one of those console
/// sessions and is honoured by the proxy for hours without consulting the
/// session again: a sweep that left them in place would let a session it
/// just ended keep opening protected environments. A grant records no link
/// to the session that minted it, so the one belonging to `keep` cannot be
/// spared; that browser signs in to the environment again through the same
/// redirect. Run it inside the caller's transaction so the sweep and the
/// change that warranted it commit together.
///
/// With no session kept, what the account asked a second person to approve is
/// withdrawn as well (ADR-136): it may have been asked by whoever the sweep
/// shuts out.
pub(crate) async fn revoke_sessions_except<C: sea_orm::ConnectionTrait>(
    conn: &C,
    user_id: i32,
    keep: Option<i32>,
) -> Result<RevokedAccess, sea_orm::DbErr> {
    let mut query = temps_entities::sessions::Entity::delete_many()
        .filter(temps_entities::sessions::Column::UserId.eq(user_id));
    if let Some(keep) = keep {
        query = query.filter(temps_entities::sessions::Column::Id.ne(keep));
    }
    let sessions = query.exec(conn).await?.rows_affected;
    let ingress_grants = crate::ingress_grants::revoke_for_user(conn, user_id).await?;
    if keep.is_none() {
        crate::approvals::withdraw::withdraw_requests_of(conn, user_id).await?;
    }
    Ok(RevokedAccess {
        sessions,
        ingress_grants,
    })
}

/// The approver of a password reset, who is shown the new password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasswordRecipient {
    pub user_id: i32,
    pub approval_request_id: i32,
}

impl PasswordRecipient {
    /// The approver, when the reset runs as an approved change: it then runs
    /// as them (`caller_id`) and answers them the password.
    pub fn of_approved(
        approved: Option<&temps_core::ApprovedChange>,
        caller_id: i32,
    ) -> Option<Self> {
        approved.map(|approved| Self {
            user_id: caller_id,
            approval_request_id: approved.request_id(),
        })
    }

    /// Record that they were shown a password of `account_id`, next to
    /// everyone who was shown an earlier one.
    async fn record<C: sea_orm::ConnectionTrait>(
        self,
        conn: &C,
        account_id: i32,
    ) -> Result<(), sea_orm::DbErr> {
        use temps_entities::user_password_recipients as recipients;
        recipients::Entity::insert(recipients::ActiveModel {
            user_id: Set(account_id),
            recipient_id: Set(self.user_id),
            approval_request_id: Set(self.approval_request_id),
            received_at: Set(Utc::now()),
        })
        .on_conflict(
            sea_orm::sea_query::OnConflict::columns([
                recipients::Column::UserId,
                recipients::Column::RecipientId,
            ])
            .update_columns([
                recipients::Column::ApprovalRequestId,
                recipients::Column::ReceivedAt,
            ])
            .to_owned(),
        )
        .exec_without_returning(conn)
        .await?;
        Ok(())
    }
}

impl UserService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        encryption_service: Arc<temps_core::EncryptionService>,
    ) -> Self {
        Self {
            db,
            encryption_service,
            mfa_setup_global: Arc::new(Semaphore::new(MAX_CONCURRENT_MFA_SETUPS)),
            mfa_setup_users: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn acquire_mfa_setup_permit(
        &self,
        user_id: i32,
    ) -> Result<MfaSetupPermit, UserServiceError> {
        let user_lock = {
            let mut users = self.mfa_setup_users.lock().await;
            users
                .entry(user_id)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let user = user_lock.lock_owned().await;
        let global = self
            .mfa_setup_global
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| {
                UserServiceError::Internal("MFA setup concurrency limiter closed".to_string())
            })?;
        Ok(MfaSetupPermit {
            _user: user,
            _global: global,
        })
    }

    /// [`verify_current_password`] under the limits of authenticator setup,
    /// for the other way of adding a first second factor (a passkey): the
    /// password hashing of one account is serialized and the total across
    /// accounts is capped, whichever factor is being added.
    pub(crate) async fn verify_current_password_for_second_factor(
        &self,
        user: &temps_entities::users::Model,
        current_password: Option<&str>,
    ) -> Result<(), UserServiceError> {
        let _permit = self.acquire_mfa_setup_permit(user.id).await?;
        verify_current_password(user, current_password)
    }

    pub async fn initialize_roles(&self) -> Result<(), UserServiceError> {
        let now = Utc::now();

        // Create admin role if it doesn't exist
        let admin_role = temps_entities::roles::ActiveModel {
            name: Set(RoleType::Admin.as_str().to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };

        // Try to insert, ignore if it already exists
        let _ = admin_role.insert(self.db.as_ref()).await;

        // Create user role if it doesn't exist
        let user_role = temps_entities::roles::ActiveModel {
            name: Set(RoleType::User.as_str().to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };

        // Try to insert, ignore if it already exists
        let _ = user_role.insert(self.db.as_ref()).await;

        // Create demo role if it doesn't exist
        // This is used for demo mode access via demo.<preview_domain> subdomain
        let demo_role = temps_entities::roles::ActiveModel {
            name: Set("demo".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };

        // Try to insert, ignore if it already exists
        let _ = demo_role.insert(self.db.as_ref()).await;

        info!("Initialized default roles (admin, user, demo)");
        Ok(())
    }

    pub async fn has_role(
        &self,
        user_id_val: i32,
        role_type_val: RoleType,
    ) -> Result<bool, UserServiceError> {
        // First get the role by name
        let role = temps_entities::roles::Entity::find()
            .filter(temps_entities::roles::Column::Name.eq(role_type_val.as_str().to_lowercase()))
            .one(self.db.as_ref())
            .await?;

        if let Some(role) = role {
            // Then check if user has this role
            let user_role = temps_entities::user_roles::Entity::find()
                .filter(temps_entities::user_roles::Column::UserId.eq(user_id_val))
                .filter(temps_entities::user_roles::Column::RoleId.eq(role.id))
                .one(self.db.as_ref())
                .await?;

            Ok(user_role.is_some())
        } else {
            Ok(false)
        }
    }

    /// Whether the user holds any of the roles that administer the instance
    /// (`ADMINISTRATOR_ROLES`), which is wider than [`Self::is_admin`].
    pub async fn holds_administrator_role(&self, user_id: i32) -> Result<bool, UserServiceError> {
        use temps_core::security_events::ADMINISTRATOR_ROLES;
        Ok(temps_entities::roles::Entity::find()
            .inner_join(temps_entities::user_roles::Entity)
            .filter(temps_entities::user_roles::Column::UserId.eq(user_id))
            .filter(temps_entities::roles::Column::Name.is_in(ADMINISTRATOR_ROLES.iter().copied()))
            .one(self.db.as_ref())
            .await?
            .is_some())
    }

    pub async fn is_admin(&self, user_id: i32) -> Result<bool, UserServiceError> {
        self.has_role(user_id, RoleType::Admin).await
    }

    /// See [`current_session_role`].
    pub async fn current_session_role(
        &self,
        user_id: i32,
    ) -> Result<crate::permissions::Role, UserServiceError> {
        Ok(current_session_role(self.db.as_ref(), user_id).await?)
    }

    pub async fn get_user_with_roles(
        &self,
        user_id: i32,
    ) -> Result<UserWithRoles, UserServiceError> {
        user_with_roles_in(self.db.as_ref(), user_id).await
    }

    /// An administrator's grant of `role_type` to `user_id`: returns the user
    /// with every role they now hold. A role request from single sign-on that
    /// was waiting is withdrawn: confirming it later would replace the roles
    /// just decided. The grant and the read-back are one transaction: when
    /// the read fails the grant is rolled back, so a caller is never told an
    /// assignment failed while it is in fact stored.
    ///
    /// `clearance` is what the second-person gate answered. Here and in every
    /// other write that takes it, it is confirmed once the account is locked:
    /// the change is refused when the account is not the one an approver read
    /// about, or when nobody was asked and approvals are on by now.
    pub async fn assign_role_returning_user(
        &self,
        user_id: i32,
        role_type: RoleType,
        clearance: &Clearance,
    ) -> Result<UserWithRoles, UserServiceError> {
        let role = self
            .get_role_by_type(role_type.clone())
            .await
            .map_err(|_| {
                UserServiceError::RoleNotFound(format!("Role {} not found", role_type.as_str()))
            })?;
        let txn = self.db.begin().await?;
        // The lock a sign-in recording a role request and a confirmation
        // take, so neither lands between the grant and the withdrawal.
        let user = temps_entities::users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;
        confirm::<_, UserServiceError>(clearance, &txn, || owner_fingerprint(&user)).await?;
        let now = Utc::now();
        temps_entities::user_roles::ActiveModel {
            user_id: Set(user_id),
            role_id: Set(role.id),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&txn)
        .await?;
        crate::oidc_service::withdraw_role_request(&txn, user_id).await?;
        let updated = user_with_roles_in(&txn, user_id).await?;
        txn.commit().await?;
        info!("Assigned role {} to user {}", role.id, user_id);
        Ok(updated)
    }

    /// Make `role_type` the only role of `user_id`, in one transaction.
    ///
    /// Answers the user with that role and the roles taken away. A role the
    /// user already has is left as it is, with the date it was given: an
    /// approver's role has to be old enough. As with a grant or a removal, a
    /// role request from single sign-on that was waiting is withdrawn:
    /// confirming it later would undo this decision.
    pub async fn replace_roles_returning_user(
        &self,
        user_id: i32,
        role_type: RoleType,
        clearance: &Clearance,
    ) -> Result<(UserWithRoles, Vec<String>), UserServiceError> {
        let role = self
            .get_role_by_type(role_type.clone())
            .await
            .map_err(|_| {
                UserServiceError::RoleNotFound(format!("Role {} not found", role_type.as_str()))
            })?;
        let txn = self.db.begin().await?;
        let user = temps_entities::users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;
        // This may take an administrator away, as `remove_role_from_user` does.
        if role_type != RoleType::Admin {
            lock_admin_removals(&txn).await?;
        }
        confirm::<_, UserServiceError>(clearance, &txn, || owner_fingerprint(&user)).await?;
        let held = temps_entities::user_roles::Entity::find()
            .find_also_related(temps_entities::roles::Entity)
            .filter(temps_entities::user_roles::Column::UserId.eq(user_id))
            .all(&txn)
            .await?;
        if !held.iter().any(|(entry, _)| entry.role_id == role.id) {
            let now = Utc::now();
            temps_entities::user_roles::ActiveModel {
                user_id: Set(user_id),
                role_id: Set(role.id),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&txn)
            .await?;
        }
        let removed: std::collections::BTreeSet<String> = held
            .into_iter()
            .filter(|(entry, _)| entry.role_id != role.id)
            .map(|(entry, held_role)| {
                held_role.map_or_else(|| entry.role_id.to_string(), |held_role| held_role.name)
            })
            .collect();
        crate::oidc_service::withdraw_role_request(&txn, user_id).await?;
        if !removed.is_empty() {
            temps_entities::user_roles::Entity::delete_many()
                .filter(temps_entities::user_roles::Column::UserId.eq(user_id))
                .filter(temps_entities::user_roles::Column::RoleId.ne(role.id))
                .exec(&txn)
                .await?;
            // As in `remove_role_from_user`: an ingress grant may rest on a
            // role that is gone now.
            crate::ingress_grants::revoke_for_user(&txn, user_id)
                .await
                .map_err(|e| UserServiceError::IngressGrantRevocation {
                    user_id,
                    operation: "replacing a role",
                    reason: e.to_string(),
                })?;
        }
        let updated = user_with_roles_in(&txn, user_id).await?;
        txn.commit().await?;
        info!(
            user_id,
            role = role_type.as_str(),
            ?removed,
            "Replaced the roles of a user"
        );
        Ok((updated, removed.into_iter().collect()))
    }

    pub async fn assign_default_role(&self, user_id: i32) -> Result<(), UserServiceError> {
        // Get the user role
        let user_role = temps_entities::roles::Entity::find()
            .filter(temps_entities::roles::Column::Name.eq(RoleType::User.as_str()))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| UserServiceError::RoleNotFound("User role not found".to_string()))?;

        // Assign the user role
        self.assign_role_to_user(user_id, user_role.id).await?;

        Ok(())
    }

    pub async fn assign_role_to_user(
        &self,
        user_id: i32,
        role_id: i32,
    ) -> Result<(), UserServiceError> {
        // Verify user exists
        temps_entities::users::Entity::find_by_id(user_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;

        // Verify role exists
        temps_entities::roles::Entity::find_by_id(role_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| UserServiceError::RoleNotFound(format!("Role {} not found", role_id)))?;

        let new_user_role = temps_entities::user_roles::ActiveModel {
            user_id: Set(user_id),
            role_id: Set(role_id),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };

        new_user_role.insert(self.db.as_ref()).await?;

        info!("Assigned role {} to user {}", role_id, user_id);
        Ok(())
    }

    pub async fn get_all_users(
        &self,
        include_deleted: bool,
    ) -> Result<Vec<UserWithRoles>, UserServiceError> {
        let mut query = temps_entities::users::Entity::find()
            .filter(temps_entities::users::Column::Id.ne(0))
            .order_by_desc(temps_entities::users::Column::CreatedAt);

        if !include_deleted {
            query = query.filter(temps_entities::users::Column::DeletedAt.is_null());
        }

        let users = query.all(self.db.as_ref()).await?;
        let mut users_with_roles = Vec::new();

        for user in users {
            // Get roles for each user
            let user_role_entries = temps_entities::user_roles::Entity::find()
                .filter(temps_entities::user_roles::Column::UserId.eq(user.id))
                .all(self.db.as_ref())
                .await?;

            let mut roles = Vec::new();
            for user_role_entry in user_role_entries {
                if let Some(role) =
                    temps_entities::roles::Entity::find_by_id(user_role_entry.role_id)
                        .one(self.db.as_ref())
                        .await?
                {
                    roles.push(role.into());
                }
            }

            users_with_roles.push(UserWithRoles {
                user: user.into(),
                roles,
            });
        }

        Ok(users_with_roles)
    }

    pub async fn get_role_by_type(
        &self,
        role_type: RoleType,
    ) -> Result<temps_entities::roles::Model, UserServiceError> {
        let role = temps_entities::roles::Entity::find()
            .filter(temps_entities::roles::Column::Name.eq(role_type.as_str()))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                UserServiceError::RoleNotFound(format!("Role {} not found", role_type.as_str()))
            })?;

        Ok(role)
    }
    pub async fn get_user_by_id(
        &self,
        user_id: i32,
    ) -> Result<temps_entities::users::Model, UserServiceError> {
        let user = temps_entities::users::Entity::find_by_id(user_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;

        Ok(user)
    }

    pub async fn assign_role_by_type(
        &self,
        user_id: i32,
        role_type: RoleType,
    ) -> Result<(), UserServiceError> {
        // Get role ID for the role type
        let role = self
            .get_role_by_type(role_type.clone())
            .await
            .map_err(|_| {
                UserServiceError::RoleNotFound(format!("Role {} not found", role_type.as_str()))
            })?;

        // Assign the role
        self.assign_role_to_user(user_id, role.id).await?;

        Ok(())
    }

    pub async fn create_user(
        &self,
        username: String,
        email: String,
        password: Option<String>,
        roles: Vec<RoleType>,
        must_change_password: bool,
        clearance: &Clearance,
    ) -> Result<UserWithRoles, UserServiceError> {
        let new_user = NewUser::prepare(username, email, password, roles, must_change_password)?;
        let transaction = self.db.begin().await?;
        // Creating overwrites nothing an approver read about.
        confirm::<_, UserServiceError>(clearance, &transaction, String::new).await?;
        // Build the response from the records already resolved inside this
        // transaction. Once commit succeeds there must be no fallible read
        // that can turn a successfully-created account into an HTTP 500.
        let (user, roles) = new_user.insert_on(&transaction).await?;
        transaction.commit().await?;

        info!("Created new user with id: {}", user.id);
        Ok(UserWithRoles {
            user: ServiceUser::from(user),
            roles: roles.into_iter().map(ServiceRole::from).collect(),
        })
    }

    /// [`Self::create_user`] inside the caller's transaction, for an account
    /// that signs in without a password. On an error the caller must not
    /// commit.
    pub(crate) async fn create_passwordless_user_on<C: sea_orm::ConnectionTrait>(
        &self,
        conn: &C,
        username: String,
        email: String,
        role: RoleType,
    ) -> Result<temps_entities::users::Model, UserServiceError> {
        let (user, _) = NewUser::prepare(username, email, None, vec![role], false)?
            .insert_on(conn)
            .await?;
        Ok(user)
    }

    pub async fn delete_user(
        &self,
        user_id: i32,
    ) -> Result<temps_entities::users::Model, UserServiceError> {
        // The soft delete and the end of everything the user was issued
        // commit together: sessions, pending password changes and resets, and
        // Temps-login ingress grants. None of it works on a deleted account,
        // and none of it may come back when the account is restored. The row
        // lock, the one `update_user` and `restore_user` take, makes the
        // address encoded below the one the row holds when the delete
        // commits, not one a concurrent edit has since replaced.
        let transaction = self.db.begin().await?;
        let user = temps_entities::users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;

        if user.deleted_at.is_some() {
            return Err(UserServiceError::AlreadyDeleted(user_id));
        }

        lock_admin_removals(&transaction).await?;

        // Soft delete the user by setting deleted_at and changing email to prevent duplicates
        let now = Utc::now();
        let deleted_email = deleted_user_email(now.timestamp(), &user.email);

        let mut user_update: temps_entities::users::ActiveModel = user.into();
        user_update.deleted_at = Set(Some(now));
        user_update.email = Set(deleted_email);
        user_update.password_reset_token = Set(None);
        user_update.password_reset_expires = Set(None);

        let deleted_user = user_update.update(&transaction).await?;
        // The row stays, so the networks the account signed in from do not go
        // with it by themselves. The update above comes first: a sign-in
        // being remembered now holds the row until its network is stored, and
        // one that comes later finds the account deleted.
        user_sign_in_networks::Entity::delete_many()
            .filter(user_sign_in_networks::Column::UserId.eq(user_id))
            .exec(&transaction)
            .await?;
        // A role the user's sign-in asked for does not wait for them to be
        // restored.
        crate::oidc_service::withdraw_role_request(&transaction, user_id).await?;
        let revoked = revoke_sessions_except(&transaction, user_id, None)
            .await
            .map_err(|e| UserServiceError::Database {
                reason: format!(
                    "Failed to end the sessions and ingress login grants of user {user_id} while deleting the user: {e}"
                ),
            })?;
        crate::approvals::withdraw::withdraw_requests_of(&transaction, user_id).await?;
        transaction.commit().await?;

        info!(
            "Soft deleted user with id: {}, email changed to prevent duplicates; ended {} session(s) and {} ingress login grant(s)",
            user_id, revoked.sessions, revoked.ingress_grants
        );
        Ok(deleted_user)
    }

    pub async fn remove_role_from_user(
        &self,
        user_id_val: i32,
        role_type: RoleType,
    ) -> Result<(), UserServiceError> {
        // Get role ID for the role type
        let role = temps_entities::roles::Entity::find()
            .filter(temps_entities::roles::Column::Name.eq(role_type.as_str()))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                UserServiceError::RoleNotFound(format!("Role {} not found", role_type.as_str()))
            })?;

        // Delete the user_role entry. Losing a role can take away the
        // permission a Temps-login ingress grant was minted on, so the
        // user's grants are revoked in the same transaction. So is a role
        // request from single sign-on that was waiting: confirming it later
        // would undo this decision. The user's row lock, which a sign-in
        // recording a request and a confirmation take, orders the three.
        let transaction = self.db.begin().await?;
        temps_entities::users::Entity::find_by_id(user_id_val)
            .select_only()
            .column(temps_entities::users::Column::Id)
            .lock_exclusive()
            .into_tuple::<i32>()
            .one(&transaction)
            .await?;
        if role_type == RoleType::Admin {
            lock_admin_removals(&transaction).await?;
        }
        let delete_result = temps_entities::user_roles::Entity::delete_many()
            .filter(temps_entities::user_roles::Column::UserId.eq(user_id_val))
            .filter(temps_entities::user_roles::Column::RoleId.eq(role.id))
            .exec(&transaction)
            .await?;

        if delete_result.rows_affected == 0 {
            return Err(UserServiceError::RoleNotFound(format!(
                "Role {} not assigned to user {}",
                role_type.as_str(),
                user_id_val
            )));
        }

        crate::oidc_service::withdraw_role_request(&transaction, user_id_val).await?;
        let revoked = crate::ingress_grants::revoke_for_user(&transaction, user_id_val)
            .await
            .map_err(|e| UserServiceError::IngressGrantRevocation {
                user_id: user_id_val,
                operation: "removing a role",
                reason: e.to_string(),
            })?;
        transaction.commit().await?;

        info!(
            "Removed role {} from user {}; revoked {} ingress login grant(s)",
            role_type.as_str(),
            user_id_val,
            revoked
        );
        Ok(())
    }

    /// Change a user's email, name, or both.
    ///
    /// A new email goes through the same gate as
    /// [`create_user`](Self::create_user): [`normalize_user_email`] validates
    /// and lowercases it, so `PATCH` can no longer store a value that `POST`
    /// would have rejected. An address another account already holds, in any
    /// letter case, is [`UserServiceError::EmailTaken`] (409), not the raw
    /// unique-index violation that used to surface as a 500.
    ///
    /// An email identical to the stored one is not a change: the console's
    /// edit forms send the email with every save, and an account an older
    /// release stored with an unnormalized address (mixed case, or sharing an
    /// address with another account in a different case) must stay editable
    /// without its address being rewritten or refused. Such rows are left
    /// exactly as they are until someone changes the address on purpose.
    ///
    /// A new email for a soft-deleted user is stored the way
    /// [`delete_user`](Self::delete_user) stores theirs,
    /// `deleted_<unix seconds>_<email>`, so [`restore_user`](Self::restore_user)
    /// gives the account exactly that address and never mistakes an
    /// administrator's address for one the delete encoded. When another
    /// account already holds that encoded value as its own address the edit
    /// is [`UserServiceError::DeletedEmailEncodingTaken`] (409), not
    /// `EmailTaken`: the requested address itself is free.
    pub async fn update_user(
        &self,
        user_id: i32,
        email_p: Option<String>,
        name_p: Option<String>,
        clearance: &Clearance,
    ) -> Result<UserWithRoles, UserServiceError> {
        self.update_user_details(user_id, email_p, name_p, clearance)
            .await
            .map(|updated| updated.user)
    }

    /// [`Self::update_user`], also saying which address the account had when
    /// the update changed it, read under the same lock.
    pub async fn update_user_details(
        &self,
        user_id: i32,
        email_p: Option<String>,
        name_p: Option<String>,
        clearance: &Clearance,
    ) -> Result<UpdatedUser, UserServiceError> {
        // The same rule `create_user` applies to a new username, checked
        // before touching the database.
        let name = name_p
            .map(|name| {
                let name = name.trim().to_string();
                let name_chars = name.chars().count();
                if !(1..=MAX_USER_NAME_CHARS).contains(&name_chars)
                    || name.chars().any(char::is_control)
                {
                    return Err(UserServiceError::Validation(format!(
                        "Username for user {user_id} must contain between 1 and \
                         {MAX_USER_NAME_CHARS} characters"
                    )));
                }
                Ok(name)
            })
            .transpose()?;

        // The row lock serializes this with a concurrent edit of the same
        // user; the unique index settles a race with another account claiming
        // the address between the check below and the write (every address
        // written from now on is lowercase, so the index sees the collision).
        let transaction = self.db.begin().await?;
        let existing_user = temps_entities::users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;
        confirm::<_, UserServiceError>(clearance, &transaction, || {
            owner_fingerprint(&existing_user)
        })
        .await?;

        let email = match email_p {
            Some(requested) if requested != existing_user.email => {
                let email = normalize_user_email(&requested).ok_or_else(|| {
                    UserServiceError::Validation(format!(
                        "Cannot update user {user_id}: {requested:?} is not a valid email address"
                    ))
                })?;
                if let Some(holder) =
                    other_user_with_email(&transaction, Some(user_id), &email).await?
                {
                    warn!(
                        user_id,
                        holder_user_id = holder.id,
                        "Refusing to update user email: another account already holds it"
                    );
                    return Err(UserServiceError::EmailTaken { email });
                }
                Some(email)
            }
            // Unchanged: keep the stored value byte for byte.
            _ => None,
        };

        // A deleted account keeps its address encoded, so the new one stays
        // free until a restore checks and claims it, and restore reads back
        // exactly this address, even one that itself starts `deleted_<n>_`.
        let is_deleted = existing_user.deleted_at.is_some();
        let stored_email = email.as_ref().map(|email| match existing_user.deleted_at {
            Some(deleted_at) => deleted_user_email(deleted_at.timestamp(), email),
            None => email.clone(),
        });

        // The encoded form is what the unique index sees for a deleted
        // account, and an active account may legitimately hold an address of
        // that shape. That is not the requested address being taken (it was
        // checked above), so say what actually collides.
        let encoding_taken =
            |email: &str, stored_email: &str| UserServiceError::DeletedEmailEncodingTaken {
                user_id,
                email: email.to_string(),
                stored_email: stored_email.to_string(),
            };
        if let (true, Some(email), Some(stored_email)) = (is_deleted, &email, &stored_email) {
            if let Some(holder) =
                other_user_with_email(&transaction, Some(user_id), stored_email).await?
            {
                warn!(
                    user_id,
                    holder_user_id = holder.id,
                    "Refusing to update deleted user's email: its stored form belongs to another account"
                );
                return Err(encoding_taken(email, stored_email));
            }
        }

        // A deleted account has no address in use to speak of, and an older
        // address corrected to lower case still is the same mailbox.
        let previous_email = email
            .is_some()
            .then(|| existing_user.email.clone())
            .filter(|previous| !is_deleted && Some(previous.trim().to_lowercase()) != email);
        let mut user_update: temps_entities::users::ActiveModel = existing_user.into();
        if let Some(stored_email) = &stored_email {
            user_update.email = Set(stored_email.clone());
        }
        if let Some(name) = name {
            user_update.name = Set(name);
        }

        let updated_user = user_update.update(&transaction).await.map_err(|error| {
            // The index is the backstop for a claim that lands between the
            // check and this write. For a deleted account it only ever sees
            // the encoded form.
            match (&email, &stored_email) {
                (Some(email), Some(stored_email)) if is_deleted => {
                    match email_taken_or(error, stored_email) {
                        UserServiceError::EmailTaken { .. } => encoding_taken(email, stored_email),
                        other => other,
                    }
                }
                (Some(email), _) => email_taken_or(error, email),
                _ => error.into(),
            }
        })?;

        let user_with_roles = user_with_roles_in(&transaction, updated_user.id).await?;
        transaction.commit().await?;

        info!(user_id, email_changed = email.is_some(), "Updated user");
        Ok(UpdatedUser {
            user: user_with_roles,
            previous_email,
        })
    }

    /// Reset another user's password to a freshly generated temporary one and
    /// return it, so the administrator can hand it over.
    ///
    /// The account is flagged `must_change_password`: the temporary password
    /// only gets the user as far as the first-login password-change flow,
    /// where they must choose their own. Every existing session is revoked and
    /// any pending reset credential (email link or first-login change session)
    /// is cleared, so nothing issued before the reset keeps working. The
    /// password is never logged.
    ///
    /// `shown_to` is who approved the reset, if it needed an approval, and is
    /// shown the password. It is recorded with the password itself: from then
    /// on that person and this account can never approve for each other.
    pub async fn admin_reset_password(
        &self,
        user_id: i32,
        shown_to: Option<PasswordRecipient>,
        clearance: &Clearance,
    ) -> Result<(temps_entities::users::Model, String), UserServiceError> {
        let temporary_password = generate_temporary_password();

        use argon2::PasswordHasher;
        let password_hash = argon2::Argon2::default()
            .hash_password(temporary_password.as_bytes())
            .map_err(|e| {
                UserServiceError::Internal(format!(
                    "Failed to hash temporary password for user {}: {}",
                    user_id, e
                ))
            })?
            .to_string();

        let transaction = self.db.begin().await?;
        let user = temps_entities::users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;
        confirm::<_, UserServiceError>(clearance, &transaction, || owner_fingerprint(&user))
            .await?;

        if user.deleted_at.is_some() {
            return Err(UserServiceError::PasswordResetOnDeletedUser { user_id });
        }

        let mut user_update: temps_entities::users::ActiveModel = user.into();
        user_update.password_hash = Set(Some(password_hash));
        user_update.must_change_password = Set(true);
        user_update.password_reset_token = Set(None);
        user_update.password_reset_expires = Set(None);
        user_update.updated_at = Set(Utc::now());
        let updated_user = user_update.update(&transaction).await?;
        if let Some(recipient) = shown_to {
            recipient.record(&transaction, user_id).await?;
        }

        temps_entities::sessions::Entity::delete_many()
            .filter(temps_entities::sessions::Column::UserId.eq(user_id))
            .exec(&transaction)
            .await?;
        // Ingress login grants are minted from those sessions; a reset that
        // assumes the old credentials are compromised ends them too.
        crate::ingress_grants::revoke_for_user(&transaction, user_id)
            .await
            .map_err(|e| UserServiceError::IngressGrantRevocation {
                user_id,
                operation: "resetting the password",
                reason: e.to_string(),
            })?;
        crate::approvals::withdraw::withdraw_requests_of(&transaction, user_id).await?;

        transaction.commit().await?;

        info!(
            "Temporary password issued for user {}; existing sessions and ingress login grants revoked",
            user_id
        );
        Ok((updated_user, temporary_password))
    }

    /// Remove another user's second factor (admin recovery for a user who
    /// lost both their authenticator and their recovery codes).
    ///
    /// See [`clear_mfa_enrollment`] for exactly what is cleared. Every session
    /// of the user is revoked, so nothing signed in or half-way through a
    /// sign-in challenge under the old factor keeps working. The password is
    /// left alone: the user signs in with it and can enroll again.
    ///
    /// Refuses a deleted user (restore them first) and a user with no
    /// factor at all, so an administrator who picked the wrong account is
    /// told so instead of silently signing that user out everywhere. Refuses
    /// the only administrator with a second factor while both rules are on:
    /// nobody could sign in to turn one of them off.
    pub async fn admin_reset_mfa(
        &self,
        user_id: i32,
        clearance: &Clearance,
    ) -> Result<ClearedMfaEnrollment, UserServiceError> {
        let transaction = self.db.begin().await?;
        let user = temps_entities::users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;
        confirm::<_, UserServiceError>(clearance, &transaction, || owner_fingerprint(&user))
            .await?;

        if user.deleted_at.is_some() {
            return Err(UserServiceError::MfaResetOnDeletedUser { user_id });
        }
        if !user.mfa_enabled {
            return Err(UserServiceError::MfaNotEnrolled { user_id });
        }
        // Held for the reason `verify_and_disable_mfa` holds them.
        let settings = crate::auth_service::hold_settings_on(&transaction).await?;
        if crate::auth_service::needs_to_keep_mfa_on(&transaction, &settings, user_id).await? {
            // Two administrators resetting each other: the second sees the first.
            lock_admin_removals(&transaction).await?;
            if !temps_config::another_administrator_has_mfa(&transaction, user_id).await? {
                return Err(UserServiceError::LastAdministratorWithMfa { user_id });
            }
        }

        let cleared = clear_mfa_enrollment(&transaction, user).await?;
        transaction.commit().await?;

        info!(
            "MFA removed from user {}; {} session(s) revoked",
            user_id, cleared.sessions_revoked
        );
        Ok(cleared)
    }

    /// Undo [`delete_user`](Self::delete_user): clear `deleted_at` and put
    /// back the email the user held before deletion, so they can sign in with
    /// it again.
    ///
    /// The delete freed that address, so another account may hold it now.
    /// Restore then refuses with [`UserServiceError::RestoreEmailTaken`] and
    /// changes nothing: the other account keeps its address. An administrator
    /// can give the deleted user a different email and restore again.
    pub async fn restore_user(
        &self,
        user_id: i32,
        clearance: &Clearance,
    ) -> Result<UserWithRoles, UserServiceError> {
        Self::restore_in(self.db.as_ref(), user_id, clearance).await
    }

    /// The deleted accounts that held `email` when they were deleted, for an
    /// operator on the host who knows the address and not the ID.
    pub async fn deleted_users_with_email(
        db: &DatabaseConnection,
        email: &str,
    ) -> Result<Vec<temps_entities::users::Model>, UserServiceError> {
        let Some(email) = normalize_user_email(email) else {
            return Ok(Vec::new());
        };
        // The stored address carries the moment of the delete in front, so
        // the query narrows by its end and each row is then decoded.
        let candidates = temps_entities::users::Entity::find()
            .filter(temps_entities::users::Column::DeletedAt.is_not_null())
            .filter(temps_entities::users::Column::Email.ends_with(email.as_str()))
            .order_by_asc(temps_entities::users::Column::Id)
            .all(db)
            .await?;
        Ok(candidates
            .into_iter()
            .filter(|user| {
                user.deleted_at
                    .and_then(|deleted_at| {
                        original_email_of_deleted_user(&user.email, deleted_at.timestamp())
                    })
                    .is_some_and(|original| original == email)
            })
            .collect())
    }

    /// [`Self::restore_user`] without a running server, for a host command.
    pub async fn restore_deleted_user(
        db: &DatabaseConnection,
        user_id: i32,
    ) -> Result<UserWithRoles, UserServiceError> {
        Self::restore_in(db, user_id, &Clearance::Settled).await
    }

    async fn restore_in(
        db: &DatabaseConnection,
        user_id: i32,
        clearance: &Clearance,
    ) -> Result<UserWithRoles, UserServiceError> {
        // The row lock serializes this with a concurrent delete or restore of
        // the same user; the unique index on `users.email` settles a race
        // with another account claiming the address.
        let transaction = db.begin().await?;
        let user = temps_entities::users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;
        confirm::<_, UserServiceError>(clearance, &transaction, || owner_fingerprint(&user))
            .await?;

        let Some(deleted_at) = user.deleted_at else {
            return Err(UserServiceError::NotDeleted(user_id));
        };

        let Some(email) = original_email_of_deleted_user(&user.email, deleted_at.timestamp())
        else {
            warn!(
                user_id,
                stored_email = %user.email,
                "Refusing to restore user: the original email cannot be recovered"
            );
            return Err(UserServiceError::RestoreEmailUnrecoverable {
                user_id,
                stored_email: user.email,
            });
        };

        // Compared case-insensitively: sign-in lowercases the address it
        // looks up, so two accounts differing only in case would share it.
        if let Some(holder) = other_user_with_email(&transaction, Some(user_id), &email).await? {
            warn!(
                user_id,
                holder_user_id = holder.id,
                email = %email,
                "Refusing to restore user: their email now belongs to another account"
            );
            return Err(UserServiceError::RestoreEmailTaken { user_id, email });
        }

        let mut user_update: temps_entities::users::ActiveModel = user.into();
        user_update.deleted_at = Set(None);
        user_update.email = Set(email.clone());
        // Deletion ended everything the user was issued, but a sign-in still
        // in progress at that moment, or an older release that did not, can
        // have left something behind. The account comes back without it.
        user_update.password_reset_token = Set(None);
        user_update.password_reset_expires = Set(None);
        user_update.updated_at = Set(Utc::now());
        user_update.update(&transaction).await.map_err(|error| {
            match email_taken_or(error, &email) {
                UserServiceError::EmailTaken { email } => {
                    UserServiceError::RestoreEmailTaken { user_id, email }
                }
                other => other,
            }
        })?;
        revoke_sessions_except(&transaction, user_id, None)
            .await
            .map_err(|e| UserServiceError::Database {
                reason: format!(
                    "Failed to end the sessions and ingress login grants of user {user_id} while restoring the user: {e}"
                ),
            })?;

        let user_with_roles = user_with_roles_in(&transaction, user_id).await?;
        transaction.commit().await?;

        info!(user_id, email = %email, "Restored user with their original email");
        Ok(user_with_roles)
    }

    /// Generate a recovery-code set for `user_id` off the async workers,
    /// under the same per-user and global limits as authenticator-app setup
    /// (both hash the same number of codes with Argon2).
    pub(crate) async fn issue_recovery_code_set(
        &self,
        user_id: i32,
    ) -> Result<RecoveryCodeSet, UserServiceError> {
        let permit = self.acquire_mfa_setup_permit(user_id).await?;
        let (_permit, codes) = run_mfa_setup_blocking(permit, generate_recovery_code_set).await?;
        Ok(codes)
    }

    /// Start enrolling an authenticator app: issue a new TOTP seed and store
    /// it as pending until [`Self::verify_and_enable_mfa`] confirms it.
    ///
    /// What the caller must prove depends on the account:
    ///
    /// - **No second factor yet.** The current password, when the account has
    ///   one. A new set of recovery codes is issued and returned.
    /// - **Already has one (a passkey).** The current password as above, and
    ///   the session `session_id` must have been verified with that factor
    ///   recently, or [`UserServiceError::StepUpRequired`] is returned. The
    ///   account keeps its recovery codes; none are returned.
    ///
    /// An authenticator app that is already confirmed is never replaced here:
    /// it has to be removed first.
    pub async fn setup_mfa(
        &self,
        user_id: i32,
        current_password: Option<&str>,
        session_id: Option<i32>,
    ) -> Result<MfaSetupData, UserServiceError> {
        self.setup_mfa_with(
            user_id,
            MfaSetupReauth::CurrentPassword(current_password),
            session_id,
        )
        .await
    }

    /// [`Self::setup_mfa`] for a user who has just signed in through single
    /// sign-on and must enrol before their sign-in completes: the identity
    /// provider's sign-in, held as a pending challenge, stands in for the
    /// password re-check. Callers verify that challenge first.
    ///
    /// A sign-in challenge is not a session and holds no verification, so an
    /// account that already has a second factor is refused
    /// ([`UserServiceError::StepUpRequired`]): it answers its challenge with
    /// that factor instead.
    pub(crate) async fn setup_mfa_at_sso_sign_in(
        &self,
        user_id: i32,
        challenge_token: &str,
    ) -> Result<MfaSetupData, UserServiceError> {
        self.setup_mfa_with(
            user_id,
            MfaSetupReauth::SsoSignInChallenge(challenge_token),
            None,
        )
        .await
    }

    async fn setup_mfa_with(
        &self,
        user_id: i32,
        reauth: MfaSetupReauth<'_>,
        session_id: Option<i32>,
    ) -> Result<MfaSetupData, UserServiceError> {
        use crate::mfa_guard::{totp_enrolment, TotpEnrolment};

        // Serialize setup per user and cap total Argon2 work across accounts.
        // This guard is acquired before any database or CPU work so repeated
        // requests cannot amplify password hashing for one account.
        let permit = self.acquire_mfa_setup_permit(user_id).await?;

        // Fetch the display identity before generating the candidate. The
        // exclusive database lock below is only held for the final
        // compare-and-write, never for Argon2 or QR rendering.
        let initial_user = temps_entities::users::Entity::find_by_id(user_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;

        if totp_enrolment(&initial_user) == TotpEnrolment::Confirmed {
            return Err(UserServiceError::MfaAlreadyEnabled(user_id));
        }

        // A first second factor is confirmed with the account password,
        // before any new credentials are generated. Accounts with no password
        // set (SSO-only) have nothing to re-verify, and neither does an
        // enrolment the caller holds a fresh SSO sign-in challenge for. An
        // account that already has a second factor proves that one instead:
        // the verified-session check under the lock below, which a password
        // cannot replace.
        let first_factor = !initial_user.mfa_enabled;
        if let (true, MfaSetupReauth::CurrentPassword(current_password)) = (first_factor, reauth) {
            verify_current_password(&initial_user, current_password)?;
        }

        // Argon2 and PNG encoding are intentionally kept off Tokio's async
        // workers. An unverified enrollment is replaceable as one complete
        // bundle, so every successful retry rotates all credentials together.
        let email = initial_user.email;
        // The permit moves into the non-cancellable blocking task. If the HTTP
        // request is cancelled, Argon2 retains both guards until it actually
        // exits instead of silently escaping the concurrency cap.
        let (_permit, candidate) = run_mfa_setup_blocking(permit, move || {
            generate_mfa_setup_candidate(&email, first_factor)
        })
        .await?;

        // Lock only for the final state check and atomic bundle replacement.
        // A concurrent request may have enabled MFA while the candidate was
        // generated, so the condition must be checked again under the lock.
        let transaction = self.db.begin().await?;
        let user = temps_entities::users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;
        if totp_enrolment(&user) == TotpEnrolment::Confirmed {
            return Err(UserServiceError::MfaAlreadyEnabled(user_id));
        }
        if user.mfa_enabled == first_factor {
            // The account gained or lost its second factor while the
            // candidate was generated; what this request proved (and whether
            // it carries recovery codes) no longer matches the account.
            return Err(UserServiceError::SecondFactorChanged { user_id });
        }
        if user.mfa_enabled {
            // Adding a factor to an enrolled account is as sensitive as
            // removing one: it must come from a session that just proved the
            // existing factor, not merely from one that knows the password.
            let elevated = match session_id {
                Some(session_id) => {
                    crate::sensitive_action::session_has_recent_step_up(
                        &transaction,
                        user_id,
                        session_id,
                    )
                    .await?
                }
                None => false,
            };
            if !elevated {
                return Err(UserServiceError::StepUpRequired { user_id });
            }
        }
        // An enrolment authorized by a single sign-on challenge writes only
        // while that challenge is still live: waiting for the setup permit
        // and generating the candidate take time, and a challenge revoked
        // (a link reset, a provider teardown) or expired meanwhile no longer
        // authorizes anything. The challenge row is held `FOR SHARE` until
        // this commits: a revocation that deletes it first is waited for and
        // the row is then gone, and one that comes later waits for this
        // commit. That holds whether or not the revocation takes the user
        // lock (provider teardown does not).
        if let MfaSetupReauth::SsoSignInChallenge(token) = reauth {
            let challenge = temps_entities::sessions::Entity::find()
                .filter(
                    temps_entities::sessions::Column::SessionToken
                        .eq(crate::auth_service::stored_session_token(token)),
                )
                .filter(temps_entities::sessions::Column::UserId.eq(user_id))
                .filter(temps_entities::sessions::Column::MfaPending.eq(true))
                .lock_shared()
                .one(&transaction)
                .await?
                // Expiry is judged once the lock is held: the read can wait
                // on a revocation that then rolls back, and a cutoff taken
                // before that wait would accept a challenge that expired
                // during it.
                .filter(|challenge| challenge.expires_at > Utc::now());
            let Some(challenge) = challenge else {
                warn!(
                    user_id,
                    "MFA enrolment refused: its single sign-on challenge ended while the second factor was prepared"
                );
                return Err(UserServiceError::SsoChallengeEnded { user_id });
            };
            // A password challenge also stands on the rule for
            // administrators, which may have been turned on, or come to cover
            // this user, while the second factor was prepared.
            if !crate::auth_service::opened_by_sso(&challenge)
                && crate::auth_service::password_may_not_set_up_mfa_on(&transaction, user_id)
                    .await?
            {
                warn!(
                    user_id,
                    "MFA enrolment refused: administrators may not set up a second factor with a password alone"
                );
                return Err(UserServiceError::PasswordMfaSetupForbidden { user_id });
            }
        }

        // Only the encrypted seed is persisted; the plaintext goes back to the
        // caller once, for the authenticator QR code / manual entry. It is
        // tagged pending so it verifies nothing until it is confirmed.
        let sealed_secret = crate::mfa_guard::seal_pending_mfa_secret(
            &self.encryption_service,
            user_id,
            &candidate.secret_key,
        )?;
        let mut user_update: temps_entities::users::ActiveModel = user.into();
        user_update.mfa_secret = Set(Some(sealed_secret));
        let recovery_codes = match candidate.recovery_codes {
            Some(codes) => {
                user_update.mfa_enabled = Set(false);
                user_update.mfa_recovery_codes = Set(Some(
                    serde_json::to_string(&codes.hashed)
                        .map_err(UserServiceError::Serialization)?,
                ));
                codes.display
            }
            None => Vec::new(),
        };
        user_update.update(&transaction).await?;
        // The accepted-step watermark belongs to the secret being replaced;
        // carried over, it would reject the new authenticator's first codes.
        crate::mfa_guard::forget_totp_step(&transaction, user_id).await?;
        transaction.commit().await?;

        Ok(MfaSetupData {
            secret_key: candidate.secret_key,
            qr_code: candidate.qr_code,
            recovery_codes,
        })
    }

    /// Confirm a pending authenticator-app enrolment with a TOTP code.
    ///
    /// When this is the account's first second factor, MFA is turned on and
    /// every other session for the user is revoked in the same transaction:
    /// a session established before the second factor existed must not keep
    /// working as if it had passed it. `current_session_id` (the caller's
    /// own session) is kept so the enrolling tab stays signed in; `None`
    /// revokes everything. An account that already had a second factor (a
    /// passkey) keeps its sessions: each of them already passed it.
    ///
    /// The confirming code is subject to the same single-use rule as every
    /// other TOTP check. Wrong codes here are not counted towards the
    /// per-user lockout: the caller is choosing their own secret, so there is
    /// nothing to brute-force, and counting would only let a typo lock the
    /// user out of the factor they are setting up. That exemption only holds
    /// while the secret is still pending, so an account whose authenticator
    /// app is already confirmed is refused here: its codes go through the
    /// counted, lockout-aware paths instead.
    pub async fn verify_and_enable_mfa(
        &self,
        user_id: i32,
        code: &str,
        current_session_id: Option<i32>,
    ) -> Result<(), UserServiceError> {
        use crate::mfa_guard::{totp_enrolment, FactorCheck, TotpEnrolment};

        let transaction = self.db.begin().await?;
        let user = temps_entities::users::Entity::find_by_id(user_id)
            .filter(temps_entities::users::Column::DeletedAt.is_null())
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;

        match totp_enrolment(&user) {
            TotpEnrolment::Confirmed => return Err(UserServiceError::MfaAlreadyEnabled(user_id)),
            TotpEnrolment::None => return Err(UserServiceError::MfaNotSetup(user_id)),
            TotpEnrolment::Pending => {}
        }

        let now = Utc::now();
        let guard = crate::mfa_guard::load_guard(&transaction, user_id).await?;
        let Some(factor) = crate::mfa_guard::check_factor(
            &self.encryption_service,
            &user,
            guard.last_totp_step,
            code,
            FactorCheck::EnrolmentConfirmation,
            now,
        )
        .await?
        else {
            return Err(UserServiceError::InvalidMfaCode);
        };
        let user = crate::mfa_guard::record_success(
            &transaction,
            &self.encryption_service,
            user,
            &guard,
            &factor,
            now,
        )
        .await?;

        let first_factor = !user.mfa_enabled;
        let confirmed_secret = user
            .mfa_secret
            .as_deref()
            .map(|stored| crate::mfa_guard::confirmed_mfa_secret(stored).to_string());
        let mut user_update: temps_entities::users::ActiveModel = user.into();
        user_update.mfa_enabled = Set(true);
        user_update.mfa_secret = Set(confirmed_secret);
        user_update.update(&transaction).await?;

        let revoked = if first_factor {
            revoke_sessions_except(&transaction, user_id, current_session_id).await?
        } else {
            RevokedAccess {
                sessions: 0,
                ingress_grants: 0,
            }
        };
        transaction.commit().await?;

        info!(
            user_id,
            first_factor,
            revoked_sessions = revoked.sessions,
            revoked_ingress_grants = revoked.ingress_grants,
            "Authenticator app confirmed as a second factor; other sessions and ingress login grants revoked if it is the first"
        );
        Ok(())
    }

    /// Turn on the second factor rule of a new installation if it waited for
    /// an administrator who has one (see
    /// [`temps_config::turn_on_awaited_second_factor_rule`]).
    pub(crate) async fn turn_on_awaited_second_factor_rule(
        &self,
    ) -> Result<bool, temps_config::settings_guard::StoreSettingsError> {
        temps_config::turn_on_awaited_second_factor_rule(self.db.as_ref()).await
    }

    pub async fn verify_mfa_code(
        &self,
        user_id: i32,
        code: &str,
    ) -> Result<bool, UserServiceError> {
        let transaction = self.db.begin().await?;
        let valid = self
            .verify_mfa_code_in_transaction(&transaction, user_id, code)
            .await?;
        transaction.commit().await?;
        Ok(valid)
    }

    /// Verify MFA while keeping the user row locked in the caller's
    /// transaction. Step-up authorization uses this to make recovery-code
    /// consumption and session elevation one atomic state transition.
    ///
    /// Accepts a TOTP code from the confirmed authenticator app whose step is
    /// newer than any accepted before, or an unused recovery code (consumed
    /// here). An account whose only factor is a passkey has no authenticator
    /// app, so only its recovery codes can match. Returns `Ok(false)` for a
    /// wrong code **after recording the failure in `transaction`**: callers
    /// must commit on `Ok(false)` too, or the failure is rolled back and the
    /// per-user throttle never engages. Returns
    /// [`UserServiceError::MfaLocked`] without evaluating the code while the
    /// user is locked out.
    pub(crate) async fn verify_mfa_code_in_transaction(
        &self,
        transaction: &DatabaseTransaction,
        user_id: i32,
        code: &str,
    ) -> Result<bool, UserServiceError> {
        // Every check-and-write below (TOTP step, recovery-code burn,
        // failure counter) relies on this exclusive row lock.
        let user = temps_entities::users::Entity::find_by_id(user_id)
            .filter(temps_entities::users::Column::DeletedAt.is_null())
            .lock_exclusive()
            .one(transaction)
            .await?
            .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;

        if !user.mfa_enabled {
            return Err(UserServiceError::MfaNotSetup(user_id));
        }

        let now = Utc::now();
        let guard = crate::mfa_guard::load_guard(transaction, user_id).await?;
        if let Some(retry_after_seconds) = guard.lockout_remaining_seconds(now) {
            return Err(UserServiceError::MfaLocked {
                user_id,
                retry_after_seconds,
            });
        }

        match crate::mfa_guard::check_factor(
            &self.encryption_service,
            &user,
            guard.last_totp_step,
            code,
            crate::mfa_guard::FactorCheck::Verification,
            now,
        )
        .await?
        {
            Some(factor) => {
                crate::mfa_guard::record_success(
                    transaction,
                    &self.encryption_service,
                    user,
                    &guard,
                    &factor,
                    now,
                )
                .await?;
                Ok(true)
            }
            None => {
                crate::mfa_guard::record_failure(transaction, user_id, &guard, now).await?;
                Ok(false)
            }
        }
    }

    /// Turn off the user's own second factor, given a valid code for it.
    pub async fn verify_and_disable_mfa(
        &self,
        user_id: i32,
        code: &str,
    ) -> Result<(), UserServiceError> {
        // One transaction, so a refusal spends no recovery code.
        let transaction = self.db.begin().await?;
        let user = temps_entities::users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;
        // Held, so that a save that starts to require a second factor either
        // is seen here or sees this one gone.
        let settings = crate::auth_service::hold_settings_on(&transaction).await?;
        if crate::auth_service::needs_to_keep_mfa_on(&transaction, &settings, user_id).await? {
            return Err(UserServiceError::MfaNeededToSignIn { user_id });
        }
        if !self
            .verify_mfa_code_in_transaction(&transaction, user_id, code)
            .await?
        {
            // Committed, so the wrong code counts towards the lockout.
            transaction.commit().await?;
            return Err(UserServiceError::Validation(
                "Invalid verification code".to_string(),
            ));
        }
        disable_mfa_in(&transaction, user).await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Turn the second factor off from a session that was verified with it
    /// recently, for accounts that have no code to type (passkey only).
    /// Returns [`UserServiceError::StepUpRequired`] when `session_id` holds
    /// no current elevation.
    pub async fn disable_mfa_after_step_up(
        &self,
        user_id: i32,
        session_id: i32,
    ) -> Result<(), UserServiceError> {
        let transaction = self.db.begin().await?;
        let user = temps_entities::users::Entity::find_by_id(user_id)
            .filter(temps_entities::users::Column::DeletedAt.is_null())
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;
        if !user.mfa_enabled {
            return Err(UserServiceError::MfaNotSetup(user_id));
        }
        // Held, so that a save that starts to require a second factor either
        // is seen here or sees this one gone.
        let settings = crate::auth_service::hold_settings_on(&transaction).await?;
        if crate::auth_service::needs_to_keep_mfa_on(&transaction, &settings, user_id).await? {
            return Err(UserServiceError::MfaNeededToSignIn { user_id });
        }
        if !crate::sensitive_action::session_has_recent_step_up(&transaction, user_id, session_id)
            .await?
        {
            return Err(UserServiceError::StepUpRequired { user_id });
        }
        disable_mfa_in(&transaction, user).await?;
        transaction.commit().await?;
        Ok(())
    }
}

/// Clear the user's second factor and every recent verification made with it.
async fn disable_mfa_in(
    transaction: &DatabaseTransaction,
    user: temps_entities::users::Model,
) -> Result<(), sea_orm::DbErr> {
    let user_id = user.id;
    let mut user_update: temps_entities::users::ActiveModel = user.into();
    user_update.mfa_secret = Set(None);
    user_update.mfa_enabled = Set(false);
    user_update.mfa_recovery_codes = Set(None);
    user_update.update(transaction).await?;

    temps_entities::sessions::Entity::update_many()
        .col_expr(
            temps_entities::sessions::Column::StepUpExpiresAt,
            sea_orm::sea_query::Expr::value(Option::<chrono::DateTime<Utc>>::None),
        )
        .filter(temps_entities::sessions::Column::UserId.eq(user_id))
        .exec(transaction)
        .await?;
    delete_passkeys(transaction, user_id).await?;
    Ok(())
}

/// Delete every passkey of `user_id` and any ceremony still in flight.
///
/// Whatever turns `mfa_enabled` off must call this in the same transaction: a
/// credential left behind would be a factor the account does not know it
/// has, and it would come back to life the next time a factor is enrolled.
pub(crate) async fn delete_passkeys<C: sea_orm::ConnectionTrait>(
    conn: &C,
    user_id: i32,
) -> Result<u64, sea_orm::DbErr> {
    temps_entities::user_passkey_ceremonies::Entity::delete_many()
        .filter(temps_entities::user_passkey_ceremonies::Column::UserId.eq(user_id))
        .exec(conn)
        .await?;
    Ok(temps_entities::user_passkeys::Entity::delete_many()
        .filter(temps_entities::user_passkeys::Column::UserId.eq(user_id))
        .exec(conn)
        .await?
        .rows_affected)
}

/// A duplicate email on insert is the caller's to fix, not a database
/// failure: `users.email` carries the unique index `idx_users_email_unique`.
/// Matched by that name so a collision on another unique column keeps its own
/// error.
fn email_taken_or(error: sea_orm::DbErr, email: &str) -> UserServiceError {
    if error.to_string().contains("idx_users_email_unique") {
        UserServiceError::EmailTaken {
            email: email.to_string(),
        }
    } else {
        error.into()
    }
}

/// An account checked and ready to be written.
struct NewUser {
    username: String,
    email: String,
    password_hash: Option<String>,
    roles: Vec<RoleType>,
    must_change_password: bool,
}

impl NewUser {
    /// Check what the caller asked for and hash the password, which takes
    /// long enough to keep out of the transaction that writes the account.
    fn prepare(
        username: String,
        email: String,
        password: Option<String>,
        roles: Vec<RoleType>,
        must_change_password: bool,
    ) -> Result<Self, UserServiceError> {
        let username = username.trim().to_string();
        let username_chars = username.chars().count();
        if !(1..=MAX_USER_NAME_CHARS).contains(&username_chars)
            || username.chars().any(char::is_control)
        {
            return Err(UserServiceError::Validation(format!(
                "Name must contain between 1 and {MAX_USER_NAME_CHARS} characters"
            )));
        }

        let email = normalize_user_email(&email).ok_or_else(|| {
            UserServiceError::Validation("A valid email address is required".to_string())
        })?;

        if roles.is_empty() {
            return Err(UserServiceError::Validation(
                "At least one valid role is required".to_string(),
            ));
        }

        let mut role_names = std::collections::HashSet::new();
        if roles.iter().any(|role| !role_names.insert(role.as_str())) {
            return Err(UserServiceError::Validation(
                "Duplicate roles are not allowed".to_string(),
            ));
        }

        if must_change_password && password.is_none() {
            return Err(UserServiceError::Validation(
                "A temporary password is required when first-login password change is enabled"
                    .to_string(),
            ));
        }

        // Hash password if provided using Argon2 (same as auth_service for consistency)
        let password_hash = if let Some(pwd) = password {
            // Validate password complexity
            crate::auth_service::validate_password_complexity(&pwd)
                .map_err(|e| UserServiceError::Validation(e.to_string()))?;
            debug!("Hashing password with Argon2 for user: {}", username);
            use argon2::PasswordHasher;

            let argon2 = argon2::Argon2::default();
            let hash = argon2
                .hash_password(pwd.as_bytes())
                .map_err(|e| {
                    error!(
                        "Failed to hash password with Argon2 for user {}: {}",
                        username, e
                    );
                    UserServiceError::Internal(format!("Failed to hash password: {}", e))
                })?
                .to_string();
            Some(hash)
        } else {
            warn!(
                "No password provided for user: {} - password_hash will be NULL",
                username
            );
            None
        };

        Ok(Self {
            username,
            email,
            password_hash,
            roles,
            must_change_password,
        })
    }

    /// Write the account and its roles through `conn`. The caller's
    /// transaction makes it all or nothing: on an error it must not commit.
    async fn insert_on<C: sea_orm::ConnectionTrait>(
        self,
        conn: &C,
    ) -> Result<
        (
            temps_entities::users::Model,
            Vec<temps_entities::roles::Model>,
        ),
        UserServiceError,
    > {
        let Self {
            username,
            email,
            password_hash,
            roles,
            must_change_password,
        } = self;
        let now = Utc::now();

        // Resolve every role before writing the user. This both produces a
        // precise error and prevents a missing role from creating an account
        // that cannot be administered as intended.
        let mut resolved_roles = Vec::with_capacity(roles.len());
        for role_type in roles {
            let role = temps_entities::roles::Entity::find()
                .filter(temps_entities::roles::Column::Name.eq(role_type.as_str()))
                .one(conn)
                .await?
                .ok_or_else(|| {
                    UserServiceError::RoleNotFound(format!("Role {} not found", role_type.as_str()))
                })?;
            resolved_roles.push(role);
        }

        // The unique index compares case-sensitively; an account an older
        // release stored as `Someone@…` must still block `someone@…`.
        if let Some(holder) = other_user_with_email(conn, None, &email).await? {
            warn!(
                holder_user_id = holder.id,
                "Refusing to create user: another account already holds the email"
            );
            return Err(UserServiceError::EmailTaken { email });
        }

        let new_user = temps_entities::users::ActiveModel {
            name: Set(username.clone()),
            email: Set(email.clone()),
            deleted_at: Set(None),
            mfa_enabled: Set(false),
            mfa_secret: Set(None),
            mfa_recovery_codes: Set(None),
            password_hash: Set(password_hash),
            email_verified: Set(false),
            email_verification_token: Set(None),
            email_verification_expires: Set(None),
            password_reset_token: Set(None),
            password_reset_expires: Set(None),
            must_change_password: Set(must_change_password),
            ..Default::default()
        };

        let user = new_user
            .insert(conn)
            .await
            .map_err(|error| email_taken_or(error, &email))?;

        // Assign roles
        for role in &resolved_roles {
            let new_user_role = temps_entities::user_roles::ActiveModel {
                user_id: Set(user.id),
                role_id: Set(role.id),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            };

            new_user_role.insert(conn).await?;
        }

        Ok((user, resolved_roles))
    }
}

/// The account other than `except_user_id` that already holds `email`,
/// compared case-insensitively.
///
/// `users.email` is unique, but only case-sensitively: `idx_users_email_unique`
/// indexes the column itself, not `lower(email)`. Every address written now is
/// lowercase, but an older release stored addresses as given, so a row may
/// hold `Someone@example.com` and the index would still accept
/// `someone@example.com` beside it. An address is therefore refused when any
/// other row holds it in any case.
///
/// Soft-deleted rows are included on purpose: `delete_user` and an edit of a
/// deleted account store their address as `deleted_<unix seconds>_<email>`,
/// so a deleted account holds a plain address only when an older release
/// wrote it, and such a row would leave two accounts claiming it once
/// restored.
async fn other_user_with_email<C: sea_orm::ConnectionTrait>(
    conn: &C,
    except_user_id: Option<i32>,
    email: &str,
) -> Result<Option<temps_entities::users::Model>, UserServiceError> {
    let mut query = temps_entities::users::Entity::find().filter(
        sea_orm::sea_query::Expr::expr(sea_orm::sea_query::Func::lower(
            sea_orm::sea_query::Expr::col(temps_entities::users::Column::Email),
        ))
        .eq(email.to_lowercase()),
    );
    if let Some(user_id) = except_user_id {
        query = query.filter(temps_entities::users::Column::Id.ne(user_id));
    }
    Ok(query.one(conn).await?)
}

/// A user and every role they hold, read through `conn` (the pool or an
/// open transaction). One query for every role, not one per assignment.
async fn user_with_roles_in<C: sea_orm::ConnectionTrait>(
    conn: &C,
    user_id: i32,
) -> Result<UserWithRoles, UserServiceError> {
    let user = temps_entities::users::Entity::find_by_id(user_id)
        .one(conn)
        .await?
        .ok_or_else(|| UserServiceError::NotFound(format!("User {} not found", user_id)))?;
    let role_ids: Vec<i32> = temps_entities::user_roles::Entity::find()
        .filter(temps_entities::user_roles::Column::UserId.eq(user_id))
        .all(conn)
        .await?
        .into_iter()
        .map(|entry| entry.role_id)
        .collect();
    let roles = if role_ids.is_empty() {
        Vec::new()
    } else {
        temps_entities::roles::Entity::find()
            .filter(temps_entities::roles::Column::Id.is_in(role_ids))
            .all(conn)
            .await?
    };
    Ok(UserWithRoles {
        user: user.into(),
        roles: roles.into_iter().map(|r| r.into()).collect(),
    })
}

mod sessions;
pub use sessions::UserSessionView;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_taken_email_is_reported_as_taken_not_as_a_database_error() {
        let duplicate = sea_orm::DbErr::Custom(
            "error returned from database: duplicate key value violates unique constraint \"idx_users_email_unique\"".to_string(),
        );
        let error = email_taken_or(duplicate, "ops@example.com");
        assert!(
            matches!(&error, UserServiceError::EmailTaken { email } if email == "ops@example.com"),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "A user with email ops@example.com already exists"
        );

        let other = sea_orm::DbErr::Custom("connection reset by peer".to_string());
        assert!(!matches!(
            email_taken_or(other, "ops@example.com"),
            UserServiceError::EmailTaken { .. }
        ));
    }
    use argon2::PasswordHasher;
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase, MockExecResult};

    fn user(mfa_enabled: bool, recovery_codes: Option<String>) -> temps_entities::users::Model {
        let now = Utc::now();
        temps_entities::users::Model {
            id: 7,
            name: "MFA User".to_string(),
            email: "mfa@example.com".to_string(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: mfa_enabled.then(|| "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP".to_string()),
            mfa_enabled,
            mfa_recovery_codes: recovery_codes,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn role(role_type: RoleType) -> temps_entities::roles::Model {
        let now = Utc::now();
        temps_entities::roles::Model {
            id: match role_type {
                RoleType::Admin => 1,
                RoleType::User => 2,
            },
            name: role_type.as_str().to_string(),
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn a_role_grant_whose_read_back_fails_is_rolled_back() {
        let now = Utc::now();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![role(RoleType::Admin)]])
            .append_query_results([vec![user(false, None)]])
            .append_query_results([vec![temps_entities::user_roles::Model {
                id: 11,
                user_id: 7,
                role_id: 1,
                created_at: now,
                updated_at: now,
            }]])
            .append_exec_results([sea_orm::MockExecResult::default()])
            .append_query_errors([DbErr::Custom("connection reset".to_string())])
            .into_connection();
        let db = Arc::new(db);
        let service = UserService::new(db.clone(), crate::mfa_guard::test_support::encryption());

        let result = service
            .assign_role_returning_user(7, RoleType::Admin, &Clearance::Settled)
            .await;
        assert!(result.is_err(), "a failed read-back is reported");

        drop(service);
        let db = Arc::try_unwrap(db).expect("the service was the only other owner");
        let log = format!("{:?}", db.into_transaction_log());
        assert!(
            log.contains("INSERT INTO") && log.contains("user_roles"),
            "{log}"
        );
        assert!(
            log.contains("ROLLBACK") && !log.contains("COMMIT"),
            "the grant is rolled back, not committed, when the read-back fails: {log}"
        );
    }

    #[tokio::test]
    async fn a_role_grant_returns_the_user_with_the_role() {
        let now = Utc::now();
        let grant = temps_entities::user_roles::Model {
            id: 11,
            user_id: 7,
            role_id: 1,
            created_at: now,
            updated_at: now,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![role(RoleType::Admin)]])
            .append_query_results([vec![user(false, None)]])
            .append_query_results([vec![grant.clone()]])
            .append_exec_results([sea_orm::MockExecResult::default()])
            .append_query_results([vec![user(false, None)]])
            .append_query_results([vec![grant]])
            .append_query_results([vec![role(RoleType::Admin)]])
            .into_connection();
        let service = UserService::new(Arc::new(db), crate::mfa_guard::test_support::encryption());

        let updated = service
            .assign_role_returning_user(7, RoleType::Admin, &Clearance::Settled)
            .await
            .unwrap();
        assert_eq!(updated.user.id, 7);
        assert_eq!(updated.roles.len(), 1);
        assert_eq!(updated.roles[0].id, 1);
    }

    fn held_role(id: i32, role_type: RoleType) -> temps_entities::user_roles::Model {
        let given = Utc::now() - chrono::Duration::days(90);
        temps_entities::user_roles::Model {
            id,
            user_id: 7,
            role_id: role(role_type).id,
            created_at: given,
            updated_at: given,
        }
    }

    #[tokio::test]
    async fn replacing_a_role_gives_the_new_one_and_takes_the_others_in_one_transaction() {
        let deleted = MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let new = held_role(12, RoleType::Admin);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![role(RoleType::Admin)]])
            .append_query_results([vec![user(false, None)]])
            .append_query_results([vec![(
                held_role(11, RoleType::User),
                Some(role(RoleType::User)),
            )]])
            .append_query_results([vec![new.clone()]])
            .append_query_results([vec![user(false, None)]])
            .append_query_results([vec![new]])
            .append_query_results([vec![role(RoleType::Admin)]])
            .append_exec_results([deleted.clone(), deleted.clone(), deleted])
            .into_connection();
        let db = Arc::new(db);
        let service = UserService::new(db.clone(), crate::mfa_guard::test_support::encryption());

        let (updated, removed) = service
            .replace_roles_returning_user(7, RoleType::Admin, &Clearance::Settled)
            .await
            .expect("replaced");
        assert_eq!(updated.roles.len(), 1);
        assert_eq!(removed, ["user"]);

        drop(service);
        let db = Arc::try_unwrap(db).expect("the service was the only other owner");
        let log = format!("{:?}", db.into_transaction_log());
        let inserted = log.find("INSERT INTO").expect("the new role is given");
        let taken = log.find("DELETE FROM").expect("the old role is taken");
        assert!(inserted < taken, "{log}");
        assert_eq!(log.matches("COMMIT").count(), 1, "{log}");
        assert!(log.contains("FOR UPDATE"), "{log}");
    }

    #[tokio::test]
    async fn replacing_a_role_with_itself_keeps_the_date_it_was_given() {
        // How long an administrator has been one decides whether they may
        // approve, so the row must not be written again.
        let kept = held_role(11, RoleType::Admin);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![role(RoleType::Admin)]])
            .append_query_results([vec![user(false, None)]])
            .append_query_results([vec![(kept.clone(), Some(role(RoleType::Admin)))]])
            .append_query_results([vec![user(false, None)]])
            .append_query_results([vec![kept]])
            .append_query_results([vec![role(RoleType::Admin)]])
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let db = Arc::new(db);
        let service = UserService::new(db.clone(), crate::mfa_guard::test_support::encryption());

        let (_, removed) = service
            .replace_roles_returning_user(7, RoleType::Admin, &Clearance::Settled)
            .await
            .expect("nothing to do");
        assert!(removed.is_empty());

        drop(service);
        let db = Arc::try_unwrap(db).expect("the service was the only other owner");
        let log = format!("{:?}", db.into_transaction_log());
        assert!(
            !log.contains("INSERT") && !log.contains(r#"DELETE FROM \"user_roles\""#),
            "{log}"
        );
        // Deciding the role withdraws what single sign-on asked for, though.
        assert!(
            log.contains(r#"DELETE FROM \"sso_role_elevations\""#),
            "{log}"
        );
    }

    #[tokio::test]
    async fn replacing_the_admin_role_withdraws_a_role_request_and_holds_off_other_removals() {
        let done = MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let new = held_role(12, RoleType::User);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![role(RoleType::User)]])
            .append_query_results([vec![user(false, None)]])
            .append_query_results([vec![role(RoleType::Admin)]])
            .append_query_results([vec![(
                held_role(11, RoleType::Admin),
                Some(role(RoleType::Admin)),
            )]])
            .append_query_results([vec![new.clone()]])
            .append_query_results([vec![user(false, None)]])
            .append_query_results([vec![new]])
            .append_query_results([vec![role(RoleType::User)]])
            .append_exec_results([done.clone(), done.clone(), done])
            .into_connection();
        let db = Arc::new(db);
        let service = UserService::new(db.clone(), crate::mfa_guard::test_support::encryption());

        let (_, removed) = service
            .replace_roles_returning_user(7, RoleType::User, &Clearance::Settled)
            .await
            .expect("replaced");
        assert_eq!(removed, ["admin"]);

        drop(service);
        let db = Arc::try_unwrap(db).expect("the service was the only other owner");
        let log = format!("{:?}", db.into_transaction_log());
        let locked = log
            .find("FOR NO KEY UPDATE")
            .expect("other removals of an administrator wait");
        let taken = log
            .find(r#"DELETE FROM \"user_roles\""#)
            .expect("the role is taken");
        assert!(locked < taken, "{log}");
        assert!(
            log.contains(r#"DELETE FROM \"sso_role_elevations\""#),
            "{log}"
        );
        assert_eq!(log.matches("COMMIT").count(), 1, "{log}");
    }

    #[test]
    fn user_email_is_normalized_and_strictly_validated() {
        assert_eq!(
            normalize_user_email("  Admin@Example.COM  "),
            Some("admin@example.com".to_string())
        );
        for invalid in ["", "missing-at.example.com", "@example.com", "user@"] {
            assert_eq!(normalize_user_email(invalid), None, "accepted {invalid:?}");
        }
    }

    #[tokio::test]
    async fn create_user_rejects_invalid_identity_before_database_writes() {
        let service = UserService::new(
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
            crate::mfa_guard::test_support::encryption(),
        );

        let blank_name = service
            .create_user(
                "  ".to_string(),
                "valid@example.com".to_string(),
                None,
                vec![RoleType::User],
                false,
                &Clearance::Settled,
            )
            .await;
        assert!(matches!(blank_name, Err(UserServiceError::Validation(_))));

        let malformed_email = service
            .create_user(
                "Valid User".to_string(),
                "not-an-email".to_string(),
                None,
                vec![RoleType::User],
                false,
                &Clearance::Settled,
            )
            .await;
        assert!(matches!(
            malformed_email,
            Err(UserServiceError::Validation(_))
        ));
    }

    #[tokio::test]
    async fn create_user_requires_at_least_one_role() {
        let service = UserService::new(
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
            crate::mfa_guard::test_support::encryption(),
        );

        let result = service
            .create_user(
                "roleless".to_string(),
                "roleless@example.com".to_string(),
                None,
                vec![],
                false,
                &Clearance::Settled,
            )
            .await;

        assert!(matches!(result, Err(UserServiceError::Validation(_))));
    }

    #[tokio::test]
    async fn create_user_rejects_duplicate_roles() {
        let service = UserService::new(
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
            crate::mfa_guard::test_support::encryption(),
        );

        let result = service
            .create_user(
                "duplicate-role".to_string(),
                "duplicate@example.com".to_string(),
                None,
                vec![RoleType::User, RoleType::User],
                false,
                &Clearance::Settled,
            )
            .await;

        assert!(matches!(result, Err(UserServiceError::Validation(_))));
    }

    #[tokio::test]
    async fn create_user_does_not_insert_account_when_role_is_missing() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<temps_entities::roles::Model>::new()])
                .into_connection(),
        );
        let service = UserService::new(db.clone(), crate::mfa_guard::test_support::encryption());

        let result = service
            .create_user(
                "missing-role".to_string(),
                "missing-role@example.com".to_string(),
                None,
                vec![RoleType::User],
                false,
                &Clearance::Settled,
            )
            .await;

        assert!(matches!(result, Err(UserServiceError::RoleNotFound(_))));
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service released the database")
            .into_transaction_log();
        let statements: Vec<_> = log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .collect();
        assert!(statements
            .iter()
            .any(|statement| statement.sql.starts_with("SELECT")));
        assert!(!statements
            .iter()
            .any(|statement| statement.sql.starts_with("INSERT INTO \"users\"")));
    }

    #[tokio::test]
    async fn create_user_rolls_back_when_role_assignment_fails() {
        let new_user = user(false, None);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![role(RoleType::User)]])
                // No other account holds the address in any case.
                .append_query_results([Vec::<temps_entities::users::Model>::new()])
                .append_query_results([vec![new_user]])
                .append_query_errors([DbErr::Custom(
                    "simulated role assignment failure".to_string(),
                )])
                .into_connection(),
        );
        let service = UserService::new(db.clone(), crate::mfa_guard::test_support::encryption());

        let result = service
            .create_user(
                "atomic-user".to_string(),
                "atomic@example.com".to_string(),
                None,
                vec![RoleType::User],
                false,
                &Clearance::Settled,
            )
            .await;

        assert!(matches!(result, Err(UserServiceError::Database { .. })));
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service released the database")
            .into_transaction_log();
        assert_eq!(
            log.len(),
            1,
            "all provisioning writes share one transaction"
        );
        let statements = log[0].statements();
        assert!(statements
            .iter()
            .any(|statement| statement.sql.starts_with("INSERT INTO \"users\"")));
        assert!(statements
            .iter()
            .any(|statement| { statement.sql.starts_with("INSERT INTO \"user_roles\"") }));
    }

    #[tokio::test]
    async fn create_user_returns_committed_records_without_a_post_commit_read() {
        let new_user = user(false, None);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![role(RoleType::User)]])
                // No other account holds the address in any case.
                .append_query_results([Vec::<temps_entities::users::Model>::new()])
                .append_query_results([vec![new_user.clone()]])
                .append_query_results([vec![temps_entities::user_roles::Model {
                    id: 1,
                    user_id: new_user.id,
                    role_id: 2,
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                }]])
                .into_connection(),
        );
        let service = UserService::new(db.clone(), crate::mfa_guard::test_support::encryption());

        let created = service
            .create_user(
                "Created User".to_string(),
                "created@example.com".to_string(),
                None,
                vec![RoleType::User],
                false,
                &Clearance::Settled,
            )
            .await
            .expect("committed user should be returned without another query");

        assert_eq!(created.user.id, new_user.id);
        assert_eq!(created.roles.len(), 1);
        assert_eq!(created.roles[0].name, RoleType::User.as_str());
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service released the database")
            .into_transaction_log();
        let statements: Vec<_> = log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .collect();
        // Role resolution and the any-case email check read before the
        // account is written; nothing reads after it.
        let insert_at = statements
            .iter()
            .position(|statement| statement.sql.starts_with("INSERT INTO \"users\""))
            .expect("the account is inserted");
        assert_eq!(
            statements[..insert_at]
                .iter()
                .filter(|statement| statement.sql.starts_with("SELECT"))
                .count(),
            2,
            "role resolution and the email check are the only reads"
        );
        assert!(
            !statements[insert_at..]
                .iter()
                .any(|statement| statement.sql.starts_with("SELECT")),
            "no read after the account is written"
        );
    }

    #[tokio::test]
    async fn verification_fails_closed_when_mfa_is_disabled() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![user(false, None)]])
                .into_connection(),
        );
        let service = UserService::new(db, crate::mfa_guard::test_support::encryption());

        let result = service.verify_mfa_code(7, "anything").await;
        assert!(matches!(result, Err(UserServiceError::MfaNotSetup(7))));
    }

    #[tokio::test]
    async fn mfa_setup_limits_parallel_work_globally_and_per_user() {
        use std::time::Duration;

        let service = UserService::new(
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
            crate::mfa_guard::test_support::encryption(),
        );
        let first_user = service
            .acquire_mfa_setup_permit(7)
            .await
            .expect("first setup should acquire a permit");

        let duplicate = tokio::time::timeout(
            Duration::from_millis(25),
            service.acquire_mfa_setup_permit(7),
        )
        .await;
        assert!(
            duplicate.is_err(),
            "a second setup for the same account must be serialized"
        );

        let second_user = service
            .acquire_mfa_setup_permit(8)
            .await
            .expect("a second account may use the remaining global permit");
        let global_overflow = tokio::time::timeout(
            Duration::from_millis(25),
            service.acquire_mfa_setup_permit(9),
        )
        .await;
        assert!(
            global_overflow.is_err(),
            "MFA setup must cap total concurrent password hashing"
        );

        drop(first_user);
        service
            .acquire_mfa_setup_permit(9)
            .await
            .expect("a queued account should proceed after a permit is released");
        drop(second_user);
    }

    #[tokio::test]
    async fn cancelled_mfa_setup_holds_admission_until_blocking_work_exits() {
        use std::sync::mpsc;
        use std::time::Duration;

        let service = Arc::new(UserService::new(
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
            crate::mfa_guard::test_support::encryption(),
        ));
        let first = service
            .acquire_mfa_setup_permit(7)
            .await
            .expect("first setup should acquire a permit");
        let second = service
            .acquire_mfa_setup_permit(8)
            .await
            .expect("second setup should fill the global limit");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let task = tokio::spawn(run_mfa_setup_blocking(first, move || {
            let _ = started_tx.send(());
            release_rx.recv().map_err(|error| {
                UserServiceError::Internal(format!(
                    "MFA cancellation test release failed: {}",
                    error
                ))
            })?;
            Ok(())
        }));
        started_rx
            .await
            .expect("blocking setup should report that it started");
        task.abort();
        let cancelled = task.await;
        assert!(matches!(cancelled, Err(error) if error.is_cancelled()));

        assert!(
            tokio::time::timeout(
                Duration::from_millis(25),
                service.acquire_mfa_setup_permit(7)
            )
            .await
            .is_err(),
            "cancellation must not release the per-user guard while work continues"
        );
        assert!(
            tokio::time::timeout(
                Duration::from_millis(25),
                service.acquire_mfa_setup_permit(9)
            )
            .await
            .is_err(),
            "cancellation must not release the global permit while work continues"
        );

        release_tx
            .send(())
            .expect("blocking work should still own its release receiver");
        tokio::time::timeout(Duration::from_secs(1), service.acquire_mfa_setup_permit(9))
            .await
            .expect("permit should be released after blocking work exits")
            .expect("limiter should remain open");
        drop(second);
    }

    #[tokio::test]
    async fn setup_mfa_retry_rotates_complete_unverified_credential_bundle() {
        let mut pending = user(false, Some("[\"existing-hash\"]".to_string()));
        pending.mfa_secret = Some("JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP".to_string());
        let updated = pending.clone();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![pending.clone()], vec![pending], vec![updated]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                .into_connection(),
        );
        let service = UserService::new(db.clone(), crate::mfa_guard::test_support::encryption());

        let setup = service
            .setup_mfa(7, None, None)
            .await
            .expect("pending MFA setup should be resumable");

        assert_ne!(setup.secret_key, "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP");
        assert_eq!(setup.recovery_codes.len(), 8);
        // F-012: ten symbols from the unambiguous alphabet, shown grouped.
        assert!(setup.recovery_codes.iter().all(|code| {
            let canonical = crate::mfa_guard::normalize_recovery_code(code);
            code.len() == crate::mfa_guard::RECOVERY_CODE_LENGTH + 1
                && canonical.len() == crate::mfa_guard::RECOVERY_CODE_LENGTH
                && canonical
                    .bytes()
                    .all(|b| crate::mfa_guard::RECOVERY_CODE_ALPHABET.contains(&b))
        }));
        let encoded_png = setup
            .qr_code
            .strip_prefix("data:image/png;base64,")
            .expect("MFA setup should return a PNG data URL");
        let png = base64::engine::general_purpose::STANDARD
            .decode(encoded_png)
            .expect("QR code should be base64-encoded");
        let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .expect("QR code should be a valid PNG")
            .into_luma8();

        // The top-left finder pattern is seven dark modules wide on its first row.
        let (left, top, _) = image
            .enumerate_pixels()
            .find(|(_, _, pixel)| pixel.0 == [0])
            .expect("QR code should contain dark modules");
        let finder_width = (left..image.width())
            .take_while(|&x| image.get_pixel(x, top).0 == [0])
            .count() as u32;
        let quiet_zone = 4 * (finder_width / 7);

        assert!(quiet_zone > 0);
        assert_eq!(
            (left, top),
            (quiet_zone, quiet_zone),
            "QR code should start four modules from the image edges"
        );
        assert!(image.enumerate_pixels().all(|(x, y, pixel)| {
            let in_quiet_zone = x < quiet_zone
                || y < quiet_zone
                || x >= image.width() - quiet_zone
                || y >= image.height() - quiet_zone;
            !in_quiet_zone || pixel.0 == [255]
        }));

        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service released the database")
            .into_transaction_log();
        let statements: Vec<_> = log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .collect();
        assert!(statements
            .iter()
            .any(|statement| statement.sql.contains("FOR UPDATE")));
        let user_update = statements
            .iter()
            .find(|statement| statement.sql.starts_with("UPDATE \"users\""))
            .expect("setup must write the new credential bundle");
        // F-008: the seed is persisted encrypted, never as the plaintext
        // value handed back for the QR code.
        let written = format!("{:?}", user_update.values);
        assert!(written.contains(crate::mfa_guard::MFA_SECRET_ENCRYPTED_PREFIX));
        assert!(!written.contains(&setup.secret_key));
    }

    #[tokio::test]
    async fn setup_mfa_rechecks_enabled_state_under_the_write_lock() {
        let pending = user(false, Some("[\"pending-hash\"]".to_string()));
        let enabled = user(true, Some("[\"existing-hash\"]".to_string()));
        let expected_secret = enabled.mfa_secret.clone();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![pending], vec![enabled]])
                .into_connection(),
        );
        let service = UserService::new(db.clone(), crate::mfa_guard::test_support::encryption());

        let result = service.setup_mfa(7, None, None).await;

        assert!(matches!(
            result,
            Err(UserServiceError::MfaAlreadyEnabled(7))
        ));
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service released the database")
            .into_transaction_log();
        let statements: Vec<_> = log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .collect();
        assert!(statements
            .iter()
            .any(|statement| statement.sql.contains("FOR UPDATE")));
        assert!(!statements
            .iter()
            .any(|statement| statement.sql.starts_with("UPDATE \"users\"")));
        assert!(expected_secret.is_some());
    }

    #[tokio::test]
    async fn recovery_code_is_consumed_under_an_exclusive_row_lock() {
        // Typed with a separator and in lower case; stored in canonical form.
        let recovery_code = "abcde-fgh23";
        let hash = argon2::Argon2::default()
            .hash_password(b"ABCDEFGH23")
            .expect("test recovery code hashes")
            .to_string();
        let original = user(
            true,
            Some(serde_json::to_string(&vec![hash]).expect("recovery codes serialize")),
        );
        let consumed = user(true, Some("[]".to_string()));
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![original]])
                .append_query_results([Vec::<temps_entities::user_mfa_guards::Model>::new()])
                // No recorded encryption key, so the plain seed stays.
                .append_query_results([Vec::<temps_entities::user_mfa_guards::Model>::new()])
                .append_query_results([vec![consumed]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 7,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = UserService::new(db.clone(), crate::mfa_guard::test_support::encryption());

        assert!(service
            .verify_mfa_code(7, recovery_code)
            .await
            .expect("recovery code verifies"));

        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service released the database")
            .into_transaction_log();
        let statements: Vec<_> = log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .collect();
        assert!(
            statements
                .iter()
                .any(|statement| statement.sql.contains("FOR UPDATE")),
            "verification must lock the user row"
        );
        assert!(
            statements
                .iter()
                .any(|statement| statement.sql.starts_with("UPDATE \"users\"")),
            "verification must consume the recovery code before commit"
        );
    }

    #[test]
    fn generated_temporary_passwords_always_pass_complexity_rules() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..500 {
            let password = generate_temporary_password();
            assert_eq!(password.chars().count(), TEMPORARY_PASSWORD_LENGTH);
            crate::auth_service::validate_password_complexity(&password)
                .unwrap_or_else(|e| panic!("{password:?} rejected: {e}"));
            assert!(
                !password.chars().any(|c| "0O1lI".contains(c)),
                "{password:?} contains an ambiguous character"
            );
            seen.insert(password);
        }
        assert_eq!(seen.len(), 500, "temporary passwords must not repeat");
    }

    #[tokio::test]
    async fn admin_password_reset_refuses_deleted_user_without_writes() {
        let mut deleted = user(false, None);
        deleted.deleted_at = Some(Utc::now());
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![deleted]])
                .into_connection(),
        );
        let service = UserService::new(db.clone(), crate::mfa_guard::test_support::encryption());

        let result = service
            .admin_reset_password(7, None, &Clearance::Settled)
            .await;
        assert!(matches!(
            result,
            Err(UserServiceError::PasswordResetOnDeletedUser { user_id: 7 })
        ));

        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service released the database")
            .into_transaction_log();
        assert!(log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .all(|statement| !statement.sql.starts_with("UPDATE")
                && !statement.sql.starts_with("DELETE")));
    }

    #[tokio::test]
    async fn disabling_mfa_clears_every_session_elevation() {
        let enabled = user(true, None);
        let disabled = user(false, None);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![disabled]])
            // Session elevations, passkey ceremonies, passkeys.
            .append_exec_results([
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 2,
                },
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                },
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
            ])
            .into_connection();
        let transaction = db.begin().await.unwrap();
        disable_mfa_in(&transaction, enabled)
            .await
            .expect("MFA disable should clear elevations");
        transaction.commit().await.unwrap();

        let log = db.into_transaction_log();
        let statements: Vec<_> = log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .collect();
        assert!(statements.iter().any(|statement| {
            statement.sql.starts_with("UPDATE \"sessions\"")
                && statement.sql.contains("step_up_expires_at")
        }));
        // Turning the second factor off leaves no passkey behind.
        assert!(statements
            .iter()
            .any(|statement| statement.sql.starts_with("DELETE FROM \"user_passkeys\"")));
        assert!(statements.iter().any(|statement| statement
            .sql
            .starts_with("DELETE FROM \"user_passkey_ceremonies\"")));
    }

    #[tokio::test]
    async fn enabling_mfa_revokes_every_other_session_and_keeps_the_current_one() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let secret = crate::mfa_guard::test_support::new_secret();
        let user = temps_entities::users::ActiveModel {
            email: Set("enable@example.com".to_string()),
            name: Set("Enable".to_string()),
            email_verified: Set(true),
            mfa_enabled: Set(false),
            mfa_secret: Set(Some(secret.clone())),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        let mut ids = Vec::new();
        for token in ["enrolling-tab", "other-device"] {
            let session = temps_entities::sessions::ActiveModel {
                user_id: Set(user.id),
                session_token: Set(token.to_string()),
                expires_at: Set(Utc::now() + chrono::Duration::days(1)),
                mfa_pending: Set(false),
                ..Default::default()
            }
            .insert(db.db.as_ref())
            .await
            .unwrap();
            ids.push(session.id);
        }
        let grant = crate::ingress_grants::test_support::live_grant(&db.db, user.id).await;

        let service = UserService::new(db.db.clone(), crate::mfa_guard::test_support::encryption());
        let code = crate::mfa_guard::test_support::code_at(&secret, Utc::now());
        service
            .verify_and_enable_mfa(user.id, &code, Some(ids[0]))
            .await
            .expect("valid enrolment code enables MFA");
        assert!(
            crate::ingress_grants::test_support::is_revoked(&db.db, grant).await,
            "an ingress grant minted before enrolment must not outlive the session sweep"
        );

        let remaining: Vec<i32> = temps_entities::sessions::Entity::find()
            .filter(temps_entities::sessions::Column::UserId.eq(user.id))
            .all(db.db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect();
        assert_eq!(
            remaining,
            vec![ids[0]],
            "only the enrolling session survives"
        );

        // The confirming code is now spent: it cannot also pass step-up.
        let transaction = db.db.begin().await.unwrap();
        assert!(!service
            .verify_mfa_code_in_transaction(&transaction, user.id, &code)
            .await
            .unwrap());
    }

    async fn mfa_db() -> Option<temps_test_utils::TestDatabase> {
        match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                None
            }
            Err(error) => panic!("test database setup failed: {error}"),
        }
    }

    #[tokio::test]
    async fn enrolment_confirmation_refuses_an_already_enabled_factor() {
        let Some(db) = mfa_db().await else {
            return;
        };
        let secret = crate::mfa_guard::test_support::new_secret();
        let user = temps_entities::users::ActiveModel {
            email: Set("enrolled@example.com".to_string()),
            name: Set("Enrolled".to_string()),
            email_verified: Set(true),
            mfa_enabled: Set(true),
            mfa_secret: Set(Some(secret.clone())),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        let locked_until = Utc::now() + chrono::Duration::minutes(5);
        temps_entities::user_mfa_guards::ActiveModel {
            user_id: Set(user.id),
            last_totp_step: Set(None),
            failed_attempts: Set(crate::mfa_guard::USER_LOCKOUT_THRESHOLD),
            locked_until: Set(Some(locked_until)),
            updated_at: Set(Utc::now()),
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        let other = temps_entities::sessions::ActiveModel {
            user_id: Set(user.id),
            session_token: Set("other-device".to_string()),
            expires_at: Set(Utc::now() + chrono::Duration::days(1)),
            mfa_pending: Set(false),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let service = UserService::new(db.db.clone(), crate::mfa_guard::test_support::encryption());
        let code = crate::mfa_guard::test_support::code_at(&secret, Utc::now());
        let result = service.verify_and_enable_mfa(user.id, &code, None).await;
        assert!(
            matches!(result, Err(UserServiceError::MfaAlreadyEnabled(id)) if id == user.id),
            "an enabled factor must not be re-confirmed through enrolment: {result:?}"
        );

        let guard = temps_entities::user_mfa_guards::Entity::find_by_id(user.id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            guard.failed_attempts,
            crate::mfa_guard::USER_LOCKOUT_THRESHOLD,
            "the lockout must not be cleared"
        );
        assert!(guard.locked_until.is_some_and(|until| until > Utc::now()));
        assert_eq!(guard.last_totp_step, None, "the code must not be spent");
        assert!(temps_entities::sessions::Entity::find_by_id(other.id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .is_some());
    }

    /// Deleting an account ends what it was issued, and restoring it does not
    /// bring back what a sign-in still in progress left behind. Another
    /// account's sessions and credentials are not touched.
    #[tokio::test]
    async fn deleting_and_restoring_a_user_leave_no_credential_behind() {
        use crate::auth_service::PasswordTokenPurpose::FirstLogin;
        use sea_orm::PaginatorTrait;
        let Some(db) = mfa_db().await else {
            return;
        };
        let conn = db.db.as_ref();
        let session = |user_id: i32, token: String, mfa_pending: bool| {
            temps_entities::sessions::ActiveModel {
                user_id: Set(user_id),
                session_token: Set(token),
                expires_at: Set(Utc::now() + chrono::Duration::days(1)),
                mfa_pending: Set(mfa_pending),
                ..Default::default()
            }
        };
        let mut users = Vec::new();
        for name in ["leaver", "bystander"] {
            let user = temps_entities::users::ActiveModel {
                email: Set(format!("{name}@example.com")),
                name: Set(name.to_string()),
                email_verified: Set(true),
                must_change_password: Set(true),
                password_reset_token: Set(Some(FirstLogin.stored_value(name))),
                password_reset_expires: Set(Some(Utc::now() + chrono::Duration::minutes(15))),
                ..Default::default()
            }
            .insert(conn)
            .await
            .unwrap();
            for pending in [false, true] {
                session(user.id, format!("{name}-{pending}"), pending)
                    .insert(conn)
                    .await
                    .unwrap();
            }
            let grant = crate::ingress_grants::test_support::live_grant(&db.db, user.id).await;
            users.push((user.id, grant));
        }
        let [(leaver, leaver_grant), (bystander, bystander_grant)] = users[..] else {
            panic!("two users");
        };
        let sessions_of = |user_id: i32| {
            temps_entities::sessions::Entity::find()
                .filter(temps_entities::sessions::Column::UserId.eq(user_id))
                .count(conn)
        };

        let service = UserService::new(db.db.clone(), crate::mfa_guard::test_support::encryption());
        service.delete_user(leaver).await.unwrap();
        assert_eq!(sessions_of(leaver).await.unwrap(), 0);
        let deleted = stored_user(&db, leaver).await;
        assert_eq!(deleted.password_reset_token, None);
        assert_eq!(deleted.password_reset_expires, None);
        assert!(crate::ingress_grants::test_support::is_revoked(&db.db, leaver_grant).await);

        // Written by a sign-in that overlapped the deletion.
        session(leaver, "late".to_string(), true)
            .insert(conn)
            .await
            .unwrap();
        let mut late: temps_entities::users::ActiveModel = deleted.into();
        late.password_reset_token = Set(Some(FirstLogin.stored_value("late")));
        late.update(conn).await.unwrap();
        service
            .restore_user(leaver, &temps_core::Clearance::Settled)
            .await
            .unwrap();
        assert_eq!(sessions_of(leaver).await.unwrap(), 0);
        assert_eq!(stored_user(&db, leaver).await.password_reset_token, None);

        assert_eq!(sessions_of(bystander).await.unwrap(), 2);
        assert_eq!(
            stored_user(&db, bystander).await.password_reset_token,
            Some(FirstLogin.stored_value("bystander"))
        );
        assert!(!crate::ingress_grants::test_support::is_revoked(&db.db, bystander_grant).await);
    }

    #[tokio::test]
    async fn resetting_mfa_ends_ingress_grants_with_the_sessions() {
        let Some(db) = mfa_db().await else {
            return;
        };
        let mut users = Vec::new();
        for name in ["lost-factor", "bystander"] {
            let user = temps_entities::users::ActiveModel {
                email: Set(format!("{name}@example.com")),
                name: Set(name.to_string()),
                email_verified: Set(true),
                mfa_enabled: Set(true),
                ..Default::default()
            }
            .insert(db.db.as_ref())
            .await
            .unwrap();
            temps_entities::sessions::ActiveModel {
                user_id: Set(user.id),
                session_token: Set(format!("session-of-{name}")),
                expires_at: Set(Utc::now() + chrono::Duration::days(1)),
                mfa_pending: Set(false),
                ..Default::default()
            }
            .insert(db.db.as_ref())
            .await
            .unwrap();
            let grant = crate::ingress_grants::test_support::live_grant(&db.db, user.id).await;
            users.push((user.id, grant));
        }

        let service = UserService::new(db.db.clone(), crate::mfa_guard::test_support::encryption());
        let cleared = service
            .admin_reset_mfa(users[0].0, &Clearance::Settled)
            .await
            .unwrap();
        assert_eq!(cleared.sessions_revoked, 1);
        assert!(
            crate::ingress_grants::test_support::is_revoked(&db.db, users[0].1).await,
            "the reset ends every session, so the grants minted from them end too"
        );
        assert!(!crate::ingress_grants::test_support::is_revoked(&db.db, users[1].1).await);
    }

    /// An enrolled account with one passkey, a passkey prompt in flight, and a
    /// session that, when `elevated`, verified the second factor just now.
    /// Returns the user and the session.
    async fn passkey_account(
        db: &temps_test_utils::TestDatabase,
        name: &str,
        elevated: bool,
    ) -> (i32, i32) {
        let now = Utc::now();
        let user = temps_entities::users::ActiveModel {
            email: Set(format!("{name}@example.com")),
            name: Set(name.to_string()),
            email_verified: Set(true),
            mfa_enabled: Set(true),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        let session = temps_entities::sessions::ActiveModel {
            user_id: Set(user.id),
            session_token: Set(format!("session-of-{name}")),
            expires_at: Set(now + chrono::Duration::days(1)),
            mfa_pending: Set(false),
            step_up_expires_at: Set(elevated.then(|| now + chrono::Duration::minutes(5))),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        temps_entities::user_passkeys::ActiveModel {
            user_id: Set(user.id),
            name: Set("Laptop".to_string()),
            credential_id: Set(format!("credential-of-{name}")),
            credential: Set("{}".to_string()),
            user_handle: Set(sea_orm::prelude::Uuid::new_v4()),
            created_at: Set(now),
            last_used_at: Set(None),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        temps_entities::user_passkey_ceremonies::ActiveModel {
            user_id: Set(user.id),
            session_id: Set(session.id),
            purpose: Set("authenticate".to_string()),
            state: Set("{}".to_string()),
            expires_at: Set(now + chrono::Duration::minutes(5)),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        (user.id, session.id)
    }

    /// How many passkeys and passkey prompts `user_id` has.
    async fn passkey_rows(db: &temps_test_utils::TestDatabase, user_id: i32) -> (u64, u64) {
        use sea_orm::PaginatorTrait;
        let passkeys = temps_entities::user_passkeys::Entity::find()
            .filter(temps_entities::user_passkeys::Column::UserId.eq(user_id))
            .count(db.db.as_ref())
            .await
            .unwrap();
        let ceremonies = temps_entities::user_passkey_ceremonies::Entity::find()
            .filter(temps_entities::user_passkey_ceremonies::Column::UserId.eq(user_id))
            .count(db.db.as_ref())
            .await
            .unwrap();
        (passkeys, ceremonies)
    }

    /// A passkey is a live second factor: a reset that left one behind would
    /// leave the account a factor nobody knows it has, which would work again
    /// the next time one is enrolled. Another account's passkeys stay.
    #[tokio::test]
    async fn resetting_mfa_removes_that_accounts_passkeys_and_nobody_elses() {
        let Some(db) = mfa_db().await else {
            return;
        };
        let (lost, _) = passkey_account(&db, "lost-passkey", false).await;
        let (bystander, _) = passkey_account(&db, "bystander", false).await;

        let service = UserService::new(db.db.clone(), crate::mfa_guard::test_support::encryption());
        service
            .admin_reset_mfa(lost, &Clearance::Settled)
            .await
            .unwrap();

        assert_eq!(passkey_rows(&db, lost).await, (0, 0));
        assert_eq!(passkey_rows(&db, bystander).await, (1, 1));
        let stored = temps_entities::users::Entity::find_by_id(lost)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert!(!stored.mfa_enabled);
    }

    /// An account whose only factor is a passkey has no code to turn it off
    /// with, so it does that from a session that just verified the passkey.
    /// That path answers to the same rules as the one that takes a code.
    #[tokio::test]
    async fn turning_mfa_off_from_a_verified_session_keeps_the_rules_of_the_code_path() {
        let Some(db) = mfa_db().await else {
            return;
        };
        let service = UserService::new(db.db.clone(), crate::mfa_guard::test_support::encryption());
        service.initialize_roles().await.unwrap();
        let (admin, elevated_session) = passkey_account(&db, "passkey-admin", true).await;
        service
            .assign_role_by_type(admin, RoleType::Admin)
            .await
            .unwrap();
        let stale_session = temps_entities::sessions::ActiveModel {
            user_id: Set(admin),
            session_token: Set("session-without-step-up".to_string()),
            expires_at: Set(Utc::now() + chrono::Duration::days(1)),
            mfa_pending: Set(false),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        let (bystander, _) = passkey_account(&db, "bystander", true).await;

        let set_rules = |on: bool| {
            let db = db.db.clone();
            async move {
                let data = serde_json::json!({
                    "require_mfa_for_all_users": on,
                    "require_mfa_for_admins": on,
                });
                let existing = temps_entities::settings::Entity::find_by_id(1)
                    .one(db.as_ref())
                    .await
                    .unwrap();
                let row = temps_entities::settings::ActiveModel {
                    id: Set(1),
                    data: Set(data),
                    ..Default::default()
                };
                if existing.is_some() {
                    row.update(db.as_ref()).await.unwrap();
                } else {
                    row.insert(db.as_ref()).await.unwrap();
                }
            }
        };

        // With both rules on, an administrator without a second factor could
        // not sign in again.
        set_rules(true).await;
        let refused = service
            .disable_mfa_after_step_up(admin, elevated_session)
            .await;
        assert!(
            matches!(refused, Err(UserServiceError::MfaNeededToSignIn { user_id }) if user_id == admin),
            "{refused:?}"
        );
        assert_eq!(passkey_rows(&db, admin).await, (1, 1));

        // A session that did not just verify the factor proves nothing.
        set_rules(false).await;
        let refused = service
            .disable_mfa_after_step_up(admin, stale_session.id)
            .await;
        assert!(
            matches!(refused, Err(UserServiceError::StepUpRequired { user_id }) if user_id == admin),
            "{refused:?}"
        );
        assert_eq!(passkey_rows(&db, admin).await, (1, 1));

        service
            .disable_mfa_after_step_up(admin, elevated_session)
            .await
            .unwrap();
        assert_eq!(passkey_rows(&db, admin).await, (0, 0));
        assert_eq!(passkey_rows(&db, bystander).await, (1, 1));
        let stored = temps_entities::users::Entity::find_by_id(admin)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert!(!stored.mfa_enabled);
    }

    #[tokio::test]
    async fn re_enrolment_accepts_the_new_secret_right_after_disabling() {
        let Some(db) = mfa_db().await else {
            return;
        };
        let old_secret = crate::mfa_guard::test_support::new_secret();
        let user = temps_entities::users::ActiveModel {
            email: Set("re-enrol@example.com".to_string()),
            name: Set("Re-enrol".to_string()),
            email_verified: Set(true),
            mfa_enabled: Set(true),
            mfa_secret: Set(Some(old_secret.clone())),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        let service = UserService::new(db.db.clone(), crate::mfa_guard::test_support::encryption());

        // Disabling spends the old authenticator's code one step ahead, the
        // furthest the skew window accepts.
        let ahead = crate::mfa_guard::test_support::code_at(
            &old_secret,
            Utc::now() + chrono::Duration::seconds(30),
        );
        service
            .verify_and_disable_mfa(user.id, &ahead)
            .await
            .expect("disable with a valid code");

        let setup = service
            .setup_mfa(user.id, None, None)
            .await
            .expect("start a new enrolment");
        let code = crate::mfa_guard::test_support::code_at(&setup.secret_key, Utc::now());
        service
            .verify_and_enable_mfa(user.id, &code, None)
            .await
            .expect("the new secret's current code must be accepted");
    }

    #[tokio::test]
    async fn legacy_plaintext_mfa_secret_is_encrypted_after_a_successful_verification() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        // A row enrolled before at-rest encryption: the bare base32 seed.
        let secret = crate::mfa_guard::test_support::new_secret();
        let user = temps_entities::users::ActiveModel {
            email: Set("legacy-seed@example.com".to_string()),
            name: Set("Legacy Seed".to_string()),
            email_verified: Set(true),
            mfa_enabled: Set(true),
            mfa_secret: Set(Some(secret.clone())),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        let encryption = crate::mfa_guard::test_support::encryption();
        let service = UserService::new(db.db.clone(), encryption.clone());

        // While the key is not known to be the installation's own, the seed
        // stays as it is: the right key would not open it.
        assert!(service
            .verify_mfa_code(
                user.id,
                &crate::mfa_guard::test_support::code_at(&secret, Utc::now())
            )
            .await
            .expect("it verifies with any key"));
        let stored = temps_entities::users::Entity::find_by_id(user.id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap()
            .mfa_secret;
        assert_eq!(stored.as_deref(), Some(secret.as_str()));
        // Forget that code, so the next one may be of the same time step.
        temps_entities::user_mfa_guards::Entity::delete_many()
            .exec(db.db.as_ref())
            .await
            .unwrap();

        temps_config::data_keys::DataKeys::new(
            db.db.clone(),
            encryption.clone(),
            Arc::new(encryption.local_key_provider()),
        )
        .ensure_derivation_key()
        .await
        .expect("the key goes on record at a start");
        let now = Utc::now();
        assert!(service
            .verify_mfa_code(
                user.id,
                &crate::mfa_guard::test_support::code_at(&secret, now)
            )
            .await
            .expect("legacy plaintext seed must keep verifying"));

        let stored = temps_entities::users::Entity::find_by_id(user.id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap()
            .mfa_secret
            .expect("seed must still be present");
        assert!(stored.starts_with(crate::mfa_guard::MFA_SECRET_ENCRYPTED_PREFIX));
        assert!(!stored.contains(&secret));
        assert_eq!(
            crate::mfa_guard::open_mfa_secret(&encryption, user.id, &stored).unwrap(),
            secret
        );

        // The authenticator keeps working against the re-encrypted row.
        let later = now + chrono::Duration::seconds(30);
        assert!(service
            .verify_mfa_code(
                user.id,
                &crate::mfa_guard::test_support::code_at(&secret, later)
            )
            .await
            .expect("encrypted seed must verify"));
    }

    #[test]
    fn a_deleted_users_original_email_is_read_back_from_the_stored_value() {
        const DELETED_AT: i64 = 1_765_000_000;
        let stored = deleted_user_email(DELETED_AT, "alice@example.test");
        assert_eq!(stored, "deleted_1765000000_alice@example.test");
        assert_eq!(
            original_email_of_deleted_user(&stored, DELETED_AT).as_deref(),
            Some("alice@example.test")
        );

        // Only the layer one delete added is removed.
        assert_eq!(
            original_email_of_deleted_user("deleted_2_deleted_1_bob@example.test", 2).as_deref(),
            Some("deleted_1_bob@example.test")
        );

        // An address that was never rewritten (an administrator set it on the
        // deleted account) is kept as it is, even one starting `deleted_`.
        assert_eq!(
            original_email_of_deleted_user("carol@example.test", DELETED_AT).as_deref(),
            Some("carol@example.test")
        );
        assert_eq!(
            original_email_of_deleted_user("deleted_dan@example.test", DELETED_AT).as_deref(),
            Some("deleted_dan@example.test")
        );
        // Including one shaped exactly like the delete's layer: its digits are
        // not the row's deletion time, so the delete did not write it.
        assert_eq!(
            original_email_of_deleted_user("deleted_123_grace@example.test", DELETED_AT).as_deref(),
            Some("deleted_123_grace@example.test")
        );
        // One an older release stored as given comes back the way every
        // address is written now, with or without the delete's layer: sign-in
        // looks up the lowercase form.
        assert_eq!(
            original_email_of_deleted_user("Erin@Example.test", DELETED_AT).as_deref(),
            Some("erin@example.test")
        );
        assert_eq!(
            original_email_of_deleted_user("deleted_1765000000_Frank@Example.test", DELETED_AT)
                .as_deref(),
            Some("frank@example.test")
        );

        // Not a usable address once the delete's layer is removed, or no
        // usable address at all: nothing to recover.
        for unrecoverable in [
            "deleted_1765000000_",
            "deleted_1765000000_not an email",
            "deleted_1765000000_@example.test",
            "deleted_123_",
            "deleted_12a_x",
            "deleted_",
            "not an email",
            "",
        ] {
            assert_eq!(
                original_email_of_deleted_user(unrecoverable, DELETED_AT),
                None,
                "{unrecoverable:?}"
            );
        }
    }

    /// Deleting an account only marks it, so the networks it signed in from
    /// are deleted with it here and not by the database. Another account that
    /// signed in from the same network keeps its own.
    #[tokio::test]
    async fn deleting_a_user_forgets_the_networks_they_signed_in_from() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = user_service_with_roles(&db).await;
        let mut ids = Vec::new();
        for email in ["leaving@example.test", "staying@example.test"] {
            let created = service
                .create_user(
                    "Administrator".to_string(),
                    email.to_string(),
                    Some("Password123!".to_string()),
                    vec![RoleType::Admin],
                    false,
                    &Clearance::Settled,
                )
                .await
                .unwrap();
            ids.push(created.user.id);
            user_sign_in_networks::Entity::insert(user_sign_in_networks::ActiveModel {
                user_id: Set(created.user.id),
                network_key: Set("as64500:PT".to_string()),
                first_seen_at: Set(Utc::now()),
                last_seen_at: Set(Utc::now()),
            })
            .exec_without_returning(db.db.as_ref())
            .await
            .unwrap();
        }

        service.delete_user(ids[0]).await.unwrap();

        let kept: Vec<i32> = user_sign_in_networks::Entity::find()
            .all(db.db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|network| network.user_id)
            .collect();
        assert_eq!(kept, [ids[1]]);
        // Restored, the account has no known network until it signs in again.
        service
            .restore_user(ids[0], &Clearance::Settled)
            .await
            .unwrap();
        assert_eq!(
            user_sign_in_networks::Entity::find()
                .all(db.db.as_ref())
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn restoring_a_deleted_user_puts_back_their_original_email() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = UserService::new(db.db.clone(), crate::mfa_guard::test_support::encryption());
        service.initialize_roles().await.unwrap();
        let created = service
            .create_user(
                "Restored".to_string(),
                "restored@example.test".to_string(),
                Some("Password123!".to_string()),
                vec![RoleType::User],
                false,
                &Clearance::Settled,
            )
            .await
            .unwrap();
        let user_id = created.user.id;

        let deleted = service.delete_user(user_id).await.unwrap();
        assert_ne!(deleted.email, "restored@example.test");

        let restored = service
            .restore_user(user_id, &Clearance::Settled)
            .await
            .unwrap();
        assert_eq!(restored.user.email, "restored@example.test");
        assert!(restored.user.deleted_at.is_none());
        assert_eq!(restored.roles.len(), 1, "roles survive the round trip");

        let stored = temps_entities::users::Entity::find_by_id(user_id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.email, "restored@example.test");
        assert!(stored.deleted_at.is_none());

        // The address is the account's again: a new account cannot take it.
        let duplicate = service
            .create_user(
                "Other".to_string(),
                "restored@example.test".to_string(),
                Some("Password123!".to_string()),
                vec![RoleType::User],
                false,
                &Clearance::Settled,
            )
            .await;
        assert!(
            matches!(&duplicate, Err(UserServiceError::EmailTaken { email }) if email == "restored@example.test"),
            "{duplicate:?}"
        );
    }

    #[tokio::test]
    async fn restore_is_refused_when_another_account_took_the_email() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = UserService::new(db.db.clone(), crate::mfa_guard::test_support::encryption());
        service.initialize_roles().await.unwrap();
        let original = service
            .create_user(
                "Original".to_string(),
                "shared@example.test".to_string(),
                Some("Password123!".to_string()),
                vec![RoleType::User],
                false,
                &Clearance::Settled,
            )
            .await
            .unwrap();
        let deleted = service.delete_user(original.user.id).await.unwrap();

        // The delete freed the address, and a new account claimed it.
        let newcomer = service
            .create_user(
                "Newcomer".to_string(),
                "shared@example.test".to_string(),
                Some("Password123!".to_string()),
                vec![RoleType::User],
                false,
                &Clearance::Settled,
            )
            .await
            .unwrap();

        let newcomer_before = temps_entities::users::Entity::find_by_id(newcomer.user.id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();

        let result = service
            .restore_user(original.user.id, &Clearance::Settled)
            .await;
        assert!(
            matches!(
                &result,
                Err(UserServiceError::RestoreEmailTaken { user_id, email })
                    if *user_id == original.user.id && email == "shared@example.test"
            ),
            "{result:?}"
        );
        let message = result
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        assert!(message.contains(&original.user.id.to_string()), "{message}");
        assert!(message.contains("shared@example.test"), "{message}");

        // Neither account changed.
        let still_deleted = temps_entities::users::Entity::find_by_id(original.user.id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(still_deleted, deleted);
        let newcomer_after = temps_entities::users::Entity::find_by_id(newcomer.user.id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(newcomer_after, newcomer_before);
        assert_eq!(newcomer_after.email, "shared@example.test");
    }

    #[tokio::test]
    async fn restore_is_refused_when_the_original_email_cannot_be_recovered() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = UserService::new(db.db.clone(), crate::mfa_guard::test_support::encryption());
        let deleted = temps_entities::users::ActiveModel {
            email: Set("deleted_123_".to_string()),
            name: Set("Unrecoverable".to_string()),
            email_verified: Set(true),
            mfa_enabled: Set(false),
            deleted_at: Set(Some(Utc::now())),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let result = service.restore_user(deleted.id, &Clearance::Settled).await;
        assert!(
            matches!(
                &result,
                Err(UserServiceError::RestoreEmailUnrecoverable { user_id, stored_email })
                    if *user_id == deleted.id && stored_email == "deleted_123_"
            ),
            "{result:?}"
        );
        let unchanged = temps_entities::users::Entity::find_by_id(deleted.id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged, deleted);
    }

    #[tokio::test]
    async fn restore_keeps_a_legacy_plain_address_shaped_like_the_deletion_marker() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = UserService::new(db.db.clone(), crate::mfa_guard::test_support::encryption());
        // An older release let an administrator set a plain address on a
        // deleted account; this one happens to look like the delete's layer,
        // but its digits are not the row's deletion time.
        let legacy = "deleted_123_legacy@example.test";
        let deleted = temps_entities::users::ActiveModel {
            email: Set(legacy.to_string()),
            name: Set("Legacy".to_string()),
            email_verified: Set(true),
            mfa_enabled: Set(false),
            deleted_at: Set(Some(Utc::now())),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let restored = service
            .restore_user(deleted.id, &Clearance::Settled)
            .await
            .unwrap();

        assert!(restored.user.deleted_at.is_none());
        assert_eq!(restored.user.email, legacy, "not stripped to legacy@...");
    }

    #[tokio::test]
    async fn restore_is_refused_when_another_account_holds_the_email_in_another_case() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = UserService::new(db.db.clone(), crate::mfa_guard::test_support::encryption());
        // An older release stored addresses as given, so a live account may
        // hold the restored user's address in another case, which the
        // case-sensitive unique index would let both rows keep.
        let holder = temps_entities::users::ActiveModel {
            email: Set("Shared@Example.test".to_string()),
            name: Set("Holder".to_string()),
            email_verified: Set(true),
            mfa_enabled: Set(false),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        let deleted_at = Utc::now();
        let deleted = temps_entities::users::ActiveModel {
            email: Set(deleted_user_email(
                deleted_at.timestamp(),
                "shared@example.test",
            )),
            name: Set("Deleted".to_string()),
            email_verified: Set(true),
            mfa_enabled: Set(false),
            deleted_at: Set(Some(deleted_at)),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let result = service.restore_user(deleted.id, &Clearance::Settled).await;
        assert!(
            matches!(
                &result,
                Err(UserServiceError::RestoreEmailTaken { user_id, email })
                    if *user_id == deleted.id && email == "shared@example.test"
            ),
            "{result:?}"
        );
        for untouched in [&holder, &deleted] {
            let stored = temps_entities::users::Entity::find_by_id(untouched.id)
                .one(db.db.as_ref())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&stored, untouched);
        }
    }

    #[tokio::test]
    async fn restore_gives_back_the_email_an_administrator_set_on_the_deleted_account() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = UserService::new(db.db.clone(), crate::mfa_guard::test_support::encryption());
        service.initialize_roles().await.unwrap();
        let mut restored_emails = Vec::new();
        // The second address has the delete's own shape: restore must give it
        // back as the administrator typed it, not strip it to `alice@...`.
        for (name, replacement) in [
            ("Renamed", "renamed@example.test"),
            ("Marker", "deleted_123_alice@example.test"),
        ] {
            let created = service
                .create_user(
                    name.to_string(),
                    format!("{}-before@example.test", name.to_lowercase()),
                    Some("Password123!".to_string()),
                    vec![RoleType::User],
                    false,
                    &Clearance::Settled,
                )
                .await
                .unwrap();
            let user_id = created.user.id;
            service.delete_user(user_id).await.unwrap();

            let edited = service
                .update_user(
                    user_id,
                    Some(replacement.to_string()),
                    None,
                    &Clearance::Settled,
                )
                .await
                .unwrap();
            assert!(edited.user.deleted_at.is_some());
            assert_ne!(
                edited.user.email, replacement,
                "a deleted account does not hold the plain address"
            );

            let restored = service
                .restore_user(user_id, &Clearance::Settled)
                .await
                .unwrap();
            assert!(restored.user.deleted_at.is_none());
            restored_emails.push(restored.user.email);
        }
        assert_eq!(
            restored_emails,
            ["renamed@example.test", "deleted_123_alice@example.test"]
        );
    }

    #[tokio::test]
    async fn editing_a_deleted_account_reports_a_collision_of_its_stored_form_accurately() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = user_service_with_roles(&db).await;
        let deleted_id = create_account(&service, "Gone", "gone@example.test").await;
        service.delete_user(deleted_id).await.unwrap();
        let deleted_at = stored_user(&db, deleted_id)
            .await
            .deleted_at
            .expect("the account is deleted");
        let encoded = deleted_user_email(deleted_at.timestamp(), "alice@example.test");
        // An active account may hold an address of the delete's own shape.
        let holder_id = create_account(&service, "Holder", &encoded).await;
        let before = stored_user(&db, deleted_id).await;

        let error = service
            .update_user(
                deleted_id,
                Some("alice@example.test".to_string()),
                None,
                &Clearance::Settled,
            )
            .await
            .expect_err("the stored form collides with the active account");

        assert!(
            matches!(
                &error,
                UserServiceError::DeletedEmailEncodingTaken { user_id, email, stored_email }
                    if *user_id == deleted_id
                        && email == "alice@example.test"
                        && *stored_email == encoded
            ),
            "{error:?}"
        );
        assert_eq!(
            stored_user(&db, deleted_id).await,
            before,
            "nothing written"
        );
        assert_eq!(stored_user(&db, holder_id).await.email, encoded);

        // The deleted account still comes back with its own address, and the
        // requested one was free all along.
        let restored = service
            .restore_user(deleted_id, &Clearance::Settled)
            .await
            .unwrap();
        assert_eq!(restored.user.email, "gone@example.test");
        let edited = service
            .update_user(
                deleted_id,
                Some("alice@example.test".to_string()),
                None,
                &Clearance::Settled,
            )
            .await
            .unwrap();
        assert_eq!(edited.user.email, "alice@example.test");
    }

    #[tokio::test]
    async fn delete_encodes_the_email_a_concurrent_edit_committed() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = std::sync::Arc::new(UserService::new(
            db.db.clone(),
            crate::mfa_guard::test_support::encryption(),
        ));
        service.initialize_roles().await.unwrap();
        let created = service
            .create_user(
                "Racer".to_string(),
                "old@example.test".to_string(),
                Some("Password123!".to_string()),
                vec![RoleType::User],
                false,
                &Clearance::Settled,
            )
            .await
            .unwrap();
        let user_id = created.user.id;

        // An edit holds the row lock, as `update_user` does, while the delete
        // starts; the edit commits only after the delete is waiting.
        let edit = db.db.begin().await.unwrap();
        let locked = temps_entities::users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&edit)
            .await
            .unwrap()
            .unwrap();
        let delete = tokio::spawn({
            let service = service.clone();
            async move { service.delete_user(user_id).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let mut changed: temps_entities::users::ActiveModel = locked.into();
        changed.email = Set("new@example.test".to_string());
        changed.update(&edit).await.unwrap();
        edit.commit().await.unwrap();

        let deleted = delete.await.unwrap().unwrap();
        let deleted_at = deleted.deleted_at.expect("the account is deleted");
        assert_eq!(
            original_email_of_deleted_user(&deleted.email, deleted_at.timestamp()).as_deref(),
            Some("new@example.test"),
            "stored {:?}",
            deleted.email
        );
        let restored = service
            .restore_user(user_id, &Clearance::Settled)
            .await
            .unwrap();
        assert_eq!(restored.user.email, "new@example.test");
    }

    /// A database for the email-update and restore tests, or `None` when no
    /// container runtime or external PostgreSQL is available.
    async fn email_update_db() -> Option<temps_test_utils::TestDatabase> {
        match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Database not available, skipping test: {error}");
                None
            }
            Err(error) => panic!("test database setup failed: {error}"),
        }
    }

    async fn user_service_with_roles(db: &temps_test_utils::TestDatabase) -> UserService {
        let service = UserService::new(db.db.clone(), crate::mfa_guard::test_support::encryption());
        service.initialize_roles().await.unwrap();
        service
    }

    async fn create_account(service: &UserService, name: &str, email: &str) -> i32 {
        service
            .create_user(
                name.to_string(),
                email.to_string(),
                Some("Password123!".to_string()),
                vec![RoleType::User],
                false,
                &Clearance::Settled,
            )
            .await
            .unwrap_or_else(|error| panic!("creating {email} failed: {error:?}"))
            .user
            .id
    }

    async fn stored_user(
        db: &temps_test_utils::TestDatabase,
        user_id: i32,
    ) -> temps_entities::users::Model {
        temps_entities::users::Entity::find_by_id(user_id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .expect("user still exists")
    }

    /// Reproduces #2448: `PATCH /api/users/{id}` (and `/users/me`, which
    /// shares this method) answered a taken address with the raw unique-index
    /// violation as a 500 "Database error".
    #[tokio::test]
    async fn updating_a_user_email_to_one_another_account_holds_is_reported_as_taken() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = user_service_with_roles(&db).await;
        let holder = create_account(&service, "Holder", "holder@example.test").await;
        let mover = create_account(&service, "Mover", "mover@example.test").await;

        let holder_before = stored_user(&db, holder).await;
        let mover_before = stored_user(&db, mover).await;

        let result = service
            .update_user(
                mover,
                Some("holder@example.test".to_string()),
                None,
                &Clearance::Settled,
            )
            .await;

        assert!(
            matches!(
                &result,
                Err(UserServiceError::EmailTaken { email }) if email == "holder@example.test"
            ),
            "a taken address must be reported as taken, not as a database error: {result:?}"
        );

        // Neither account changed: the holder keeps its address, and the
        // refused update left the mover exactly as it was.
        assert_eq!(stored_user(&db, holder).await, holder_before);
        assert_eq!(stored_user(&db, mover).await, mover_before);
    }

    /// Reproduces #2448 step 3: an address differing only in case used to be
    /// accepted, leaving two accounts competing for one login (sign-in looks
    /// the address up lowercased).
    #[tokio::test]
    async fn updating_a_user_email_to_a_case_variant_of_another_account_is_refused() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = user_service_with_roles(&db).await;
        let holder = create_account(&service, "Holder", "holder@example.test").await;
        let mover = create_account(&service, "Mover", "mover@example.test").await;

        let holder_before = stored_user(&db, holder).await;
        let mover_before = stored_user(&db, mover).await;

        for variant in ["HOLDER@example.test", "Holder@Example.Test"] {
            let result = service
                .update_user(mover, Some(variant.to_string()), None, &Clearance::Settled)
                .await;
            assert!(
                matches!(&result, Err(UserServiceError::EmailTaken { .. })),
                "{variant} differs from an existing address only in case: {result:?}"
            );
        }

        assert_eq!(stored_user(&db, holder).await, holder_before);
        assert_eq!(stored_user(&db, mover).await, mover_before);
    }

    /// Reproduces #2448: the update path performed no email validation at
    /// all, so a non-address string was stored happily.
    #[tokio::test]
    async fn updating_a_user_email_to_an_invalid_address_is_a_validation_error() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = user_service_with_roles(&db).await;
        let user_id = create_account(&service, "Mover", "mover@example.test").await;
        let before = stored_user(&db, user_id).await;

        for invalid in [
            "not an email",
            "no-at-sign.example.test",
            "missing@tld",
            "@example.test",
            "trailing@example.test.",
            "",
            "   ",
        ] {
            let result = service
                .update_user(
                    user_id,
                    Some(invalid.to_string()),
                    None,
                    &Clearance::Settled,
                )
                .await;
            assert!(
                matches!(&result, Err(UserServiceError::Validation(_))),
                "{invalid:?} is not a valid address: {result:?}"
            );
        }

        assert_eq!(
            stored_user(&db, user_id).await,
            before,
            "a rejected address must not be written"
        );
    }

    /// The happy path still works, and stores the address the way
    /// `create_user` would: trimmed and lowercased, so sign-in finds it.
    #[tokio::test]
    async fn updating_a_user_email_normalizes_it_the_way_create_does() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = user_service_with_roles(&db).await;
        let user_id = create_account(&service, "Mover", "mover@example.test").await;

        let updated = service
            .update_user(
                user_id,
                Some("  New.Address@Example.Test  ".to_string()),
                None,
                &Clearance::Settled,
            )
            .await
            .expect("a valid address is accepted");

        assert_eq!(updated.user.email, "new.address@example.test");
        assert_eq!(
            stored_user(&db, user_id).await.email,
            "new.address@example.test"
        );
        assert_eq!(updated.roles.len(), 1, "roles survive the update");

        // Re-stating the account's own address in another case is not a
        // conflict with itself.
        let same = service
            .update_user(
                user_id,
                Some("NEW.ADDRESS@EXAMPLE.TEST".to_string()),
                None,
                &Clearance::Settled,
            )
            .await
            .expect("an account may restate its own address");
        assert_eq!(same.user.email, "new.address@example.test");
    }

    /// A row an older release left behind, written straight to the table:
    /// `create_user` and `update_user` normalize, so this is the only way to
    /// reproduce one.
    async fn insert_legacy_account(
        db: &temps_test_utils::TestDatabase,
        name: &str,
        email: &str,
    ) -> i32 {
        temps_entities::users::ActiveModel {
            name: Set(name.to_string()),
            email: Set(email.to_string()),
            deleted_at: Set(None),
            mfa_enabled: Set(false),
            email_verified: Set(false),
            must_change_password: Set(false),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap_or_else(|error| panic!("inserting legacy {email} failed: {error:?}"))
        .id
    }

    /// Accounts that already differ only in case predate this validation:
    /// `idx_users_email_unique` indexes `email`, not `lower(email)`, so the
    /// old update path could store both. They are **left exactly as they
    /// are**: nothing merges, renames or deletes one of them, and no migration
    /// is added that would fail on them. An operator finds them with
    /// `SELECT lower(email) FROM users GROUP BY 1 HAVING count(*) > 1`.
    ///
    /// What the new code does with them: edits that keep the email (the
    /// console resends it with every save) still work and keep the stored
    /// value byte for byte, a case-only change onto the other row's address
    /// is refused, and no third account can join them on that address.
    #[tokio::test]
    async fn accounts_that_already_differ_only_by_case_are_left_untouched() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = user_service_with_roles(&db).await;

        let lower = create_account(&service, "Lower", "shared@example.test").await;
        let upper = insert_legacy_account(&db, "Upper", "SHARED@example.test").await;
        let lower_before = stored_user(&db, lower).await;

        // A name-only edit, with and without the unchanged email resent.
        service
            .update_user(
                upper,
                None,
                Some("Upper Renamed".to_string()),
                &Clearance::Settled,
            )
            .await
            .expect("an edit that does not touch the email still works");
        service
            .update_user(
                upper,
                Some("SHARED@example.test".to_string()),
                Some("Upper Renamed Again".to_string()),
                &Clearance::Settled,
            )
            .await
            .expect("resending the stored email unchanged is not an email change");
        let upper_after = stored_user(&db, upper).await;
        assert_eq!(
            upper_after.email, "SHARED@example.test",
            "the stored address is left exactly as it was"
        );
        assert_eq!(upper_after.name, "Upper Renamed Again");

        // Moving the mixed-case row onto its twin's exact address is a
        // collision, not a normalization: refused, nothing written.
        let result = service
            .update_user(
                upper,
                Some("shared@example.test".to_string()),
                None,
                &Clearance::Settled,
            )
            .await;
        assert!(
            matches!(&result, Err(UserServiceError::EmailTaken { email }) if email == "shared@example.test"),
            "{result:?}"
        );
        assert_eq!(stored_user(&db, upper).await, upper_after);

        // The other row is untouched by all of it.
        assert_eq!(stored_user(&db, lower).await, lower_before);

        // And a third account cannot join them, by update or by create.
        let third = create_account(&service, "Third", "third@example.test").await;
        let result = service
            .update_user(
                third,
                Some("Shared@Example.Test".to_string()),
                None,
                &Clearance::Settled,
            )
            .await;
        assert!(
            matches!(&result, Err(UserServiceError::EmailTaken { .. })),
            "a third case variant must be refused: {result:?}"
        );
        assert_eq!(stored_user(&db, third).await.email, "third@example.test");
    }

    /// A lone account the old update path stored with capitals (sign-in
    /// matches the lowercased address exactly, so it cannot sign in with a
    /// password) can now be corrected by setting the same address in lower
    /// case: no other account holds it, so it is not a conflict.
    #[tokio::test]
    async fn a_lone_mixed_case_address_can_be_corrected_to_lower_case() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = user_service_with_roles(&db).await;
        let solo = insert_legacy_account(&db, "Solo", "Solo@Example.test").await;

        let updated = service
            .update_user_details(
                solo,
                Some("solo@example.test".to_string()),
                None,
                &Clearance::Settled,
            )
            .await
            .expect("an address only this account holds is free for it to take");
        assert_eq!(updated.user.user.email, "solo@example.test");
        assert_eq!(stored_user(&db, solo).await.email, "solo@example.test");
        // The same mailbox: nobody is told that their address was replaced.
        assert_eq!(updated.previous_email, None);

        let replaced = service
            .update_user_details(
                solo,
                Some("other@example.test".to_string()),
                None,
                &Clearance::Settled,
            )
            .await
            .unwrap();
        assert_eq!(
            replaced.previous_email.as_deref(),
            Some("solo@example.test")
        );
    }

    /// Reproduces the create side of #2448's case problem: `create_user`
    /// lowercases, and the case-sensitive unique index let a new account sit
    /// beside an older one stored as `Someone@…`.
    #[tokio::test]
    async fn creating_a_user_whose_email_an_older_account_holds_in_another_case_is_refused() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = user_service_with_roles(&db).await;
        let legacy = insert_legacy_account(&db, "Legacy", "Legacy@Example.test").await;
        let legacy_before = stored_user(&db, legacy).await;

        let result = service
            .create_user(
                "Newcomer".to_string(),
                "legacy@example.test".to_string(),
                Some("Password123!".to_string()),
                vec![RoleType::User],
                false,
                &Clearance::Settled,
            )
            .await;
        assert!(
            matches!(&result, Err(UserServiceError::EmailTaken { email }) if email == "legacy@example.test"),
            "{result:?}"
        );
        assert_eq!(stored_user(&db, legacy).await, legacy_before);
        let created = temps_entities::users::Entity::find()
            .filter(temps_entities::users::Column::Email.eq("legacy@example.test"))
            .all(db.db.as_ref())
            .await
            .unwrap();
        assert!(
            created.is_empty(),
            "no second account was created: {created:?}"
        );
    }

    /// The neighbour: an account that shares nothing with the address being
    /// set is untouched by the check, and an update that legitimately moves
    /// onto a *freed* address still succeeds.
    #[tokio::test]
    async fn an_unrelated_account_is_untouched_by_an_email_update() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = user_service_with_roles(&db).await;
        let bystander = create_account(&service, "Bystander", "bystander@example.test").await;
        let mover = create_account(&service, "Mover", "mover@example.test").await;
        let bystander_before = stored_user(&db, bystander).await;

        service
            .update_user(
                mover,
                Some("moved@example.test".to_string()),
                None,
                &Clearance::Settled,
            )
            .await
            .expect("an unused address is free to take");

        assert_eq!(
            stored_user(&db, bystander).await,
            bystander_before,
            "an unrelated account must not be touched"
        );
        assert_eq!(stored_user(&db, mover).await.email, "moved@example.test");

        // The address the mover left is free for the bystander to take.
        service
            .update_user(
                bystander,
                Some("mover@example.test".to_string()),
                None,
                &Clearance::Settled,
            )
            .await
            .expect("a released address can be claimed");
        assert_eq!(
            stored_user(&db, bystander).await.email,
            "mover@example.test"
        );
    }

    /// A missing user is still a not-found, and the email is validated before
    /// the lookup only in the sense that both answers stay distinguishable.
    #[tokio::test]
    async fn updating_a_missing_user_is_not_found() {
        let Some(db) = email_update_db().await else {
            return;
        };
        let service = user_service_with_roles(&db).await;

        let result = service
            .update_user(
                987_654,
                Some("ghost@example.test".to_string()),
                None,
                &Clearance::Settled,
            )
            .await;
        assert!(
            matches!(&result, Err(UserServiceError::NotFound(message)) if message.contains("987654")),
            "{result:?}"
        );
    }
}
