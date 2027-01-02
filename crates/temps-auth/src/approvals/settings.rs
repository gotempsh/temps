// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The instance's approval settings: whether approvals are on, how old an
//! approver's second factor must be, and how long a request waits.

use std::sync::Arc;

use chrono::{Duration, Utc};
use sea_orm::{
    sea_query::OnConflict, ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    EntityTrait, JoinType, PaginatorTrait, QueryFilter, QuerySelect, RelationTrait, Set, Statement,
    TransactionTrait,
};
use temps_entities::approval_settings::{self, SETTINGS_ROW_ID};

use super::error::ApprovalError;

pub const DEFAULT_APPROVER_MFA_MIN_AGE_HOURS: i32 = 24;
pub const DEFAULT_REQUEST_TTL_HOURS: i32 = 24;
pub const MAX_APPROVER_MFA_MIN_AGE_HOURS: i32 = 8760;
pub const MAX_REQUEST_TTL_HOURS: i32 = 720;

/// The settings in effect. Without a stored row these are the defaults, with
/// approvals off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalSettings {
    pub enabled: bool,
    pub approver_mfa_min_age_hours: i32,
    pub request_ttl_hours: i32,
}

impl Default for ApprovalSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            approver_mfa_min_age_hours: DEFAULT_APPROVER_MFA_MIN_AGE_HOURS,
            request_ttl_hours: DEFAULT_REQUEST_TTL_HOURS,
        }
    }
}

impl From<approval_settings::Model> for ApprovalSettings {
    fn from(row: approval_settings::Model) -> Self {
        Self {
            enabled: row.enabled,
            approver_mfa_min_age_hours: row.approver_mfa_min_age_hours,
            request_ttl_hours: row.request_ttl_hours,
        }
    }
}

impl ApprovalSettings {
    /// Check the ranges the table also enforces, naming the field at fault.
    pub fn validate(&self) -> Result<(), ApprovalError> {
        if !(0..=MAX_APPROVER_MFA_MIN_AGE_HOURS).contains(&self.approver_mfa_min_age_hours) {
            return Err(ApprovalError::InvalidSettings {
                field: "approver_mfa_min_age_hours",
                reason: format!(
                    "{} is outside 0 to {MAX_APPROVER_MFA_MIN_AGE_HOURS} hours",
                    self.approver_mfa_min_age_hours
                ),
            });
        }
        if !(1..=MAX_REQUEST_TTL_HOURS).contains(&self.request_ttl_hours) {
            return Err(ApprovalError::InvalidSettings {
                field: "request_ttl_hours",
                reason: format!(
                    "{} is outside 1 to {MAX_REQUEST_TTL_HOURS} hours",
                    self.request_ttl_hours
                ),
            });
        }
        Ok(())
    }
}

/// Read the settings in effect. Shared by the authorizer, which asks on every
/// gated action, and the services below.
pub async fn load_approval_settings<C: ConnectionTrait>(
    conn: &C,
) -> Result<ApprovalSettings, sea_orm::DbErr> {
    Ok(approval_settings::Entity::find_by_id(SETTINGS_ROW_ID)
        .one(conn)
        .await?
        .map(ApprovalSettings::from)
        .unwrap_or_default())
}

/// A saved change, with what it replaced for the audit record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalSettingsChange {
    pub previous: ApprovalSettings,
    pub current: ApprovalSettings,
}

pub struct ApprovalSettingsService {
    db: Arc<DatabaseConnection>,
}

impl ApprovalSettingsService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    pub async fn get(&self) -> Result<ApprovalSettings, ApprovalError> {
        Ok(load_approval_settings(self.db.as_ref()).await?)
    }

    /// How many administrators other than `user_id` could approve that
    /// user's requests now, under `settings`: their second factor and their
    /// administrator role are both at least as old as those ask, and neither
    /// was ever shown the other's password by an approved reset.
    pub async fn other_eligible_approvers(
        &self,
        user_id: i32,
        settings: ApprovalSettings,
    ) -> Result<u64, ApprovalError> {
        count_other_eligible_approvers(self.db.as_ref(), user_id, settings).await
    }

    /// Save the settings as `actor_id`, over the settings `checked_against`,
    /// for `requester_id`: the person who asked, when `actor_id` approved it.
    ///
    /// A save that leaves approvals on is refused when nobody else could
    /// approve under the settings being saved: a minimum age no other
    /// administrator meets would hold every change, turning approvals back
    /// off included, until one does. "Else" is other than the requester:
    /// whoever approved this change could approve the next one too. Turning
    /// them off is never refused here.
    /// Turning them off, or changing them while on, is a gated action; the
    /// handler asks the authorizer before calling this, deciding from
    /// `checked_against`. The write is refused when the settings are no
    /// longer those: a save that needed no approval against them could
    /// otherwise undo an approved change committed in between.
    /// `clearance` is what the gate answered, [`Clearance::Settled`] when it
    /// was not asked.
    ///
    /// [`Clearance::Settled`]: temps_core::Clearance::Settled
    pub async fn update(
        &self,
        actor_id: i32,
        requester_id: i32,
        checked_against: ApprovalSettings,
        wanted: ApprovalSettings,
        clearance: &temps_core::Clearance,
    ) -> Result<ApprovalSettingsChange, ApprovalError> {
        wanted.validate()?;
        let txn = approval_settings::begin_cleared(self.db.as_ref(), clearance).await?;
        lock_settings(&txn).await?;
        let previous = load_approval_settings(&txn).await?;
        if previous != checked_against {
            return Err(ApprovalError::SettingsChanged {
                checked: checked_against,
                current: previous,
            });
        }
        if wanted.enabled && count_other_eligible_approvers(&txn, requester_id, wanted).await? == 0
        {
            return Err(ApprovalError::NoEligibleApprover {
                user_id: requester_id,
                min_age_hours: wanted.approver_mfa_min_age_hours,
            });
        }

        // The upsert's foreign key locks the actor's account while it holds
        // the settings row. A change of that account holds it already when it
        // reads the settings, so take the two in its order.
        temps_entities::users::Entity::find_by_id(actor_id)
            .lock(sea_orm::sea_query::LockType::KeyShare)
            .one(&txn)
            .await?;
        let now = Utc::now();
        let row = approval_settings::ActiveModel {
            id: Set(SETTINGS_ROW_ID),
            enabled: Set(wanted.enabled),
            approver_mfa_min_age_hours: Set(wanted.approver_mfa_min_age_hours),
            request_ttl_hours: Set(wanted.request_ttl_hours),
            updated_by: Set(Some(actor_id)),
            created_at: Set(now),
            updated_at: Set(now),
        };
        approval_settings::Entity::insert(row)
            .on_conflict(
                OnConflict::column(approval_settings::Column::Id)
                    .update_columns([
                        approval_settings::Column::Enabled,
                        approval_settings::Column::ApproverMfaMinAgeHours,
                        approval_settings::Column::RequestTtlHours,
                        approval_settings::Column::UpdatedBy,
                        approval_settings::Column::UpdatedAt,
                    ])
                    .to_owned(),
            )
            .exec_without_returning(&txn)
            .await?;
        approval_settings::commit_cleared::<ApprovalError>(txn, clearance).await?;

        Ok(ApprovalSettingsChange {
            previous,
            current: wanted,
        })
    }
}

