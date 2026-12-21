// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Agent sessions: ordinary access sessions whose consumer is an agent key
//! (ADR-132 §2). A session pins the bundle version current when it starts,
//! holds one grant per service of that version, and lasts at most the
//! bundle's lifetime, each service's cap and the key's own expiry.

use std::collections::BTreeSet;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, Duration, SubsecRound, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseTransaction,
    EntityTrait, FromQueryResult, QueryFilter, QuerySelect, Set, Statement, TransactionTrait,
};
use temps_authz::AgentKeyCredential;
use temps_entities::{
    access_bundles as bundles, access_grants as grants, access_sessions as sessions,
    access_vault_links as links, access_vaults as vaults, api_keys,
};
use uuid::Uuid;

use super::error::UnservedCleanup;
use super::gateway::{token_hash, LISTENER_SERVER_NAME};
use super::types::{
    AgentPlaceholder, AgentProxyEndpoint, AgentSessionResponse, AgentSessionService,
    StartAgentSessionRequest,
};
use super::{
    AgentAccessError, AgentAccessService, MAX_LIVE_SESSIONS, MAX_SESSIONS_PER_KEY,
    MIN_SESSION_SECONDS, PLACEHOLDER_VALUE, SESSION_TOKEN_PREFIX,
};
use crate::types::{AccessServiceProvider, SandboxAccessPolicy};

/// Variables `temps vault run` sets or removes itself; a placeholder must
/// not replace them.
const RESERVED_ENV: &[&str] = &[
    "TEMPS_API_KEY",
    "TEMPS_URL",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "NODE_USE_ENV_PROXY",
];
const MAX_ENV_NAMES: usize = 16;
/// Tries at ending a session the proxy did not serve, before it is reported
/// pending.
const UNSERVED_END_ATTEMPTS: u32 = 4;

