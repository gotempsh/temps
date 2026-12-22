// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reads and changes the stored image policy.

use std::sync::Arc;

use async_trait::async_trait;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, Condition, DatabaseConnection, DbErr,
    EntityTrait, QueryFilter, SqlErr,
};
use temps_core::DBDateTime;
use temps_entities::{environments, image_policies};

use super::rules::{ImageRules, ImageRulesSource, RuleOrigin};
use crate::error::ImagePolicyError;

/// Whose policy to read or change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyScope {
    Server,
    Environment {
        project_id: i32,
        environment_id: i32,
    },
}

impl PolicyScope {
    fn origin(self) -> RuleOrigin {
        match self {
            Self::Server => RuleOrigin::Server,
            Self::Environment { environment_id, .. } => RuleOrigin::Environment { environment_id },
        }
    }

    fn environment_id(self) -> Option<i32> {
        match self {
            Self::Server => None,
            Self::Environment { environment_id, .. } => Some(environment_id),
        }
    }

    fn row(self) -> Condition {
        match self.environment_id() {
            None => Condition::all().add(image_policies::Column::EnvironmentId.is_null()),
            Some(id) => Condition::all().add(image_policies::Column::EnvironmentId.eq(id)),
        }
    }
}

/// The policy of one scope as stored; revision 0 is one nobody has set yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredImagePolicy {
    pub require_digest: bool,
    pub revision: i32,
    pub updated_at: Option<DBDateTime>,
}

impl From<image_policies::Model> for StoredImagePolicy {
    fn from(row: image_policies::Model) -> Self {
        Self {
            require_digest: row.require_digest,
            revision: row.revision,
            updated_at: Some(row.updated_at),
        }
    }
}

/// A new policy for one scope, based on the revision its author saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyChange {
    pub require_digest: bool,
    pub expected_revision: i32,
    pub updated_by: Option<i32>,
}

pub struct ImagePolicyService {
    db: Arc<DatabaseConnection>,
}

impl ImagePolicyService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// The stored policy of `scope`, and what the server's adds to it.
    pub async fn get(&self, scope: PolicyScope) -> Result<StoredImagePolicy, ImagePolicyError> {
        self.require_environment(scope).await?;
        Ok(self
            .find(scope)
            .await?
            .map(StoredImagePolicy::from)
            .unwrap_or_default())
    }

    /// Store `change` for `scope` and return the policy it replaced and the
    /// new one. Refused when the policy is no longer at the revision the
    /// change was based on.
    pub async fn update(
        &self,
        scope: PolicyScope,
        change: PolicyChange,
    ) -> Result<(StoredImagePolicy, StoredImagePolicy), ImagePolicyError> {
        self.require_environment(scope).await?;
        let stale = || ImagePolicyError::StaleWrite {
            origin: scope.origin(),
            expected_revision: change.expected_revision,
        };
        let before = self.find(scope).await?;
        if before.as_ref().map_or(0, |row| row.revision) != change.expected_revision {
            return Err(stale());
        }

        let Some(before) = before else {
            let inserted = image_policies::ActiveModel {
                environment_id: Set(scope.environment_id()),
                require_digest: Set(change.require_digest),
                revision: Set(1),
                updated_by: Set(change.updated_by),
                ..Default::default()
            }
            .insert(self.db.as_ref())
            .await
            .map_err(|source| match source.sql_err() {
                // Someone else stored the first policy in the meantime.
                Some(SqlErr::UniqueConstraintViolation(_)) => stale(),
                _ => database("store", source),
            })?;
            return Ok((StoredImagePolicy::default(), inserted.into()));
        };

        // The revision is part of the condition, so of two writers based on
        // the same one only the first succeeds.
        let updated = image_policies::Entity::update_many()
            .col_expr(
                image_policies::Column::RequireDigest,
                Expr::value(change.require_digest),
            )
            .col_expr(
                image_policies::Column::Revision,
                Expr::col(image_policies::Column::Revision).add(1),
            )
            .col_expr(
                image_policies::Column::UpdatedBy,
                Expr::value(change.updated_by),
            )
            .col_expr(
                image_policies::Column::UpdatedAt,
                Expr::value(chrono::Utc::now()),
            )
            .filter(image_policies::Column::Id.eq(before.id))
            .filter(image_policies::Column::Revision.eq(change.expected_revision))
            .exec_with_returning(self.db.as_ref())
            .await
            .map_err(|source| database("store", source))?;
        let after = updated.into_iter().next().ok_or_else(stale)?;
        Ok((before.into(), after.into()))
    }

    async fn find(
        &self,
        scope: PolicyScope,
    ) -> Result<Option<image_policies::Model>, ImagePolicyError> {
        image_policies::Entity::find()
            .filter(scope.row())
            .one(self.db.as_ref())
            .await
            .map_err(|source| database("read", source))
    }

    /// An environment's policy is reached through its project, so an
    /// environment of another project is not found.
    async fn require_environment(&self, scope: PolicyScope) -> Result<(), ImagePolicyError> {
        let PolicyScope::Environment {
            project_id,
            environment_id,
        } = scope
        else {
            return Ok(());
        };
        let environment = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(|source| database("read", source))?;
        match environment {
            Some(_) => Ok(()),
            None => Err(ImagePolicyError::EnvironmentNotFound {
                project_id,
                environment_id,
            }),
        }
    }
}

#[async_trait]
impl ImageRulesSource for ImagePolicyService {
    async fn rules(&self, environment_id: Option<i32>) -> Result<ImageRules, ImagePolicyError> {
        let mut scopes = Condition::any().add(image_policies::Column::EnvironmentId.is_null());
        if let Some(environment_id) = environment_id {
            scopes = scopes.add(image_policies::Column::EnvironmentId.eq(environment_id));
        }
        let rows = image_policies::Entity::find()
            .filter(scopes)
            .all(self.db.as_ref())
            .await
            .map_err(|source| database("read", source))?;
        Ok(ImageRules::combine(
            rows.iter().find(|row| row.environment_id.is_none()),
            rows.iter().find(|row| row.environment_id.is_some()),
        ))
    }
}

fn database(operation: &'static str, source: DbErr) -> ImagePolicyError {
    ImagePolicyError::Database { operation, source }
}

#[cfg(test)]
mod tests;
