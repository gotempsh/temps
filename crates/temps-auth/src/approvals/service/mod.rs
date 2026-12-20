// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Approval requests: recording them, deciding them, and running the stored
//! request once a second person approves (ADR-136).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use axum::http::Method;
use chrono::{Duration, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, Set, Statement, TransactionTrait,
};
use sha2::{Digest, Sha256};
use temps_core::{
    ApprovedChange, ChangeApprovalError, ChangeApprovals, ChangeRequestTicket, ChangeRequesterKind,
    EncryptionService, NewChangeRequest, ReplayableRequest, MAX_HELD_REQUEST_BYTES,
};
use temps_entities::{
    api_keys, approval_requests, deployment_tokens, sessions, user_mfa_enrollments, users,
};

use super::error::ApprovalError;
use super::replay::{run_approved_request, ApprovalReplayHandle, ReplayOutcome};
use super::settings::load_approval_settings;
use crate::context::{AuthContext, AuthSource};
use crate::permissions::Permission;

/// Requests one requester may have waiting at once. A credential that keeps
/// asking cannot fill the table or bury the requests that matter.
pub const MAX_PENDING_PER_REQUESTER: u64 = 20;
/// Longest stored path and query.
const MAX_URI_CHARS: usize = 2048;
const MAX_SUMMARY_CHARS: usize = 300;
const MAX_DETAILS: usize = 40;
const MAX_DETAIL_LABEL_CHARS: usize = 80;
const MAX_DETAIL_VALUE_CHARS: usize = 400;
/// Longest note an approver can leave on a rejection.
pub const MAX_DECISION_NOTE_CHARS: usize = 500;
/// How long an approved request may run before its outcome is recorded as
/// unknown.
const RUN_TIMEOUT: StdDuration = StdDuration::from_secs(30 * 60);
/// A request still `executing` this long after approval was cut off by a
/// restart; it is longer than [`RUN_TIMEOUT`], so a live run is never swept.
const INTERRUPTED_AFTER_MINUTES: i64 = 45;

pub use temps_core::pagination::{DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE};

/// Clamp pagination to the limits the list serves, so a handler's page count
/// matches what the service returned. The page has a ceiling too: an
/// unbounded one overflows the offset.
pub fn normalize_pagination(page: Option<u64>, page_size: Option<u64>) -> (u64, u64) {
    (
        temps_core::pagination::clamp_page(page),
        temps_core::pagination::clamp_page_size(page_size),
    )
}

/// Lifecycle status of an approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalStatus {
    Pending,
    Executing,
    Executed,
    Failed,
    Rejected,
    Cancelled,
    Expired,
}

impl ApprovalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Executing => "executing",
            Self::Executed => "executed",
            Self::Failed => "failed",
            Self::Rejected => "rejected",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
        }
    }
}

/// Which requests a list returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApprovalListFilter {
    /// Waiting for a decision.
    #[default]
    Pending,
    /// Everything that is no longer waiting.
    Decided,
    All,
}

/// Who is looking at requests. Someone who cannot decide requests sees only
/// their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalViewer {
    pub user_id: Option<i32>,
    pub can_decide: bool,
}

impl ApprovalViewer {
    pub fn from_auth(auth: &AuthContext) -> Self {
        Self {
            user_id: auth.user_id_opt(),
            can_decide: auth.has_permission(&Permission::ApprovalsWrite),
        }
    }

    /// The condition limiting a query to what this viewer may see, or `None`
    /// when they may see nothing.
    fn scope(&self) -> Option<Condition> {
        if self.can_decide {
            return Some(Condition::all());
        }
        self.user_id
            .map(|user_id| Condition::all().add(approval_requests::Column::RequestedBy.eq(user_id)))
    }
}

/// A person named on a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalPerson {
    pub id: i32,
    pub name: String,
    pub email: String,
}

/// A request with the people on it resolved.
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRequestView {
    pub request: approval_requests::Model,
    pub requester: Option<ApprovalPerson>,
    pub decided_by: Option<ApprovalPerson>,
    /// What the credential that asked says about who stands behind it.
    pub credential: RequestCredential,
}

/// The credential a request was made with, as it is now. A deployment token
/// has no account of its own and an API key may have been made for another
/// account, but each records who created it: that person stands behind the
/// request as much as the requester does, and may not approve it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestCredential {
    /// The account that created the credential, when it records one.
    pub created_by: Option<i32>,
    /// The credential was deleted, deactivated or expired since it asked, so
    /// nobody stands behind the request any more.
    pub revoked: bool,
    /// A deployment token. Temps hands these to what it runs (every
    /// deployment gets one, reusing a token a person created when one
    /// fits, and a workspace's `TEMPS_API_TOKEN` is one), so whoever can
    /// read that environment may hold it and its creator proves nothing
    /// about who used it. No person can be bound to what it asks for. The
    /// gate refuses such requests; this keeps any recorded one unapprovable.
    pub unattributed: bool,
}

