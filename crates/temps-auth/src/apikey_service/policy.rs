// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The server-wide credential policy: reading and storing it, and the live
//! credentials it points out.

use chrono::Utc;
use sea_orm::{FromQueryResult, Statement};
use serde::{Deserialize, Serialize};
use temps_config::credential_policy::CredentialPolicy;
use temps_core::UtcDateTime;
use utoipa::ToSchema;

use super::{ApiKeyService, ApiKeyServiceError};

/// Which kind of credential a report row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CredentialKind {
    /// An API key of a user.
    ApiKey,
    /// A project token someone made. The token Temps gives an app itself is
    /// not one: it lives as long as the app uses it.
    ProjectToken,
}

/// A live credential the policy points out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ReportedCredential {
    pub kind: CredentialKind,
    pub id: i32,
    pub name: String,
    /// The first characters of the secret.
    pub prefix: String,
    /// The user the key belongs to, or who made the token.
    pub user_id: Option<i32>,
    pub user_email: Option<String>,
    pub project_id: Option<i32>,
    pub project_name: Option<String>,
    #[schema(value_type = Option<String>, format = "date-time", example = "2030-12-31T23:59:59Z")]
    pub expires_at: Option<UtcDateTime>,
    #[schema(value_type = Option<String>, format = "date-time", example = "2024-01-01T00:00:00Z")]
    pub last_used_at: Option<UtcDateTime>,
    #[schema(value_type = String, format = "date-time", example = "2024-01-01T00:00:00Z")]
    pub created_at: UtcDateTime,
    /// It never expires although it has to, or has longer to live than one
    /// made now could. It keeps working until someone changes it.
    pub outside_policy: bool,
    /// Not used for `unused_warning_days`.
    pub unused: bool,
}

/// Live credentials of every user and project that the policy points out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CredentialPolicyReport {
    /// This page, newest first.
    pub credentials: Vec<ReportedCredential>,
    /// Every credential pointed out, across all pages.
    pub total: u64,
    /// Those outside the policy, across all pages.
    pub outside_policy: u64,
    /// Those not used for a long time, across all pages.
    pub unused: u64,
}

#[derive(Debug, FromQueryResult)]
struct ReportRow {
    is_api_key: bool,
    id: i32,
    name: String,
    prefix: String,
    user_id: Option<i32>,
    user_email: Option<String>,
    project_id: Option<i32>,
    project_name: Option<String>,
    expires_at: Option<UtcDateTime>,
    last_used_at: Option<UtcDateTime>,
    created_at: UtcDateTime,
    outside_policy: bool,
    unused: bool,
}

#[derive(Debug, FromQueryResult)]
struct ReportCounts {
    total: i64,
    outside_policy: i64,
    unused: i64,
}

/// The live credentials with what the policy says about each. `$1` is now,
/// `$2` whether an expiry is required, `$3` the latest expiry one made now
/// could have, `$4` the instant before which a last use is too long ago. One
/// never used counts from when its secret was made: its last rotation, else
/// its creation. Never from `updated_at`, which a rename moves too.
///
/// Left out: keys Temps gives a managed service and tokens it gives an app or
/// a sandbox. They end with what they were made for.
const REPORTED: &str = r#"
WITH live AS (
    SELECT TRUE AS is_api_key, k.id, k.name, k.key_prefix AS prefix, k.user_id,
           k.project_id, k.expires_at, k.last_used_at, k.created_at, k.rotated_at
    FROM api_keys k
    WHERE k.is_active AND (k.expires_at IS NULL OR k.expires_at > $1)
      AND k.service_id IS NULL
    UNION ALL
    SELECT FALSE, t.id, t.name, t.token_prefix, t.created_by,
           t.project_id, t.expires_at, t.last_used_at, t.created_at, t.rotated_at
    FROM deployment_tokens t
    WHERE t.is_active AND (t.expires_at IS NULL OR t.expires_at > $1)
      AND t.created_by IS NOT NULL AND t.sandbox_id IS NULL
), judged AS (
    SELECT live.*,
           (($2::boolean AND expires_at IS NULL)
             OR COALESCE(expires_at > $3::timestamptz, FALSE)) AS outside_policy,
           COALESCE(COALESCE(last_used_at, rotated_at, created_at) < $4::timestamptz, FALSE) AS unused
    FROM live
), reported AS (
    SELECT * FROM judged WHERE outside_policy OR unused
)
"#;

