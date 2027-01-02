// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use chrono::Utc;
use sea_orm::{
    prelude::*, ColumnTrait, ConnectionTrait, DatabaseBackend, EntityTrait, FromQueryResult,
    QueryFilter, QueryOrder, QuerySelect, Set, Statement,
};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use temps_core::{
    AuditError, AuditEventTap, AuditLogger, AuditOperation, AuditResult, AuditedEvent,
    AuditedNetwork, UtcDateTime,
};
use temps_database::DbConnection;
use temps_entities::{audit_logs, ip_geolocations, users};
use temps_geo::IpAddressService;
use tokio::sync::Notify;
use tracing::warn;

#[derive(Debug, Clone, Copy)]
pub struct AuditLogFilter<'a> {
    pub action: Option<&'a str>,
    pub resource_id: Option<&'a str>,
    pub user_id: Option<i32>,
    pub from: Option<UtcDateTime>,
    pub to: Option<UtcDateTime>,
    pub limit: i32,
    pub offset: i32,
}

/// Where an audited request came from, resolved by
/// [`AuditService::resolve_origin`] before the row is written.
#[derive(Debug, Clone)]
pub struct AuditOrigin {
    ip_address: Option<String>,
    resolved: Option<ResolvedOrigin>,
}

#[derive(Debug, Clone)]
struct ResolvedOrigin {
    ip_address_id: i32,
    network: AuditedNetwork,
}

/// An audit row written by [`AuditService::insert_audit_log`] that nobody has
/// been told about yet.
#[derive(Debug)]
#[must_use = "publish the row once the transaction that stored it commits"]
pub struct StoredAuditLog {
    row: audit_logs::Model,
    ip_address: Option<String>,
    network: Option<AuditedNetwork>,
    recorded_at: chrono::DateTime<Utc>,
}

impl StoredAuditLog {
    /// The row as stored.
    pub fn row(&self) -> &audit_logs::Model {
        &self.row
    }
}

/// How a resource's audit page finds the events of a vault's children.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResourceReadPlan {
    /// Through `access_vault_audit_events`, filled when each event is written
    /// (`m20261113_000013_vault_audit_attribution`): three bounded index walks,
    /// whatever the vault's history.
    Attributed,
    /// By enumerating the children at read time: one probe per session,
    /// bundle, link, service and service version. Only while pre-migration
    /// events are still being attributed, so none is missing meanwhile.
    Enumerated,
}

// Every branch applies the filters and keeps only its newest `offset + limit`
// rows, walking a `(key, audit_date DESC, id DESC)` index so it stops at the
// page boundary instead of reading the resource's whole history. The events
// that name the resource in their own payload come from the `audit_logs_*_recent`
// expression indexes; those of the vault's sessions, bundles, links, services
// and service versions come from `access_vault_audit_events_recent`, where they
// were attributed when written. The outer query merges at most three pages.
const ATTRIBUTED_RESOURCE_IDS_SQL: &str = r"WITH candidates AS (
 (SELECT id, audit_date FROM audit_logs WHERE temps_audit_json(data)->>'resource_id' = $1
  AND ($2::text IS NULL OR operation_type LIKE $2) AND ($3::integer IS NULL OR user_id=$3)
  AND ($4::timestamptz IS NULL OR audit_date >= $4) AND ($5::timestamptz IS NULL OR audit_date <= $5)
  ORDER BY audit_date DESC, id DESC LIMIT ($6::bigint + $7::bigint))
 UNION
 (SELECT id, audit_date FROM audit_logs WHERE temps_audit_json(data)->>'vault_id' = $1
  AND ($2::text IS NULL OR operation_type LIKE $2) AND ($3::integer IS NULL OR user_id=$3)
  AND ($4::timestamptz IS NULL OR audit_date >= $4) AND ($5::timestamptz IS NULL OR audit_date <= $5)
  ORDER BY audit_date DESC, id DESC LIMIT ($6::bigint + $7::bigint))
 UNION
 (SELECT event.audit_log_id AS id, event.audit_date FROM access_vault_audit_events event
  JOIN audit_logs log ON log.id = event.audit_log_id
  WHERE event.vault_id = $1
  AND ($2::text IS NULL OR log.operation_type LIKE $2) AND ($3::integer IS NULL OR log.user_id=$3)
  AND ($4::timestamptz IS NULL OR event.audit_date >= $4) AND ($5::timestamptz IS NULL OR event.audit_date <= $5)
  ORDER BY event.audit_date DESC, event.audit_log_id DESC LIMIT ($6::bigint + $7::bigint))
)
SELECT id FROM candidates ORDER BY audit_date DESC, id DESC LIMIT $6 OFFSET $7";

// The read-time enumeration the attribution replaces, kept for the upgrade
// window. Child resources are probed one key at a time through LATERAL, so
// each key contributes at most `offset + limit` rows, but the number of keys
// grows with the vault's history. OFFSET 0 on the LATERAL subqueries keeps the
// planner from flattening them back into an unbounded join.
const ENUMERATED_RESOURCE_IDS_SQL: &str = r"WITH candidates AS (
 (SELECT id, audit_date FROM audit_logs WHERE temps_audit_json(data)->>'resource_id' = $1
  AND ($2::text IS NULL OR operation_type LIKE $2) AND ($3::integer IS NULL OR user_id=$3)
  AND ($4::timestamptz IS NULL OR audit_date >= $4) AND ($5::timestamptz IS NULL OR audit_date <= $5)
  ORDER BY audit_date DESC, id DESC LIMIT ($6::bigint + $7::bigint))
 UNION
 (SELECT id, audit_date FROM audit_logs WHERE temps_audit_json(data)->>'vault_id' = $1
  AND ($2::text IS NULL OR operation_type LIKE $2) AND ($3::integer IS NULL OR user_id=$3)
  AND ($4::timestamptz IS NULL OR audit_date >= $4) AND ($5::timestamptz IS NULL OR audit_date <= $5)
  ORDER BY audit_date DESC, id DESC LIMIT ($6::bigint + $7::bigint))
 UNION
 (SELECT event.id, event.audit_date FROM access_service_audit_scopes scope
  CROSS JOIN LATERAL (
   SELECT id, audit_date FROM audit_logs
   WHERE temps_audit_json(data)->>'service_scope_key' = scope.scope_key
   AND ($2::text IS NULL OR operation_type LIKE $2) AND ($3::integer IS NULL OR user_id=$3)
   AND ($4::timestamptz IS NULL OR audit_date >= $4) AND ($5::timestamptz IS NULL OR audit_date <= $5)
   ORDER BY audit_date DESC, id DESC LIMIT ($6::bigint + $7::bigint) OFFSET 0
  ) event WHERE scope.vault_id = $1)
 UNION
 (SELECT event.id, event.audit_date FROM (
   SELECT id FROM access_bundles WHERE vault_id = $1
   UNION SELECT id FROM access_sessions WHERE vault_id = $1
   UNION SELECT id FROM access_vault_links WHERE vault_id = $1
   UNION SELECT unnest(service_ids) FROM access_vaults WHERE id = $1
   UNION SELECT service_id FROM access_vault_service_history WHERE vault_id = $1
  ) child CROSS JOIN LATERAL (
   SELECT id, audit_date FROM audit_logs
   WHERE temps_audit_json(data)->>'resource_id' = child.id
   AND NOT (temps_audit_json(data) ? 'vault_id' OR temps_audit_json(data) ? 'service_scope_key')
   AND ($2::text IS NULL OR operation_type LIKE $2) AND ($3::integer IS NULL OR user_id=$3)
   AND ($4::timestamptz IS NULL OR audit_date >= $4) AND ($5::timestamptz IS NULL OR audit_date <= $5)
   ORDER BY audit_date DESC, id DESC LIMIT ($6::bigint + $7::bigint) OFFSET 0
  ) event)
)
SELECT id FROM candidates ORDER BY audit_date DESC, id DESC LIMIT $6 OFFSET $7";

#[derive(FromQueryResult)]
struct AuditId {
    id: i32,
}

/// Whether every pre-migration event is attributed: the backfill deletes its
/// cursor row when it is done, and nothing recreates it.
const ATTRIBUTION_READY_SQL: &str =
    "SELECT NOT EXISTS (SELECT 1 FROM access_vault_audit_backfill) AS ready";

#[derive(FromQueryResult)]
struct AttributionReady {
    ready: bool,
}

fn resource_ids_statement(
    resource_id: &str,
    filter: &AuditLogFilter<'_>,
    plan: ResourceReadPlan,
) -> Statement {
    Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        match plan {
            ResourceReadPlan::Attributed => ATTRIBUTED_RESOURCE_IDS_SQL,
            ResourceReadPlan::Enumerated => ENUMERATED_RESOURCE_IDS_SQL,
        },
        [
            resource_id.into(),
            filter.action.map(|action| format!("%{action}%")).into(),
            filter.user_id.into(),
            filter.from.into(),
            filter.to.into(),
            (audit_page_limit(filter.limit) as i64).into(),
            (audit_page_offset(filter.offset) as i64).into(),
        ],
    )
}

