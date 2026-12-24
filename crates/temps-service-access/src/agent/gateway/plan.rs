// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the agent proxy enforces: every live agent session, read in one
//! consistent snapshot, turned into one binding per session.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use sea_orm::{
    AccessMode, DatabaseBackend, DatabaseConnection, EntityTrait, FromQueryResult, IsolationLevel,
    Statement, TransactionTrait,
};
use temps_core::{secret_string::SecretString, source_networks::AllowedSources, EncryptionService};
use temps_entities::sandbox_access_authorities as authorities;
use temps_service_access_runtime::MAX_WORKER_BINDINGS;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::authority::AuthorizedBinding;
use crate::tokenless::{
    BindingConsumer, BindingTarget, PrepareSession, PreparedBinding, SessionLabels,
    MAX_BINDING_GRANTS,
};
use crate::types::SandboxAccessPolicy;

/// One eligible grant of a live agent session.
#[derive(Debug, FromQueryResult)]
pub(super) struct AgentGrantRow {
    pub session_id: String,
    pub vault_id: String,
    pub consumer_id: String,
    pub project_id: Option<i32>,
    pub token_hash: String,
    pub api_key_id: i32,
    pub allowed_cidrs: Option<Vec<String>>,
    pub grant_id: String,
    pub service_id: String,
    pub service_version: i32,
    pub policy: serde_json::Value,
    pub max_ttl_seconds: i32,
    pub expires_at: DateTime<Utc>,
    pub credential_encrypted: Option<String>,
}

/// Every grant an agent session may still use: the session, its link, its
/// key and the key's issuer are all live, and each grant is the one approved
/// at session start, at the service version and policy it was approved for.
/// A grant whose service changed since is not enforced; renewal approves the
/// current version. Sessions are taken oldest first, so a session admitted
/// before the proxy filled up keeps its place.
const LIVE_AGENT_GRANTS: &str = r#"
SELECT s.id AS session_id, s.vault_id, s.access_consumer_id AS consumer_id, s.project_id,
       s.agent_token_hash AS token_hash, k.id AS api_key_id, k.allowed_cidrs,
       g.id AS grant_id, g.service_id, g.service_version, g.policy_snapshot AS policy, svc.max_ttl_seconds,
       g.expires_at, svc.credential_encrypted
FROM access_sessions s
JOIN access_vault_links l ON l.id = s.link_id AND l.revoked_at IS NULL
     AND l.access_consumer_id = s.access_consumer_id
JOIN access_consumers c ON c.id = s.access_consumer_id AND c.kind = 'api_key'
JOIN api_keys k ON k.id = c.api_key_id AND k.is_active AND k.bundle_id = s.bundle_id
     AND (k.expires_at IS NULL OR k.expires_at > now())
JOIN users u ON u.id = k.user_id AND u.deleted_at IS NULL
JOIN access_grants g ON g.id = ANY(s.grant_ids) AND g.access_consumer_id = s.access_consumer_id
     AND g.sandbox_id IS NULL
JOIN access_services svc ON svc.id = g.service_id
LEFT JOIN access_service_revisions rev ON rev.service_id = g.service_id AND rev.revision = g.service_version
WHERE s.consumer_kind = 'api_key' AND s.sandbox_id IS NULL AND s.agent_token_hash IS NOT NULL
  AND s.revoked_at IS NULL AND s.expires_at > now() + interval '1 second'
  AND g.revoked_at IS NULL AND g.expires_at > now() + interval '1 second'
  AND svc.enabled AND svc.version = g.service_version AND {current_policy}
  AND svc.policy->'github_repository' IS NULL AND svc.credential_encrypted IS NOT NULL
  AND EXISTS (SELECT 1 FROM user_roles ur JOIN roles role ON role.id = ur.role_id
              WHERE ur.user_id = k.user_id AND role.name = 'admin')
ORDER BY s.created_at, s.id, g.id
LIMIT $1
"#;

/// [`LIVE_AGENT_GRANTS`] with the check that each grant's approved policy is
/// still its service's: against the recorded revision once the access data
/// model's copy (ADR-131) is complete, and until then against the live
/// service when the copy has not recorded its revision yet, so a service
/// from before the upgrade is served like one saved after it.
fn live_agent_grants(copied: bool) -> String {
    let current_policy = if copied {
        "rev.policy = g.policy_snapshot"
    } else {
        "COALESCE(rev.policy, svc.policy) = g.policy_snapshot"
    };
    LIVE_AGENT_GRANTS.replace("{current_policy}", current_policy)
}

#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error("Cannot {operation} for the agent proxy: database operation failed")]
    Database {
        operation: &'static str,
        #[source]
        source: sea_orm::DbErr,
    },
    #[error("Agent proxy authority {boot_id} is missing or closed")]
    AuthorityMissing { boot_id: Uuid },
}

fn database(operation: &'static str) -> impl FnOnce(sea_orm::DbErr) -> PlanError {
    move |source| PlanError::Database { operation, source }
}

