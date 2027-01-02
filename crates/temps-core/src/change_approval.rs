// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Second-person approval of sensitive changes (ADR-136).
//!
//! When the [`SensitiveActionAuthorizer`](crate::SensitiveActionAuthorizer)
//! answers [`RequireApproval`](crate::SensitiveActionDecision::RequireApproval),
//! the handler does not run the change. It hands the request it received,
//! byte for byte, to [`ChangeApprovals`], which stores it. When a second
//! person approves, the stored request is sent through the same router again
//! carrying an [`ApprovedChange`], and the handler's gate lets that one
//! request through. Nothing is rebuilt from the approver's input, so what was
//! approved is what runs.
//!
//! This module holds only what domain crates need to ask for an approval.
//! The record, the approver rules and the replay live in `temps-auth`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::Method;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use thiserror::Error;
use tokio::sync::watch;

use crate::SensitiveActionPrincipal;

/// Largest request body that can be held for approval. A change that needs
/// more than this (an upload) cannot wait for a second person and is refused.
pub const MAX_HELD_REQUEST_BYTES: usize = 256 * 1024;

/// The request a gated handler received, kept so approval can send it again
/// unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayableRequest {
    pub method: Method,
    /// Path and query as the console router saw them, `/api` prefix included.
    pub uri: String,
    /// The body exactly as it arrived; empty for a request without one.
    pub body: Bytes,
}

/// A fingerprint of `state` for [`NewChangeRequest::precondition`]: the
/// SHA-256 of its JSON. Equal states give equal fingerprints; it reveals
/// nothing of the values.
pub fn state_fingerprint(state: &impl serde::Serialize) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    match serde_json::to_vec(state) {
        Ok(json) => hasher.update(&json),
        // Plain records always serialize; should one not, it compares by
        // the error, which is the same for the same shape every time.
        Err(error) => hasher.update(format!("unserializable: {error}").as_bytes()),
    }
    hex::encode(hasher.finalize())
}

/// One line of what a change will do, shown to the approver.
///
/// A plain detail is stored as it is and listed, so it is never a secret: the
/// handler writes names and counts, not values. A
/// [`sealed`](Self::sealed) one may be a value that decides what runs and
/// could hold a secret, such as a command line: it is stored encrypted and
/// shown only to a person who can decide the request.
#[derive(Clone, PartialEq, Eq)]
pub struct ApprovalDetail {
    pub label: String,
    pub value: String,
    pub sealed: bool,
}

impl std::fmt::Debug for ApprovalDetail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let value = if self.sealed { "***" } else { &self.value };
        f.debug_struct("ApprovalDetail")
            .field("label", &self.label)
            .field("value", &value)
            .field("sealed", &self.sealed)
            .finish()
    }
}

impl ApprovalDetail {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            sealed: false,
        }
    }

    /// A detail whose value only a person who can decide the request sees.
    pub fn sealed(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            sealed: true,
            ..Self::new(label, value)
        }
    }
}

/// How the person or machine asking for a change authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeRequesterKind {
    UserSession,
    ApiKey,
    CliToken,
    DeploymentToken,
    Unattended,
}

impl ChangeRequesterKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserSession => "user_session",
            Self::ApiKey => "api_key",
            Self::CliToken => "cli_token",
            Self::DeploymentToken => "deployment_token",
            Self::Unattended => "unattended",
        }
    }
}

/// Who asked for a change. `user_id` is the account behind the credential,
/// when there is one; it is what the "never the requester" rule compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeRequester {
    pub kind: ChangeRequesterKind,
    pub user_id: Option<i32>,
    /// The browser session, API key or deployment token that asked, or the
    /// API key a plugin was called with. The request stands only while it
    /// does.
    pub credential_id: Option<i32>,
}

