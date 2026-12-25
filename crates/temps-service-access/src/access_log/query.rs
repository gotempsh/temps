// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reading the access log: newest first, filtered by vault, sandbox (or any
//! consumer), outcome and time, joined to the names a person recognises.

use std::{collections::BTreeMap, sync::Arc};

use chrono::{DateTime, Utc};
use sea_orm::{DatabaseBackend, DatabaseConnection, FromQueryResult, Statement, Value};
use serde::{Deserialize, Serialize};
use temps_service_access_runtime::AuditOutcome;
use utoipa::{IntoParams, ToSchema};

use super::{error::AccessLogError, event::DROPPED_ACTION};

pub const DEFAULT_PAGE_SIZE: u64 = 20;
pub const MAX_PAGE_SIZE: u64 = 100;

#[derive(Debug, Default, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct VaultAccessEventQuery {
    /// Only events that used this vault's credentials.
    pub vault_id: Option<String>,
    /// Only events from this sandbox (its public ID, as in `/sandboxes/{id}`).
    pub sandbox_id: Option<String>,
    /// Only events from this consumer (`consumer_sandbox_<id>`).
    pub consumer_id: Option<String>,
    /// `success`, `denied` or `failure`.
    pub outcome: Option<String>,
    /// Events at or after this time (ISO 8601).
    pub since: Option<DateTime<Utc>>,
    /// Events before this time (ISO 8601).
    pub until: Option<DateTime<Utc>>,
    /// Page number, from 1.
    pub page: Option<u64>,
    /// Events per page: 20 by default, at most 100.
    pub page_size: Option<u64>,
}

/// One request a sandbox made through the credential proxy. Never carries
/// headers, bodies, query strings or credentials.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct VaultAccessEventResponse {
    pub event_id: String,
    pub at: DateTime<Utc>,
    /// e.g. `proxy.inject`, `proxy.response`, `proxy.deny`, or
    /// `access_log.dropped` where events could not be recorded.
    pub action: String,
    /// `success`, `denied` or `failure`.
    pub outcome: String,
    pub consumer_id: Option<String>,
    pub project_id: Option<i32>,
    /// The sandbox's public ID, when it still exists.
    pub sandbox_id: Option<String>,
    pub sandbox_name: Option<String>,
    /// For an agent key's events: the key's name, kept after it is deleted.
    pub api_key_name: Option<String>,
    /// For an agent key's events: who issued the key.
    pub api_key_issuer_name: Option<String>,
    /// The Temps access session the request was granted by.
    pub session_id: Option<String>,
    pub grant_id: Option<String>,
    pub service_id: Option<String>,
    pub service_name: Option<String>,
    pub vault_id: Option<String>,
    pub vault_name: Option<String>,
    pub method: Option<String>,
    /// `host:port` of the upstream.
    pub host: Option<String>,
    /// The request path, without its query string.
    pub path: Option<String>,
    /// The upstream's HTTP status, on `proxy.response`.
    pub status: Option<i16>,
    pub duration_ms: Option<i64>,
    /// Why a request was refused or failed, its request and credential IDs,
    /// and rate-limit figures.
    pub detail: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct VaultAccessEventList {
    pub items: Vec<VaultAccessEventResponse>,
    pub page: u64,
    pub page_size: u64,
    pub total: u64,
    /// Whether the log records what this filter asks about, so an empty
    /// list can be told apart from requests that are not recorded.
    pub coverage: AccessLogCoverage,
}

/// What the access log records for a filter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AccessLogCoverage {
    /// `false` when the filter names a sandbox whose requests are not
    /// recorded (it runs on a worker node).
    pub recorded: bool,
    /// Why the requests are not recorded, when they are not.
    pub reason: Option<String>,
}

/// Why a worker-hosted sandbox has no access log rows.
pub const WORKER_SANDBOX_NOT_RECORDED: &str = "This sandbox runs on a worker node. Requests \
    from sandboxes on worker nodes reach vault services but are not recorded in the access log \
    yet; only sandboxes on the control plane are.";

#[derive(FromQueryResult)]
struct SandboxNode {
    node_id: Option<i32>,
}

#[derive(FromQueryResult)]
struct Row {
    event_id: String,
    at: DateTime<Utc>,
    action: String,
    outcome: String,
    consumer_id: Option<String>,
    project_id: Option<i32>,
    sandbox_public_id: Option<String>,
    sandbox_name: Option<String>,
    api_key_name: Option<String>,
    api_key_issuer_name: Option<String>,
    session_id: Option<String>,
    grant_id: Option<String>,
    service_id: Option<String>,
    service_name: Option<String>,
    vault_id: Option<String>,
    vault_name: Option<String>,
    method: Option<String>,
    host: Option<String>,
    path: Option<String>,
    status: Option<i16>,
    duration_ms: Option<i64>,
    detail: serde_json::Value,
}