#[cfg(test)]
thread_local! {
    /// Tests: nanoseconds added to the clock, as a Linux clock reads them,
    /// so the truncation below is exercised on any host.
    pub(crate) static CLOCK_EXTRA_NANOS: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// The current time at the precision PostgreSQL stores, microseconds, so
/// the expiry a session start reports (in its response, or in a 503 when
/// ending it is still pending) is the one its row holds.
fn stored_now() -> DateTime<Utc> {
    let now = Utc::now();
    #[cfg(test)]
    let now = now + Duration::nanoseconds(CLOCK_EXTRA_NANOS.with(std::cell::Cell::get));
    now.trunc_subsecs(6)
}

/// One service of the pinned bundle revision, as it is now.
#[derive(Debug, FromQueryResult)]
struct BundleService {
    bundle_name: String,
    bundle_ttl: i32,
    service_id: String,
    service_name: String,
    service_version: i32,
    enabled: bool,
    max_ttl_seconds: i32,
    has_credential: bool,
    github: bool,
    policy: Option<serde_json::Value>,
}

/// The pinned revision's services, locked against edits until commit.
const BUNDLE_SERVICES: &str = r#"
SELECT br.name AS bundle_name, COALESCE(br.ttl_seconds, b.ttl_seconds) AS bundle_ttl,
       svc.id AS service_id, svc.name AS service_name, svc.version AS service_version,
       svc.enabled, svc.max_ttl_seconds, svc.credential_encrypted IS NOT NULL AS has_credential,
       svc.policy->'github_repository' IS NOT NULL AS github, rev.policy
FROM access_bundles b
JOIN access_bundle_revisions br ON br.bundle_id = b.id AND br.revision = b.version
JOIN access_bundle_revision_services brs ON brs.bundle_id = br.bundle_id AND brs.revision = br.revision
JOIN access_services svc ON svc.id = brs.service_id
LEFT JOIN access_service_revisions rev ON rev.service_id = svc.id AND rev.revision = svc.version
WHERE b.id = $1
ORDER BY svc.id
FOR SHARE OF svc
"#;

/// The same, until the access data model's copy (ADR-131) completes: a
/// bundle or service from before the upgrade may have no revision yet, so
/// the bundle's services come from its `service_ids`, which phase 2 keeps
/// exact, and a service without a recorded revision answers with its live
/// policy, as every pre-copy reader does.
const BUNDLE_SERVICES_BEFORE_COPY: &str = r#"
SELECT COALESCE(br.name, b.name) AS bundle_name, COALESCE(br.ttl_seconds, b.ttl_seconds) AS bundle_ttl,
       svc.id AS service_id, svc.name AS service_name, svc.version AS service_version,
       svc.enabled, svc.max_ttl_seconds, svc.credential_encrypted IS NOT NULL AS has_credential,
       svc.policy->'github_repository' IS NOT NULL AS github, COALESCE(rev.policy, svc.policy) AS policy
FROM access_bundles b
LEFT JOIN access_bundle_revisions br ON br.bundle_id = b.id AND br.revision = b.version
JOIN access_services svc ON svc.id = ANY(b.service_ids)
LEFT JOIN access_service_revisions rev ON rev.service_id = svc.id AND rev.revision = svc.version
WHERE b.id = $1
ORDER BY svc.id
FOR SHARE OF svc
"#;

/// What a key is allowed to do now, read under a share lock so a
/// concurrent revocation waits for this transaction and then revokes what
/// it created.
struct LiveKey {
    id: i32,
    issuer: i32,
    bundle_id: String,
    expires_at: Option<DateTime<Utc>>,
}

impl AgentAccessService {
    /// Starts a session of the calling key's bundle.
    pub async fn start_session(
        &self,
        api_key_id: i32,
        credential: &AgentKeyCredential,
        bundle_id: &str,
        request: StartAgentSessionRequest,
    ) -> Result<AgentSessionResponse, AgentAccessError> {
        self.open_session(api_key_id, credential, bundle_id, None, request)
            .await
    }

    /// Starts the session that replaces `session_id`, at the bundle's
    /// current version. The old session keeps serving the connections it
    /// has until it expires, so renewal never cuts a streamed response, or
    /// until the new one is renewed in turn: renewing a session ends the one
    /// it replaced, so a chain of renewals holds at most two live sessions.
    /// Refused once the key is revoked or expired, or the old session ended.
    ///
    /// A session has at most one live replacement. Renewing it again (a
    /// retry whose first response was lost) ends the replacement the earlier
    /// renewal made, whose token its caller never received, in the same
    /// transaction that records the new one.
    pub async fn renew_session(
        &self,
        api_key_id: i32,
        credential: &AgentKeyCredential,
        bundle_id: &str,
        session_id: &str,
        request: StartAgentSessionRequest,
    ) -> Result<AgentSessionResponse, AgentAccessError> {
        self.open_session(api_key_id, credential, bundle_id, Some(session_id), request)
            .await
    }

    async fn open_session(
        &self,
        api_key_id: i32,
        credential: &AgentKeyCredential,
        bundle_id: &str,
        renewing: Option<&str>,
        request: StartAgentSessionRequest,
    ) -> Result<AgentSessionResponse, AgentAccessError> {
        let names = requested_env(&request.env)?;
        let endpoint = self.proxy_endpoint().await?;
        let ca_certificate_pem =
            self.gateway
                .interception_ca_pem()
                .await
                .map_err(|e| AgentAccessError::Gateway {
                    operation: "register its worker",
                    reason: e.to_string(),
                })?;
        let id = format!("session_{}", Uuid::new_v4().simple());
        let db = |operation| {
            let id = id.clone();
            move |e| AgentAccessError::database(operation, id, e)
        };
        let tx = self.db.begin().await.map_err(db("begin agent session"))?;
        // One session start at a time, so the live-session caps hold.
        tx.execute(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock(hashtext('temps_vault_agent_sessions'))",
        ))
        .await
        .map_err(db("serialize agent session starts"))?;
        // Read before the rows it qualifies, so "complete" is never newer
        // than what this transaction reads.
        let copied = self
            .foundation_copy
            .complete(&tx)
            .await
            .map_err(db("read the access data copy's progress"))?;
        let key = Self::live_key(&tx, api_key_id, credential, bundle_id).await?;
        let consumer = Self::consumer_id(key.id);
        if let Some(previous) = renewing {
            Self::require_live_session(&tx, &consumer, api_key_id, previous).await?;
        }
        let link = links::Entity::find()
            .filter(links::Column::AccessConsumerId.eq(consumer.as_str()))
            .filter(links::Column::RevokedAt.is_null())
            .one(&tx)
            .await
            .map_err(db("read agent key link"))?
            .ok_or(AgentAccessError::LinkRevoked { api_key_id })?;
        let vault = vaults::Entity::find_by_id(&link.vault_id)
            .filter(vaults::Column::RetiredAt.is_null())
            .lock_shared()
            .one(&tx)
            .await
            .map_err(db("lock vault"))?
            .ok_or_else(|| AgentAccessError::VaultNotFound {
                vault_id: link.vault_id.clone(),
            })?;
        let bundle = bundles::Entity::find_by_id(&key.bundle_id)
            .filter(bundles::Column::VaultId.eq(vault.id.as_str()))
            .filter(bundles::Column::RetiredAt.is_null())
            .lock_shared()
            .one(&tx)
            .await
            .map_err(db("lock bundle"))?
            .ok_or_else(|| AgentAccessError::BundleNotFound {
                vault_id: vault.id.clone(),
                bundle_id: key.bundle_id.clone(),
            })?;
        let services = BundleService::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            if copied {
                BUNDLE_SERVICES
            } else {
                BUNDLE_SERVICES_BEFORE_COPY
            },
            [bundle.id.clone().into()],
        ))
        .all(&tx)
        .await
        .map_err(db("read bundle services"))?;
        let Some(first) = services.first() else {
            return Err(AgentAccessError::validation(
                "bundle_id",
                format!("bundle {} holds no services", bundle.id),
            ));
        };
        let bundle_name = first.bundle_name.clone();
        let now = stored_now();
        let mut seconds = i64::from(first.bundle_ttl);
        let mut selected = Vec::with_capacity(services.len());
        for service in services {
            let unsupported = |reason| AgentAccessError::UnsupportedService {
                bundle_id: bundle.id.clone(),
                service_id: service.service_id.clone(),
                reason,
            };
            if !service.enabled {
                return Err(unsupported("the service is disabled"));
            }
            if service.github {
                return Err(unsupported(
                    "GitHub repository services use the host's GitHub connection, which agents outside Temps cannot use yet",
                ));
            }
            if !service.has_credential {
                return Err(unsupported("the service has no stored credential"));
            }
            let policy_json = service.policy.clone().ok_or_else(|| {
                unsupported("the service's current version has no recorded revision")
            })?;
            let policy: SandboxAccessPolicy = serde_json::from_value(policy_json.clone())
                .map_err(|_| unsupported("the service's recorded policy does not decode"))?;
            seconds = seconds.min(i64::from(service.max_ttl_seconds));
            selected.push((service, policy_json, policy));
        }
        let mut expires_at = now + Duration::seconds(seconds);
        if let Some(key_expiry) = key.expires_at {
            expires_at = expires_at.min(key_expiry);
        }
        if expires_at - now < Duration::seconds(MIN_SESSION_SECONDS) {
            return Err(AgentAccessError::validation(
                "expires_at",
                "the session would last under a minute: the key is about to expire, or the bundle's lifetime is too short",
            ));
        }
        let mut superseded = Vec::new();
        if let Some(previous) = renewing {
            Self::end_replaced_session(&tx, &consumer, previous, now).await?;
            superseded = Self::end_earlier_replacements(&tx, &consumer, previous, now).await?;
        }
        Self::check_capacity(&tx, &consumer, api_key_id, renewing).await?;
        let mut grant_ids = Vec::with_capacity(selected.len());
        let mut session_services = Vec::with_capacity(selected.len());
        let mut providers = Vec::new();
        for (service, policy_json, policy) in &selected {
            let grant_id = format!("grant_{}", Uuid::new_v4().simple());
            grants::ActiveModel {
                id: Set(grant_id.clone()),
                project_id: Set(vault.project_id),
                service_id: Set(service.service_id.clone()),
                assignment_id: Set(None),
                sandbox_id: Set(None),
                service_version: Set(service.service_version),
                policy_snapshot: Set(policy_json.clone()),
                created_by: Set(Some(key.issuer)),
                version: Set(1),
                created_at: Set(now),
                expires_at: Set(expires_at),
                revoked_at: Set(None),
                access_consumer_id: Set(Some(consumer.clone())),
            }
            .insert(&tx)
            .await
            .map_err(db("create agent session grant"))?;
            grant_ids.push(grant_id);
            providers.extend(policy.provider.clone());
            session_services.push(AgentSessionService {
                id: service.service_id.clone(),
                name: service.service_name.clone(),
                origin: policy.origin.clone(),
                provider: policy.provider.clone(),
            });
        }
        let placeholders = placeholders(names, &providers);
        let token = new_token();
        let consent = serde_json::json!({
            "agent_key": key.id,
            "renews": renewing,
            "bundle_version": bundle.version,
            "services": selected
                .iter()
                .map(|(s, _, _)| serde_json::json!({"id": s.service_id, "version": s.service_version}))
                .collect::<Vec<_>>(),
            "env": placeholders.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
        });
        sessions::ActiveModel {
            id: Set(id.clone()),
            project_id: Set(vault.project_id),
            vault_id: Set(vault.id.clone()),
            link_id: Set(Some(link.id)),
            legacy_project_link: Set(false),
            bundle_id: Set(bundle.id.clone()),
            bundle_name: Set(bundle_name),
            bundle_version: Set(bundle.version),
            consumer_kind: Set("api_key".into()),
            consumer_id: Set(consumer.clone()),
            sandbox_id: Set(None),
            agent_token_hash: Set(Some(token_hash(&token))),
            created_by: Set(Some(key.issuer)),
            consent: Set(consent),
            grant_ids: Set(grant_ids),
            created_at: Set(now),
            expires_at: Set(expires_at),
            revoked_at: Set(None),
            access_consumer_id: Set(Some(consumer)),
        }
        .insert(&tx)
        .await
        .map_err(db("create agent session"))?;
        tx.commit().await.map_err(db("commit agent session"))?;
        // An earlier replacement this renewal superseded stops being served
        // now; the reconciliation below drops it too if this cannot.
        for (session_id, token_hash) in &superseded {
            if let Err(error) = self
                .gateway
                .retire_session(session_id, token_hash.as_deref())
                .await
            {
                tracing::warn!(%session_id, %error, "Agent proxy did not cut a superseded replacement at once; the next reconciliation does");
            }
        }
        // Answer only for a session the proxy serves: the caller starts its
        // command, or moves to the replacement, on this response.
        let applied = self.gateway.apply_now().await;
        if self.gateway.route(&token_hash(&token)).is_none() {
            let reason = match applied {
                Err(error) => super::error::NotServed::Apply(error),
                Ok(()) => super::error::NotServed::NoRoom,
            };
            tracing::warn!(session_id = %id, %reason, "Agent proxy did not serve a new session; ending it");
            // Ended so it holds no grants or capacity. The renewed session,
            // if any, keeps serving.
            let cleanup = self.end_unserved_session(api_key_id, &id, expires_at).await;
            return Err(AgentAccessError::SessionNotServed {
                session_id: id,
                bundle_version: bundle.version,
                reason,
                cleanup,
            });
        }
        Ok(AgentSessionResponse {
            session_id: id,
            token,
            expires_at,
            vault_id: vault.id,
            bundle_id: bundle.id,
            bundle_version: bundle.version,
            proxy: endpoint,
            ca_certificate_pem,
            placeholders,
            services: session_services,
        })
    }

    /// Ends one of the key's sessions and its grants, and cuts its
    /// connections. Ending an ended session changes nothing in storage, and
    /// cuts again what the proxy may still serve.
    pub async fn end_session(
        &self,
        api_key_id: i32,
        session_id: &str,
    ) -> Result<(), AgentAccessError> {
        let consumer = Self::consumer_id(api_key_id);
        let db = |operation| move |e| AgentAccessError::database(operation, session_id, e);
        let tx = self
            .db
            .begin()
            .await
            .map_err(db("begin ending agent session"))?;
        // The key row first, as starting and renewing do: rotating the key
        // or shortening its expiry updates that row before its trigger
        // touches the grants and then the sessions, so taking the session
        // first would lock the two in the opposite order and deadlock.
        api_keys::Entity::find_by_id(api_key_id)
            .lock_shared()
            .one(&tx)
            .await
            .map_err(db("lock agent key"))?;
        let session = sessions::Entity::find_by_id(session_id)
            .filter(sessions::Column::AccessConsumerId.eq(consumer.as_str()))
            .lock_exclusive()
            .one(&tx)
            .await
            .map_err(db("lock agent session"))?
            .ok_or_else(|| AgentAccessError::SessionNotFound {
                session_id: session_id.into(),
                api_key_id,
            })?;
        if session.revoked_at.is_none() {
            let now = Utc::now();
            tx.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE access_grants SET revoked_at = $1, version = version + 1 \
                 WHERE id = ANY($2) AND access_consumer_id = $3 AND revoked_at IS NULL",
                [
                    now.into(),
                    session.grant_ids.clone().into(),
                    consumer.clone().into(),
                ],
            ))
            .await
            .map_err(db("revoke agent session grants"))?;
            tx.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE access_sessions SET revoked_at = $1 WHERE id = $2 AND revoked_at IS NULL",
                [now.into(), session_id.into()],
            ))
            .await
            .map_err(db("end agent session"))?;
        }
        tx.commit()
            .await
            .map_err(db("commit ending agent session"))?;
        // Cut it directly, also when it had already ended: a repeated end
        // confirms the connections are closed.
        self.gateway
            .retire_session(session_id, session.agent_token_hash.as_deref())
            .await
            .map_err(|source| AgentAccessError::SessionNotCut {
                session_id: session_id.into(),
                source,
            })
    }

    /// Ends a session the proxy did not serve, retrying an end that failed
    /// before it committed (a database error) a bounded number of times.
    /// Reports it pending if it still did not commit: the session then stays
    /// live, though no caller holds its token, until it expires.
    async fn end_unserved_session(
        &self,
        api_key_id: i32,
        session_id: &str,
        expires_at: DateTime<Utc>,
    ) -> UnservedCleanup {
        let retry = temps_core::retry::RetryConfig::new(UNSERVED_END_ATTEMPTS)
            .with_base_delay(std::time::Duration::from_millis(100))
            .with_max_delay(std::time::Duration::from_secs(1));
        let ended = retry
            .retry_if(
                || self.end_session(api_key_id, session_id),
                |error| matches!(error, AgentAccessError::Database { .. }),
            )
            .await;
        match ended {
            Ok(()) => UnservedCleanup::Ended,
            // Committed; the proxy drops it at its next pass. It was not
            // routed when checked, so nothing used it.
            Err(AgentAccessError::SessionNotCut { .. }) => UnservedCleanup::Ended,
            Err(error) => {
                tracing::error!(%session_id, api_key_id, %error, %expires_at, "Could not end an agent session the proxy did not serve; it stays live, unused, until it expires");
                UnservedCleanup::Pending { expires_at }
            }
        }
    }

    async fn live_key(
        tx: &DatabaseTransaction,
        api_key_id: i32,
        credential: &AgentKeyCredential,
        bundle_id: &str,
    ) -> Result<LiveKey, AgentAccessError> {
        let key = api_keys::Entity::find_by_id(api_key_id)
            .lock_shared()
            .one(tx)
            .await
            .map_err(|e| AgentAccessError::database("lock agent key", api_key_id.to_string(), e))?
            .ok_or(AgentAccessError::KeyInactive { api_key_id })?;
        let expired = key.expires_at.is_some_and(|at| at <= Utc::now());
        if !key.is_active || expired {
            return Err(AgentAccessError::KeyInactive { api_key_id });
        }
        // A rotation updates this row, so it either committed
        // before this read, and the secret differs, or waits for this
        // session and then ends it with the key's other sessions.
        if !credential.is_current(&key.key_hash) {
            return Err(AgentAccessError::KeyRotated { api_key_id });
        }
        // The middleware read the bundle from the same row; a mismatch means
        // the row changed under this request.
        match key.bundle_id {
            Some(bundle) if bundle == bundle_id => Ok(LiveKey {
                id: key.id,
                issuer: key.user_id,
                bundle_id: bundle,
                expires_at: key.expires_at,
            }),
            _ => Err(AgentAccessError::KeyInactive { api_key_id }),
        }
    }

    async fn require_live_session(
        tx: &DatabaseTransaction,
        consumer: &str,
        api_key_id: i32,
        session_id: &str,
    ) -> Result<(), AgentAccessError> {
        let session = sessions::Entity::find_by_id(session_id)
            .filter(sessions::Column::AccessConsumerId.eq(consumer))
            .one(tx)
            .await
            .map_err(|e| AgentAccessError::database("read renewed session", session_id, e))?
            .ok_or_else(|| AgentAccessError::SessionNotFound {
                session_id: session_id.into(),
                api_key_id,
            })?;
        if session.revoked_at.is_some() || session.expires_at <= Utc::now() {
            return Err(AgentAccessError::SessionEnded {
                session_id: session_id.into(),
            });
        }
        Ok(())
    }

    /// Ends, with its grants, the session `renewed` itself replaced, if it is
    /// still live. By the time the agent renews again (three quarters into
    /// the lifetime) that session has normally expired; ending it bounds a
    /// chain of renewals, however fast, to two live sessions.
    async fn end_replaced_session(
        tx: &DatabaseTransaction,
        consumer: &str,
        renewed: &str,
        now: DateTime<Utc>,
    ) -> Result<(), AgentAccessError> {
        tx.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "WITH ended AS ( \
               UPDATE access_sessions SET revoked_at = $1 \
               WHERE access_consumer_id = $3 AND revoked_at IS NULL AND expires_at > $1 \
                 AND id = (SELECT consent->>'renews' FROM access_sessions \
                           WHERE id = $2 AND access_consumer_id = $3) \
               RETURNING grant_ids) \
             UPDATE access_grants SET revoked_at = $1, version = version + 1 \
             WHERE id IN (SELECT unnest(grant_ids) FROM ended) \
               AND access_consumer_id = $3 AND revoked_at IS NULL",
            [now.into(), renewed.into(), consumer.into()],
        ))
        .await
        .map_err(|e| {
            AgentAccessError::database("end the session a renewed session replaced", renewed, e)
        })?;
        Ok(())
    }

    /// Ends, with their grants, the live replacements an earlier renewal of
    /// `renewed` made: a renewal retried after its response was lost must
    /// leave one replacement, not two. Every renewal runs under the session
    /// advisory lock, so no other renewal of `renewed` interleaves between
    /// this and the insert of the new replacement. Returns the ended
    /// sessions and their token hashes, for the proxy to cut.
    async fn end_earlier_replacements(
        tx: &DatabaseTransaction,
        consumer: &str,
        renewed: &str,
        now: DateTime<Utc>,
    ) -> Result<Vec<(String, Option<String>)>, AgentAccessError> {
        #[derive(FromQueryResult)]
        struct Ended {
            id: String,
            agent_token_hash: Option<String>,
        }
        let ended = Ended::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "WITH ended AS ( \
               UPDATE access_sessions SET revoked_at = $1 \
               WHERE access_consumer_id = $3 AND consumer_kind = 'api_key' \
                 AND revoked_at IS NULL AND consent->>'renews' = $2 \
               RETURNING id, grant_ids, agent_token_hash), \
             grants AS ( \
               UPDATE access_grants SET revoked_at = $1, version = version + 1 \
               WHERE id IN (SELECT unnest(grant_ids) FROM ended) \
                 AND access_consumer_id = $3 AND revoked_at IS NULL) \
             SELECT id, agent_token_hash FROM ended",
            [now.into(), renewed.into(), consumer.into()],
        ))
        .all(tx)
        .await
        .map_err(|e| {
            AgentAccessError::database(
                "end an earlier replacement of a renewed session",
                renewed,
                e,
            )
        })?;
        for session in &ended {
            tracing::info!(session_id = %session.id, renewed, "Renewal retried; ended the replacement the earlier renewal made");
        }
        Ok(ended
            .into_iter()
            .map(|session| (session.id, session.agent_token_hash))
            .collect())
    }

    /// Refuses a session past the per-key or the instance cap. Per key, a
    /// session another live session renewed is on its way out (it only
    /// finishes the connections it has), so it does not count, and neither
    /// does the one being renewed now: a renewal at the cap still goes
    /// through. A chain holds at most two live sessions
    /// ([`Self::end_replaced_session`]), so a key has at most twice its cap.
    /// The instance cap counts every live session, renewed or not: the proxy
    /// serves that many, and a session it would not serve is never issued.
    async fn check_capacity(
        tx: &DatabaseTransaction,
        consumer: &str,
        api_key_id: i32,
        renewing: Option<&str>,
    ) -> Result<(), AgentAccessError> {
        #[derive(FromQueryResult)]
        struct Live {
            own: i64,
            all: i64,
        }
        let live = Live::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "WITH live AS ( \
               SELECT id, access_consumer_id, consent->>'renews' AS renews \
               FROM access_sessions WHERE consumer_kind = 'api_key' \
                 AND revoked_at IS NULL AND expires_at > now()) \
             SELECT count(*) FILTER ( \
                      WHERE access_consumer_id = $1 AND id IS DISTINCT FROM $2 \
                        AND id NOT IN (SELECT renews FROM live WHERE renews IS NOT NULL)) AS own, \
                    count(*) AS all \
             FROM live",
            [consumer.into(), renewing.map(str::to_owned).into()],
        ))
        .one(tx)
        .await
        .map_err(|e| AgentAccessError::database("count live agent sessions", consumer, e))?
        .unwrap_or(Live { own: 0, all: 0 });
        if live.own >= MAX_SESSIONS_PER_KEY {
            return Err(AgentAccessError::TooManyKeySessions {
                api_key_id,
                live: live.own,
            });
        }
        if live.all >= MAX_LIVE_SESSIONS {
            return Err(AgentAccessError::ProxyFull { live: live.all });
        }
        Ok(())
    }
}