impl From<&SensitiveActionPrincipal> for ChangeRequester {
    fn from(principal: &SensitiveActionPrincipal) -> Self {
        match principal {
            SensitiveActionPrincipal::UserSession {
                user_id,
                session_id,
                ..
            } => Self {
                kind: ChangeRequesterKind::UserSession,
                user_id: Some(*user_id),
                credential_id: Some(*session_id),
            },
            SensitiveActionPrincipal::ApiKey { user_id, key_id } => Self {
                kind: ChangeRequesterKind::ApiKey,
                user_id: Some(*user_id),
                credential_id: Some(*key_id),
            },
            // Work the server runs for an account with no session behind it
            // (`temps login` mints an API key, not one of these). There is no
            // token to revoke: it stands as long as the account does.
            SensitiveActionPrincipal::CliToken { user_id } => Self {
                kind: ChangeRequesterKind::CliToken,
                user_id: Some(*user_id),
                credential_id: None,
            },
            SensitiveActionPrincipal::DeploymentToken { token_id } => Self {
                kind: ChangeRequesterKind::DeploymentToken,
                user_id: None,
                credential_id: Some(*token_id),
            },
            SensitiveActionPrincipal::Unattended { user_id, key_id } => Self {
                kind: ChangeRequesterKind::Unattended,
                user_id: *user_id,
                credential_id: *key_id,
            },
        }
    }
}

/// A change waiting to be recorded for approval.
#[derive(Debug, Clone)]
pub struct NewChangeRequest {
    /// [`SensitiveAction::as_str`](crate::SensitiveAction::as_str) of the gated action.
    pub action: &'static str,
    pub requester: ChangeRequester,
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    /// The account the change is about, when it changes who can use one
    /// ([`SensitiveAction::target_user_id`](crate::SensitiveAction::target_user_id)).
    pub target_user_id: Option<i32>,
    /// Permission the approver must hold as well, in its `domain:verb` form:
    /// the one the handler itself required of the requester.
    pub required_permission: String,
    /// Everything the requester was allowed when they asked, as the approvals
    /// service writes it. A handler checks more than one permission, and the
    /// change does not run once the requester is allowed less.
    pub requester_grant: String,
    /// One sentence naming the change, shown in lists.
    pub summary: String,
    pub details: Vec<ApprovalDetail>,
    pub request: ReplayableRequest,
    /// A fingerprint of the target's state the request was made against,
    /// when its body overwrites more than the change being approved (a
    /// settings form sends every field). The approved request is refused if
    /// the target no longer matches, so an approval never writes back a
    /// stale snapshot over changes made while it waited.
    pub precondition: Option<String>,
}

/// Receipt for a recorded request, returned to the requester.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRequestTicket {
    pub id: i32,
    pub action: String,
    pub summary: String,
    pub expires_at: DateTime<Utc>,
}

/// Why a change could not be recorded for approval.
#[derive(Debug, Error)]
pub enum ChangeApprovalError {
    #[error(
        "The request for '{action}' is {bytes} bytes; at most {limit} bytes can be held for approval"
    )]
    RequestTooLarge {
        action: &'static str,
        bytes: usize,
        limit: usize,
    },
    #[error(
        "{pending} requests from this requester already wait for approval (limit {limit}); \
         have them approved, rejected or cancelled before asking for '{action}'"
    )]
    TooManyPending {
        action: &'static str,
        pending: u64,
        limit: u64,
    },
    #[error("Failed to record the approval request for '{action}': {reason}")]
    Storage {
        action: &'static str,
        reason: String,
    },
}

/// Records changes that need a second person's approval.
///
/// Registered as `Arc<dyn ChangeApprovals>`. Gated handlers reach it through
/// `temps_auth::ApprovalGate`, never directly.
#[async_trait]
pub trait ChangeApprovals: Send + Sync {
    async fn request_approval(
        &self,
        request: NewChangeRequest,
    ) -> Result<ChangeRequestTicket, ChangeApprovalError>;
}

/// A [`ChangeApprovals`] that records nothing: every request fails, so a
/// change that needs approval never runs unapproved. For tests and tools
/// that build an approval gate without an approvals service behind it.
pub struct NoChangeApprovals;

#[async_trait]
impl ChangeApprovals for NoChangeApprovals {
    async fn request_approval(
        &self,
        request: NewChangeRequest,
    ) -> Result<ChangeRequestTicket, ChangeApprovalError> {
        Err(ChangeApprovalError::Storage {
            action: request.action,
            reason: "no approvals service is available to record the request".to_string(),
        })
    }
}

/// A credential an approved change made while it ran, such as a temporary
/// password. The handler attaches it to its response's extensions; the
/// approvals service hands it to the approver in the answer to the approval,
/// once. It is never stored, logged or audited.
#[derive(Clone, PartialEq, Eq)]
pub struct IssuedCredential {
    /// What it is, as the approver reads it.
    pub label: &'static str,
    pub secret: crate::secret_string::SecretString,
}