/// One page of audit events with the user and address each names, newest
/// first. `ids` is the page a resource filter already resolved, which is
/// then read whole.
///
/// `ORDER BY audit_date DESC, id DESC` is the order of
/// `idx_audit_logs_audit_date_id` read backward, and of
/// `idx_audit_logs_user_audit_date_id` within one user, so a page costs the
/// rows it returns (plus the ones a filter rejects on the way) instead of a
/// sort of the whole history. Keep them in step: another order, or an
/// expression around `audit_date`, puts the sort back.
fn audit_page_select(
    filter: &AuditLogFilter<'_>,
    ids: Option<Vec<i32>>,
) -> sea_orm::SelectThree<audit_logs::Entity, users::Entity, ip_geolocations::Entity> {
    let mut query = audit_logs::Entity::find();
    let offset = if ids.is_some() {
        0
    } else {
        audit_page_offset(filter.offset)
    };
    if let Some(ids) = ids {
        query = query.filter(audit_logs::Column::Id.is_in(ids));
    }
    if let Some(action) = filter.action {
        query = query.filter(audit_logs::Column::OperationType.contains(action));
    }
    if let Some(user_id) = filter.user_id {
        query = query.filter(audit_logs::Column::UserId.eq(user_id));
    }
    if let Some(from) = filter.from {
        query = query.filter(audit_logs::Column::AuditDate.gte(from));
    }
    if let Some(to) = filter.to {
        query = query.filter(audit_logs::Column::AuditDate.lte(to));
    }
    query
        .order_by_desc(audit_logs::Column::AuditDate)
        .order_by_desc(audit_logs::Column::Id)
        .limit(audit_page_limit(filter.limit))
        .offset(offset)
        .find_also_related(users::Entity)
        .find_also_related(ip_geolocations::Entity)
}

#[derive(Debug, thiserror::Error)]
pub enum AuditQueryError {
    #[error("Failed to list audit logs for resource {resource_id:?}, operation {operation:?}, user {user_id:?}, limit {limit}, offset {offset}: {source}")]
    Read {
        resource_id: Option<String>,
        operation: Option<String>,
        user_id: Option<i32>,
        limit: i32,
        offset: i32,
        #[source]
        source: DbErr,
    },
}

pub const PERMISSION_DENIED_RETENTION_DAYS: i64 = 90;
pub const PERMISSION_DENIED_PRUNE_BATCH_SIZE: u64 = 2_048;
pub const PERMISSION_DENIED_PRUNE_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(60 * 60);
pub(crate) const PERMISSION_DENIED_OPERATION: &str = "PERMISSION_DENIED";
/// Written by `temps-analytics` when a visitor enrichment changes a visitor.
/// A deployment token can trigger these from any address if it leaks, so like
/// permission denials they keep the IP in the audit JSON without creating a
/// durable geolocation row per caller address.
const VISITOR_ENRICHED_OPERATION: &str = "VISITOR_ENRICHED";

#[derive(Debug, thiserror::Error)]
pub enum AuditMaintenanceError {
    #[error("permission-denied retention batch size {batch_size} is outside 1..={max_batch_size}")]
    InvalidBatchSize {
        batch_size: u64,
        max_batch_size: u64,
    },
    #[error(
        "failed to prune permission-denied audit rows older than {cutoff} with batch size \
         {batch_size}: {source}"
    )]
    PrunePermissionDenied {
        cutoff: DateTimeUtc,
        batch_size: u64,
        #[source]
        source: DbErr,
    },
}

/// Audit log with enriched user and IP geolocation data
#[derive(Debug, Clone, Serialize)]
pub struct AuditLogWithDetails {
    pub log: audit_logs::Model,
    pub user: Option<users::Model>,
    pub ip_address: Option<ip_geolocations::Model>,
}

pub struct AuditService {
    db: Arc<DbConnection>,
    ip_service: Arc<IpAddressService>,
    /// Set once the vault audit backfill is seen complete; it never reverts,
    /// so later reads skip the check.
    attribution_ready: AtomicBool,
    /// Wakes the sealer that links new rows into the audit chain (ADR-139).
    /// `None` in one-shot tools: the server links their rows on its next pass.
    chain_signal: Option<Arc<Notify>>,
    /// Where stored rows are offered to a consumer (security notifications).
    /// Empty until one installs itself, and in tools that have none.
    event_tap: Arc<AuditEventTap>,
}

impl AuditService {
    pub fn new(db: Arc<DbConnection>, ip_service: Arc<IpAddressService>) -> Self {
        Self {
            db,
            ip_service,
            attribution_ready: AtomicBool::new(false),
            chain_signal: None,
            event_tap: Arc::new(AuditEventTap::new()),
        }
    }

    /// Raise `signal` once a stored row is durable, so it is linked into the
    /// audit chain at once. Raising it never waits and cannot fail the write.
    pub fn with_chain_signal(mut self, signal: Arc<Notify>) -> Self {
        self.chain_signal = Some(signal);
        self
    }

    /// Offer every stored row to the sink installed on `event_tap`.
    pub fn with_event_tap(mut self, event_tap: Arc<AuditEventTap>) -> Self {
        self.event_tap = event_tap;
        self
    }

    /// Which query serves a resource page: the attributed one once every
    /// pre-migration event is attributed, the enumeration until then.
    async fn resource_read_plan(&self) -> Result<ResourceReadPlan, DbErr> {
        if self.attribution_ready.load(Ordering::Acquire) {
            return Ok(ResourceReadPlan::Attributed);
        }
        let ready = AttributionReady::find_by_statement(Statement::from_string(
            DatabaseBackend::Postgres,
            ATTRIBUTION_READY_SQL,
        ))
        .one(self.db.as_ref())
        .await?
        .is_some_and(|row| row.ready);
        if ready {
            self.attribution_ready.store(true, Ordering::Release);
            Ok(ResourceReadPlan::Attributed)
        } else {
            Ok(ResourceReadPlan::Enumerated)
        }
    }

    pub async fn create_audit_log_typed<T: AuditOperation + ?Sized>(
        &self,
        operation: &T,
    ) -> AuditResult<temps_entities::audit_logs::Model> {
        let origin = self
            .resolve_origin(&operation.operation_type(), operation.ip_address())
            .await;
        let stored = self
            .insert_audit_log(origin, operation, self.db.as_ref())
            .await?;
        Ok(self.publish(stored))
    }

    /// Resolve where a request came from, for an audit row written later.
    ///
    /// The first of three steps of [`Self::create_audit_log_typed`], for a
    /// caller that writes the row inside its own transaction: this one reads
    /// the pool (the geolocation lookup), so it runs before the transaction
    /// opens and the transaction never waits for a second connection.
    pub async fn resolve_origin(
        &self,
        operation_type: &str,
        ip_address: Option<String>,
    ) -> AuditOrigin {
        // Permission denials are attacker-amplifiable and already retain their
        // safe origin string inside the bounded audit JSON. Creating a durable
        // geolocation row for each rotating denial IP would outlive the 90-day
        // audit row and turn the security signal into an unbounded side table.
        let resolved = match (operation_type, ip_address.as_deref()) {
            (PERMISSION_DENIED_OPERATION | VISITOR_ENRICHED_OPERATION, _) => None,
            (_, Some(ip)) => match self.ip_service.get_or_create_ip(ip).await {
                Ok(resolved) => Some(ResolvedOrigin {
                    ip_address_id: resolved.id,
                    network: AuditedNetwork {
                        country: resolved.country,
                        country_code: resolved.country_code,
                        city: resolved.city,
                        asn_number: resolved.asn_number,
                        asn_organization: resolved.asn_org,
                    },
                }),
                Err(err) => {
                    warn!("Error getting ip address {:?}: {}", ip, err);
                    None
                }
            },
            (_, None) => None,
        };
        AuditOrigin {
            ip_address,
            resolved,
        }
    }

    /// Store the audit row for `operation` through `connection` (a
    /// transaction, or the pool), without telling anyone yet.
    ///
    /// The second step: hand the result to [`Self::publish`] once whatever
    /// `connection` belongs to has committed, so the notifier never acts on
    /// a row that was rolled back. An `origin` resolved for another address
    /// is not attached to this row.
    pub async fn insert_audit_log<T, C>(
        &self,
        origin: AuditOrigin,
        operation: &T,
        connection: &C,
    ) -> AuditResult<StoredAuditLog>
    where
        T: AuditOperation + ?Sized,
        C: ConnectionTrait,
    {
        let now = Utc::now();
        let operation_type = operation.operation_type();
        let ip_address = operation.ip_address();
        let resolved = origin.resolved.filter(|_| origin.ip_address == ip_address);
        let data_json = operation.serialize()?;

        let new_audit_log = audit_logs::ActiveModel {
            user_id: Set(stored_actor(operation.user_id())),
            operation_type: Set(operation_type.clone()),
            user_agent: Set(operation.user_agent().to_string()),
            ip_address_id: Set(resolved.as_ref().map(|resolved| resolved.ip_address_id)),
            audit_date: Set(now),
            created_at: Set(now),
            data: Set(data_json),
            ..Default::default()
        };

        let row = new_audit_log
            .insert(connection)
            .await
            .map_err(|source| AuditError::write(&operation_type, source))?;
        Ok(StoredAuditLog {
            row,
            ip_address,
            network: resolved.map(|resolved| resolved.network),
            recorded_at: now,
        })
    }

    /// Offer a stored row to the notifier and return it: the last step,
    /// once the row is durable.
    ///
    /// Never awaited on: the sink queues or drops, so it can neither delay
    /// nor fail the audited write.
    pub fn publish(&self, stored: StoredAuditLog) -> audit_logs::Model {
        let StoredAuditLog {
            row,
            ip_address,
            network,
            recorded_at,
        } = stored;
        if let Some(signal) = &self.chain_signal {
            signal.notify_one();
        }
        if let Some(sink) = self.event_tap.sink_for(&row.operation_type) {
            sink.offer(AuditedEvent {
                audit_log_id: row.id,
                operation_type: row.operation_type.clone(),
                actor_user_id: row.user_id,
                ip_address,
                user_agent: row.user_agent.clone(),
                data: row.data.clone(),
                network,
                recorded_at,
            });
        }
        row
    }