/// A session token: the prefix and 256 random bits.
fn new_token() -> String {
    let mut bytes = zeroize::Zeroizing::new([0u8; 32]);
    rand08::RngCore::fill_bytes(&mut rand08::rngs::OsRng, &mut *bytes);
    format!("{SESSION_TOKEN_PREFIX}{}", URL_SAFE_NO_PAD.encode(*bytes))
}

/// Validated, de-duplicated variable names the agent asked for.
fn requested_env(names: &[String]) -> Result<BTreeSet<String>, AgentAccessError> {
    if names.len() > MAX_ENV_NAMES {
        return Err(AgentAccessError::validation(
            "env",
            format!("at most {MAX_ENV_NAMES} variables"),
        ));
    }
    let mut valid = BTreeSet::new();
    for name in names {
        let well_formed = !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
            && name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
        if !well_formed {
            return Err(AgentAccessError::validation(
                "env",
                format!("{name:?} is not an upper-case environment variable name"),
            ));
        }
        if RESERVED_ENV.contains(&name.as_str()) {
            return Err(AgentAccessError::validation(
                "env",
                format!("{name} is set by temps vault run itself"),
            ));
        }
        valid.insert(name.clone());
    }
    Ok(valid)
}

/// The variable a provider's own SDK reads its credential from.
fn provider_env(provider: &AccessServiceProvider) -> &'static str {
    match provider {
        AccessServiceProvider::Anthropic => "ANTHROPIC_API_KEY",
        AccessServiceProvider::Openai => "OPENAI_API_KEY",
        AccessServiceProvider::Mistral => "MISTRAL_API_KEY",
        AccessServiceProvider::Groq => "GROQ_API_KEY",
        AccessServiceProvider::Github => "GITHUB_TOKEN",
        AccessServiceProvider::Gitlab => "GITLAB_TOKEN",
        AccessServiceProvider::Stripe => "STRIPE_API_KEY",
        AccessServiceProvider::Resend => "RESEND_API_KEY",
        AccessServiceProvider::Sendgrid => "SENDGRID_API_KEY",
        AccessServiceProvider::Vercel => "VERCEL_TOKEN",
        AccessServiceProvider::Netlify => "NETLIFY_AUTH_TOKEN",
    }
}

