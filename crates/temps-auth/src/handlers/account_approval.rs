// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What an approver reads before an account changes hands (ADR-136).
//!
//! These changes give the person making them another account, or control of
//! one, and that account could then be the second person. While approvals are
//! on each of them waits for somebody else.

use std::future::Future;

use temps_core::problemdetails::Problem;
use temps_core::{
    ApprovalDetail, ApprovedChange, ReplayableRequest, RequestMetadata, SensitiveAction,
};
use temps_entities::types::RoleType;
use temps_entities::users;

use crate::context::AuthContext;
use crate::permissions::Permission;
use crate::types::CreateUserRequest;
use crate::user_service::{normalize_user_email, UserServiceError};
use crate::{ApprovalGate, ApprovalSubmission};

/// Told to a caller who creates an account with a password while the request
/// would have to wait: the password would be stored with it, and the person
/// who chose it could sign in as the new account.
const CREATE_WITHOUT_PASSWORD: &str =
    "Leave the password out: once the account is approved, its owner sets one from the \
     password reset email, or another administrator resets it.";

pub(super) const OWN_EMAIL_FROM_CONSOLE: &str =
    "Sign in to the console and change your email address there.";

fn submission(
    summary: String,
    details: Vec<ApprovalDetail>,
    request: ReplayableRequest,
    precondition: Option<String>,
) -> ApprovalSubmission {
    ApprovalSubmission {
        project_id: None,
        environment_id: None,
        required_permission: Permission::UsersManage,
        summary,
        details,
        request,
        precondition,
    }
}

/// Who the account belongs to. An approval of "make this account an
/// administrator" is for the person it named then, not for whoever signs in
/// with it by the time it runs.
fn owner_fingerprint(user: &users::Model) -> String {
    temps_core::state_fingerprint(&(
        user.id,
        &user.name,
        &user.email,
        user.deleted_at,
        user.oidc_provider_id,
        &user.oidc_subject,
    ))
}

fn account(user: &users::Model) -> ApprovalDetail {
    ApprovalDetail::new(
        "Account",
        format!("{} <{}> (user {})", user.name, user.email, user.id),
    )
}

/// Who is asking, and on which request.
pub(super) struct Call<'a> {
    pub gate: &'a ApprovalGate,
    pub auth: &'a AuthContext,
    pub metadata: &'a RequestMetadata,
    pub approved: Option<&'a ApprovedChange>,
    pub held: ReplayableRequest,
}

impl Call<'_> {
    async fn require(
        self,
        action: SensitiveAction,
        submission: impl FnOnce(ReplayableRequest) -> ApprovalSubmission,
    ) -> Result<(), Problem> {
        let held = self.held;
        self.gate
            .require(self.auth, self.metadata, self.approved, action, || {
                submission(held)
            })
            .await
    }
}

/// Hold a change to the account of `user`, which `summary` and `more`
/// describe.
pub(super) async fn require_second_person(
    call: Call<'_>,
    action: SensitiveAction,
    user: &users::Model,
    summary: String,
    more: Vec<ApprovalDetail>,
) -> Result<(), Problem> {
    call.require(action, |held| {
        let mut details = vec![account(user)];
        details.extend(more);
        submission(summary, details, held, Some(owner_fingerprint(user)))
    })
    .await
}

/// [`require_second_person`] for a change that never read the account before
/// it made it: `load` runs only when the policy does not let it through.
pub(super) async fn require_if_gated(
    call: Call<'_>,
    action: SensitiveAction,
    load: impl Future<Output = Result<users::Model, UserServiceError>>,
    summary: impl FnOnce(&users::Model) -> String,
    more: Vec<ApprovalDetail>,
) -> Result<(), Problem> {
    if call.approved.is_none() && call.gate.allows(call.auth, &action).await {
        return Ok(());
    }
    let user = load.await?;
    let summary = summary(&user);
    require_second_person(call, action, &user, summary, more).await
}

/// Hold giving `role` to `user`, and taking the others away when it is to be
/// the only one.
pub(super) async fn require_for_role(
    call: Call<'_>,
    user: &users::Model,
    role: &RoleType,
    replaces_others: bool,
) -> Result<(), Problem> {
    let mut details = vec![ApprovalDetail::new("Role", role.to_string())];
    if replaces_others {
        details.push(ApprovalDetail::new(
            "Other roles",
            "Taken away: this becomes the only role of the account",
        ));
    }
    require_second_person(
        call,
        SensitiveAction::AssignRole { user_id: user.id },
        user,
        format!("Give {} the {role} role", user.name),
        details,
    )
    .await
}

/// Hold a change of the email address of `user_id`, whom `load` reads, to `email`.
///
/// Answers whether the address is to be written. The console sends the
/// stored one back with a new name; that changes no address and asks nobody.
pub(super) async fn require_for_email(
    call: Call<'_>,
    user_id: i32,
    load: impl Future<Output = Result<users::Model, UserServiceError>>,
    email: &str,
    new_name: Option<&str>,
) -> Result<bool, Problem> {
    let action = SensitiveAction::ChangeUserEmail { user_id };
    let user = match call.approved {
        Some(_) => load.await?,
        None => {
            // The account is only read while the change is gated.
            if call.gate.allows(call.auth, &action).await {
                return Ok(true);
            }
            let user = load.await?;
            if normalize_user_email(email).as_deref() == Some(user.email.as_str())
                || email == user.email
            {
                return Ok(false);
            }
            user
        }
    };
    let mut changes = vec![ApprovalDetail::new("New email", email)];
    if let Some(name) = new_name {
        changes.push(ApprovalDetail::new("New name", name));
    }
    let summary = format!("Change the email address of {}", user.name);
    require_second_person(call, action, &user, summary, changes).await?;
    Ok(true)
}

/// Hold the creation of an account. One that sets a password is refused:
/// held, the request would keep the password, and whoever chose it could sign
/// in as the account somebody else approved.
pub(super) async fn require_for_new_account(
    call: Call<'_>,
    request: &CreateUserRequest,
    roles: &[RoleType],
) -> Result<(), Problem> {
    let action = SensitiveAction::CreateUser;
    if request.password.is_some() {
        return call
            .gate
            .require_unheld(call.auth, action, CREATE_WITHOUT_PASSWORD)
            .await;
    }
    call.require(action, |held| of_new_account(request, roles, held))
        .await
}

fn of_new_account(
    request: &CreateUserRequest,
    roles: &[RoleType],
    held: ReplayableRequest,
) -> ApprovalSubmission {
    let email = request.email.as_deref().unwrap_or("none");
    let roles: Vec<String> = roles.iter().map(ToString::to_string).collect();
    submission(
        format!("Create the account {}", request.username),
        vec![
            ApprovalDetail::new("Name", request.username.clone()),
            ApprovalDetail::new("Email", email),
            ApprovalDetail::new(
                "Roles",
                if roles.is_empty() {
                    "none".to_string()
                } else {
                    roles.join(", ")
                },
            ),
        ],
        held,
        None,
    )
}

#[cfg(test)]
mod tests;
