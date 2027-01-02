// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Optional per-sandbox preview password.
//!
//! Sandboxes default to `temps_login` preview access: a visitor must be a
//! signed-in Temps user who may read the sandbox. Setting a password via
//! `PUT /v1/sandboxes/{id}/preview-password` switches the sandbox to
//! `password` access instead, so a reviewer without a Temps account can be
//! let in; the proxy's `check_preview_auth` path then requires a cookie
//! minted against the stored argon2 hash before forwarding traffic.
//!
//! Unlike workspace sessions, sandbox passwords are **user-supplied**, not
//! generated. The user picks the password; we never see it again after
//! hashing. Min-length is enforced at the HTTP boundary.
//!
//! Persistence lives in `SandboxService`. This module is pure crypto.

use argon2::{Argon2, PasswordHash, PasswordVerifier};
use temps_auth::password_hashing::PasswordHashingError;

use crate::error::SandboxError;

/// Minimum plaintext length we'll accept. Short enough to not annoy users
/// who just want a shared team password, long enough that online brute force
/// against the Pingora rate limiter isn't practical. Offline attackers face
/// argon2id.
pub const MIN_PASSWORD_LEN: usize = 8;

/// Maximum plaintext length. argon2 itself has no meaningful upper bound,
/// but capping here prevents a malicious client from forcing the server to
/// hash gigabyte-long "passwords".
pub const MAX_PASSWORD_LEN: usize = 256;

/// Outcome of hashing a user-supplied password.
pub struct HashedPassword {
    /// Argon2 PHC string. Persist in `preview_password_hash`.
    pub hash: String,
    /// Last 4 characters of the plaintext. Safe to display in the UI.
    pub hint: String,
}

/// Validate a user-supplied plaintext against the length rules. Returns a
/// descriptive error string on rejection so the handler can surface it
/// directly in a Problem Details `detail`.
pub fn validate(plaintext: &str) -> Result<(), String> {
    let len = plaintext.chars().count();
    if len < MIN_PASSWORD_LEN {
        return Err(format!(
            "password must be at least {} characters",
            MIN_PASSWORD_LEN
        ));
    }
    if len > MAX_PASSWORD_LEN {
        return Err(format!(
            "password must be at most {} characters",
            MAX_PASSWORD_LEN
        ));
    }
    Ok(())
}

/// Hash a validated plaintext. Caller is responsible for calling
/// [`validate`] first — this function trusts its input.
///
/// The hash runs in the process-wide hashing slots, off the async workers
/// (`temps_auth::password_hashing`), so it can be refused as busy.
pub async fn hash_password(plaintext: &str) -> Result<HashedPassword, PasswordHashingError> {
    let hash = temps_auth::password_hashing::hash_password(plaintext).await?;
    Ok(HashedPassword {
        hash,
        hint: last_four(plaintext),
    })
}

/// Why hashing the preview password of `sandbox_id` did not produce a hash:
/// refused for lack of a hashing slot (retryable), or failed.
pub fn hash_error(sandbox_id: &str, error: PasswordHashingError) -> SandboxError {
    match error {
        PasswordHashingError::Busy { waited_ms, .. } => SandboxError::PasswordHashingBusy {
            sandbox_id: sandbox_id.to_string(),
            waited_ms,
        },
        failed => SandboxError::PasswordHashFailed {
            sandbox_id: sandbox_id.to_string(),
            reason: failed.to_string(),
        },
    }
}

/// Verify a plaintext attempt against a stored argon2 PHC hash.
/// Returns `Ok(true)` on match, `Ok(false)` on mismatch, `Err` only if
/// the stored hash string is malformed.
pub fn verify_password(attempt: &str, stored_hash: &str) -> Result<bool, String> {
    let parsed =
        PasswordHash::new(stored_hash).map_err(|e| format!("stored hash is invalid: {}", e))?;
    Ok(Argon2::default()
        .verify_password(attempt.as_bytes(), &parsed)
        .is_ok())
}

fn last_four(s: &str) -> String {
    let count = s.chars().count();
    s.chars().skip(count.saturating_sub(4)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_too_short() {
        assert!(validate("short").is_err());
        assert!(validate("1234567").is_err());
    }

    #[test]
    fn validate_accepts_min_length() {
        assert!(validate("12345678").is_ok());
    }

    #[test]
    fn validate_rejects_too_long() {
        let too_long: String = "a".repeat(MAX_PASSWORD_LEN + 1);
        assert!(validate(&too_long).is_err());
    }

    #[tokio::test]
    async fn hash_round_trip() {
        let hp = hash_password("correct-horse-battery-staple")
            .await
            .expect("hash");
        assert!(hp.hash.starts_with("$argon2"));
        assert_eq!(hp.hint.chars().count(), 4);
        assert!(verify_password("correct-horse-battery-staple", &hp.hash).unwrap());
        assert!(!verify_password("wrong-password", &hp.hash).unwrap());
    }

    #[tokio::test]
    async fn hash_is_salted() {
        // Same plaintext → different hashes (different salts).
        let a = hash_password("same-input-12345").await.unwrap();
        let b = hash_password("same-input-12345").await.unwrap();
        assert_ne!(a.hash, b.hash);
    }

    #[tokio::test]
    async fn hint_is_last_four() {
        let hp = hash_password("abcdefghij").await.unwrap();
        assert_eq!(hp.hint, "ghij");
    }

    #[test]
    fn malformed_stored_hash_errors() {
        assert!(verify_password("anything", "not-a-phc-string").is_err());
    }

    #[test]
    fn a_refusal_for_lack_of_a_slot_stays_retryable_and_a_failure_does_not() {
        let busy = hash_error(
            "sbx_busy",
            PasswordHashingError::Busy {
                slots: 2,
                waited_ms: 10_000,
            },
        );
        assert!(
            matches!(
                &busy,
                SandboxError::PasswordHashingBusy { sandbox_id, waited_ms: 10_000 }
                    if sandbox_id == "sbx_busy"
            ),
            "{busy:?}"
        );
        let failed = hash_error(
            "sbx_failed",
            PasswordHashingError::Hash {
                reason: "no entropy".to_string(),
            },
        );
        assert!(
            matches!(
                &failed,
                SandboxError::PasswordHashFailed { sandbox_id, reason }
                    if sandbox_id == "sbx_failed" && reason.contains("no entropy")
            ),
            "{failed:?}"
        );
    }
}
