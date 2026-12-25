// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Issuing, listing and revoking agent keys of a vault. The handlers allow
//! these to administrators only.

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend, EntityTrait, FromQueryResult,
    QueryFilter, QuerySelect, Set, Statement, TransactionTrait,
};
use temps_core::secret_string::SecretString;
use temps_entities::{
    access_bundles as bundles, access_consumers as consumers, access_vault_links as links,
    access_vaults as vaults,
};

use super::types::{AgentKeyList, AgentKeyQuery, AgentKeyResponse, IssueAgentKeyRequest};
use super::{AgentAccessError, AgentAccessService};

#[derive(Debug, FromQueryResult)]
struct KeyRow {
    id: i32,
    name: String,
    key_prefix: String,
    vault_id: String,
    bundle_id: String,
    bundle_name: String,
    is_active: bool,
    expires_at: Option<DateTime<Utc>>,
    last_used_at: Option<DateTime<Utc>>,
    live_sessions: i64,
    created_at: DateTime<Utc>,
    total: i64,
}

impl From<KeyRow> for AgentKeyResponse {
    fn from(row: KeyRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            key_prefix: row.key_prefix,
            vault_id: row.vault_id,
            bundle_id: row.bundle_id,
            bundle_name: row.bundle_name,
            active: row.is_active,
            expires_at: row.expires_at,
            last_used_at: row.last_used_at,
            live_sessions: row.live_sessions,
            created_at: row.created_at,
        }
    }
}

/// The agent keys of one vault, newest first, with their bundle and how
/// many live sessions each holds. `$2` narrows to one key.
const VAULT_KEYS: &str = r#"
SELECT k.id, k.name, k.key_prefix, b.vault_id, b.id AS bundle_id, b.name AS bundle_name,
       k.is_active, k.expires_at, k.last_used_at, k.created_at,
       (SELECT count(*) FROM access_sessions s
         WHERE s.access_consumer_id = 'consumer_api_key_' || k.id
           AND s.revoked_at IS NULL AND s.expires_at > now()) AS live_sessions,
       count(*) OVER () AS total
FROM api_keys k
JOIN access_bundles b ON b.id = k.bundle_id
WHERE b.vault_id = $1 AND ($2::int4 IS NULL OR k.id = $2)
ORDER BY k.created_at DESC, k.id DESC
LIMIT $3 OFFSET $4
"#;

impl AgentAccessService {
    /// Issues a key for one live bundle of a live vault, with its consumer
    /// and its vault link, in one transaction. The secret is returned once.
    /// `caller_key_id` is the API key asking, if one is: the agent key is
    /// held to its networks and lifetime.
    pub async fn issue_key(
        &self,
        vault_id: &str,
        issuer_user_id: i32,
        request: IssueAgentKeyRequest,
        caller_key_id: Option<i32>,
    ) -> Result<(AgentKeyResponse, SecretString), AgentAccessError> {
        let db = |operation| move |e| AgentAccessError::database(operation, vault_id, e);
        // Asked before the transaction opens, so no lock is held while a
        // provider reads its store.
        let limits =
            self.credential_limits
                .limits()
                .await
                .map_err(|error| AgentAccessError::IssueKey {
                    name: request.name.clone(),
                    bundle_id: request.bundle_id.clone(),
                    source: error.into(),
                })?;
        let tx = self.db.begin().await.map_err(db("begin agent key issue"))?;
        // Serializes with vault retirement and bundle edits.
        vaults::Entity::find_by_id(vault_id)
            .filter(vaults::Column::RetiredAt.is_null())
            .lock_shared()
            .one(&tx)
            .await
            .map_err(db("lock vault"))?
            .ok_or_else(|| AgentAccessError::VaultNotFound {
                vault_id: vault_id.into(),
            })?;
        let bundle = bundles::Entity::find_by_id(&request.bundle_id)
            .filter(bundles::Column::VaultId.eq(vault_id))
            .filter(bundles::Column::RetiredAt.is_null())
            .lock_shared()
            .one(&tx)
            .await
            .map_err(db("read bundle"))?
            .ok_or_else(|| AgentAccessError::BundleNotFound {
                vault_id: vault_id.into(),
                bundle_id: request.bundle_id.clone(),
            })?;
        let (key, secret) = temps_auth::ApiKeyService::insert_agent_key(
            &tx,
            &limits,
            issuer_user_id,
            &request.name,
            &bundle.id,
            request.expires_at,
            caller_key_id,
        )
        .await
        .map_err(|source| AgentAccessError::IssueKey {
            name: request.name.clone(),
            bundle_id: bundle.id.clone(),
            source,
        })?;
        let consumer = Self::consumer_id(key.id);
        consumers::ActiveModel {
            id: Set(consumer.clone()),
            kind: Set("api_key".into()),
            sandbox_id: Set(None),
            api_key_id: Set(Some(key.id)),
            created_at: Set(Utc::now()),
        }
        .insert(&tx)
        .await
        .map_err(db("create agent key consumer"))?;
        links::ActiveModel {
            id: Set(format!("link_{}", uuid::Uuid::new_v4().simple())),
            vault_id: Set(vault_id.into()),
            project_id: Set(None),
            sandbox_id: Set(None),
            access_consumer_id: Set(Some(consumer)),
            created_at: Set(Utc::now()),
            revoked_at: Set(None),
        }
        .insert(&tx)
        .await
        .map_err(db("link agent key to vault"))?;
        tx.commit().await.map_err(db("commit agent key issue"))?;
        Ok((
            AgentKeyResponse {
                id: key.id,
                name: key.name,
                key_prefix: key.key_prefix,
                vault_id: vault_id.into(),
                bundle_id: bundle.id,
                bundle_name: bundle.name,
                active: key.is_active,
                expires_at: key.expires_at,
                last_used_at: key.last_used_at,
                live_sessions: 0,
                created_at: key.created_at,
            },
            secret,
        ))
    }