    /// Delete one bounded batch of expired permission-denial rows.
    ///
    /// Production runs this hourly with a 2,048-row batch and 90-day cutoff.
    /// The recorder can persist at most 17 rows/minute (1,020/hour), so one
    /// successful pass removes more than twice the maximum rows created in a
    /// cadence interval while keeping every delete transaction bounded.
    pub async fn prune_permission_denied_before(
        &self,
        cutoff: DateTimeUtc,
        batch_size: u64,
    ) -> Result<u64, AuditMaintenanceError> {
        if batch_size == 0 || batch_size > PERMISSION_DENIED_PRUNE_BATCH_SIZE {
            return Err(AuditMaintenanceError::InvalidBatchSize {
                batch_size,
                max_batch_size: PERMISSION_DENIED_PRUNE_BATCH_SIZE,
            });
        }

        let statement = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"
WITH expired AS (
    SELECT id
    FROM audit_logs
    WHERE operation_type = $1 AND audit_date < $2
    ORDER BY audit_date ASC, id ASC
    LIMIT $3
)
DELETE FROM audit_logs
WHERE id IN (SELECT id FROM expired)
"#,
            vec![
                PERMISSION_DENIED_OPERATION.into(),
                cutoff.into(),
                (batch_size as i64).into(),
            ],
        );
        self.db
            .execute(statement)
            .await
            .map(|result| result.rows_affected())
            .map_err(|source| AuditMaintenanceError::PrunePermissionDenied {
                cutoff,
                batch_size,
                source,
            })
    }

    pub async fn get_user_audit_logs(
        &self,
        user_id_param: i32,
        limit: Option<u64>,
    ) -> anyhow::Result<Vec<temps_entities::audit_logs::Model>> {
        let mut query = temps_entities::audit_logs::Entity::find()
            .filter(temps_entities::audit_logs::Column::UserId.eq(user_id_param))
            .order_by_desc(temps_entities::audit_logs::Column::AuditDate);

        if let Some(limit_val) = limit {
            query = query.limit(limit_val);
        }

        let results = query.all(self.db.as_ref()).await?;
        Ok(results)
    }

    pub async fn get_recent_audit_logs(
        &self,
        limit: u64,
    ) -> anyhow::Result<Vec<temps_entities::audit_logs::Model>> {
        let results = temps_entities::audit_logs::Entity::find()
            .order_by_desc(temps_entities::audit_logs::Column::AuditDate)
            .limit(limit)
            .all(self.db.as_ref())
            .await?;

        Ok(results)
    }
    pub async fn filter_audit_logs(
        &self,
        filter: AuditLogFilter<'_>,
    ) -> Result<Vec<AuditLogWithDetails>, AuditQueryError> {
        // Resolve at most one page of IDs through the resource indexes, then
        // enrich that bounded page with JOINs. This keeps both query count and
        // decoded row memory bounded independently of unrelated audit history.
        let ids = if let Some(resource_id) = filter.resource_id {
            let read_error = |source| AuditQueryError::Read {
                resource_id: Some(resource_id.into()),
                operation: filter.action.map(str::to_owned),
                user_id: filter.user_id,
                limit: filter.limit,
                offset: filter.offset,
                source,
            };
            let plan = self.resource_read_plan().await.map_err(read_error)?;
            let ids =
                AuditId::find_by_statement(resource_ids_statement(resource_id, &filter, plan))
                    .all(self.db.as_ref())
                    .await
                    .map_err(read_error)?;
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            Some(ids.into_iter().map(|row| row.id).collect::<Vec<_>>())
        } else {
            None
        };
        let AuditLogFilter {
            action,
            resource_id,
            user_id,
            limit,
            offset,
            ..
        } = filter;
        let logs = audit_page_select(&filter, ids)
            .all(self.db.as_ref())
            .await
            .map_err(|source| AuditQueryError::Read {
                resource_id: resource_id.map(str::to_owned),
                operation: action.map(str::to_owned),
                user_id,
                limit,
                offset,
                source,
            })?;
        Ok(logs
            .into_iter()
            .map(|(log, user, ip_address)| AuditLogWithDetails {
                log,
                user,
                ip_address,
            })
            .collect())
    }

    pub async fn get_log_by_id(&self, log_id: i32) -> anyhow::Result<Option<AuditLogWithDetails>> {
        let log = temps_entities::audit_logs::Entity::find_by_id(log_id)
            .one(self.db.as_ref())
            .await
            .map_err(|e| anyhow::anyhow!("Failed to get audit log by ID {}: {}", log_id, e))?;

        if let Some(log) = log {
            // Fetch related user (user_id is None once the account is deleted)
            let user = match log.user_id {
                Some(uid) => {
                    temps_entities::users::Entity::find_by_id(uid)
                        .one(self.db.as_ref())
                        .await?
                }
                None => None,
            };

            // Fetch related IP geolocation if present
            let ip_address = if let Some(ip_address_id) = log.ip_address_id {
                temps_entities::ip_geolocations::Entity::find_by_id(ip_address_id)
                    .one(self.db.as_ref())
                    .await?
            } else {
                None
            };

            Ok(Some(AuditLogWithDetails {
                log,
                user,
                ip_address,
            }))
        } else {
            Ok(None)
        }
    }
}

// Implement the AuditLogger trait for AuditService
#[async_trait::async_trait]
impl AuditLogger for AuditService {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.create_audit_log_typed(operation).await?;
        Ok(())
    }
}

/// The actor a row is stored under. Events no user caused (a worker node
/// registering, a background job) carry `0` by convention; `audit_logs.user_id`
/// references `users`, where no such row exists, so `0` is stored as "no user"
/// instead of failing the insert and losing the event.
fn stored_actor(user_id: Option<i32>) -> Option<i32> {
    user_id.filter(|id| *id != 0)
}

/// Page size for an audit log read. A negative `limit` cast to `u64` becomes a
/// value Postgres can't bind, which panics the handler.
fn audit_page_limit(limit: i32) -> u64 {
    u64::from(limit.clamp(1, 100).unsigned_abs())
}

/// Offset for an audit log read; negative means the start, for the same reason.
fn audit_page_offset(offset: i32) -> u64 {
    u64::from(offset.max(0).unsigned_abs())
}

#[cfg(test)]
mod page_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn audit_paging_stays_bindable_for_out_of_range_values() {
        use super::{audit_page_limit, audit_page_offset};

        assert_eq!(audit_page_limit(-1), 1);
        assert_eq!(audit_page_limit(i32::MIN), 1);
        assert_eq!(audit_page_limit(0), 1);
        assert_eq!(audit_page_limit(20), 20);
        assert_eq!(audit_page_limit(i32::MAX), 100);

