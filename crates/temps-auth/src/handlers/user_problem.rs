// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How a [`UserServiceError`] answers an HTTP request: the status, title
//! and detail of its Problem Details response.

use axum::http::StatusCode;
use temps_core::problemdetails::{new as problem_new, Problem};
use tracing::error;

use crate::user_service::UserServiceError;

/// Response for a second-factor attempt refused because the account is in a
/// lockout window. Deliberately says nothing about whether the code was
/// right: it was not evaluated.
pub(super) fn mfa_locked_problem(retry_after_seconds: i64) -> Problem {
    temps_core::error_builder::ErrorBuilder::new(StatusCode::TOO_MANY_REQUESTS)
        .type_("https://temps.sh/probs/mfa-locked")
        .title("Too Many Verification Attempts")
        .detail(format!(
            "Too many incorrect verification codes. Try again in {} seconds.",
            retry_after_seconds
        ))
        .value("error_code", "MFA_LOCKED")
        .value("retry_after_seconds", retry_after_seconds)
        .build()
}

/// Response for a sign-in challenge that can no longer be completed: it is
/// missing, expired, or was discarded after too many wrong codes. Unlike
/// [`invalid_mfa_problem`] it is not retryable with another code, so the
/// `MFA_CHALLENGE_ENDED` code tells the client to restart sign-in.
pub(crate) fn mfa_challenge_ended_problem(title: &str, detail: &str) -> Problem {
    temps_core::error_builder::ErrorBuilder::new(StatusCode::UNAUTHORIZED)
        .type_("https://temps.sh/probs/mfa-challenge-ended")
        .title(title)
        .detail(detail)
        .value("error_code", "MFA_CHALLENGE_ENDED")
        .build()
}

pub(super) fn invalid_mfa_problem() -> Problem {
    problem_new(StatusCode::UNAUTHORIZED)
        .with_title("MFA Verification Failed")
        .with_detail("The verification code is incorrect or has expired. Please try again with a new code from your authenticator app.")
}

