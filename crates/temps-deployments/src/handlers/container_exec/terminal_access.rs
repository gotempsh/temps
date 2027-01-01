// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether the caller of an open terminal may still have it.
//!
//! A terminal is authorized when it opens and can then stay open for hours.
//! Meanwhile exec is turned off for the environment, a key is revoked, a member
//! leaves the project. No client is trusted to notice, so the server asks
//! itself the questions of a new request again while the terminal is open.

use std::sync::Arc;
use std::time::Duration;

use temps_auth::{AuthContext, CallerRefreshError, Permission};
use temps_core::problemdetails::Problem;
use tokio::time::Instant;
use tracing::{info, warn};

use super::{verify_container_exec_access, RequestedContainer};
use crate::handlers::types::AppState;

/// How often access is checked again, and how long one check may take.
const RECHECK: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 30_000 });

/// How long a terminal stays open while access cannot be checked: enough for
/// a database restart, not for keeping a shell by keeping the check from
/// working.
const MAX_UNVERIFIED: Duration = Duration::from_millis(if cfg!(test) { 2_000 } else { 300_000 });

pub(super) struct TerminalAccess {
    pub(super) state: Arc<AppState>,
    pub(super) caller: AuthContext,
    /// No later than the credential was accepted, give or take the request's
    /// way to its handler.
    pub(super) authenticated_at: chrono::DateTime<chrono::Utc>,
    pub(super) requested: RequestedContainer,
}

enum Lost {
    /// A new request would be refused.
    Refused(String),
    /// Whether it would be could not be found out.
    Unverified(String),
}

impl TerminalAccess {
    /// Resolves once the caller may no longer have the terminal, with what to
    /// tell them.
    pub(super) async fn ended(self) -> String {
        let container_id = &self.requested.container_id;
        let user_id = self.caller.user_id_opt();
        let mut verified = Instant::now();
        loop {
            tokio::time::sleep(RECHECK).await;
            let check = tokio::time::timeout(RECHECK, self.check()).await;
            match check.unwrap_or_else(|_| Err(Lost::Unverified("the check timed out".into()))) {
                Ok(()) => verified = Instant::now(),
                Err(Lost::Refused(reason)) => {
                    info!(container_id = %container_id, ?user_id, %reason, "Closing a terminal: its caller's access ended");
                    return format!("Your access to this terminal ended. {reason}");
                }
                Err(Lost::Unverified(reason)) => {
                    warn!(container_id = %container_id, ?user_id, %reason, "Could not check whether an open terminal's caller still has access");
                    if verified.elapsed() >= MAX_UNVERIFIED {
                        return "The server could not confirm that you still have access to this \
                                terminal."
                            .to_string();
                    }
                }
            }
        }
    }

    async fn check(&self) -> Result<(), Lost> {
        let caller = self
            .state
            .deployment_service
            .refresh_caller(&self.caller, self.authenticated_at)
            .await
            .map_err(|error| match error {
                CallerRefreshError::Ended { .. } => Lost::Refused(format!("{error}.")),
                CallerRefreshError::Unverified { .. } => Lost::Unverified(error.to_string()),
            })?;
        if !caller.has_permission(&Permission::ContainersExec) {
            return Err(Lost::Refused(
                "It requires the containers:exec permission.".to_string(),
            ));
        }
        verify_container_exec_access(&self.state, &caller, self.requested.clone(), |_| {})
            .await
            .map_err(|problem| {
                let reason = told(&problem);
                if problem.status_code.is_client_error() {
                    Lost::Refused(reason)
                } else {
                    Lost::Unverified(reason)
                }
            })?;
        self.check_current_project_role(&caller).await
    }

    /// The guards of a request may answer from a cache, which a role lowered on
    /// another server does not clear here. That delay would come on top of the
    /// time between two checks, so this one reads the role as it is.
    async fn check_current_project_role(&self, caller: &AuthContext) -> Result<(), Lost> {
        if caller.is_deployment_token() || caller.bypasses_project_membership() {
            return Ok(());
        }
        let (Some(checker), Some(user_id)) =
            (&self.state.project_access_checker, caller.user_id_opt())
        else {
            return Ok(());
        };
        let project_id = self.requested.project_id;
        let permissions = checker
            .current_project_permissions(user_id, project_id)
            .await
            .map_err(|error| {
                Lost::Unverified(format!(
                    "Could not read the role of user {user_id} on project {project_id}: {error}"
                ))
            })?;
        match permissions {
            // Shared with no team, so no role narrows what they may do.
            None => Ok(()),
            Some(held) if held.contains(&Permission::ContainersExec.to_string()) => Ok(()),
            Some(held) if held.is_empty() => Err(Lost::Refused(
                "Your team membership does not include access to this project.".to_string(),
            )),
            Some(_) => Err(Lost::Refused(
                "Your role on this project does not include the containers:exec permission."
                    .to_string(),
            )),
        }
    }
}

/// What a refused request would have been told.
fn told(problem: &Problem) -> String {
    ["detail", "title"]
        .iter()
        .find_map(|field| problem.body.get(*field)?.as_str())
        .unwrap_or("The server gave no reason.")
        .to_string()
}