    /// The vault's agent keys, revoked ones included, newest first.
    pub async fn list_keys(
        &self,
        vault_id: &str,
        query: AgentKeyQuery,
    ) -> Result<AgentKeyList, AgentAccessError> {
        let page = temps_core::pagination::clamp_page(query.page);
        let page_size = temps_core::pagination::clamp_page_size(query.page_size);
        self.vault_exists(vault_id).await?;
        let rows = self
            .key_rows(vault_id, None, page_size, (page - 1) * page_size)
            .await?;
        let total = rows.first().map_or(0, |row| row.total.max(0) as u64);
        Ok(AgentKeyList {
            items: rows.into_iter().map(Into::into).collect(),
            total,
            page,
            page_size,
        })
    }

    /// Revokes a key of this vault. Its link, sessions and grants are
    /// revoked in the same transaction by the database, and the proxy cuts
    /// its connections before this returns. If the proxy cannot confirm the
    /// cut in time, the revocation still stands and
    /// [`AgentAccessError::KeyNotCut`] says so; revoking again changes
    /// nothing in storage and confirms the cut.
    pub async fn revoke_key(
        &self,
        vault_id: &str,
        api_key_id: i32,
    ) -> Result<AgentKeyResponse, AgentAccessError> {
        let db = |operation| move |e| AgentAccessError::database(operation, vault_id, e);
        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE api_keys SET is_active = false, updated_at = now() \
                 WHERE id = $1 AND is_active \
                   AND bundle_id IN (SELECT id FROM access_bundles WHERE vault_id = $2)",
                [api_key_id.into(), vault_id.into()],
            ))
            .await
            .map_err(db("revoke agent key"))?;
        let key = self
            .key_rows(vault_id, Some(api_key_id), 1, 0)
            .await?
            .pop()
            .ok_or_else(|| AgentAccessError::KeyNotFound {
                vault_id: vault_id.into(),
                api_key_id,
            })?;
        // Cut directly, not through a reconciliation: the revocation must not
        // depend on one completing. The reconciler is woken for the rest.
        let cut = self.gateway.cut_ended_sessions_of_key(api_key_id).await;
        self.gateway.wake();
        if let Err(source) = cut {
            return Err(AgentAccessError::KeyNotCut {
                vault_id: vault_id.into(),
                api_key_id,
                source,
            });
        }
        Ok(key.into())
    }

    async fn vault_exists(&self, vault_id: &str) -> Result<(), AgentAccessError> {
        vaults::Entity::find_by_id(vault_id)
            .filter(vaults::Column::RetiredAt.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(|e| AgentAccessError::database("read vault", vault_id, e))?
            .map(|_| ())
            .ok_or_else(|| AgentAccessError::VaultNotFound {
                vault_id: vault_id.into(),
            })
    }

    async fn key_rows(
        &self,
        vault_id: &str,
        api_key_id: Option<i32>,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<KeyRow>, AgentAccessError> {
        KeyRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            VAULT_KEYS,
            [
                vault_id.into(),
                api_key_id.into(),
                (limit as i64).into(),
                (offset as i64).into(),
            ],
        ))
        .all(self.db.as_ref())
        .await
        .map_err(|e| AgentAccessError::database("list agent keys", vault_id, e))
    }
}