/// The authority row and the eligible grants, from one snapshot, so a
/// revocation that commits in between is seen by both or neither.
pub(super) async fn read(
    db: &DatabaseConnection,
    foundation_copy: &crate::foundation_copy::FoundationCopy,
    boot_id: Uuid,
) -> Result<(authorities::Model, Vec<AgentGrantRow>), PlanError> {
    let tx = db
        .begin_with_config(
            Some(IsolationLevel::RepeatableRead),
            Some(AccessMode::ReadOnly),
        )
        .await
        .map_err(database("begin agent snapshot"))?;
    // First in the snapshot, so "complete" is never newer than the rows.
    let copied = foundation_copy
        .complete(&tx)
        .await
        .map_err(database("read the access data copy's progress"))?;
    let authority = authorities::Entity::find_by_id(boot_id)
        .one(&tx)
        .await
        .map_err(database("read agent proxy authority"))?
        .filter(|row| row.closed_at.is_none())
        .ok_or(PlanError::AuthorityMissing { boot_id })?;
    let limit = (MAX_WORKER_BINDINGS * MAX_BINDING_GRANTS) as i64;
    let rows = AgentGrantRow::find_by_statement(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        live_agent_grants(copied),
        [limit.into()],
    ))
    .all(&tx)
    .await
    .map_err(database("read live agent grants"))?;
    tx.commit().await.map_err(database("end agent snapshot"))?;
    Ok((authority, rows))
}

/// The data plane binding ID of a session: the UUID in its ID, so the same
/// session keeps its binding across reconciliations.
pub(super) fn incarnation_of(session_id: &str) -> Option<Uuid> {
    let raw = session_id.strip_prefix("session_")?;
    Uuid::parse_str(raw).ok().filter(|id| !id.is_nil())
}

/// A session the proxy can serve, keyed by the hash of its token.
pub(super) struct PlannedSession {
    pub session_id: String,
    pub token_hash: String,
    pub api_key_id: i32,
    /// Where the key, and so its sessions, may be used from (ADR-137).
    pub sources: AllowedSources,
    pub binding: AuthorizedBinding,
}

/// Groups grants by session and prepares one binding each. A session whose
/// grants cannot be prepared (a stored credential that no longer decodes) is
/// left out and logged; the others still renew.
pub(super) fn prepare(
    rows: Vec<AgentGrantRow>,
    sdk_node_id: Uuid,
    version: u64,
    encryption: &EncryptionService,
    now: DateTime<Utc>,
) -> Vec<PlannedSession> {
    // The query returns each session's grants together, oldest session first.
    let mut grouped: Vec<(String, Vec<AgentGrantRow>)> = Vec::new();
    for row in rows {
        match grouped.last_mut() {
            Some((session_id, grants)) if *session_id == row.session_id => grants.push(row),
            _ => grouped.push((row.session_id.clone(), vec![row])),
        }
    }
    let mut planned = Vec::new();
    for (session_id, grants) in grouped {
        if planned.len() >= MAX_WORKER_BINDINGS {
            tracing::warn!(%session_id, limit = MAX_WORKER_BINDINGS, "Agent proxy is full; this session is not served until another ends");
            continue;
        }
        match prepare_session(&session_id, grants, sdk_node_id, version, encryption, now) {
            Ok(Some(session)) => planned.push(session),
            Ok(None) => {}
            Err(reason) => {
                tracing::warn!(%session_id, reason, "Agent session cannot be served by the proxy");
            }
        }
    }
    planned
}

fn prepare_session(
    session_id: &str,
    grants: Vec<AgentGrantRow>,
    sdk_node_id: Uuid,
    version: u64,
    encryption: &EncryptionService,
    now: DateTime<Utc>,
) -> Result<Option<PlannedSession>, &'static str> {
    let incarnation = incarnation_of(session_id).ok_or("session ID is not a session_ UUID")?;
    let Some(first) = grants.first() else {
        return Ok(None);
    };
    let token_hash = first.token_hash.clone();
    let api_key_id = first.api_key_id;
    let sources = AllowedSources::from_stored(first.allowed_cidrs.as_deref());
    let labels = SessionLabels {
        consumer_id: first.consumer_id.clone(),
        session_id: session_id.to_owned(),
        vault_id: first.vault_id.clone(),
        project_id: first.project_id,
    };
    let target = BindingTarget {
        project_id: first.project_id,
        consumer: BindingConsumer::ApiKey(first.api_key_id),
        incarnation_id: incarnation,
        node_id: sdk_node_id,
    };
    let mut requests = Vec::with_capacity(grants.len());
    let mut credentials = BTreeMap::new();
    for grant in grants.into_iter().take(MAX_BINDING_GRANTS) {
        let policy: SandboxAccessPolicy =
            serde_json::from_value(grant.policy).map_err(|_| "stored policy does not decode")?;
        let encrypted = grant
            .credential_encrypted
            .as_deref()
            .ok_or("stored credential is missing")?;
        let bytes = Zeroizing::new(
            encryption
                .decrypt(encrypted)
                .map_err(|_| "stored credential does not decrypt")?,
        );
        let value = std::str::from_utf8(&bytes).map_err(|_| "stored credential is not UTF-8")?;
        if !crate::tokenless::delivery::credential_text_is_sendable(policy.delivery.as_ref(), value)
        {
            return Err("stored credential cannot be sent in its configured format");
        }
        credentials.insert(grant.grant_id.clone(), SecretString::new(value));
        requests.push(PrepareSession {
            target: target.clone(),
            grant_id: grant.grant_id,
            service_id: grant.service_id,
            service_version: grant.service_version,
            policy,
            expires_at: grant.expires_at,
            max_ttl_seconds: grant.max_ttl_seconds,
        });
    }
    let plan = PreparedBinding::prepare_labelled(requests, version, now, Some(&labels))
        .map_err(|_| "grants cannot be prepared for the data plane")?;
    Ok(Some(PlannedSession {
        session_id: session_id.to_owned(),
        token_hash,
        api_key_id,
        sources,
        binding: AuthorizedBinding { plan, credentials },
    }))
}