        assert_eq!(audit_page_offset(-1), 0);
        assert_eq!(audit_page_offset(i32::MIN), 0);
        assert_eq!(audit_page_offset(40), 40);
    }

    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Value};
    use temps_geo::geoip_service::{GeoIpService, MockGeoIpService};

    fn service_with(db: sea_orm::DatabaseConnection) -> AuditService {
        let db = Arc::new(db);
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip));
        AuditService::new(db, ip_service)
    }

    #[tokio::test]
    async fn resource_filter_is_bound_before_pagination_and_details_use_joins() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([
                    vec![std::collections::BTreeMap::from([(
                        "ready".into(),
                        Value::Bool(Some(true)),
                    )])],
                    vec![std::collections::BTreeMap::from([(
                        "id".into(),
                        Value::Int(Some(7)),
                    )])],
                    Vec::<std::collections::BTreeMap<String, Value>>::new(),
                ])
                .into_connection(),
        );
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let service = AuditService::new(
            db.clone(),
            Arc::new(IpAddressService::new(db.clone(), geoip)),
        );
        assert!(service
            .filter_audit_logs(AuditLogFilter {
                action: None,
                resource_id: Some("vault_fixture"),
                user_id: None,
                from: None,
                to: None,
                limit: 20,
                offset: 20
            })
            .await
            .unwrap()
            .is_empty());
        drop(service);
        let transactions = Arc::try_unwrap(db).unwrap().into_transaction_log();
        assert_eq!(transactions.len(), 3);
        let readiness = &transactions[0].statements()[0];
        let statement = &transactions[1].statements()[0];
        let details = &transactions[2].statements()[0];
        assert!(readiness.sql.contains("access_vault_audit_backfill"));
        assert!(statement.sql.contains("access_vault_audit_events"));
        assert!(!statement.sql.contains("access_sessions"));
        assert!(statement.sql.contains("temps_audit_json(data)"));
        assert!(statement.sql.contains("->>'resource_id'"));
        assert!(details.sql.contains("LEFT JOIN \"users\""));
        assert!(details.sql.contains("LEFT JOIN \"ip_geolocations\""));
        assert!(statement.sql.contains("LIMIT"));
        assert!(statement.sql.contains("OFFSET"));
        assert!(statement
            .values
            .as_ref()
            .unwrap()
            .0
            .contains(&Value::from("vault_fixture")));
        assert!(!statement.sql.contains("vault_fixture"));
    }

    /// Pages enumerate the vault's children while the backfill is pending,
    /// switch to the attribution table once it is done, and stop checking.
    #[tokio::test]
    async fn resource_reads_enumerate_children_until_the_backfill_completes() {
        let ready = |value: bool| {
            vec![std::collections::BTreeMap::from([(
                "ready".to_owned(),
                Value::Bool(Some(value)),
            )])]
        };
        let none = Vec::<std::collections::BTreeMap<String, Value>>::new;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([ready(false), none(), ready(true), none(), none()])
                .into_connection(),
        );
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let service = AuditService::new(
            db.clone(),
            Arc::new(IpAddressService::new(db.clone(), geoip)),
        );
        for _ in 0..3 {
            assert!(service
                .filter_audit_logs(AuditLogFilter {
                    action: None,
                    resource_id: Some("vault_fixture"),
                    user_id: None,
                    from: None,
                    to: None,
                    limit: 20,
                    offset: 0,
                })
                .await
                .unwrap()
                .is_empty());
        }
        drop(service);
        let sql: Vec<String> = Arc::try_unwrap(db)
            .unwrap()
            .into_transaction_log()
            .iter()
            .map(|transaction| transaction.statements()[0].sql.clone())
            .collect();
        assert_eq!(sql.len(), 5, "{sql:#?}");
        assert!(sql[0].contains("access_vault_audit_backfill"));
        assert!(sql[1].contains("access_sessions"));
        assert!(sql[2].contains("access_vault_audit_backfill"));
        assert!(sql[3].contains("access_vault_audit_events"));
        assert!(!sql[3].contains("access_sessions"));
        // Ready is remembered: the third page skips the check.
        assert!(sql[4].contains("access_vault_audit_events"));
    }

    #[tokio::test]
    async fn vault_filter_uses_indexes_without_examining_unrelated_history() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping indexed vault audit query: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        temps_schema::run_post_migration_indexes(db.as_ref())
            .await
            .unwrap();
        db.execute_unprepared(r#"INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at)
 SELECT 'fixture','UPDATE_ACCESS_SERVICE',jsonb_build_object('resource_id','svc_unrelated_' || n)::text,now(),now() FROM generate_series(1,20000) n;
 INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at) VALUES('fixture','UPDATE_ACCESS_VAULT','{"resource_id":"vault_fixture"}',now(),now());
 ANALYZE audit_logs;"#).await.unwrap();
        let mut statement = resource_ids_statement(
            "vault_fixture",
            &AuditLogFilter {
                action: None,
                resource_id: Some("vault_fixture"),
                user_id: None,
                from: None,
                to: None,
                limit: 20,
                offset: 0,
            },
            ResourceReadPlan::Attributed,
        );
        statement.sql = format!("EXPLAIN (ANALYZE, FORMAT JSON) {}", statement.sql);
        let row = db.query_one(statement).await.unwrap().unwrap();
        let plan: serde_json::Value = row.try_get("", "QUERY PLAN").unwrap();
        fn examined(node: &serde_json::Value) -> f64 {
            let own = if node["Relation Name"] == "audit_logs" {
                (node["Actual Rows"].as_f64().unwrap_or(0.0)
                    + node["Rows Removed by Filter"].as_f64().unwrap_or(0.0))
                    * node["Actual Loops"].as_f64().unwrap_or(0.0)
            } else {
                0.0
            };
            own + node["Plans"]
                .as_array()
                .map_or(0.0, |children| children.iter().map(examined).sum())
        }
        assert_eq!(plan[0]["Plan"]["Actual Rows"].as_f64(), Some(1.0));
        assert!(
            examined(&plan[0]["Plan"]) < 100.0,
            "unrelated audit history was scanned: {plan}"
        );
        assert!(plan.to_string().contains("audit_logs_resource_id"));
        test.cleanup().await;
    }

    #[tokio::test]
    async fn vault_first_page_work_does_not_grow_with_matching_history() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping bounded vault audit page: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        temps_schema::run_post_migration_indexes(db.as_ref())
            .await
            .unwrap();
        // A long-lived vault: thousands of matching events spread over its own
        // payload, its service's events and its service-scope events.
        db.execute_unprepared(r#"INSERT INTO access_vaults(id,name,service_ids) VALUES('vault_busy','Busy',ARRAY['svc_busy']);
 INSERT INTO access_service_audit_scopes VALUES('svc_busy:1','vault_busy');
 INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at)
 SELECT 'fixture','UPDATE_ACCESS_VAULT',jsonb_build_object('resource_id','vault_busy')::text,now()-n*interval '1 second',now() FROM generate_series(1,4000) n;
 INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at)
 SELECT 'fixture','UPDATE_ACCESS_SERVICE',jsonb_build_object('resource_id','svc_busy')::text,now()-n*interval '1 second',now() FROM generate_series(1,4000) n;
 INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at)
 SELECT 'fixture','UPDATE_ACCESS_SERVICE',jsonb_build_object('service_scope_key','svc_busy:1')::text,now()-n*interval '1 second',now() FROM generate_series(1,4000) n;
 INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at)
 SELECT 'fixture','UPDATE_ACCESS_SERVICE',jsonb_build_object('resource_id','svc_unrelated_' || n)::text,now(),now() FROM generate_series(1,20000) n;
 ANALYZE audit_logs;"#).await.unwrap();
        let mut statement = resource_ids_statement(
            "vault_busy",
            &AuditLogFilter {
                action: None,
                resource_id: Some("vault_busy"),
                user_id: None,
                from: None,
                to: None,
                limit: 20,
                offset: 0,
            },
            ResourceReadPlan::Attributed,
        );
        statement.sql = format!("EXPLAIN (ANALYZE, FORMAT JSON) {}", statement.sql);
        let row = db.query_one(statement).await.unwrap().unwrap();
        let plan: serde_json::Value = row.try_get("", "QUERY PLAN").unwrap();
        fn examined(node: &serde_json::Value) -> f64 {
            let own = if node["Relation Name"] == "audit_logs" {
                (node["Actual Rows"].as_f64().unwrap_or(0.0)
                    + node["Rows Removed by Filter"].as_f64().unwrap_or(0.0))
                    * node["Actual Loops"].as_f64().unwrap_or(0.0)
            } else {
                0.0
            };
            own + node["Plans"]
                .as_array()
                .map_or(0.0, |children| children.iter().map(examined).sum())
        }
        assert_eq!(plan[0]["Plan"]["Actual Rows"].as_f64(), Some(20.0));
        // 12,000 events match; each of the three candidate branches may read
        // only one page worth of its newest rows.
        assert!(
            examined(&plan[0]["Plan"]) < 400.0,
            "first page examined the vault's whole matching history: {plan}"
        );
        assert!(plan.to_string().contains("_recent"));
        // Deep pages stay correct: the merged window still returns distinct,
        // newest-first ids with no duplicates across branches.
        let deep = AuditId::find_by_statement(resource_ids_statement(
            "vault_busy",
            &AuditLogFilter {
                action: None,
                resource_id: Some("vault_busy"),
                user_id: None,
                from: None,
                to: None,
                limit: 100,
                offset: 100,
            },
            ResourceReadPlan::Attributed,
        ))
        .all(db.as_ref())
        .await
        .unwrap();
        assert_eq!(deep.len(), 100);
        let unique: std::collections::BTreeSet<i32> = deep.iter().map(|row| row.id).collect();
        assert_eq!(unique.len(), 100);
        test.cleanup().await;
    }

    /// A project with a sandbox, a service and a vault that sessions can use.
    const VAULT_FIXTURE_SQL: &str = r#"
INSERT INTO users(id,name,email) VALUES(9931,'Fixture','audit-fixture@example.com');
INSERT INTO projects(id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) VALUES(9931,'Fixture','repo','owner','/','main','nodejs','audit-vault-fixture',now(),now());
INSERT INTO sandboxes(id,public_id,name,user_id,project_id,status,backend) VALUES(9931,'sbx_audit_fixture','Fixture',9931,9931,'running','docker');
INSERT INTO sandbox_access_services(id,project_id,name,policy,max_ttl_seconds,enabled,credential_encrypted) VALUES
 ('svc_one',9931,'One','{}',60,true,'encrypted-fixture'),('svc_two',9931,'Two','{}',60,true,'encrypted-fixture');