impl From<UserServiceError> for Problem {
    fn from(err: UserServiceError) -> Self {
        match err {
            UserServiceError::DatabaseConnection(msg) => {
                error!("Database connection error: {}", msg);
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database connection error")
                    .with_detail(msg)
            }
            UserServiceError::Database { reason } => {
                error!("Database error: {}", reason);
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database error")
                    .with_detail(reason)
            }
            UserServiceError::NotFound(msg) => problem_new(StatusCode::NOT_FOUND)
                .with_title("User not found")
                .with_detail(msg),
            UserServiceError::RoleNotFound(msg) => problem_new(StatusCode::NOT_FOUND)
                .with_title("Role not found")
                .with_detail(msg),
            UserServiceError::Mfa(msg) => problem_new(StatusCode::BAD_REQUEST)
                .with_title("MFA error")
                .with_detail(msg),
            UserServiceError::MfaSecretUnreadable { .. } => super::second_factor_unreadable(),
            UserServiceError::InvalidMfaCode => problem_new(StatusCode::BAD_REQUEST)
                .with_title("Invalid MFA code")
                .with_detail("The provided MFA code is invalid"),
            UserServiceError::MfaNotSetup(user_id) => problem_new(StatusCode::BAD_REQUEST)
                .with_title("MFA not setup")
                .with_detail(format!("MFA is not setup for user {}", user_id)),
            UserServiceError::MfaAlreadyEnabled(user_id) => problem_new(StatusCode::CONFLICT)
                .with_title("MFA already enabled")
                .with_detail(format!(
                    "MFA is already enabled for user {}. Disable it with current MFA verification before setting it up again.",
                    user_id
                )),
            UserServiceError::AlreadyDeleted(user_id) => problem_new(StatusCode::BAD_REQUEST)
                .with_title("User already deleted")
                .with_detail(format!("User {} is already deleted", user_id)),
            UserServiceError::NotDeleted(user_id) => problem_new(StatusCode::BAD_REQUEST)
                .with_title("User not deleted")
                .with_detail(format!("User {} is not deleted", user_id)),
            e @ UserServiceError::RestoreEmailTaken { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("Email already in use")
                .with_detail(format!(
                    "{e}. Give the user a different email, then restore them again."
                )),
            e @ UserServiceError::RestoreEmailUnrecoverable { .. } => {
                problem_new(StatusCode::CONFLICT)
                    .with_title("Original email unrecoverable")
                    .with_detail(format!(
                        "{e}. Give the user a valid email, then restore them again."
                    ))
            }
            UserServiceError::RoleAlreadyAssigned(role, user_id) => {
                problem_new(StatusCode::BAD_REQUEST)
                    .with_title("Role already assigned")
                    .with_detail(format!(
                        "Role {} is already assigned to user {}",
                        role, user_id
                    ))
            }
            UserServiceError::RoleNotAssigned(role, user_id) => {
                problem_new(StatusCode::BAD_REQUEST)
                    .with_title("Role not assigned")
                    .with_detail(format!("Role {} is not assigned to user {}", role, user_id))
            }
            UserServiceError::Validation(msg) => problem_new(StatusCode::BAD_REQUEST)
                .with_title("Validation error")
                .with_detail(msg),
            UserServiceError::Clearance(refused) => refused.into(),
            UserServiceError::EmailTaken { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("Email already in use")
                .with_detail(err.to_string()),
            e @ UserServiceError::DeletedEmailEncodingTaken { .. } => {
                problem_new(StatusCode::CONFLICT)
                    .with_title("Stored email already in use")
                    .with_detail(format!(
                        "{e}. Restore the user and then change their email, or choose a different email."
                    ))
            }
            UserServiceError::Encryption(msg) => {
                error!("Encryption error: {}", msg);
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Error")
                    .with_detail("An unexpected error occurred. Please try again.")
            }
            UserServiceError::Io(e) => {
                error!("IO error: {}", e);
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Error")
                    .with_detail("An unexpected error occurred. Please try again.")
            }
            UserServiceError::Serialization(e) => {
                error!("Serialization error: {}", e);
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Error")
                    .with_detail("An unexpected error occurred. Please try again.")
            }
            UserServiceError::PasswordHashingBusy { .. } => crate::password_hashing::busy_problem(),
            UserServiceError::Internal(msg) => {
                error!("Internal error: {}", msg);
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Error")
                    .with_detail("An unexpected error occurred. Please try again.")
            }
            UserServiceError::CurrentPasswordRequired { .. } => {
                problem_new(StatusCode::BAD_REQUEST)
                    .with_title("Current Password Required")
                    .with_detail("Provide your current password to enroll MFA.")
            }
            UserServiceError::InvalidCurrentPassword { .. } => {
                problem_new(StatusCode::UNAUTHORIZED)
                    .with_title("Invalid Current Password")
                    .with_detail("The current password you entered is incorrect.")
            }
            UserServiceError::MfaLocked {
                retry_after_seconds,
                ..
            } => mfa_locked_problem(retry_after_seconds),
            e @ UserServiceError::IngressGrantRevocation { .. } => {
                let message = e.to_string();
                error!("{}", message);
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Access Revocation Failed")
                    .with_detail(message)
            }
            UserServiceError::PasswordResetOnDeletedUser { user_id } => {
                problem_new(StatusCode::CONFLICT)
                    .with_title("User Deleted")
                    .with_detail(format!(
                        "User {} is deleted. Restore the user before resetting their password.",
                        user_id
                    ))
            }
            UserServiceError::MfaResetOnDeletedUser { user_id } => {
                problem_new(StatusCode::CONFLICT)
                    .with_title("User Deleted")
                    .with_detail(format!(
                        "User {} is deleted. Restore the user before resetting their MFA.",
                        user_id
                    ))
            }
            UserServiceError::MfaNotEnrolled { user_id } => problem_new(StatusCode::CONFLICT)
                .with_title("MFA Not Enrolled")
                .with_detail(format!(
                    "User {} has no multi-factor authentication enrolled, so there is nothing to reset.",
                    user_id
                )),
            UserServiceError::SessionNotFound { .. } => problem_new(StatusCode::NOT_FOUND)
                .with_title("Session Not Found")
                .with_detail(err.to_string()),
            UserServiceError::SsoChallengeEnded { .. } => problem_new(StatusCode::UNAUTHORIZED)
                .with_title("Sign-in Challenge Ended")
                .with_detail(err.to_string()),
            UserServiceError::PasswordMfaSetupForbidden { .. } => {
                problem_new(StatusCode::FORBIDDEN)
                    .with_title("Enrolment Not Available")
                    .with_detail(err.to_string())
            }
            UserServiceError::MfaNeededToSignIn { .. }
            | UserServiceError::LastAdministratorWithMfa { .. } => {
                problem_new(StatusCode::CONFLICT)
                    .with_title("Second Factor Required")
                    .with_detail(format!(
                        "{err}. Turn one of the two rules off in Settings → Security first."
                    ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_restore_is_a_conflict_that_names_the_user_and_address() {
        let cases = [
            (
                UserServiceError::RestoreEmailTaken {
                    user_id: 41,
                    email: "taken@example.test".to_string(),
                },
                "taken@example.test",
            ),
            (
                UserServiceError::RestoreEmailUnrecoverable {
                    user_id: 41,
                    stored_email: "deleted_123_".to_string(),
                },
                "deleted_123_",
            ),
        ];
        for (error, address) in cases {
            let problem = Problem::from(error);
            assert_eq!(problem.status_code, StatusCode::CONFLICT, "{problem:?}");
            let detail = problem
                .body
                .get("detail")
                .and_then(|detail| detail.as_str())
                .unwrap_or_default();
            assert!(detail.contains("user 41"), "{detail}");
            assert!(detail.contains(address), "{detail}");
            assert!(detail.contains("then restore them again"), "{detail}");
        }
    }

    /// A user operation refused for lack of a hashing slot is the shared
    /// retryable `503`; a hashing failure stays an internal error that shows
    /// the client nothing about it.
    #[test]
    fn a_busy_hashing_refusal_is_a_retryable_503_and_a_failure_is_a_500() {
        let busy = Problem::from(UserServiceError::PasswordHashingBusy {
            operation: "hash the temporary password for user 41".to_string(),
            waited_ms: 10_000,
        });
        assert_eq!(
            busy.status_code,
            StatusCode::SERVICE_UNAVAILABLE,
            "{busy:?}"
        );
        assert!(busy.retry_after_secs().is_some(), "{busy:?}");
        assert_eq!(
            busy.body.get("error_code").and_then(|code| code.as_str()),
            Some("PASSWORD_HASHING_BUSY")
        );

        let failed = Problem::from(UserServiceError::Internal(
            "Failed to hash the temporary password for user 41: the task panicked".to_string(),
        ));
        assert_eq!(
            failed.status_code,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{failed:?}"
        );
        let detail = failed
            .body
            .get("detail")
            .and_then(|detail| detail.as_str())
            .unwrap_or_default();
        assert!(!detail.contains("panicked"), "{detail}");
    }

    #[test]
    fn a_colliding_stored_form_is_a_conflict_that_does_not_call_the_address_taken() {
        let problem = Problem::from(UserServiceError::DeletedEmailEncodingTaken {
            user_id: 41,
            email: "alice@example.test".to_string(),
            stored_email: "deleted_1765000000_alice@example.test".to_string(),
        });
        assert_eq!(problem.status_code, StatusCode::CONFLICT, "{problem:?}");
        let title = problem
            .body
            .get("title")
            .and_then(|title| title.as_str())
            .unwrap_or_default();
        assert_eq!(title, "Stored email already in use");
        let detail = problem
            .body
            .get("detail")
            .and_then(|detail| detail.as_str())
            .unwrap_or_default();
        assert!(detail.contains("deleted user 41"), "{detail}");
        assert!(
            detail.contains("deleted_1765000000_alice@example.test"),
            "{detail}"
        );
        assert!(!detail.contains("already exists"), "{detail}");
    }
}