impl From<Row> for VaultAccessEventResponse {
    fn from(row: Row) -> Self {
        let detail = match row.detail {
            serde_json::Value::Object(map) => map
                .into_iter()
                .map(|(key, value)| {
                    let value = match value {
                        serde_json::Value::String(text) => text,
                        other => other.to_string(),
                    };
                    (key, value)
                })
                .collect(),
            _ => BTreeMap::new(),
        };
        Self {
            event_id: row.event_id,
            at: row.at,
            action: row.action,
            outcome: row.outcome,
            consumer_id: row.consumer_id,
            project_id: row.project_id,
            sandbox_id: row.sandbox_public_id,
            sandbox_name: row.sandbox_name,
            api_key_name: row.api_key_name,
            api_key_issuer_name: row.api_key_issuer_name,
            session_id: row.session_id,
            grant_id: row.grant_id,
            service_id: row.service_id,
            service_name: row.service_name,
            vault_id: row.vault_id,
            vault_name: row.vault_name,
            method: row.method,
            host: row.host,
            path: row.path,
            status: row.status,
            duration_ms: row.duration_ms,
            detail,
        }
    }
}

#[derive(FromQueryResult)]
struct Count {
    total: i64,
}

pub struct AccessLogService {
    db: Arc<DatabaseConnection>,
}

impl AccessLogService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    pub async fn list(
        &self,
        query: VaultAccessEventQuery,
    ) -> Result<VaultAccessEventList, AccessLogError> {
        let filter = Filter::new(&query)?;
        let page = query.page.unwrap_or(1).clamp(1, 1_000_000);
        let page_size = query
            .page_size
            .unwrap_or(DEFAULT_PAGE_SIZE)
            .clamp(1, MAX_PAGE_SIZE);
        let describe = filter.describe();
        let list_error = |source| AccessLogError::List {
            filter: describe.clone(),
            source,
        };
        let (events, mut values) = filter.sql();
        let total = Count::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!("SELECT COUNT(*) AS total FROM {events}"),
            values.clone(),
        ))
        .one(self.db.as_ref())
        .await
        .map_err(list_error)?
        .map_or(0, |count| u64::try_from(count.total).unwrap_or(0));
        let limit = values.len() + 1;
        values.push((page_size as i64).into());
        values.push((((page - 1) * page_size) as i64).into());
        let items = Row::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "SELECT e.event_id, e.at, e.action, e.outcome, e.consumer_id, e.project_id, \
                 sb.public_id AS sandbox_public_id, sb.name AS sandbox_name, \
                 ca.name AS api_key_name, iu.name AS api_key_issuer_name, e.session_id, \
                 e.grant_id, e.service_id, svc.name AS service_name, e.vault_id, \
                 v.name AS vault_name, e.method, e.host, e.path, e.status, e.duration_ms, e.detail \
                 FROM {events} \
                 LEFT JOIN sandboxes sb ON sb.id = e.sandbox_id \
                 LEFT JOIN access_consumer_attributions ca ON ca.consumer_id = e.consumer_id \
                 LEFT JOIN users iu ON iu.id = ca.issued_by \
                 LEFT JOIN sandbox_access_services svc ON svc.id = e.service_id \
                 LEFT JOIN access_vaults v ON v.id = e.vault_id \
                 ORDER BY e.at DESC, e.event_id DESC LIMIT ${limit} OFFSET ${}",
                limit + 1
            ),
            values,
        ))
        .all(self.db.as_ref())
        .await
        .map_err(list_error)?
        .into_iter()
        .map(VaultAccessEventResponse::from)
        .collect();
        let coverage = match query.sandbox_id.as_deref() {
            Some(public_id) => self.sandbox_coverage(public_id).await?,
            None => AccessLogCoverage {
                recorded: true,
                reason: None,
            },
        };
        Ok(VaultAccessEventList {
            items,
            page,
            page_size,
            total,
            coverage,
        })
    }

    /// Requests of a sandbox on a worker node are not recorded yet (its
    /// credential proxy runs there, and nothing ships its events here).
    async fn sandbox_coverage(&self, public_id: &str) -> Result<AccessLogCoverage, AccessLogError> {
        let node = SandboxNode::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT node_id FROM sandboxes WHERE public_id = $1",
            [public_id.into()],
        ))
        .one(self.db.as_ref())
        .await
        .map_err(|source| AccessLogError::List {
            filter: format!("sandbox {public_id} placement"),
            source,
        })?;
        Ok(match node.and_then(|row| row.node_id) {
            Some(_) => AccessLogCoverage {
                recorded: false,
                reason: Some(WORKER_SANDBOX_NOT_RECORDED.to_owned()),
            },
            None => AccessLogCoverage {
                recorded: true,
                reason: None,
            },
        })
    }
}