/// A credential that no longer exists.
const GONE: RequestCredential = RequestCredential {
    created_by: None,
    revoked: true,
    unattributed: false,
};

impl ApprovalRequestView {
    /// Whether `user_id` asked for this request, or created the credential
    /// that did.
    pub fn stands_behind(&self, user_id: i32) -> bool {
        self.request.requested_by == Some(user_id) || self.credential.created_by == Some(user_id)
    }
}

/// One page of requests.
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRequestPage {
    pub items: Vec<ApprovalRequestView>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

/// What is waiting, for the console's badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ApprovalCounts {
    /// Pending requests from other people that this viewer could decide.
    pub awaiting_my_decision: u64,
    /// This viewer's own pending requests.
    pub my_pending: u64,
}

pub struct ApprovalService {
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
    replay: Arc<ApprovalReplayHandle>,
}

impl ApprovalService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        encryption: Arc<EncryptionService>,
        replay: Arc<ApprovalReplayHandle>,
    ) -> Self {
        Self {
            db,
            encryption,
            replay,
        }
    }

    // -- recording ---------------------------------------------------------

    async fn record(
        &self,
        request: NewChangeRequest,
    ) -> Result<ChangeRequestTicket, ChangeApprovalError> {
        let action = request.action;
        let storage = |error: &dyn std::fmt::Display| ChangeApprovalError::Storage {
            action,
            reason: error.to_string(),
        };

        if request.request.body.len() > MAX_HELD_REQUEST_BYTES {
            return Err(ChangeApprovalError::RequestTooLarge {
                action,
                bytes: request.request.body.len(),
                limit: MAX_HELD_REQUEST_BYTES,
            });
        }
        if request.request.uri.chars().count() > MAX_URI_CHARS {
            return Err(ChangeApprovalError::RequestTooLarge {
                action,
                bytes: request.request.uri.len(),
                limit: MAX_URI_CHARS,
            });
        }

        let now = Utc::now();
        let digest = request_digest(&request.request);
        let same_requester = requester_condition(&request);

        // The lookup for the same request, the pending count and the insert
        // are one step per requester: two submissions at once would
        // otherwise both miss the other, recording the same change twice or
        // passing the pending limit together. Requests from other requesters
        // do not wait on each other.
        let txn = self.db.begin().await.map_err(|error| storage(&error))?;
        txn.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            [requester_lock_key(&request).into()],
        ))
        .await
        .map_err(|error| storage(&error))?;

        // Asking again for the same thing while the first request waits is
        // the same request: answer with it instead of piling up copies.
        let existing = approval_requests::Entity::find()
            .filter(approval_requests::Column::Status.eq(ApprovalStatus::Pending.as_str()))
            .filter(approval_requests::Column::ExpiresAt.gt(now))
            .filter(approval_requests::Column::Action.eq(action))
            .filter(approval_requests::Column::RequestDigest.eq(digest.as_str()))
            .filter(match &request.precondition {
                // Asked against another state of the target: its own request.
                Some(precondition) => {
                    approval_requests::Column::Precondition.eq(precondition.as_str())
                }
                None => approval_requests::Column::Precondition.is_null(),
            })
            .filter(same_requester.clone())
            // Through the same credential too: one that was revoked since
            // would leave the waiting request impossible to approve, and a
            // resubmission through a valid one would be answered with it.
            .filter(approval_requests::Column::RequesterKind.eq(request.requester.kind.as_str()))
            .filter(match request.requester.credential_id {
                Some(credential_id) => {
                    approval_requests::Column::RequesterCredentialId.eq(credential_id)
                }
                None => approval_requests::Column::RequesterCredentialId.is_null(),
            })
            .one(&txn)
            .await
            .map_err(|error| storage(&error))?;
        if let Some(existing) = existing {
            // Dropping the transaction releases the lock.
            return Ok(ticket(&existing));
        }

        let pending = approval_requests::Entity::find()
            .filter(approval_requests::Column::Status.eq(ApprovalStatus::Pending.as_str()))
            .filter(approval_requests::Column::ExpiresAt.gt(now))
            .filter(same_requester)
            .count(&txn)
            .await
            .map_err(|error| storage(&error))?;
        if pending >= MAX_PENDING_PER_REQUESTER {
            return Err(ChangeApprovalError::TooManyPending {
                action,
                pending,
                limit: MAX_PENDING_PER_REQUESTER,
            });
        }

        let settings = load_approval_settings(&txn)
            .await
            .map_err(|error| storage(&error))?;
        let body_encrypted = self
            .encryption
            .encrypt(&request.request.body)
            .map_err(|error| storage(&error))?;
        let details: Vec<serde_json::Value> = request
            .details
            .iter()
            .take(MAX_DETAILS)
            .map(|detail| {
                serde_json::json!({
                    "label": truncate(&detail.label, MAX_DETAIL_LABEL_CHARS),
                    "value": truncate(&detail.value, MAX_DETAIL_VALUE_CHARS),
                })
            })
            .collect();

        let row = approval_requests::ActiveModel {
            action: Set(action.to_string()),
            status: Set(ApprovalStatus::Pending.as_str().to_string()),
            requester_kind: Set(request.requester.kind.as_str().to_string()),
            requested_by: Set(request.requester.user_id),
            requester_credential_id: Set(request.requester.credential_id),
            project_id: Set(request.project_id),
            environment_id: Set(request.environment_id),
            required_permission: Set(request.required_permission),
            summary: Set(truncate(&request.summary, MAX_SUMMARY_CHARS)),
            details: Set(serde_json::Value::Array(details)),
            request_method: Set(request.request.method.to_string()),
            request_uri: Set(request.request.uri),
            request_digest: Set(digest),
            request_body_encrypted: Set(body_encrypted),
            precondition: Set(request.precondition),
            expires_at: Set(now + Duration::hours(i64::from(settings.request_ttl_hours))),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .map_err(|error| storage(&error))?;
        txn.commit().await.map_err(|error| storage(&error))?;

        tracing::info!(
            request_id = row.id,
            action,
            requester_kind = %row.requester_kind,
            requested_by = ?row.requested_by,
            "Sensitive change recorded for second-person approval"
        );
        Ok(ticket(&row))
    }

    // -- reading -----------------------------------------------------------

    /// Requests the viewer may see, newest first. `project_id` narrows the
    /// list to the requests about one project; it never widens what the
    /// viewer may see.
    pub async fn list(
        &self,
        viewer: ApprovalViewer,
        filter: ApprovalListFilter,
        project_id: Option<i32>,
        page: Option<u64>,
        page_size: Option<u64>,
    ) -> Result<ApprovalRequestPage, ApprovalError> {
        let (page, page_size) = normalize_pagination(page, page_size);
        let Some(scope) = viewer.scope() else {
            return Ok(ApprovalRequestPage {
                items: Vec::new(),
                total: 0,
                page,
                page_size,
            });
        };
        self.settle_overdue().await?;

        let mut query = approval_requests::Entity::find().filter(scope);
        query =
            match filter {
                ApprovalListFilter::Pending => query
                    .filter(approval_requests::Column::Status.eq(ApprovalStatus::Pending.as_str())),
                ApprovalListFilter::Decided => query
                    .filter(approval_requests::Column::Status.ne(ApprovalStatus::Pending.as_str())),
                ApprovalListFilter::All => query,
            };
        if let Some(project_id) = project_id {
            query = query.filter(approval_requests::Column::ProjectId.eq(project_id));
        }
        let paginator = query
            .order_by_desc(approval_requests::Column::CreatedAt)
            .order_by_desc(approval_requests::Column::Id)
            .paginate(self.db.as_ref(), page_size);
        let total = paginator.num_items().await?;
        let rows = paginator.fetch_page(page - 1).await?;
        let items = self.with_people(rows).await?;
        Ok(ApprovalRequestPage {
            items,
            total,
            page,
            page_size,
        })
    }

    pub async fn get(
        &self,
        request_id: i32,
        viewer: ApprovalViewer,
    ) -> Result<ApprovalRequestView, ApprovalError> {
        let scope = viewer
            .scope()
            .ok_or(ApprovalError::NotFound { request_id })?;
        self.settle_overdue().await?;
        let row = approval_requests::Entity::find_by_id(request_id)
            .filter(scope)
            .one(self.db.as_ref())
            .await?
            .ok_or(ApprovalError::NotFound { request_id })?;
        self.view(row).await
    }

    pub async fn counts(&self, viewer: ApprovalViewer) -> Result<ApprovalCounts, ApprovalError> {
        let Some(user_id) = viewer.user_id else {
            return Ok(ApprovalCounts::default());
        };
        let now = Utc::now();
        let pending = || {
            approval_requests::Entity::find()
                .filter(approval_requests::Column::Status.eq(ApprovalStatus::Pending.as_str()))
                .filter(approval_requests::Column::ExpiresAt.gt(now))
        };
        let my_pending = pending()
            .filter(approval_requests::Column::RequestedBy.eq(user_id))
            .count(self.db.as_ref())
            .await?;
        let awaiting_my_decision = if viewer.can_decide {
            pending()
                .filter(
                    Condition::any()
                        .add(approval_requests::Column::RequestedBy.is_null())
                        .add(approval_requests::Column::RequestedBy.ne(user_id)),
                )
                // Nor what was asked with a credential this viewer created:
                // they may neither approve nor reject it.
                .filter(
                    asked_with_credential_of(
                        ChangeRequesterKind::ApiKey,
                        sea_orm::sea_query::Query::select()
                            .column(api_keys::Column::Id)
                            .from(api_keys::Entity)
                            .and_where(api_keys::Column::CreatedByUserId.eq(user_id))
                            .to_owned(),
                    )
                    .not(),
                )
                .filter(
                    asked_with_credential_of(
                        ChangeRequesterKind::DeploymentToken,
                        sea_orm::sea_query::Query::select()
                            .column(deployment_tokens::Column::Id)
                            .from(deployment_tokens::Entity)
                            .and_where(deployment_tokens::Column::CreatedBy.eq(user_id))
                            .to_owned(),
                    )
                    .not(),
                )
                .count(self.db.as_ref())
                .await?
        } else {
            0
        };
        Ok(ApprovalCounts {
            awaiting_my_decision,
            my_pending,
        })
    }

    // -- deciding ----------------------------------------------------------

    /// Approve `request_id` as `approver` and run the stored request.
    ///
    /// Every approver rule is checked before anything changes: a browser
    /// session, not the requester, holding the action's own permission, with
    /// a second factor enrolled in Temps long enough ago and verified in this
    /// session. The approval itself is one compare-and-set from `pending`, so
    /// two approvers cannot both run the request.
    ///
    /// The returned view carries the outcome: `executed`, or `failed` with
    /// the reason. A failed run is not an error of this call.
    pub async fn approve(
        &self,
        request_id: i32,
        approver: &AuthContext,
    ) -> Result<ApprovalRequestView, ApprovalError> {
        let (approver_id, session_id) =
            interactive_session(approver).ok_or(ApprovalError::SessionRequired { request_id })?;
        let row = self.pending_request(request_id).await?;
        self.ensure_not_requester(&row, approver_id).await?;

        let has_required_permission = Permission::from_str(&row.required_permission)
            .is_some_and(|permission| approver.has_permission(&permission));
        if !has_required_permission {
            return Err(ApprovalError::MissingPermission {
                request_id,
                permission: row.required_permission.clone(),
            });
        }
        self.ensure_second_factor(request_id, approver_id, session_id)
            .await?;

        let router = self
            .replay
            .router()
            .ok_or(ApprovalError::ReplayUnavailable { request_id })?;
        let body = self
            .encryption
            .decrypt(&row.request_body_encrypted)
            .map_err(|error| ApprovalError::Encryption {
                operation: "decrypt",
                request_id,
                reason: error.to_string(),
            })?;
        let method = Method::from_bytes(row.request_method.as_bytes()).map_err(|error| {
            ApprovalError::Encryption {
                operation: "read the method of",
                request_id,
                reason: error.to_string(),
            }
        })?;
        let stored = ReplayableRequest {
            method,
            uri: row.request_uri.clone(),
            body: body.into(),
        };

        // The approval: only one caller moves the request out of `pending`.
        let now = Utc::now();
        let claimed = approval_requests::Entity::update_many()
            .col_expr(
                approval_requests::Column::Status,
                Expr::value(ApprovalStatus::Executing.as_str()),
            )
            .col_expr(
                approval_requests::Column::DecidedBy,
                Expr::value(approver_id),
            )
            .col_expr(approval_requests::Column::DecidedAt, Expr::value(now))
            .filter(approval_requests::Column::Id.eq(request_id))
            .filter(approval_requests::Column::Status.eq(ApprovalStatus::Pending.as_str()))
            .filter(approval_requests::Column::ExpiresAt.gt(now))
            // The credential that asked was checked above; checked again in
            // this statement, a revocation committed since stops the claim.
            .filter(credential_still_valid(&row, now))
            .exec(self.db.as_ref())
            .await?;
        if claimed.rows_affected == 0 {
            // Someone else decided it, it expired, or its credential was
            // revoked, between the read and the write; say which.
            let current = self.pending_request(request_id).await?;
            if self.request_credential(&current).await?.revoked {
                return Err(ApprovalError::RequesterGone { request_id });
            }
            return Err(ApprovalError::NotPending {
                request_id,
                status: ApprovalStatus::Pending.as_str().to_string(),
            });
        }
        tracing::info!(
            request_id,
            action = %row.action,
            approver_id,
            requested_by = ?row.requested_by,
            "Approval request approved; running the stored request"
        );

        let approved = ApprovedChange::new(request_id, row.action.clone())
            .with_precondition(row.precondition.clone());
        let outcome = match tokio::time::timeout(
            RUN_TIMEOUT,
            run_approved_request(router, &stored, approver.clone(), approved),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(_) => ReplayOutcome {
                status: axum::http::StatusCode::GATEWAY_TIMEOUT,
                error: Some(format!(
                    "The change did not finish within {} minutes; check its outcome before \
                     asking again",
                    RUN_TIMEOUT.as_secs() / 60
                )),
            },
        };
        self.record_outcome(request_id, &row.action, &outcome)
            .await?;

        let row = approval_requests::Entity::find_by_id(request_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(ApprovalError::NotFound { request_id })?;
        self.view(row).await
    }

    /// Reject `request_id`. Takes a browser session and someone other than
    /// the requester, like an approval; it runs nothing, so it does not ask
    /// for the second factor.
    pub async fn reject(
        &self,
        request_id: i32,
        approver: &AuthContext,
        note: Option<String>,
    ) -> Result<ApprovalRequestView, ApprovalError> {
        let (approver_id, _session_id) =
            interactive_session(approver).ok_or(ApprovalError::SessionRequired { request_id })?;
        let note = note
            .map(|note| note.trim().to_string())
            .filter(|note| !note.is_empty());
        if let Some(note) = &note {
            let length = note.chars().count();
            if length > MAX_DECISION_NOTE_CHARS {
                return Err(ApprovalError::NoteTooLong {
                    request_id,
                    length,
                    limit: MAX_DECISION_NOTE_CHARS,
                });
            }
        }
        let row = self.pending_request(request_id).await?;
        if row.requested_by == Some(approver_id) {
            return Err(ApprovalError::ApproverIsRequester {
                request_id,
                user_id: approver_id,
            });
        }
        // A request whose credential was revoked can still be rejected.
        if self.request_credential(&row).await?.created_by == Some(approver_id) {
            return Err(ApprovalError::ApproverCreatedCredential {
                request_id,
                user_id: approver_id,
            });
        }
        let now = Utc::now();
        let updated = approval_requests::Entity::update_many()
            .col_expr(
                approval_requests::Column::Status,
                Expr::value(ApprovalStatus::Rejected.as_str()),
            )
            .col_expr(
                approval_requests::Column::DecidedBy,
                Expr::value(approver_id),
            )
            .col_expr(approval_requests::Column::DecidedAt, Expr::value(now))
            .col_expr(approval_requests::Column::FinishedAt, Expr::value(now))
            .col_expr(approval_requests::Column::DecisionNote, Expr::value(note))
            .filter(approval_requests::Column::Id.eq(request_id))
            .filter(approval_requests::Column::Status.eq(ApprovalStatus::Pending.as_str()))
            .exec(self.db.as_ref())
            .await?;
        self.after_transition(request_id, updated.rows_affected)
            .await
    }

    /// Withdraw a request. Only the account that asked can, with any of its
    /// credentials.
    pub async fn cancel(
        &self,
        request_id: i32,
        requester: &AuthContext,
    ) -> Result<ApprovalRequestView, ApprovalError> {
        let row = approval_requests::Entity::find_by_id(request_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(ApprovalError::NotFound { request_id })?;
        let is_requester =
            row.requested_by.is_some() && row.requested_by == requester.user_id_opt();
        if !is_requester {
            // Someone who could not see the request learns nothing from this.
            return Err(if ApprovalViewer::from_auth(requester).can_decide {
                ApprovalError::NotRequester { request_id }
            } else {
                ApprovalError::NotFound { request_id }
            });
        }
        if row.status != ApprovalStatus::Pending.as_str() {
            return Err(ApprovalError::NotPending {
                request_id,
                status: row.status,
            });
        }
        let now = Utc::now();
        let updated = approval_requests::Entity::update_many()
            .col_expr(
                approval_requests::Column::Status,
                Expr::value(ApprovalStatus::Cancelled.as_str()),
            )
            .col_expr(approval_requests::Column::FinishedAt, Expr::value(now))
            .filter(approval_requests::Column::Id.eq(request_id))
            .filter(approval_requests::Column::Status.eq(ApprovalStatus::Pending.as_str()))
            .exec(self.db.as_ref())
            .await?;
        self.after_transition(request_id, updated.rows_affected)
            .await
    }

    /// Mark what time has settled: pending requests past their expiry, and
    /// runs a restart cut off. Both are single statements over rows found by
    /// the status index, so this costs nothing when there is nothing to do.
    pub async fn settle_overdue(&self) -> Result<(), ApprovalError> {
        let now = Utc::now();
        approval_requests::Entity::update_many()
            .col_expr(
                approval_requests::Column::Status,
                Expr::value(ApprovalStatus::Expired.as_str()),
            )
            .col_expr(approval_requests::Column::FinishedAt, Expr::value(now))
            .filter(approval_requests::Column::Status.eq(ApprovalStatus::Pending.as_str()))
            .filter(approval_requests::Column::ExpiresAt.lte(now))
            .exec(self.db.as_ref())
            .await?;
        approval_requests::Entity::update_many()
            .col_expr(
                approval_requests::Column::Status,
                Expr::value(ApprovalStatus::Failed.as_str()),
            )
            .col_expr(approval_requests::Column::FinishedAt, Expr::value(now))
            .col_expr(
                approval_requests::Column::Error,
                Expr::value(
                    "The server stopped while this change was running; its outcome was not \
                     recorded. Check the target before asking again.",
                ),
            )
            .filter(approval_requests::Column::Status.eq(ApprovalStatus::Executing.as_str()))
            .filter(
                approval_requests::Column::DecidedAt
                    .lt(now - Duration::minutes(INTERRUPTED_AFTER_MINUTES)),
            )
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    // -- helpers -----------------------------------------------------------

    /// Load a request that can still be decided, or say why it cannot.
    async fn pending_request(
        &self,
        request_id: i32,
    ) -> Result<approval_requests::Model, ApprovalError> {
        let row = approval_requests::Entity::find_by_id(request_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(ApprovalError::NotFound { request_id })?;
        if row.status != ApprovalStatus::Pending.as_str() {
            return Err(ApprovalError::NotPending {
                request_id,
                status: row.status,
            });
        }
        if row.expires_at <= Utc::now() {
            return Err(ApprovalError::Expired {
                request_id,
                expired_at: row.expires_at,
            });
        }
        Ok(row)
    }

    /// The approver is never the requester nor the creator of the credential
    /// that asked, and a request whose requesting account or credential is
    /// gone has nobody standing behind it.
    async fn ensure_not_requester(
        &self,
        row: &approval_requests::Model,
        approver_id: i32,
    ) -> Result<(), ApprovalError> {
        let request_id = row.id;
        if row.requested_by == Some(approver_id) {
            return Err(ApprovalError::ApproverIsRequester {
                request_id,
                user_id: approver_id,
            });
        }
        let credential = self.request_credential(row).await?;
        if credential.created_by == Some(approver_id) {
            return Err(ApprovalError::ApproverCreatedCredential {
                request_id,
                user_id: approver_id,
            });
        }
        if credential.revoked {
            return Err(ApprovalError::RequesterGone { request_id });
        }
        if credential.unattributed {
            return Err(ApprovalError::UnattributedCredential {
                request_id,
                token_id: row.requester_credential_id.unwrap_or_default(),
            });
        }
        let Some(requested_by) = row.requested_by else {
            // Only a credential with no account asks without one. Any other
            // kind without an account lost it since asking.
            let accountless = row.requester_kind == ChangeRequesterKind::DeploymentToken.as_str()
                || row.requester_kind == ChangeRequesterKind::Unattended.as_str();
            return if accountless {
                Ok(())
            } else {
                Err(ApprovalError::RequesterGone { request_id })
            };
        };
        let requester = users::Entity::find_by_id(requested_by)
            .one(self.db.as_ref())
            .await?;
        match requester {
            Some(user) if user.deleted_at.is_none() => Ok(()),
            Some(_) | None => Err(ApprovalError::RequesterGone { request_id }),
        }
    }

    async fn request_credential(
        &self,
        row: &approval_requests::Model,
    ) -> Result<RequestCredential, ApprovalError> {
        Ok(self
            .request_credentials(std::slice::from_ref(row))
            .await?
            .remove(&row.id)
            .unwrap_or_default())
    }

    /// The credentials `rows` were asked with, by request id: one query per
    /// kind of credential, none when no row was asked with a credential that
    /// records its creator.
    async fn request_credentials(
        &self,
        rows: &[approval_requests::Model],
    ) -> Result<HashMap<i32, RequestCredential>, ApprovalError> {
        let credential_of = |kind: ChangeRequesterKind| -> Vec<(i32, i32)> {
            rows.iter()
                .filter(|row| row.requester_kind == kind.as_str())
                .filter_map(|row| row.requester_credential_id.map(|id| (row.id, id)))
                .collect()
        };
        let tokens = credential_of(ChangeRequesterKind::DeploymentToken);
        let keys = credential_of(ChangeRequesterKind::ApiKey);
        let now = Utc::now();
        let mut found: HashMap<i32, RequestCredential> = HashMap::new();
        if !tokens.is_empty() {
            let current: HashMap<i32, RequestCredential> = deployment_tokens::Entity::find()
                .filter(deployment_tokens::Column::Id.is_in(tokens.iter().map(|(_, id)| *id)))
                .all(self.db.as_ref())
                .await?
                .into_iter()
                .map(|token| {
                    let expired = token.expires_at.is_some_and(|at| at <= now);
                    let credential = RequestCredential {
                        created_by: token.created_by,
                        revoked: !token.is_active || expired,
                        unattributed: true,
                    };
                    (token.id, credential)
                })
                .collect();
            found.extend(tokens.iter().map(|(request_id, token_id)| {
                (*request_id, current.get(token_id).copied().unwrap_or(GONE))
            }));
        }
        if !keys.is_empty() {
            let current: HashMap<i32, RequestCredential> = api_keys::Entity::find()
                .filter(api_keys::Column::Id.is_in(keys.iter().map(|(_, id)| *id)))
                .all(self.db.as_ref())
                .await?
                .into_iter()
                .map(|key| {
                    let expired = key.expires_at.is_some_and(|at| at <= now);
                    // A key always belongs to an account: `requested_by`.
                    let credential = RequestCredential {
                        created_by: key.created_by_user_id,
                        revoked: !key.is_active || expired,
                        unattributed: false,
                    };
                    (key.id, credential)
                })
                .collect();
            found.extend(keys.iter().map(|(request_id, key_id)| {
                (*request_id, current.get(key_id).copied().unwrap_or(GONE))
            }));
        }
        Ok(found)
    }

    /// The approver's second factor: enrolled in Temps, long enough ago, and
    /// verified in this session. Read from the database, not from the
    /// request's snapshot of the user.
    async fn ensure_second_factor(
        &self,
        request_id: i32,
        approver_id: i32,
        session_id: i32,
    ) -> Result<(), ApprovalError> {
        let not_enrolled = ApprovalError::ApproverMfaNotEnrolled {
            request_id,
            user_id: approver_id,
        };
        let Some(user) = users::Entity::find_by_id(approver_id)
            .one(self.db.as_ref())
            .await?
        else {
            return Err(not_enrolled);
        };
        if !user.mfa_enabled || user.deleted_at.is_some() {
            return Err(not_enrolled);
        }
        let Some(enrollment) = user_mfa_enrollments::Entity::find_by_id(approver_id)
            .one(self.db.as_ref())
            .await?
        else {
            return Err(ApprovalError::ApproverMfaEnrollmentUnknown {
                request_id,
                user_id: approver_id,
            });
        };
        let settings = load_approval_settings(self.db.as_ref()).await?;
        let now = Utc::now();
        let eligible_at = enrollment.enrolled_at
            + Duration::hours(i64::from(settings.approver_mfa_min_age_hours));
        if eligible_at > now {
            return Err(ApprovalError::ApproverMfaTooRecent {
                request_id,
                user_id: approver_id,
                eligible_at,
            });
        }

        let verified = sessions::Entity::find_by_id(session_id)
            .filter(sessions::Column::UserId.eq(approver_id))
            .filter(sessions::Column::ExpiresAt.gt(now))
            .filter(sessions::Column::MfaPending.eq(false))
            .one(self.db.as_ref())
            .await?
            .and_then(|session| session.step_up_expires_at)
            .is_some_and(|expires_at| expires_at > now);
        if !verified {
            return Err(ApprovalError::StepUpRequired {
                request_id,
                user_id: approver_id,
            });
        }
        Ok(())
    }

    async fn record_outcome(
        &self,
        request_id: i32,
        action: &str,
        outcome: &ReplayOutcome,
    ) -> Result<(), ApprovalError> {
        let status = if outcome.succeeded() {
            ApprovalStatus::Executed
        } else {
            ApprovalStatus::Failed
        };
        if outcome.succeeded() {
            tracing::info!(request_id, action, "Approved change ran");
        } else {
            tracing::warn!(
                request_id,
                action,
                http_status = outcome.status.as_u16(),
                error = outcome.error.as_deref().unwrap_or_default(),
                "Approved change failed"
            );
        }
        approval_requests::Entity::update_many()
            .col_expr(
                approval_requests::Column::Status,
                Expr::value(status.as_str()),
            )
            .col_expr(
                approval_requests::Column::ResultStatus,
                Expr::value(i32::from(outcome.status.as_u16())),
            )
            .col_expr(
                approval_requests::Column::Error,
                Expr::value(outcome.error.clone()),
            )
            .col_expr(
                approval_requests::Column::FinishedAt,
                Expr::value(Utc::now()),
            )
            .filter(approval_requests::Column::Id.eq(request_id))
            .filter(approval_requests::Column::Status.eq(ApprovalStatus::Executing.as_str()))
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// After a compare-and-set out of `pending`: the updated request, or why
    /// nothing was updated.
    async fn after_transition(
        &self,
        request_id: i32,
        rows_affected: u64,
    ) -> Result<ApprovalRequestView, ApprovalError> {
        let row = approval_requests::Entity::find_by_id(request_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(ApprovalError::NotFound { request_id })?;
        if rows_affected == 0 {
            return Err(ApprovalError::NotPending {
                request_id,
                status: row.status,
            });
        }
        self.view(row).await
    }

    async fn view(
        &self,
        row: approval_requests::Model,
    ) -> Result<ApprovalRequestView, ApprovalError> {
        let mut views = self.with_people(vec![row]).await?;
        views
            .pop()
            .ok_or(ApprovalError::Database(sea_orm::DbErr::Custom(
                "an approval request disappeared while it was being read".to_string(),
            )))
    }

    /// Resolve the people on `rows` with one query, not one per row.
    async fn with_people(
        &self,
        rows: Vec<approval_requests::Model>,
    ) -> Result<Vec<ApprovalRequestView>, ApprovalError> {
        let mut ids: Vec<i32> = rows
            .iter()
            .flat_map(|row| [row.requested_by, row.decided_by])
            .flatten()
            .collect();
        ids.sort_unstable();
        ids.dedup();
        let people: HashMap<i32, ApprovalPerson> = if ids.is_empty() {
            HashMap::new()
        } else {
            users::Entity::find()
                .filter(users::Column::Id.is_in(ids))
                .all(self.db.as_ref())
                .await?
                .into_iter()
                .map(|user| {
                    (
                        user.id,
                        ApprovalPerson {
                            id: user.id,
                            name: user.name,
                            email: user.email,
                        },
                    )
                })
                .collect()
        };
        let credentials = self.request_credentials(&rows).await?;
        Ok(rows
            .into_iter()
            .map(|row| ApprovalRequestView {
                requester: row.requested_by.and_then(|id| people.get(&id).cloned()),
                decided_by: row.decided_by.and_then(|id| people.get(&id).cloned()),
                credential: credentials.get(&row.id).copied().unwrap_or_default(),
                request: row,
            })
            .collect())
    }
}

#[async_trait]
impl ChangeApprovals for ApprovalService {
    async fn request_approval(
        &self,
        request: NewChangeRequest,
    ) -> Result<ChangeRequestTicket, ChangeApprovalError> {
        self.record(request).await
    }
}

/// The user and stored session behind `auth`, when it is a browser session a
/// person is sitting at. API keys, CLI tokens, deployment tokens and plugin
/// calls are not.
fn interactive_session(auth: &AuthContext) -> Option<(i32, i32)> {
    if auth.is_plugin_delegated() {
        return None;
    }
    match &auth.source {
        AuthSource::Session {
            user,
            session_id: Some(session_id),
        } => Some((user.id, *session_id)),
        AuthSource::Session {
            session_id: None, ..
        }
        | AuthSource::CliToken { .. }
        | AuthSource::ApiKey { .. }
        | AuthSource::DeploymentToken { .. } => None,
    }
}

/// The claim's condition that the credential `row` was asked with is still
/// active and unexpired; always true for a request asked without one.
fn credential_still_valid(row: &approval_requests::Model, now: chrono::DateTime<Utc>) -> Condition {
    use sea_orm::sea_query::Query;
    let Some(credential_id) = row.requester_credential_id else {
        return Condition::all();
    };
    let active = if row.requester_kind == ChangeRequesterKind::ApiKey.as_str() {
        Query::select()
            .expr(Expr::val(1))
            .from(api_keys::Entity)
            .and_where(api_keys::Column::Id.eq(credential_id))
            .and_where(api_keys::Column::IsActive.eq(true))
            .cond_where(
                Condition::any()
                    .add(api_keys::Column::ExpiresAt.is_null())
                    .add(api_keys::Column::ExpiresAt.gt(now)),
            )
            .to_owned()
    } else if row.requester_kind == ChangeRequesterKind::DeploymentToken.as_str() {
        Query::select()
            .expr(Expr::val(1))
            .from(deployment_tokens::Entity)
            .and_where(deployment_tokens::Column::Id.eq(credential_id))
            .and_where(deployment_tokens::Column::IsActive.eq(true))
            .cond_where(
                Condition::any()
                    .add(deployment_tokens::Column::ExpiresAt.is_null())
                    .add(deployment_tokens::Column::ExpiresAt.gt(now)),
            )
            .to_owned()
    } else {
        return Condition::all();
    };
    Condition::all().add(Expr::exists(active))
}

/// Requests asked with a credential of `kind` among `credential_ids`. The
/// credential is required to be set, so negating this keeps the requests
/// asked without one (an SQL `NULL IN (...)` would drop them).
fn asked_with_credential_of(
    kind: ChangeRequesterKind,
    credential_ids: sea_orm::sea_query::SelectStatement,
) -> Condition {
    Condition::all()
        .add(approval_requests::Column::RequesterKind.eq(kind.as_str()))
        .add(approval_requests::Column::RequesterCredentialId.is_not_null())
        .add(approval_requests::Column::RequesterCredentialId.in_subquery(credential_ids))
}

/// The advisory-lock key for one requester: the account behind the request,
/// or the kind and credential when there is none. Keyed like
/// [`requester_condition`], so the lock covers exactly the rows it counts.
fn requester_lock_key(request: &NewChangeRequest) -> String {
    match request.requester.user_id {
        Some(user_id) => format!("approval-requester:user:{user_id}"),
        None => format!(
            "approval-requester:{}:{}",
            request.requester.kind.as_str(),
            request
                .requester
                .credential_id
                .map_or_else(|| "none".to_string(), |id| id.to_string())
        ),
    }
}

/// Rows asked for by the same requester as `request`: the same account, or
/// for a credential without one, the same credential.
fn requester_condition(request: &NewChangeRequest) -> Condition {
    match request.requester.user_id {
        Some(user_id) => Condition::all().add(approval_requests::Column::RequestedBy.eq(user_id)),
        None => Condition::all()
            .add(approval_requests::Column::RequestedBy.is_null())
            .add(approval_requests::Column::RequesterKind.eq(request.requester.kind.as_str()))
            .add(match request.requester.credential_id {
                Some(credential_id) => {
                    approval_requests::Column::RequesterCredentialId.eq(credential_id)
                }
                None => approval_requests::Column::RequesterCredentialId.is_null(),
            }),
    }
}

fn request_digest(request: &ReplayableRequest) -> String {
    let mut hasher = Sha256::new();
    hasher.update(request.method.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(request.uri.as_bytes());
    hasher.update([0]);
    hasher.update(&request.body);
    hex::encode(hasher.finalize())
}

fn ticket(row: &approval_requests::Model) -> ChangeRequestTicket {
    ChangeRequestTicket {
        id: row.id,
        action: row.action.clone(),
        summary: row.summary.clone(),
        expires_at: row.expires_at,
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests;