INSERT INTO access_vaults(id,project_id,name,service_ids) VALUES('vault_a',9931,'A',ARRAY['svc_one','svc_two']),('vault_b',9931,'B','{}');
INSERT INTO access_bundles(id,project_id,vault_id,name,service_ids,ttl_seconds) VALUES('bundle_a',9931,'vault_a','A',ARRAY['svc_one'],60);
INSERT INTO sandbox_service_grants(id,project_id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at) VALUES('grant_a',9931,'svc_one',9931,1,'{}',9931,now()+interval '1 hour');
"#;

    /// `count` sessions of `vault_a`, named `session_a_<n>`.
    fn sessions_sql(count: u32) -> String {
        format!(
            "INSERT INTO access_sessions(id,project_id,vault_id,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at) \
             SELECT 'session_a_' || n,9931,'vault_a','bundle_a','A',1,'sandbox','sbx_audit_fixture',9931,9931,'{{\"immutable\":\"consent\"}}',ARRAY['grant_a'],now(),now()+interval '1 hour' \
             FROM generate_series(1,{count}) n"
        )
    }

    /// Writes `sql` as pre-migration history: no attribution trigger, and a
    /// backfill cursor covering every row written so far.
    async fn write_legacy_history(db: &sea_orm::DatabaseConnection, sql: &str) {
        db.execute_unprepared(&format!(
            "ALTER TABLE audit_logs DISABLE TRIGGER access_vault_audit_on_log; {sql}; \
             ALTER TABLE audit_logs ENABLE TRIGGER access_vault_audit_on_log; \
             INSERT INTO access_vault_audit_backfill(upper_id) SELECT max(id) FROM audit_logs \
             ON CONFLICT (singleton) DO UPDATE SET upper_id = excluded.upper_id"
        ))
        .await
        .unwrap();
    }

    async fn page_ids(
        db: &sea_orm::DatabaseConnection,
        vault_id: &str,
        filter: &AuditLogFilter<'_>,
        plan: ResourceReadPlan,
    ) -> Vec<i32> {
        AuditId::find_by_statement(resource_ids_statement(vault_id, filter, plan))
            .all(db)
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect()
    }

    async fn explain(
        db: &sea_orm::DatabaseConnection,
        filter: &AuditLogFilter<'_>,
        plan: ResourceReadPlan,
    ) -> serde_json::Value {
        let mut statement = resource_ids_statement("vault_a", filter, plan);
        statement.sql = format!("EXPLAIN (ANALYZE, FORMAT JSON) {}", statement.sql);
        let row = db.query_one(statement).await.unwrap().unwrap();
        let plan: serde_json::Value = row.try_get("", "QUERY PLAN").unwrap();
        plan[0]["Plan"].clone()
    }

    fn plan_nodes(node: &serde_json::Value) -> Vec<&serde_json::Value> {
        let mut nodes = vec![node];
        for child in node["Plans"].as_array().into_iter().flatten() {
            nodes.extend(plan_nodes(child));
        }
        nodes
    }

    /// Rows read from audit and attribution tables, over every loop.
    fn rows_examined(plan: &serde_json::Value) -> f64 {
        plan_nodes(plan)
            .into_iter()
            .filter(|node| {
                matches!(
                    node["Relation Name"].as_str(),
                    Some("audit_logs" | "access_vault_audit_events")
                )
            })
            .map(|node| {
                (node["Actual Rows"].as_f64().unwrap_or(0.0)
                    + node["Rows Removed by Filter"].as_f64().unwrap_or(0.0))
                    * node["Actual Loops"].as_f64().unwrap_or(0.0)
            })
            .sum()
    }

    /// Largest number of times one `audit_logs` probe ran.
    fn max_audit_probe_loops(plan: &serde_json::Value) -> f64 {
        plan_nodes(plan)
            .into_iter()
            .filter(|node| node["Relation Name"] == "audit_logs")
            .filter_map(|node| node["Actual Loops"].as_f64())
            .fold(0.0, f64::max)
    }

    fn relations(plan: &serde_json::Value) -> std::collections::BTreeSet<String> {
        plan_nodes(plan)
            .into_iter()
            .filter_map(|node| node["Relation Name"].as_str().map(str::to_owned))
            .collect()
    }

    /// One line per plan node, for the test output.
    fn plan_shape(node: &serde_json::Value, depth: usize, out: &mut String) {
        use std::fmt::Write as _;
        let _ = writeln!(
            out,
            "{:indent$}{} {} {} loops={} rows={}",
            "",
            node["Node Type"].as_str().unwrap_or("?"),
            node["Relation Name"].as_str().unwrap_or(""),
            node["Index Name"].as_str().unwrap_or(""),
            node["Actual Loops"],
            node["Actual Rows"],
            indent = depth * 2
        );
        for child in node["Plans"].as_array().into_iter().flatten() {
            plan_shape(child, depth + 1, out);
        }
    }

    /// A vault with thousands of sessions and service versions: the read-time
    /// enumeration probes `audit_logs` once per key, the attributed read does
    /// not, and both return the same page.
    #[tokio::test]
    async fn vault_page_work_does_not_grow_with_sessions_or_service_versions() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping vault audit key-count bound: database unavailable");
            return;
        }
        const KEYS: u32 = 2_000;
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        temps_schema::run_post_migration_indexes(db.as_ref())
            .await
            .unwrap();
        db.execute_unprepared(VAULT_FIXTURE_SQL).await.unwrap();
        db.execute_unprepared(&format!(
            "{}; INSERT INTO access_service_audit_scopes SELECT 'svc_one:' || n,'vault_a' FROM generate_series(1,{KEYS}) n",
            sessions_sql(KEYS)
        ))
        .await
        .unwrap();
        // Two events per session and per service version, all older than the
        // page, plus unrelated history.
        write_legacy_history(
            db.as_ref(),
            &format!(
                "INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at) \
                 SELECT 'fixture','REVOKE_ACCESS_SESSION',jsonb_build_object('resource_id','session_a_' || (n % {KEYS} + 1))::text,now()-n*interval '1 second',now() FROM generate_series(1,{events}) n; \
                 INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at) \
                 SELECT 'fixture','UPDATE_ACCESS_SERVICE',jsonb_build_object('resource_id','svc_one','service_scope_key','svc_one:' || (n % {KEYS} + 1))::text,now()-n*interval '1 second',now() FROM generate_series(1,{events}) n; \
                 INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at) \
                 SELECT 'fixture','UPDATE_ACCESS_SERVICE',jsonb_build_object('resource_id','svc_unrelated_' || n)::text,now(),now() FROM generate_series(1,20000) n",
                events = KEYS * 2
            ),
        )
        .await;
        db.execute_unprepared(
            "ANALYZE audit_logs; ANALYZE access_sessions; ANALYZE access_service_audit_scopes",
        )
        .await
        .unwrap();
        let first = AuditLogFilter {
            action: None,
            resource_id: Some("vault_a"),
            user_id: None,
            from: None,
            to: None,
            limit: 20,
            offset: 0,
        };
        let deep = AuditLogFilter {
            limit: 100,
            offset: 100,
            ..first
        };

        let before = explain(db.as_ref(), &first, ResourceReadPlan::Enumerated).await;
        let mut shape = String::new();
        plan_shape(&before, 0, &mut shape);
        eprintln!("enumerated first page:\n{shape}");
        assert!(
            max_audit_probe_loops(&before) >= f64::from(KEYS),
            "the enumeration should probe once per key: {before}"
        );
        let expected_first =
            page_ids(db.as_ref(), "vault_a", &first, ResourceReadPlan::Enumerated).await;
        let expected_deep =
            page_ids(db.as_ref(), "vault_a", &deep, ResourceReadPlan::Enumerated).await;
        assert_eq!(expected_first.len(), 20);
        assert_eq!(expected_deep.len(), 100);

        let summary = temps_schema::run_vault_audit_backfill(db.as_ref())
            .await
            .unwrap();
        assert!(summary.complete);
        assert_eq!(summary.attributed, i64::from(KEYS) * 4);
        db.execute_unprepared("ANALYZE access_vault_audit_events")
            .await
            .unwrap();

        for (filter, expected) in [(&first, &expected_first), (&deep, &expected_deep)] {
            let after = explain(db.as_ref(), filter, ResourceReadPlan::Attributed).await;
            let mut shape = String::new();
            plan_shape(&after, 0, &mut shape);
            eprintln!(
                "attributed page (limit {}, offset {}):\n{shape}",
                filter.limit, filter.offset
            );
            let window = f64::from(filter.limit + filter.offset);
            // Three branches, each at most one window of its newest rows,
            // plus the audit row each attributed candidate joins.
            assert!(
                rows_examined(&after) <= 4.0 * window + 10.0,
                "attributed read examined more than its window: {after}"
            );
            assert!(max_audit_probe_loops(&after) <= window + 1.0, "{after}");
            let touched = relations(&after);
            for child in [
                "access_sessions",
                "access_service_audit_scopes",
                "access_bundles",
                "access_vault_links",
                "access_vault_service_history",
                "access_vaults",
            ] {
                assert!(
                    !touched.contains(child),
                    "attributed read touched {child}: {after}"
                );
            }
            assert!(after
                .to_string()
                .contains("access_vault_audit_events_recent"));
            assert_eq!(
                &page_ids(db.as_ref(), "vault_a", filter, ResourceReadPlan::Attributed).await,
                expected
            );
        }
        test.cleanup().await;
    }

    /// Every vault, filter and page returns the same events through the
    /// attribution table, after the backfill, as through the enumeration;
    /// including membership that changes before and after the backfill, and
    /// services that leave a vault.
    #[tokio::test]
    async fn backfilled_attribution_returns_the_enumerated_events() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping vault audit backfill equivalence: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(VAULT_FIXTURE_SQL).await.unwrap();
        db.execute_unprepared(&format!(
            "{}; INSERT INTO access_service_audit_scopes VALUES('svc_one:1','vault_a'),('svc_one:2','vault_a'),('svc_two:1','vault_a')",
            sessions_sql(3)
        ))
        .await
        .unwrap();
        write_legacy_history(
            db.as_ref(),
            r#"INSERT INTO audit_logs(user_id,user_agent,operation_type,data,audit_date,created_at) VALUES
 (9931,'fixture','UPDATE_ACCESS_VAULT','{"resource_id":"vault_a"}',now()-interval '40 minutes',now()),
 (NULL,'fixture','UPDATE_ACCESS_VAULT','{"resource_id":"vault_b"}',now()-interval '39 minutes',now()),
 (9931,'fixture','REVOKE_ACCESS_SESSION','{"resource_id":"session_a_1","vault_id":"vault_a"}',now()-interval '38 minutes',now()),
 (NULL,'fixture','REVOKE_ACCESS_VAULT_LINK','{"resource_id":"link_gone","vault_id":"vault_b"}',now()-interval '37 minutes',now()),
 (9931,'fixture','CREATE_ACCESS_SERVICE','{"resource_id":"svc_one","service_scope_key":"svc_one:1"}',now()-interval '36 minutes',now()),
 (NULL,'fixture','UPDATE_ACCESS_SERVICE','{"resource_id":"svc_one","service_scope_key":"svc_one:2"}',now()-interval '35 minutes',now()),
 (9931,'fixture','UPDATE_ACCESS_SERVICE','{"resource_id":"svc_two","service_scope_key":"svc_two:1"}',now()-interval '34 minutes',now()),
 (NULL,'fixture','UPDATE_ACCESS_SERVICE','{"resource_id":"svc_one"}',now()-interval '33 minutes',now()),
 (9931,'fixture','UPDATE_ACCESS_SERVICE','{"resource_id":"svc_one"}',now()-interval '32 minutes',now()),
 (NULL,'fixture','UPDATE_ACCESS_SERVICE','{"resource_id":"svc_two"}',now()-interval '31 minutes',now()),
 (9931,'fixture','CREATE_ACCESS_BUNDLE','{"resource_id":"bundle_a"}',now()-interval '30 minutes',now()),
 (NULL,'fixture','CREATE_ACCESS_SESSION','{"resource_id":"session_a_1"}',now()-interval '20 minutes',now()),
 (9931,'fixture','CREATE_ACCESS_SESSION','{"resource_id":"session_a_2"}',now()-interval '19 minutes',now()),
 (NULL,'fixture','UPDATE_ACCESS_SESSION','{"resource_id":"session_a_2","vault_id":"vault_other"}',now()-interval '18 minutes',now()),
 (9931,'fixture','UPDATE_ACCESS_SERVICE','{"resource_id":"svc_other"}',now()-interval '17 minutes',now()),
 (NULL,'fixture','UPDATE_ACCESS_VAULT','not JSON',now()-interval '16 minutes',now()),
 (9931,'fixture','UPDATE_ACCESS_SERVICE','{"resource_id":"svc_two"}',now()-interval '15 minutes',now())"#,
        )
        .await;
        // Membership that changed after the history was written but before the
        // backfill: a link captured svc_one's first version for vault_b, and
        // svc_two moved from vault_a to vault_b.
        db.execute_unprepared(
            "INSERT INTO access_service_audit_scopes VALUES('svc_one:1','vault_b');
             UPDATE access_vaults SET service_ids=ARRAY['svc_one'] WHERE id='vault_a';
             UPDATE access_vaults SET service_ids=ARRAY['svc_two'] WHERE id='vault_b';",
        )
        .await
        .unwrap();

        let now = chrono::Utc::now();
        let base = AuditLogFilter {
            action: None,
            resource_id: None,
            user_id: None,
            from: None,
            to: None,
            limit: 100,
            offset: 0,
        };
        let filters = [
            base,
            AuditLogFilter {
                action: Some("SERVICE"),
                ..base
            },
            AuditLogFilter {
                user_id: Some(9931),
                ..base
            },
            AuditLogFilter {
                from: Some(now - chrono::Duration::minutes(35) - chrono::Duration::seconds(30)),
                to: Some(now - chrono::Duration::minutes(18) - chrono::Duration::seconds(30)),
                ..base
            },
            AuditLogFilter { limit: 3, ..base },
            AuditLogFilter {
                limit: 3,
                offset: 3,
                ..base
            },
            AuditLogFilter {
                limit: 3,
                offset: 9,
                ..base
            },
        ];
        async fn pages(
            db: &sea_orm::DatabaseConnection,
            filters: &[AuditLogFilter<'_>],
            plan: ResourceReadPlan,
        ) -> Vec<Vec<i32>> {
            let mut pages = Vec::new();
            for vault_id in ["vault_a", "vault_b"] {
                for filter in filters {
                    let filter = AuditLogFilter {
                        resource_id: Some(vault_id),
                        ..*filter
                    };
                    pages.push(page_ids(db, vault_id, &filter, plan).await);
                }
            }
            pages
        }

        let enumerated = pages(db.as_ref(), &filters, ResourceReadPlan::Enumerated).await;
        // vault_a: own, named, three scoped, svc_one x2, svc_two x2 (it held
        // svc_two), bundle, two sessions. vault_b: own, named, svc_one:1,
        // svc_two x2.
        assert_eq!(enumerated[0].len(), 12);
        assert_eq!(enumerated[filters.len()].len(), 5);
        let summary = temps_schema::run_vault_audit_backfill(db.as_ref())
            .await
            .unwrap();
        assert!(summary.complete && summary.batches > 0);
        assert_eq!(
            pages(db.as_ref(), &filters, ResourceReadPlan::Attributed).await,
            enumerated
        );

        // After the backfill: live events, a later link for svc_two's version,
        // svc_one joining vault_b, and vault_a retiring svc_one.
        db.execute_unprepared(
            r#"INSERT INTO audit_logs(user_id,user_agent,operation_type,data,audit_date,created_at) VALUES
 (9931,'fixture','UPDATE_ACCESS_SERVICE','{"resource_id":"svc_two"}',now()-interval '10 minutes',now()),
 (NULL,'fixture','REVOKE_ACCESS_SESSION','{"resource_id":"session_a_3"}',now()-interval '9 minutes',now()),
 (9931,'fixture','UPDATE_ACCESS_SERVICE','{"resource_id":"svc_one","service_scope_key":"svc_one:3"}',now()-interval '8 minutes',now());
 INSERT INTO access_service_audit_scopes VALUES('svc_two:1','vault_b'),('svc_one:3','vault_a');
 UPDATE access_vaults SET service_ids=ARRAY['svc_two','svc_one'] WHERE id='vault_b';
 UPDATE access_vaults SET service_ids='{}' WHERE id='vault_a';
 INSERT INTO audit_logs(user_id,user_agent,operation_type,data,audit_date,created_at) VALUES
 (NULL,'fixture','DELETE_ACCESS_SERVICE','{"resource_id":"svc_one"}',now()-interval '7 minutes',now());"#,
        )
        .await
        .unwrap();
        let enumerated = pages(db.as_ref(), &filters, ResourceReadPlan::Enumerated).await;
        // vault_a: + svc_two, session_a_3, svc_one:3 and svc_one's deletion.
        // vault_b: + svc_two, svc_two:1, and svc_one's three unscoped events.
        assert_eq!(enumerated[0].len(), 16);
        assert_eq!(enumerated[filters.len()].len(), 10);
        assert_eq!(
            pages(db.as_ref(), &filters, ResourceReadPlan::Attributed).await,
            enumerated
        );
        test.cleanup().await;
    }

    #[tokio::test]
    async fn service_events_keep_their_write_scope_after_moves_and_retirement() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping immutable service audit scope: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(r#"
INSERT INTO access_vaults(id,name,service_ids) VALUES('vault_first','First',ARRAY['svc_fixture']),('vault_second','Second','{}');
INSERT INTO access_service_audit_scopes VALUES('svc_fixture:2','vault_first');
UPDATE access_vaults SET service_ids='{}' WHERE id='vault_first';
UPDATE access_vaults SET service_ids=ARRAY['svc_fixture'] WHERE id='vault_second';
INSERT INTO access_service_audit_scopes VALUES('svc_fixture:3','vault_second'),('svc_fixture:4','vault_second');
UPDATE access_vaults SET service_ids='{}' WHERE id='vault_second';
INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at) VALUES
('fixture','CREATE_ACCESS_SERVICE','{"resource_id":"svc_fixture","service_scope_key":"svc_fixture:1"}',now(),now()),
('fixture','UPDATE_ACCESS_SERVICE','{"resource_id":"svc_fixture","service_scope_key":"svc_fixture:2"}',now(),now()),
('fixture','UPDATE_ACCESS_SERVICE','{"resource_id":"svc_fixture","service_scope_key":"svc_fixture:3"}',now(),now()),
('fixture','DELETE_ACCESS_SERVICE','{"resource_id":"svc_fixture","service_scope_key":"svc_fixture:4"}',now(),now());
"#).await.unwrap();
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let service = AuditService::new(
            db.clone(),
            Arc::new(IpAddressService::new(db.clone(), geoip)),
        );
        for (vault_id, expected) in [
            ("vault_first", vec!["svc_fixture:2"]),
            ("vault_second", vec!["svc_fixture:3", "svc_fixture:4"]),
        ] {
            let page = service
                .filter_audit_logs(AuditLogFilter {
                    action: None,
                    resource_id: Some(vault_id),
                    user_id: None,
                    from: None,
                    to: None,
                    limit: 20,
                    offset: 0,
                })
                .await
                .unwrap();
            let mut keys: Vec<String> = page
                .iter()
                .map(|row| {
                    serde_json::from_str::<serde_json::Value>(&row.log.data).unwrap()
                        ["service_scope_key"]
                        .as_str()
                        .unwrap()
                        .into()
                })
                .collect();
            keys.sort();
            assert_eq!(keys, expected);
        }
        test.cleanup().await;
    }

    #[tokio::test]
    async fn resource_filter_excludes_other_resources_and_malformed_payloads_before_paging() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping resource audit filter: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(
            r#"INSERT INTO access_vaults(id,name,service_ids) VALUES ('vault_fixture','Fixture',ARRAY['service_legacy']);
        INSERT INTO access_bundles(id,vault_id,name,service_ids,ttl_seconds) VALUES ('bundle_legacy','vault_fixture','Fixture',ARRAY['service_legacy'],60);
        INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at) VALUES
        ('fixture','UPDATE_ACCESS_VAULT','{"resource_id":"vault_fixture"}',now(),now()),
        ('fixture','UPDATE_ACCESS_VAULT','{"resource_id":"vault_fixture"}',now(),now()),
        ('fixture','UPDATE_ACCESS_VAULT','{"resource_id":"vault_other"}',now(),now()),
        ('fixture','UPDATE_ACCESS_VAULT','not JSON',now(),now()),
        ('fixture','CREATE_ACCESS_BUNDLE','{"resource_id":"bundle_legacy"}',now(),now()),
        ('fixture','UPDATE_ACCESS_SERVICE','{"resource_id":"service_legacy"}',now(),now()),
        ('fixture','REVOKE_ACCESS_VAULT_LINK','{"resource_id":"link_deleted","vault_id":"vault_fixture"}',now(),now()),
        ('fixture','REVOKE_ACCESS_SESSION','{"resource_id":"session_deleted","vault_id":"vault_fixture"}',now(),now()),
        ('fixture','UPDATE_ACCESS_BUNDLE','{"resource_id":"bundle_legacy","vault_id":"vault_other"}',now(),now())"#,
        )
        .await
        .unwrap();
        // Retirement removes membership before emitting its audit event. Both
        // that deletion and the earlier write must remain in the vault history.
        db.execute_unprepared(
            r#"UPDATE access_vaults SET service_ids='{}' WHERE id='vault_fixture';
        INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at) VALUES
        ('fixture','DELETE_ACCESS_SERVICE','{"resource_id":"service_legacy"}',now(),now()),
        ('fixture','DELETE_ACCESS_SERVICE','{"resource_id":"service_other"}',now(),now())"#,
        )
        .await
        .unwrap();
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let service = AuditService::new(
            db.clone(),
            Arc::new(IpAddressService::new(db.clone(), geoip)),
        );
        let mut ids = Vec::new();
        for offset in 0..8 {
            let page = service
                .filter_audit_logs(AuditLogFilter {
                    action: None,
                    resource_id: Some("vault_fixture"),
                    user_id: None,
                    from: None,
                    to: None,
                    limit: 1,
                    offset,
                })
                .await
                .unwrap();
            if offset < 7 {
                assert_eq!(page.len(), 1);
                assert!(!page[0].log.data.contains("vault_other"));
                assert!(!page[0].log.data.contains("service_other"));
                ids.push(page[0].log.id);
            } else {
                assert!(page.is_empty());
            }
        }
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 7);
        drop(service);
        drop(db);
        test.cleanup().await;
    }

    #[tokio::test]
    async fn resource_query_failure_preserves_requested_id() {
        let service = service_with(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([DbErr::Custom("fixture failure".into())])
                .into_connection(),
        );
        let error = service
            .filter_audit_logs(AuditLogFilter {
                action: None,
                resource_id: Some("vault_missing"),
                user_id: None,
                from: None,
                to: None,
                limit: 20,
                offset: 0,
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error, AuditQueryError::Read { resource_id: Some(ref id), .. } if id == "vault_missing")
        );
    }

    fn log_row(user_id: Option<i32>) -> audit_logs::Model {
        let now = Utc::now();
        audit_logs::Model {
            id: 1,
            user_id,
            user_agent: "test-agent".to_string(),
            operation_type: "user.login".to_string(),
            ip_address_id: None,
            audit_date: now,
            created_at: now,
            data: "{}".to_string(),
        }
    }

    #[derive(Serialize)]
    struct TestAuditOperation {
        user_id: Option<i32>,
        operation_type: &'static str,
        ip_address: Option<String>,
    }

    impl AuditOperation for TestAuditOperation {
        fn operation_type(&self) -> String {
            self.operation_type.to_string()
        }

        fn user_id(&self) -> Option<i32> {
            self.user_id
        }

        fn ip_address(&self) -> Option<String> {
            self.ip_address.clone()
        }

        fn user_agent(&self) -> &str {
            "test-agent"
        }

        fn serialize(&self) -> temps_core::AuditResult<String> {
            temps_core::serialize_audit_operation(self)
        }
    }

    async fn persisted_actor_value<T: AuditOperation>(
        operation: &T,
        user_id: Option<i32>,
    ) -> Value {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![log_row(user_id)]])
                .into_connection(),
        );
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip));
        let service = AuditService::new(db.clone(), ip_service);

        service
            .create_audit_log_typed(operation)
            .await
            .expect("test audit should be inserted");

        drop(service);
        let transactions = Arc::try_unwrap(db)
            .expect("audit service should release the database connection")
            .into_transaction_log();
        let statement = &transactions
            .first()
            .expect("audit insert should execute one statement")
            .statements()[0];
        statement
            .values
            .as_ref()
            .expect("audit insert should bind values")
            .0
            .first()
            .expect("user_id should be the first bound audit value")
            .clone()
    }

    #[tokio::test]
    async fn failed_insert_returns_a_write_error_naming_the_operation() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom("store unavailable".to_string())])
                .into_connection(),
        );
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip));
        let service = AuditService::new(db, ip_service);
        let operation = TestAuditOperation {
            user_id: Some(42),
            operation_type: "TEST_OPERATION",
            ip_address: None,
        };

        let error = service.create_audit_log(&operation).await.unwrap_err();

        assert!(matches!(
            &error,
            AuditError::Write { operation, .. } if operation == "TEST_OPERATION"
        ));
        assert_eq!(
            error.to_string(),
            "Failed to create audit log for TEST_OPERATION: Custom Error: store unavailable"
        );
    }

    #[tokio::test]
    async fn test_create_audit_log_persists_null_actor() {
        let operation = TestAuditOperation {
            user_id: None,
            operation_type: "TEST_OPERATION",
            ip_address: None,
        };
        assert_eq!(
            persisted_actor_value(&operation, operation.user_id()).await,
            Value::Int(None)
        );
    }

    #[tokio::test]
    async fn test_create_audit_log_persists_known_actor() {
        let operation = TestAuditOperation {
            user_id: Some(42),
            operation_type: "TEST_OPERATION",
            ip_address: None,
        };
        assert_eq!(
            persisted_actor_value(&operation, operation.user_id()).await,
            Value::Int(Some(42))
        );
    }

    /// By convention an event no user caused carries actor `0`. No such user
    /// exists, so it is bound as "no user".
    #[tokio::test]
    async fn an_actor_that_is_not_a_user_is_bound_as_no_user() {
        let operation = TestAuditOperation {
            user_id: Some(0),
            operation_type: "TEST_OPERATION",
            ip_address: None,
        };
        assert_eq!(
            persisted_actor_value(&operation, None).await,
            Value::Int(None)
        );
    }

    /// The same event against the real schema: `audit_logs.user_id` references
    /// `users`, so an actor of `0` fails the insert unless it is stored as
    /// "no user", and the event would be lost.
    #[tokio::test]
    async fn an_event_no_user_caused_is_stored_under_the_real_schema() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping system-actor audit write: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip));
        let service = AuditService::new(db, ip_service);
        let operation = TestAuditOperation {
            user_id: Some(0),
            operation_type: "TEST_SYSTEM_OPERATION",
            ip_address: None,
        };

        let stored = service
            .create_audit_log_typed(&operation)
            .await
            .expect("an event no user caused should be stored");

        assert_eq!(stored.user_id, None);
        assert_eq!(stored.operation_type, "TEST_SYSTEM_OPERATION");
        drop(service);
        test.cleanup().await;
    }

    /// Records what the audit writer offers, accepting one operation type.
    struct RecordingSink {
        accepted: &'static str,
        offered: std::sync::Mutex<Vec<temps_core::AuditedEvent>>,
    }

    impl RecordingSink {
        fn accepting(accepted: &'static str) -> Arc<Self> {
            Arc::new(Self {
                accepted,
                offered: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn offered(&self) -> Vec<temps_core::AuditedEvent> {
            self.offered.lock().unwrap().clone()
        }
    }

    impl temps_core::AuditEventSink for RecordingSink {
        fn accepts(&self, operation_type: &str) -> bool {
            operation_type == self.accepted
        }

        fn offer(&self, event: temps_core::AuditedEvent) {
            self.offered.lock().unwrap().push(event);
        }
    }

    fn service_with_sink(
        db: sea_orm::DatabaseConnection,
        sink: Arc<RecordingSink>,
    ) -> AuditService {
        let tap = Arc::new(AuditEventTap::new());
        tap.install(sink).unwrap();
        service_with(db).with_event_tap(tap)
    }

    #[tokio::test]
    async fn a_stored_row_is_offered_to_the_sink_with_its_resolved_network() {
        let now = Utc::now();
        let ip = temps_entities::ip_geolocations::Model {
            id: 77,
            ip_address: "203.0.113.92".to_string(),
            latitude: None,
            longitude: None,
            region: None,
            city: Some("Lisbon".to_string()),
            country: "Portugal".to_string(),
            country_code: Some("PT".to_string()),
            timezone: None,
            is_eu: true,
            asn_org: Some("Example Networks".to_string()),
            is_hosting_provider: Some(false),
            asn_number: Some(64500),
            hosting_classifier_version: None,
            created_at: now,
            updated_at: now,
            last_used_at: Some(now),
        };
        let stored = audit_logs::Model {
            id: 31,
            user_id: Some(42),
            user_agent: "test-agent".to_string(),
            operation_type: "WATCHED_OPERATION".to_string(),
            ip_address_id: Some(77),
            audit_date: now,
            created_at: now,
            data: r#"{"stored":"payload"}"#.to_string(),
        };
        let sink = RecordingSink::accepting("WATCHED_OPERATION");
        let service = service_with_sink(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![ip]])
                .append_query_results([vec![stored]])
                .into_connection(),
            sink.clone(),
        );
        let operation = TestAuditOperation {
            user_id: Some(42),
            operation_type: "WATCHED_OPERATION",
            ip_address: Some("203.0.113.92".to_string()),
        };

        service.create_audit_log(&operation).await.unwrap();

        let offered = sink.offered();
        assert_eq!(offered.len(), 1);
        let event = &offered[0];
        assert_eq!(event.audit_log_id, 31);
        assert_eq!(event.operation_type, "WATCHED_OPERATION");
        assert_eq!(event.actor_user_id, Some(42));
        assert_eq!(event.ip_address.as_deref(), Some("203.0.113.92"));
        assert_eq!(event.user_agent, "test-agent");
        assert_eq!(event.data, r#"{"stored":"payload"}"#);
        assert_eq!(
            event.network,
            Some(AuditedNetwork {
                country: Some("Portugal".to_string()),
                country_code: Some("PT".to_string()),
                city: Some("Lisbon".to_string()),
                asn_number: Some(64500),
                asn_organization: Some("Example Networks".to_string()),
            })
        );
    }

    #[tokio::test]
    async fn a_row_the_sink_does_not_accept_is_stored_and_not_offered() {
        let sink = RecordingSink::accepting("WATCHED_OPERATION");
        let service = service_with_sink(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![log_row(Some(42))]])
                .into_connection(),
            sink.clone(),
        );
        let operation = TestAuditOperation {
            user_id: Some(42),
            operation_type: "OTHER_OPERATION",
            ip_address: None,
        };

        service.create_audit_log(&operation).await.unwrap();

        assert!(sink.offered().is_empty());
    }

    #[tokio::test]
    async fn a_row_that_could_not_be_stored_is_not_offered() {
        let sink = RecordingSink::accepting("WATCHED_OPERATION");
        let service = service_with_sink(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom("store unavailable".to_string())])
                .into_connection(),
            sink.clone(),
        );
        let operation = TestAuditOperation {
            user_id: Some(42),
            operation_type: "WATCHED_OPERATION",
            ip_address: None,
        };

        assert!(service.create_audit_log(&operation).await.is_err());
        assert!(sink.offered().is_empty());
    }

    #[tokio::test]
    async fn permission_denial_keeps_ip_in_json_without_geolocation_row() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![log_row(Some(42))]])
                .into_connection(),
        );
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip));
        let service = AuditService::new(db.clone(), ip_service);
        let operation = TestAuditOperation {
            user_id: Some(42),
            operation_type: PERMISSION_DENIED_OPERATION,
            ip_address: Some("203.0.113.91".to_string()),
        };

        service
            .create_audit_log_typed(&operation)
            .await
            .expect("permission denial audit should persist");
        drop(service);
        let transactions = Arc::try_unwrap(db)
            .expect("audit service should release database")
            .into_transaction_log();
        let statements: Vec<_> = transactions
            .iter()
            .flat_map(|transaction| transaction.statements())
            .collect();
        assert_eq!(statements.len(), 1, "denial must only insert the audit row");
        assert!(statements[0].sql.contains("INSERT INTO \"audit_logs\""));
        assert!(!statements[0].sql.contains("ip_geolocations"));
        assert!(AuditOperation::serialize(&operation)
            .expect("test audit should serialize")
            .contains("203.0.113.91"));
    }

    #[tokio::test]
    async fn visitor_enrichment_keeps_ip_in_json_without_geolocation_row() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![log_row(None)]])
                .into_connection(),
        );
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip));
        let service = AuditService::new(db.clone(), ip_service);
        let operation = TestAuditOperation {
            user_id: None,
            operation_type: VISITOR_ENRICHED_OPERATION,
            ip_address: Some("203.0.113.93".to_string()),
        };

        service
            .create_audit_log_typed(&operation)
            .await
            .expect("visitor enrichment audit should persist");
        drop(service);
        let transactions = Arc::try_unwrap(db)
            .expect("audit service should release database")
            .into_transaction_log();
        let statements: Vec<_> = transactions
            .iter()
            .flat_map(|transaction| transaction.statements())
            .collect();
        assert_eq!(statements.len(), 1, "must only insert the audit row");
        assert!(!statements[0].sql.contains("ip_geolocations"));
    }

    #[tokio::test]
    async fn normal_audit_still_enriches_existing_ip() {
        let now = Utc::now();
        let ip = temps_entities::ip_geolocations::Model {
            id: 77,
            ip_address: "203.0.113.92".to_string(),
            latitude: None,
            longitude: None,
            region: None,
            city: None,
            country: "".to_string(),
            country_code: None,
            timezone: None,
            is_eu: false,
            asn_org: None,
            is_hosting_provider: None,
            asn_number: None,
            hosting_classifier_version: None,
            created_at: now,
            updated_at: now,
            last_used_at: None,
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![ip]])
                .append_query_results([vec![log_row(Some(42))]])
                .into_connection(),
        );
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip));
        let service = AuditService::new(db.clone(), ip_service);
        let operation = TestAuditOperation {
            user_id: Some(42),
            operation_type: "NORMAL_AUDIT",
            ip_address: Some("203.0.113.92".to_string()),
        };

        service
            .create_audit_log_typed(&operation)
            .await
            .expect("normal audit should enrich IP");
        drop(service);
        let transactions = Arc::try_unwrap(db)
            .expect("audit service should release database")
            .into_transaction_log();
        let sql = transactions
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(|statement| statement.sql.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(sql.contains("FROM \"ip_geolocations\""));
        assert!(sql.contains("INSERT INTO \"audit_logs\""));
    }

    #[tokio::test]
    async fn test_get_log_by_id_without_user_skips_user_lookup() {
        // Only the audit row itself is prepared. If the service issued a
        // users lookup for a log whose user_id is NULL (account deleted),
        // the mock would have no result for it and the call would error.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![log_row(None)]])
            .into_connection();
        let service = service_with(db);

        let details = service
            .get_log_by_id(1)
            .await
            .expect("audit log 1 with NULL user_id should load")
            .expect("audit log 1 should exist");

        assert_eq!(details.log.user_id, None);
        assert!(details.user.is_none());
    }

    #[tokio::test]
    async fn test_get_log_by_id_with_user_id_performs_user_lookup() {
        // A second (empty) result set is prepared for the users query: the
        // service must consume it when user_id is present, and tolerate the
        // referenced user row being absent.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![log_row(Some(7))]])
            .append_query_results([Vec::<temps_entities::users::Model>::new()])
            .into_connection();
        let service = service_with(db);

        let details = service
            .get_log_by_id(1)
            .await
            .expect("audit log 1 with user_id 7 should load")
            .expect("audit log 1 should exist");

        assert_eq!(details.log.user_id, Some(7));
        assert!(details.user.is_none());
    }

    #[tokio::test]
    async fn permission_denied_retention_is_bounded_and_parameterized() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 37,
                }])
                .into_connection(),
        );
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip));
        let service = AuditService::new(db.clone(), ip_service);
        let cutoff = Utc::now() - chrono::Duration::days(PERMISSION_DENIED_RETENTION_DAYS);

        let deleted = service
            .prune_permission_denied_before(cutoff, 128)
            .await
            .expect("bounded retention delete should succeed");
        assert_eq!(deleted, 37);

        drop(service);
        let transactions = Arc::try_unwrap(db)
            .expect("audit service should release the database connection")
            .into_transaction_log();
        let statement = &transactions
            .first()
            .expect("retention should execute one statement")
            .statements()[0];
        assert!(statement.sql.contains("operation_type = $1"));
        assert!(statement.sql.contains("audit_date < $2"));
        assert!(statement.sql.contains("LIMIT $3"));
        assert!(statement.sql.contains("ORDER BY audit_date ASC, id ASC"));
        assert_eq!(
            statement
                .values
                .as_ref()
                .expect("retention statement binds values")
                .0
                .len(),
            3
        );
        assert!(!statement.sql.contains(PERMISSION_DENIED_OPERATION));
    }

    #[tokio::test]
    async fn permission_denied_retention_rejects_unbounded_batches() {
        let service = service_with(MockDatabase::new(DatabaseBackend::Postgres).into_connection());

        for batch_size in [0, PERMISSION_DENIED_PRUNE_BATCH_SIZE + 1] {
            let error = service
                .prune_permission_denied_before(Utc::now(), batch_size)
                .await
                .expect_err("invalid batch must fail before querying");
            assert!(matches!(
                error,
                AuditMaintenanceError::InvalidBatchSize {
                    batch_size: actual,
                    max_batch_size: PERMISSION_DENIED_PRUNE_BATCH_SIZE,
                } if actual == batch_size
            ));
        }
    }

    #[tokio::test]
    async fn permission_denied_retention_database_error_has_context() {
        let service = service_with(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_errors([DbErr::Custom("retention unavailable".to_string())])
                .into_connection(),
        );
        let cutoff = Utc::now() - chrono::Duration::days(PERMISSION_DENIED_RETENTION_DAYS);

        let error = service
            .prune_permission_denied_before(cutoff, 256)
            .await
            .expect_err("database failure should be typed");
        assert!(matches!(
            error,
            AuditMaintenanceError::PrunePermissionDenied {
                cutoff: actual_cutoff,
                batch_size: 256,
                ..
            } if actual_cutoff == cutoff
        ));
    }

    #[test]
    fn retention_capacity_exceeds_maximum_permission_denied_creation_rate() {
        const MAX_ROWS_PER_MINUTE: u64 = 17;
        let intervals_per_hour = PERMISSION_DENIED_PRUNE_INTERVAL.as_secs() / 60;
        assert_eq!(intervals_per_hour, 60);
        assert!(
            PERMISSION_DENIED_PRUNE_BATCH_SIZE > MAX_ROWS_PER_MINUTE * intervals_per_hour,
            "cleanup must delete faster than the recorder can create rows"
        );
    }
}