impl std::fmt::Debug for IssuedCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedCredential")
            .field("label", &self.label)
            .field("secret", &"***")
            .finish()
    }
}

/// What the person who asked for a change may do when it runs. The change runs
/// with the approver's authority; a handler that decides on more than the gated
/// action asks these instead (`temps_auth::RequestAuthority`). Empty, nothing
/// is allowed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequesterRights {
    /// They run the instance: team membership does not restrict them.
    pub administers: bool,
    /// Permissions they hold, in their `domain:verb` form.
    pub permissions: Vec<String>,
}

/// Which came first: the write of an approved change, or the end of the time
/// its approval had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunState {
    /// The change is being prepared, or waits for a lock.
    Waiting,
    /// The write started its [`crate::Clearance`] and is being made.
    Started,
    /// The time ran out first.
    Ended,
}

/// The run of an approved change, shared by its approval and its write.
///
/// An approved change is given a limited time. Once that is over, its request
/// is recorded as interrupted and the approver is told to check the target, so
/// a change that was still waiting must not be made after all. One whose write
/// has started can no longer be called back, so its approval waits for it.
/// Whichever of [`start`](Self::start) and [`end`](Self::end) comes first
/// decides, once.
#[derive(Debug, Clone)]
pub struct ApprovalRun(Arc<watch::Sender<RunState>>);

impl Default for ApprovalRun {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(RunState::Waiting)))
    }
}

impl ApprovalRun {
    /// The time is over. Answers whether that stopped the change: `false` when
    /// its write had started, and goes on.
    pub fn end(&self) -> bool {
        self.settle(RunState::Ended) == RunState::Ended
    }

    /// The write is about to be made. Answers `false` when its time is over,
    /// and then it must not be.
    pub fn start(&self) -> bool {
        self.settle(RunState::Started) == RunState::Started
    }

    fn settle(&self, state: RunState) -> RunState {
        self.0.send_if_modified(|now| {
            let waiting = *now == RunState::Waiting;
            if waiting {
                *now = state;
            }
            waiting
        });
        *self.0.borrow()
    }

    pub fn has_ended(&self) -> bool {
        *self.0.borrow() == RunState::Ended
    }

    pub fn has_started(&self) -> bool {
        *self.0.borrow() == RunState::Started
    }

    /// Returns once the time ran out on a change that had not started; never
    /// for one that has.
    pub async fn ended(&self) {
        let ended = self
            .0
            .subscribe()
            .wait_for(|state| *state == RunState::Ended)
            .await
            .is_ok();
        if !ended {
            // The sender is gone, which `self` rules out.
            std::future::pending::<()>().await;
        }
    }
}

/// The same run, not one that happens to be in the same state.
impl PartialEq for ApprovalRun {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ApprovalRun {}

/// In-process evidence that this request is an approved change being run.
///
/// Inserted into the request's extensions by the approvals service when it
/// replays a stored request; an HTTP client cannot supply it. It opens the
/// gate for exactly one action, once: [`claim`](Self::claim) succeeds for the
/// approved action's name the first time and never again.
#[derive(Debug, Clone)]
pub struct ApprovedChange {
    request_id: i32,
    action: String,
    precondition: Option<String>,
    requested_by: Option<i32>,
    requester_rights: RequesterRights,
    claimed: Arc<AtomicBool>,
    run: ApprovalRun,
}

impl ApprovedChange {
    pub fn new(request_id: i32, action: impl Into<String>) -> Self {
        Self {
            request_id,
            action: action.into(),
            precondition: None,
            requested_by: None,
            requester_rights: RequesterRights::default(),
            claimed: Arc::new(AtomicBool::new(false)),
            run: ApprovalRun::default(),
        }
    }

    /// The [`NewChangeRequest::precondition`] the request was recorded with.
    pub fn with_precondition(mut self, precondition: Option<String>) -> Self {
        self.precondition = precondition;
        self
    }

    /// The account the request was made with.
    pub fn with_requested_by(mut self, user_id: Option<i32>) -> Self {
        self.requested_by = user_id;
        self
    }

    /// What that account may still do, checked just before the change runs.
    pub fn with_requester_rights(mut self, rights: RequesterRights) -> Self {
        self.requester_rights = rights;
        self
    }

    pub fn requester_rights(&self) -> &RequesterRights {
        &self.requester_rights
    }

