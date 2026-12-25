// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What follows when an account update replaces its email address: whether
//! the audit record says an administrator was affected, and the notice to the
//! address before.

use tracing::warn;

use crate::state::AuthState;

/// Longest the previous address of an account is tried.
const PREVIOUS_ADDRESS_NOTICE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether an account update took an address away from an administrator.
pub(super) async fn affects_administrator(
    app_state: &AuthState,
    user_id: i32,
    previous_email: &Option<String>,
) -> Option<bool> {
    if previous_email.is_none() {
        return Some(false);
    }
    app_state.is_administrator_for_audit(user_id).await
}

/// Tell an account's previous address that it was replaced, on a task of its
/// own: the update has been saved and must not wait for a mail server.
pub(super) fn tell_previous_address(
    app_state: &AuthState,
    user_id: i32,
    previous_email: String,
    by_the_account: bool,
) {
    let auth_service = app_state.auth_service.clone();
    tokio::spawn(async move {
        let notice = auth_service.tell_previous_address(&previous_email, by_the_account);
        match tokio::time::timeout(PREVIOUS_ADDRESS_NOTICE_TIMEOUT, notice).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => warn!(
                user_id,
                error = %error,
                "could not tell an account's previous address that it was replaced"
            ),
            Err(_) => warn!(
                user_id,
                timeout_secs = PREVIOUS_ADDRESS_NOTICE_TIMEOUT.as_secs(),
                "telling an account's previous address that it was replaced timed out"
            ),
        }
    });
}
