// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Resolved events and how they are written: one multi-row insert per
//! batch, idempotent on `(event_id, at)`.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sea_orm::{sea_query::OnConflict, ConnectionTrait, EntityTrait, Set};
use temps_entities::vault_access_events;
use temps_service_access_runtime::AuditOutcome;
use uuid::Uuid;

use super::{
    error::AccessLogError,
    event::{
        api_key_consumer_id, path_with_rule_literals, sandbox_consumer_id, AccessEvent,
        DROPPED_ACTION,
    },
    resolve::GrantResolution,
};

/// An event with the sandbox, project, session, service and vault its grant
/// resolved to. The grant is authoritative; the binding's labels and scope
/// fill in for events that match no grant (a request no rule allowed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEvent {
    pub event: AccessEvent,
    pub consumer_id: Option<String>,
    pub project_id: Option<i32>,
    pub sandbox_id: Option<i32>,
    pub session_id: Option<String>,
    pub service_id: Option<String>,
    pub service_name: Option<String>,
    pub vault_id: Option<String>,
    /// Through a vault linked to the sandbox itself
    /// ([`GrantResolution::sandbox_link`]), or a refusal by a sandbox that
    /// has one: its alarms are system alarms.
    pub sandbox_link: bool,
}

impl StoredEvent {
    pub fn resolve(event: AccessEvent, grants: &HashMap<String, GrantResolution>) -> Self {
        let grant = event.grant_id.as_ref().and_then(|id| grants.get(id));
        let sandbox_id = grant.map_or(event.sandbox_id, |g| g.sandbox_id);
        let mut event = event;
        // A rule marked `log_path` keeps its own literal segments; every
        // other path stays fully masked. The raw path goes no further.
        if let (Some(prefixes), Some(raw)) = (
            grant.and_then(|g| g.logged_path_prefixes.as_deref()),
            event.raw_path.as_ref(),
        ) {
            if let Some(path) = path_with_rule_literals(raw.as_str(), prefixes) {
                event.path = Some(path);
            }
        }
        event.raw_path = None;
        let consumer_id = match grant {
            Some(grant) => grant.consumer_id.clone(),
            None => event
                .sandbox_id
                .map(sandbox_consumer_id)
                .or_else(|| event.api_key_id.map(api_key_consumer_id)),
        };
        Self {
            consumer_id,
            project_id: grant.map_or(event.project_id, |g| g.project_id),
            sandbox_id,
            session_id: grant.map_or_else(|| event.session_id.clone(), |g| g.session_id.clone()),
            service_id: grant.map(|g| g.service_id.clone()),
            service_name: grant.and_then(|g| g.service_name.clone()),
            vault_id: grant.map_or_else(|| event.vault_id.clone(), |g| g.vault_id.clone()),
            sandbox_link: grant.is_some_and(|g| g.sandbox_link),
            event,
        }
    }

    pub fn into_model(self) -> vault_access_events::ActiveModel {
        let event = self.event;
        vault_access_events::ActiveModel {
            at: Set(event.at),
            event_id: Set(event.event_id),
            action: Set(event.action),
            outcome: Set(event.outcome.as_str().to_owned()),
            consumer_id: Set(self.consumer_id),
            project_id: Set(self.project_id),
            sandbox_id: Set(self.sandbox_id),
            session_id: Set(self.session_id),
            grant_id: Set(event.grant_id),
            service_id: Set(self.service_id),
            vault_id: Set(self.vault_id),
            method: Set(event.method),
            host: Set(event.host),
            path: Set(event.path),
            status: Set(event.status),
            duration_ms: Set(event.duration_ms),
            detail: Set(serde_json::Value::Object(
                event
                    .detail
                    .into_iter()
                    .map(|(key, value)| (key, value.into()))
                    .collect(),
            )),
        }
    }
}

/// The row that stands in for events the writer could not record.
pub fn gap_marker(dropped: u64, at: DateTime<Utc>) -> vault_access_events::ActiveModel {
    let mut detail = serde_json::Map::new();
    detail.insert("dropped_events".into(), dropped.into());
    detail.insert(
        "reason".into(),
        "the access log writer was saturated or could not reach the database; these events \
         were not recorded"
            .into(),
    );
    vault_access_events::ActiveModel {
        at: Set(at),
        event_id: Set(Uuid::new_v4().to_string()),
        action: Set(DROPPED_ACTION.to_owned()),
        outcome: Set(AuditOutcome::Failure.as_str().to_owned()),
        consumer_id: Set(None),
        project_id: Set(None),
        sandbox_id: Set(None),
        session_id: Set(None),
        grant_id: Set(None),
        service_id: Set(None),
        vault_id: Set(None),
        method: Set(None),
        host: Set(None),
        path: Set(None),
        status: Set(None),
        duration_ms: Set(None),
        detail: Set(serde_json::Value::Object(detail)),
    }
}

/// Inserts `rows` in one statement. A row already stored (a retried batch)
/// is skipped, not an error.
pub async fn insert_rows<C: ConnectionTrait>(
    db: &C,
    rows: Vec<vault_access_events::ActiveModel>,
) -> Result<(), AccessLogError> {
    if rows.is_empty() {
        return Ok(());
    }
    let count = rows.len();
    vault_access_events::Entity::insert_many(rows)
        .on_conflict(
            OnConflict::columns([
                vault_access_events::Column::EventId,
                vault_access_events::Column::At,
            ])
            .do_nothing()
            .to_owned(),
        )
        .exec_without_returning(db)
        .await
        .map_err(|source| AccessLogError::Insert {
            rows: count,
            source,
        })?;
    Ok(())
}
