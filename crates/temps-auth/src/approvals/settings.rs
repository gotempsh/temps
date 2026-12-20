// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The instance's approval settings: whether approvals are on, how old an
//! approver's second factor must be, and how long a request waits.

use std::sync::Arc;

use chrono::Utc;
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

    /// How many administrators other than `user_id` have a second factor
    /// enrolled, and so could approve that user's requests now or once their
    /// factor is old enough.
    pub async fn other_eligible_approvers(&self, user_id: i32) -> Result<u64, ApprovalError> {
        count_other_eligible_approvers(self.db.as_ref(), user_id).await
    }

    /// Save the settings as `actor_id`, over the settings `checked_against`.
    ///
    /// Turning approvals on is refused when nobody else could approve: the
    /// only way back would then be a second person who does not exist.
    /// Turning them off, or changing them while on, is a gated action; the
    /// handler asks the authorizer before calling this, deciding from
    /// `checked_against`. The write is refused when the settings are no
    /// longer those: a save that needed no approval against them could
    /// otherwise undo an approved change committed in between.
    pub async fn update(
        &self,
        actor_id: i32,
        checked_against: ApprovalSettings,
        wanted: ApprovalSettings,
    ) -> Result<ApprovalSettingsChange, ApprovalError> {
        wanted.validate()?;
        let txn = self.db.begin().await?;
        // The row may not exist yet, so a row lock could not cover the first
        // save: every save takes this lock instead.
        txn.execute(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock(hashtextextended('approval-settings', 0))",
        ))
        .await?;
        let previous = load_approval_settings(&txn).await?;
        if previous != checked_against {
            return Err(ApprovalError::SettingsChanged {
                checked: checked_against,
                current: previous,
            });
        }
        if wanted.enabled
            && !previous.enabled
            && count_other_eligible_approvers(&txn, actor_id).await? == 0
        {
            return Err(ApprovalError::NoEligibleApprover { user_id: actor_id });
        }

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
        txn.commit().await?;

        Ok(ApprovalSettingsChange {
            previous,
            current: wanted,
        })
    }
}

/// [`ApprovalSettingsService::other_eligible_approvers`] on `conn`: a save
/// counts inside its own transaction, so it never waits for a second pooled
/// connection while it holds the settings lock.
async fn count_other_eligible_approvers<C: ConnectionTrait>(
    conn: &C,
    user_id: i32,
) -> Result<u64, ApprovalError> {
    use temps_entities::{roles, user_roles, users};

    Ok(users::Entity::find()
        .join(JoinType::InnerJoin, users::Relation::UserRoles.def())
        .join(JoinType::InnerJoin, user_roles::Relation::Role.def())
        .filter(roles::Column::Name.eq(temps_entities::types::RoleType::Admin.as_str()))
        .filter(users::Column::Id.ne(user_id))
        .filter(users::Column::DeletedAt.is_null())
        .filter(users::Column::MfaEnabled.eq(true))
        .select_only()
        .column(users::Column::Id)
        .distinct()
        .count(conn)
        .await?)
}