fn placeholders(
    mut names: BTreeSet<String>,
    providers: &[AccessServiceProvider],
) -> Vec<AgentPlaceholder> {
    names.extend(providers.iter().map(|p| provider_env(p).to_owned()));
    names
        .into_iter()
        .map(|name| AgentPlaceholder {
            name,
            value: PLACEHOLDER_VALUE.into(),
        })
        .collect()
}

impl AgentAccessService {
    /// Where agents connect, or why they cannot.
    pub(super) async fn proxy_endpoint(&self) -> Result<AgentProxyEndpoint, AgentAccessError> {
        let settings =
            self.config
                .get_settings()
                .await
                .map_err(|source| AgentAccessError::Settings {
                    operation: "starting an agent session",
                    source,
                })?;
        let proxy = settings.vault_agent_proxy;
        if !proxy.enabled {
            return Err(AgentAccessError::ProxyDisabled);
        }
        let Some(port) = self.gateway.supervisor().listening_port() else {
            return Err(AgentAccessError::Gateway {
                operation: "accept agents",
                reason: "its listener is not running; see Settings, Vault agent proxy".into(),
            });
        };
        let host = super::proxy_settings::effective_host(
            &proxy.public_host,
            settings.external_url.as_deref(),
        )
        .ok_or_else(|| AgentAccessError::Gateway {
            operation: "tell agents where to connect",
            reason: "no public host is set and the external URL has none".into(),
        })?;
        Ok(AgentProxyEndpoint {
            host,
            port,
            server_name: LISTENER_SERVER_NAME.into(),
            certificate_pem: self.gateway.listener_certificate_pem().to_owned(),
        })
    }
}

#[cfg(test)]
mod tests;