impl ApiKeyService {
    /// The policy as stored now.
    pub async fn credential_policy(&self) -> Result<CredentialPolicy, ApiKeyServiceError> {
        Ok(CredentialPolicy::load(self.db.as_ref()).await?)
    }

    /// Store the policy. Returns the one before (`None` when it could not be
    /// read) and the one stored now. Existing credentials are not changed.
    pub async fn set_credential_policy(
        &self,
        policy: CredentialPolicy,
    ) -> Result<(Option<CredentialPolicy>, CredentialPolicy), ApiKeyServiceError> {
        self.replace_credential_policy(policy, None).await
    }

    /// Store the policy when the stored one is still `replaces`, the one the
    /// caller read and changed; otherwise nothing is written and the error
    /// names both. `None` replaces whatever is stored.
    pub async fn replace_credential_policy(
        &self,
        policy: CredentialPolicy,
        replaces: Option<&CredentialPolicy>,
    ) -> Result<(Option<CredentialPolicy>, CredentialPolicy), ApiKeyServiceError> {
        Ok(policy.store_replacing(self.db.as_ref(), replaces).await?)
    }

    /// The live credentials of the whole server that `policy` points out.
    pub async fn credential_policy_report(
        &self,
        policy: &CredentialPolicy,
        page: u64,
        page_size: u64,
    ) -> Result<CredentialPolicyReport, ApiKeyServiceError> {
        let now = Utc::now();
        let judged_by = || -> Vec<sea_orm::Value> {
            vec![
                now.into(),
                policy.expiry_required().into(),
                policy.latest_reported_expiry(now).into(),
                policy.unused_since(now).into(),
            ]
        };
        let counts = ReportCounts::find_by_statement(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "{REPORTED} SELECT COUNT(*) AS total,
                    COUNT(*) FILTER (WHERE outside_policy) AS outside_policy,
                    COUNT(*) FILTER (WHERE unused) AS unused
                 FROM reported"
            ),
            judged_by(),
        ))
        .one(self.db.as_ref())
        .await?;
        let mut values = judged_by();
        let limit = i64::try_from(page_size).unwrap_or(i64::MAX);
        let offset = i64::try_from(temps_core::config::page_index(page).saturating_mul(page_size))
            .unwrap_or(i64::MAX);
        values.push(limit.into());
        values.push(offset.into());
        let rows = ReportRow::find_by_statement(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "{REPORTED} SELECT r.is_api_key, r.id, r.name, r.prefix, r.user_id,
                    u.email AS user_email, r.project_id, p.name AS project_name,
                    r.expires_at, r.last_used_at, r.created_at, r.outside_policy, r.unused
                 FROM reported r
                 LEFT JOIN users u ON u.id = r.user_id
                 LEFT JOIN projects p ON p.id = r.project_id
                 ORDER BY r.created_at DESC, r.is_api_key, r.id DESC
                 LIMIT $5 OFFSET $6"
            ),
            values,
        ))
        .all(self.db.as_ref())
        .await?;
        let count = |n: i64| u64::try_from(n).unwrap_or(0);
        Ok(CredentialPolicyReport {
            credentials: rows
                .into_iter()
                .map(|row| ReportedCredential {
                    kind: if row.is_api_key {
                        CredentialKind::ApiKey
                    } else {
                        CredentialKind::ProjectToken
                    },
                    id: row.id,
                    name: row.name,
                    prefix: row.prefix,
                    user_id: row.user_id,
                    user_email: row.user_email,
                    project_id: row.project_id,
                    project_name: row.project_name,
                    expires_at: row.expires_at,
                    last_used_at: row.last_used_at,
                    created_at: row.created_at,
                    outside_policy: row.outside_policy,
                    unused: row.unused,
                })
                .collect(),
            total: counts.as_ref().map_or(0, |c| count(c.total)),
            outside_policy: counts.as_ref().map_or(0, |c| count(c.outside_policy)),
            unused: counts.as_ref().map_or(0, |c| count(c.unused)),
        })
    }
}

/// Check the expiry a key is about to get against the policy.
pub(super) fn require_allowed_expiry(
    policy: &CredentialPolicy,
    name: &str,
    created_at: UtcDateTime,
    expires_at: UtcDateTime,
) -> Result<(), ApiKeyServiceError> {
    match policy.exceeded_by(created_at, expires_at) {
        Some(latest) => Err(ApiKeyServiceError::LifetimeTooLong {
            name: name.to_string(),
            max_days: policy.max_lifetime_days.unwrap_or_default(),
            latest,
        }),
        None => Ok(()),
    }
}