/// The events a query matches, as [`Filter::sql`] builds them, to check
/// how they are read.
#[cfg(test)]
pub(super) fn events_sql(query: &VaultAccessEventQuery) -> (String, Vec<Value>) {
    #[allow(clippy::unwrap_used, reason = "tests pass valid filters")]
    Filter::new(query).unwrap().sql()
}

/// A validated filter. Every value is bound, never spliced into SQL.
struct Filter<'a> {
    vault_id: Option<&'a str>,
    sandbox_id: Option<&'a str>,
    consumer_id: Option<&'a str>,
    outcome: Option<AuditOutcome>,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
}

impl<'a> Filter<'a> {
    fn new(query: &'a VaultAccessEventQuery) -> Result<Self, AccessLogError> {
        let outcome = query
            .outcome
            .as_deref()
            .map(|value| {
                AuditOutcome::parse(value).ok_or_else(|| AccessLogError::InvalidFilter {
                    field: "outcome",
                    reason: format!("{value:?} is not success, denied or failure"),
                })
            })
            .transpose()?;
        if let (Some(since), Some(until)) = (query.since, query.until) {
            if since >= until {
                return Err(AccessLogError::InvalidFilter {
                    field: "since",
                    reason: format!("{since} is not before until {until}"),
                });
            }
        }
        let text = |field: &'static str, value: &'a Option<String>| match value.as_deref() {
            Some(v) if v.is_empty() || v.len() > 128 => Err(AccessLogError::InvalidFilter {
                field,
                reason: "must be 1 to 128 characters".into(),
            }),
            other => Ok(other),
        };
        Ok(Self {
            vault_id: text("vault_id", &query.vault_id)?,
            sandbox_id: text("sandbox_id", &query.sandbox_id)?,
            consumer_id: text("consumer_id", &query.consumer_id)?,
            outcome,
            since: query.since,
            until: query.until,
        })
    }

    /// The matching events, as a `FROM` item aliased `e`, and its values.
    /// A scoped view reads the scope's rows and the gap rows as two
    /// branches of a `UNION ALL`, so each can use its own index (the
    /// scope's `(…, at DESC)` index and the partial index on gap rows)
    /// rather than an `OR` that scans the whole history.
    fn sql(&self) -> (String, Vec<Value>) {
        let mut values: Vec<Value> = Vec::new();
        let mut placeholder = |value: Value| {
            values.push(value);
            format!("${}", values.len())
        };
        // Who the event is about. A gap row is about nobody in particular:
        // the events it stands for could have been any vault's or sandbox's,
        // so every scoped view shows it rather than looking complete.
        let mut scope = Vec::new();
        if let Some(id) = self.vault_id {
            scope.push(format!("e.vault_id = {}", placeholder(id.into())));
        }
        if let Some(id) = self.sandbox_id {
            scope.push(format!(
                "e.sandbox_id = (SELECT id FROM sandboxes WHERE public_id = {})",
                placeholder(id.into())
            ));
        }
        if let Some(id) = self.consumer_id {
            scope.push(format!("e.consumer_id = {}", placeholder(id.into())));
        }
        let mut clauses = Vec::new();
        if let Some(outcome) = self.outcome {
            clauses.push(format!(
                "e.outcome = {}",
                placeholder(outcome.as_str().into())
            ));
        }
        if let Some(since) = self.since {
            clauses.push(format!("e.at >= {}", placeholder(since.into())));
        }
        if let Some(until) = self.until {
            clauses.push(format!("e.at < {}", placeholder(until.into())));
        }
        let and_clauses: String = clauses.iter().map(|c| format!(" AND {c}")).collect();
        let events = if scope.is_empty() {
            format!("(SELECT * FROM vault_access_events e WHERE TRUE{and_clauses}) e")
        } else {
            let dropped = placeholder(DROPPED_ACTION.into());
            format!(
                "(SELECT * FROM vault_access_events e WHERE {} AND e.action <> {dropped}{and_clauses} \
                 UNION ALL \
                 SELECT * FROM vault_access_events e WHERE e.action = {dropped}{and_clauses}) e",
                scope.join(" AND ")
            )
        };
        (events, values)
    }

    /// For error messages: which filters were set, never their values'
    /// secrets (there are none, but IDs are enough to find the request).
    fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(id) = self.vault_id {
            parts.push(format!("vault {id}"));
        }
        if let Some(id) = self.sandbox_id {
            parts.push(format!("sandbox {id}"));
        }
        if let Some(id) = self.consumer_id {
            parts.push(format!("consumer {id}"));
        }
        if let Some(outcome) = self.outcome {
            parts.push(format!("outcome {}", outcome.as_str()));
        }
        if parts.is_empty() {
            "all events".into()
        } else {
            parts.join(", ")
        }
    }
}
