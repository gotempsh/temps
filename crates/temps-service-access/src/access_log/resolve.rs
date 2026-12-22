// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Grant → who and what. An event names a grant (through its rule); the
//! grant names the sandbox, project and service, and the access session that
//! holds it names the vault. One query per batch, and a bounded cache, since
//! a grant's resolution never changes.

use std::collections::{HashMap, HashSet};

use sea_orm::{ConnectionTrait, DatabaseBackend, FromQueryResult, Statement};

use super::error::AccessLogError;

/// Grants remembered before the cache is cleared. A grant ID is ~40 bytes
/// and its resolution under 200 (a rule marked `log_path` adds its prefixes,
/// usually a few dozen bytes), so this stays well under 2 MB in practice and
/// under 70 MB even if every cached rule logged 32 prefixes of 512 bytes.
pub const GRANT_CACHE_CAPACITY: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct GrantResolution {
    pub grant_id: String,
    /// The consumer holding the grant: a sandbox, or an agent's API key,
    /// which has no sandbox (ADR-132).
    pub consumer_id: Option<String>,
    pub sandbox_id: Option<i32>,
    pub project_id: Option<i32>,
    pub service_id: String,
    pub service_name: Option<String>,
    pub session_id: Option<String>,
    pub vault_id: Option<String>,
    /// The session holding the grant came through a vault linked to the
    /// sandbox itself, not to its project. Project members may not be able
    /// to see that vault or sandbox, so its alarms are not raised on the
    /// project.
    pub sandbox_link: bool,
    /// The path prefixes of the grant's rule, when that rule is marked
    /// `log_path`: a request it matched is stored with the rule's literal
    /// segments instead of a fully masked path. `None` for every other rule.
    pub logged_path_prefixes: Option<Vec<String>>,
}

/// One row per grant. `access_sessions.grant_ids` has no index, which is why
/// the writer caches what this returns; a grant held by no session (a
/// project assignment) still resolves, without a vault.
const RESOLVE_GRANTS: &str = "SELECT DISTINCT ON (g.id) g.id AS grant_id, \
     COALESCE(g.access_consumer_id, 'consumer_sandbox_' || g.sandbox_id) AS consumer_id, \
     g.sandbox_id, COALESCE(g.project_id, s.project_id) AS project_id, g.service_id, \
     svc.name AS service_name, s.id AS session_id, s.vault_id, \
     l.sandbox_id IS NOT NULL AS sandbox_link, \
     CASE WHEN g.policy_snapshot::jsonb->>'log_path' = 'true' THEN ARRAY( \
       SELECT jsonb_array_elements_text(g.policy_snapshot::jsonb->'path_prefixes')) \
     END AS logged_path_prefixes \
     FROM access_grants g \
     LEFT JOIN access_sessions s ON g.id = ANY(s.grant_ids) \
     LEFT JOIN access_vault_links l ON l.id = s.link_id \
     LEFT JOIN access_services svc ON svc.id = g.service_id \
     WHERE g.id = ANY($1) \
     ORDER BY g.id, s.created_at DESC NULLS LAST";

#[derive(FromQueryResult)]
struct LinkedSandbox {
    sandbox_id: i32,
}

/// Which of `sandbox_ids` have a vault linked to the sandbox itself (a live
/// link, not one to its project). Their refusals raise system alarms: most
/// refusals name no grant, so the grant cannot say how the vault is linked.
pub async fn sandboxes_with_own_vault<C: ConnectionTrait>(
    db: &C,
    sandbox_ids: Vec<i32>,
) -> Result<HashSet<i32>, AccessLogError> {
    let count = sandbox_ids.len();
    Ok(
        LinkedSandbox::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT DISTINCT sandbox_id FROM access_vault_links \
         WHERE sandbox_id = ANY($1) AND revoked_at IS NULL",
            [sandbox_ids.into()],
        ))
        .all(db)
        .await
        .map_err(|source| AccessLogError::SandboxLinks { count, source })?
        .into_iter()
        .map(|row| row.sandbox_id)
        .collect(),
    )
}

#[derive(Default)]
pub struct GrantCache {
    entries: HashMap<String, GrantResolution>,
}

impl GrantCache {
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// The cached resolutions of `grant_ids`; nothing is queried.
    pub fn cached<'a>(
        &self,
        grant_ids: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<String, GrantResolution> {
        grant_ids
            .into_iter()
            .filter_map(|id| self.entries.get(id).map(|row| (id.to_owned(), row.clone())))
            .collect()
    }

    /// Resolves `grant_ids`, querying only those not cached. A grant the
    /// database does not know is absent from the result and is not cached,
    /// so it is looked up again next time.
    pub async fn resolve<C: ConnectionTrait>(
        &mut self,
        db: &C,
        grant_ids: impl IntoIterator<Item = String>,
    ) -> Result<HashMap<String, GrantResolution>, AccessLogError> {
        let wanted: HashSet<String> = grant_ids.into_iter().collect();
        let mut resolved = HashMap::with_capacity(wanted.len());
        let mut missing = Vec::new();
        for id in wanted {
            match self.entries.get(&id) {
                Some(row) => {
                    resolved.insert(id, row.clone());
                }
                None => missing.push(id),
            }
        }
        if missing.is_empty() {
            return Ok(resolved);
        }
        let count = missing.len();
        let rows = GrantResolution::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            RESOLVE_GRANTS,
            [missing.into()],
        ))
        .all(db)
        .await
        .map_err(|source| AccessLogError::ResolveGrants { count, source })?;
        for row in rows {
            // Answered from the query, not the cache, which may be cleared
            // while this batch is added to it.
            resolved.insert(row.grant_id.clone(), row.clone());
            self.insert(row);
        }
        Ok(resolved)
    }

    fn insert(&mut self, row: GrantResolution) {
        if self.entries.len() >= GRANT_CACHE_CAPACITY {
            tracing::debug!(
                capacity = GRANT_CACHE_CAPACITY,
                "Vault access log grant cache is full; clearing it"
            );
            self.entries.clear();
        }
        self.entries.insert(row.grant_id.clone(), row);
    }
}