/// Turn approvals off with nobody's approval, for an operator with access to
/// the host (`temps approvals disable`): the way out when no second person is
/// left who could approve it. Everything else in the settings stays. Returns
/// whether approvals were on.
///
/// Not reachable over the API: whoever can run this can already read and
/// write the database.
pub async fn disable_approvals_from_host(db: &DatabaseConnection) -> Result<bool, ApprovalError> {
    let txn = db.begin().await?;
    lock_settings(&txn).await?;
    let disabled = approval_settings::Entity::update_many()
        .col_expr(
            approval_settings::Column::Enabled,
            sea_orm::sea_query::Expr::value(false),
        )
        .col_expr(
            approval_settings::Column::UpdatedBy,
            sea_orm::sea_query::Expr::value(Option::<i32>::None),
        )
        .col_expr(
            approval_settings::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(Utc::now()),
        )
        .filter(approval_settings::Column::Id.eq(SETTINGS_ROW_ID))
        .filter(approval_settings::Column::Enabled.eq(true))
        .exec(&txn)
        .await?;
    txn.commit().await?;
    Ok(disabled.rows_affected > 0)
}

/// The row may not exist yet, so a row lock could not cover the first save:
/// every save takes this lock instead.
pub(super) async fn lock_settings<C: ConnectionTrait>(conn: &C) -> Result<(), sea_orm::DbErr> {
    conn.execute(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT pg_advisory_xact_lock(hashtextextended('approval-settings', 0))",
    ))
    .await
    .map(|_| ())
}

/// [`ApprovalSettingsService::other_eligible_approvers`] on `conn`: a save
/// counts inside its own transaction, so it never waits for a second pooled
/// connection while it holds the settings lock.
async fn count_other_eligible_approvers<C: ConnectionTrait>(
    conn: &C,
    user_id: i32,
    settings: ApprovalSettings,
) -> Result<u64, ApprovalError> {
    use temps_entities::{
        roles, user_mfa_enrollments, user_password_recipients, user_roles, users,
    };

    let old_enough = Utc::now() - Duration::hours(i64::from(settings.approver_mfa_min_age_hours));
    let enrolled = sea_orm::sea_query::Query::select()
        .column(user_mfa_enrollments::Column::UserId)
        .from(user_mfa_enrollments::Entity)
        .and_where(user_mfa_enrollments::Column::EnrolledAt.lte(old_enough))
        .to_owned();
    // Neither of two people may approve for the other once one was shown the
    // other's password (`ensure_not_in_control_of_requester`).
    let shown_theirs = sea_orm::sea_query::Query::select()
        .column(user_password_recipients::Column::RecipientId)
        .from(user_password_recipients::Entity)
        .and_where(user_password_recipients::Column::UserId.eq(user_id))
        .to_owned();
    let they_were_shown = sea_orm::sea_query::Query::select()
        .column(user_password_recipients::Column::UserId)
        .from(user_password_recipients::Entity)
        .and_where(user_password_recipients::Column::RecipientId.eq(user_id))
        .to_owned();
    Ok(users::Entity::find()
        .join(JoinType::InnerJoin, users::Relation::UserRoles.def())
        .join(JoinType::InnerJoin, user_roles::Relation::Role.def())
        .filter(roles::Column::Name.eq(temps_entities::types::RoleType::Admin.as_str()))
        .filter(users::Column::Id.ne(user_id))
        .filter(users::Column::DeletedAt.is_null())
        .filter(users::Column::MfaEnabled.eq(true))
        .filter(users::Column::Id.in_subquery(enrolled))
        .filter(users::Column::Id.not_in_subquery(shown_theirs))
        .filter(users::Column::Id.not_in_subquery(they_were_shown))
        .filter(user_roles::Column::CreatedAt.lte(old_enough))
        .select_only()
        .column(users::Column::Id)
        .distinct()
        .count(conn)
        .await?)
}