    /// Whose change this is. It runs with the approver's authority, but what
    /// it creates belongs to the person who asked for it, and what only that
    /// person owns (a Git connection) is theirs to use. `None` when no
    /// account is behind the request.
    pub fn requested_by(&self) -> Option<i32> {
        self.requested_by
    }

    /// The fingerprint of the target's state when the request was held.
    pub fn precondition(&self) -> Option<&str> {
        self.precondition.as_deref()
    }

    pub fn request_id(&self) -> i32 {
        self.request_id
    }

    /// Shared with every copy of this approval and its clearances.
    pub fn run(&self) -> &ApprovalRun {
        &self.run
    }

    pub fn action(&self) -> &str {
        &self.action
    }

    /// Use the approval for `action`. True only for the approved action, and
    /// only the first time it is asked.
    pub fn claim(&self, action: &str) -> bool {
        self.action == action
            && self
                .claimed
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }

    /// Whether a gate used this approval. A replay that ends without it never
    /// reached the gated action.
    pub fn was_claimed(&self) -> bool {
        self.claimed.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_fingerprint_changes_with_any_value_and_only_then() {
        let held = state_fingerprint(&(Some("main"), true, 3));
        assert_eq!(held, state_fingerprint(&(Some("main"), true, 3)));
        assert_ne!(held, state_fingerprint(&(Some("main"), false, 3)));
        assert_ne!(held, state_fingerprint(&(Some("release"), true, 3)));
        assert_ne!(held, state_fingerprint(&(None::<&str>, true, 3)));
        // A digest, not the values.
        assert_eq!(held.len(), 64);
        assert!(!held.contains("main"));
    }

    #[test]
    fn an_approved_change_carries_the_state_it_was_held_against() {
        let approved = ApprovedChange::new(4, "create_project");
        assert_eq!(approved.precondition(), None);
        let approved = approved.with_precondition(Some("abc".to_string()));
        assert_eq!(approved.precondition(), Some("abc"));
    }

    #[test]
    fn an_approval_opens_its_own_action_once() {
        let approved = ApprovedChange::new(7, "create_project");
        assert!(!approved.was_claimed());
        assert!(
            !approved.claim("change_project_source"),
            "an approval for one action must not open another"
        );
        assert!(!approved.was_claimed());
        assert!(approved.claim("create_project"));
        assert!(approved.was_claimed());
        assert!(
            !approved.claim("create_project"),
            "an approval is used once"
        );
    }

    #[test]
    fn a_clone_shares_the_single_use() {
        let approved = ApprovedChange::new(7, "create_project");
        let seen_by_handler = approved.clone();
        assert!(seen_by_handler.claim("create_project"));
        assert!(approved.was_claimed());
        assert!(!approved.claim("create_project"));
    }

    #[test]
    fn requester_keeps_the_account_behind_a_machine_credential() {
        let requester = ChangeRequester::from(&SensitiveActionPrincipal::ApiKey {
            user_id: 4,
            key_id: 9,
        });
        assert_eq!(requester.kind, ChangeRequesterKind::ApiKey);
        assert_eq!(requester.user_id, Some(4));
        assert_eq!(requester.credential_id, Some(9));

        let token =
            ChangeRequester::from(&SensitiveActionPrincipal::DeploymentToken { token_id: 3 });
        assert_eq!(token.user_id, None);
        assert_eq!(token.credential_id, Some(3));
        assert_eq!(token.kind.as_str(), "deployment_token");
    }

    #[test]
    fn a_plugins_request_keeps_the_api_key_it_was_called_with() {
        let requester = ChangeRequester::from(&SensitiveActionPrincipal::Unattended {
            user_id: Some(4),
            key_id: Some(9),
        });
        assert_eq!(requester.kind, ChangeRequesterKind::Unattended);
        assert_eq!(requester.user_id, Some(4));
        assert_eq!(requester.credential_id, Some(9));
    }

    #[test]
    fn an_issued_credential_does_not_print_its_secret() {
        let issued = IssuedCredential {
            label: "Temporary password",
            secret: crate::secret_string::SecretString::new("correct-horse".to_string()),
        };
        let printed = format!("{issued:?}");
        assert!(printed.contains("Temporary password"), "{printed}");
        assert!(!printed.contains("correct-horse"), "{printed}");
    }
}
