// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Postgres [`ErrorEventWriter`]: enrich each event with its client's
//! geolocation and visitor, then store the batch through the normal
//! ingestion path (grouping, regression, alerts) in one transaction.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures::StreamExt;
use sea_orm::DatabaseConnection;
use temps_geo::IpAddressService;

use super::digester::{ErrorEventWriter, EventWriteError, SpooledEvent, WriteOutcome};
use crate::services::error_tracking_service::ErrorTrackingService;
use crate::services::types::{CreateErrorEventData, ErrorTrackingError};

pub struct PostgresErrorEventWriter {
    tracking: Arc<ErrorTrackingService>,
    db: Arc<DatabaseConnection>,
    ip_address_service: Option<Arc<IpAddressService>>,
    telemetry: Arc<dyn temps_core::telemetry::TelemetryReporter>,
    concurrency: usize,
}

impl PostgresErrorEventWriter {
    pub fn new(
        tracking: Arc<ErrorTrackingService>,
        db: Arc<DatabaseConnection>,
        ip_address_service: Option<Arc<IpAddressService>>,
        telemetry: Arc<dyn temps_core::telemetry::TelemetryReporter>,
        concurrency: usize,
    ) -> Self {
        Self {
            tracking,
            db,
            ip_address_service,
            telemetry,
            concurrency: concurrency.max(1),
        }
    }

    fn outcome(&self, receipt: crate::services::types::ErrorIngestReceipt) -> WriteOutcome {
        if !receipt.stored {
            return WriteOutcome::Duplicate;
        }
        // Once-per-instance: "error tracking is in use here".
        self.telemetry.report_once(
            "error_tracking_first_error",
            temps_core::telemetry::TelemetryEvent::new(
                temps_core::telemetry::TelemetryEventKind::ErrorTrackingFirstError,
            ),
        );
        WriteOutcome::Stored
    }

    /// The batch's events with their clients' geolocation and visitor,
    /// looked up once per client address and project.
    async fn enrich_batch(&self, events: &[SpooledEvent]) -> Vec<CreateErrorEventData> {
        let keys: HashSet<(String, i32)> = events
            .iter()
            .filter_map(|spooled| {
                client_address(spooled).map(|ip| (ip.to_string(), spooled.event.project_id))
            })
            .collect();
        let clients: HashMap<(String, i32), ClientFacts> = futures::stream::iter(keys)
            .map(|(ip, project_id)| async move {
                let facts = lookup_client(
                    &ip,
                    project_id,
                    self.ip_address_service.as_ref(),
                    Some(&self.db),
                )
                .await;
                ((ip, project_id), facts)
            })
            .buffer_unordered(self.concurrency)
            .collect()
            .await;
        events
            .iter()
            .map(|spooled| {
                let mut event = spooled.event.clone();
                if let Some(facts) = client_address(spooled)
                    .and_then(|ip| clients.get(&(ip.to_string(), event.project_id)))
                {
                    facts.apply(&mut event);
                }
                event
            })
            .collect()
    }

    /// Store each event alone, `concurrency` at a time.
    async fn write_each(
        &self,
        events: &[SpooledEvent],
    ) -> Vec<Result<WriteOutcome, EventWriteError>> {
        type Indexed<'a> = std::pin::Pin<
            Box<
                dyn std::future::Future<Output = (usize, Result<WriteOutcome, EventWriteError>)>
                    + Send
                    + 'a,
            >,
        >;
        let writes: Vec<Indexed<'_>> = events
            .iter()
            .enumerate()
            .map(|(index, event)| -> Indexed<'_> {
                Box::pin(async move { (index, self.write_one(event).await) })
            })
            .collect();
        let mut results: Vec<(usize, Result<WriteOutcome, EventWriteError>)> =
            futures::stream::iter(writes)
                .buffer_unordered(self.concurrency)
                .collect()
                .await;
        results.sort_by_key(|(index, _)| *index);
        results.into_iter().map(|(_, result)| result).collect()
    }

    async fn write_one(&self, spooled: &SpooledEvent) -> Result<WriteOutcome, EventWriteError> {
        let mut event = spooled.event.clone();
        let project_id = event.project_id;
        enrich_error_event(
            &mut event,
            spooled.client_ip.as_deref(),
            self.ip_address_service.as_ref(),
            Some(&self.db),
        )
        .await;
        match self.tracking.process_error_event_with_receipt(event).await {
            Ok(receipt) => Ok(self.outcome(receipt)),
            Err(error) => Err(classify(project_id, error)),
        }
    }
}

/// Map a storage failure to retry-until-reachable or count-towards-dead-letter.
pub(super) fn classify(project_id: i32, error: ErrorTrackingError) -> EventWriteError {
    let reason = error.to_string();
    let kind = match &error {
        ErrorTrackingError::Database(db) => failure_kind(db),
        _ => FailureKind::Rejected,
    };
    match kind {
        FailureKind::Outage => EventWriteError::Unavailable { project_id, reason },
        FailureKind::Contended => EventWriteError::Contended { project_id, reason },
        FailureKind::Rejected => EventWriteError::Rejected { project_id, reason },
    }
}

/// What a storage failure says about the store, as opposed to the event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FailureKind {
    /// The store cannot take writes right now: retry until it can.
    Outage,
    /// This write lost a race with another (deadlock, serialization): retry
    /// the batch, the store itself is fine.
    Contended,
    /// The store refused this event.
    Rejected,
}

/// Classify a Postgres SQLSTATE. Whole classes count as outages because
/// every code in them is about the server, never the row:
/// * `08` connection exception;
/// * `53` insufficient resources (disk full `53100`, out of memory,
///   too many connections);
/// * `57` operator intervention (statement timeout `57014`, shutdown,
///   cannot connect now);
/// * `58` system error (I/O error on the server);
/// * `25006` read-only transaction: a failover left us on a replica.
pub(super) fn sqlstate_kind(code: &str) -> FailureKind {
    match code {
        "40001" | "40P01" => FailureKind::Contended,
        "25006" => FailureKind::Outage,
        _ if ["08", "53", "57", "58"]
            .iter()
            .any(|class| code.starts_with(class)) =>
        {
            FailureKind::Outage
        }
        _ => FailureKind::Rejected,
    }
}

/// Whether a database error means "the database cannot take writes right
/// now", "this write lost a race", or "this event cannot be stored".
/// Retrying the first two is safe: events are deduplicated.
fn failure_kind(error: &sea_orm::DbErr) -> FailureKind {
    use sea_orm::sqlx::Error as SqlxError;
    use sea_orm::{DbErr, RuntimeErr};
    match error {
        DbErr::ConnectionAcquire(_) | DbErr::Conn(_) => FailureKind::Outage,
        DbErr::Query(RuntimeErr::SqlxError(inner)) | DbErr::Exec(RuntimeErr::SqlxError(inner)) => {
            match inner {
                SqlxError::Io(_)
                | SqlxError::PoolTimedOut
                | SqlxError::PoolClosed
                | SqlxError::WorkerCrashed => FailureKind::Outage,
                SqlxError::Database(db) => db
                    .code()
                    .map_or(FailureKind::Rejected, |code| sqlstate_kind(code.as_ref())),
                _ => FailureKind::Rejected,
            }
        }
        _ => FailureKind::Rejected,
    }
}

#[async_trait::async_trait]
impl ErrorEventWriter for PostgresErrorEventWriter {
    /// Store the batch in one transaction ([`ErrorTrackingService::process_error_events_batch`]).
    /// An outage or a lost race fails every event, so the batch is retried
    /// as it is; a batch the store refused for another reason is stored
    /// event by event, so one bad event is the only one refused.
    async fn write_batch(
        &self,
        events: &[SpooledEvent],
    ) -> Vec<Result<WriteOutcome, EventWriteError>> {
        let enriched = self.enrich_batch(events).await;
        match self.tracking.process_error_events_batch(enriched).await {
            Ok(receipts) => receipts
                .into_iter()
                .zip(events)
                .map(|(receipt, spooled)| match receipt {
                    Ok(receipt) => Ok(self.outcome(receipt)),
                    Err(error) => Err(classify(spooled.event.project_id, error)),
                })
                .collect(),
            Err(error) => {
                let reason = error.to_string();
                match classify(0, error) {
                    EventWriteError::Rejected { .. } => {
                        tracing::warn!(events = events.len(), %reason, "Error event batch refused; storing its events one by one");
                        self.write_each(events).await
                    }
                    EventWriteError::Unavailable { .. } => events
                        .iter()
                        .map(|spooled| {
                            Err(EventWriteError::Unavailable {
                                project_id: spooled.event.project_id,
                                reason: reason.clone(),
                            })
                        })
                        .collect(),
                    EventWriteError::Contended { .. } => events
                        .iter()
                        .map(|spooled| {
                            Err(EventWriteError::Contended {
                                project_id: spooled.event.project_id,
                                reason: reason.clone(),
                            })
                        })
                        .collect(),
                }
            }
        }
    }

    async fn is_available(&self) -> bool {
        self.db.ping().await.is_ok()
    }
}

/// Enrich error event data with IP geolocation and visitor information.
///
/// Resolves the client IP to a geolocation record and looks up the most
/// recent visitor for this project with the same IP address. Runs in the
/// digester, never on the request path.
pub async fn enrich_error_event(
    error_data: &mut CreateErrorEventData,
    client_ip: Option<&str>,
    ip_address_service: Option<&Arc<IpAddressService>>,
    db: Option<&Arc<DatabaseConnection>>,
) {
    let ip = match client_ip.or(error_data.user_ip_address.as_deref()) {
        Some(ip) if !ip.is_empty() => ip.to_string(),
        _ => return,
    };
    lookup_client(&ip, error_data.project_id, ip_address_service, db)
        .await
        .apply(error_data);
}

/// The address an event's client is located by: the connection's, else the
/// one the SDK reported.
fn client_address(spooled: &SpooledEvent) -> Option<&str> {
    spooled
        .client_ip
        .as_deref()
        .or(spooled.event.user_ip_address.as_deref())
        .filter(|ip| !ip.is_empty())
}

/// Where a client address is, and the project's latest visitor from it.
#[derive(Debug, Default, Clone, Copy)]
struct ClientFacts {
    geolocation_id: Option<i32>,
    visitor_id: Option<i32>,
}

impl ClientFacts {
    fn apply(self, error_data: &mut CreateErrorEventData) {
        if let Some(geolocation_id) = self.geolocation_id {
            error_data.ip_geolocation_id = Some(geolocation_id);
        }
        if let Some(visitor_id) = self.visitor_id {
            error_data.visitor_id = Some(visitor_id);
        }
    }
}

async fn lookup_client(
    ip: &str,
    project_id: i32,
    ip_address_service: Option<&Arc<IpAddressService>>,
    db: Option<&Arc<DatabaseConnection>>,
) -> ClientFacts {
    let mut facts = ClientFacts::default();
    let Some(ip_service) = ip_address_service else {
        return facts;
    };
    match ip_service.get_or_create_ip(ip).await {
        Ok(ip_info) => {
            let geo_id = ip_info.id;
            facts.geolocation_id = Some(geo_id);
            if let Some(db) = db {
                use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
                use temps_entities::visitor;
                match visitor::Entity::find()
                    .filter(visitor::Column::ProjectId.eq(project_id))
                    .filter(visitor::Column::IpAddressId.eq(geo_id))
                    .order_by_desc(visitor::Column::LastSeen)
                    .one(db.as_ref())
                    .await
                {
                    Ok(Some(found)) => facts.visitor_id = Some(found.id),
                    Ok(None) => {}
                    Err(error) => {
                        tracing::debug!(project_id, %error, "Failed to look up visitor by IP");
                    }
                }
            }
        }
        Err(error) => {
            tracing::debug!(project_id, %error, "Failed to resolve IP geolocation");
        }
    }
    facts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_failures_are_outages_and_bad_rows_are_rejections() {
        let outage = classify(
            7,
            ErrorTrackingError::Database(sea_orm::DbErr::Conn(sea_orm::RuntimeErr::Internal(
                "connection refused".into(),
            ))),
        );
        assert!(matches!(
            outage,
            EventWriteError::Unavailable { project_id: 7, .. }
        ));
        let rejected = classify(
            7,
            ErrorTrackingError::Database(sea_orm::DbErr::Custom("bad row".into())),
        );
        assert!(matches!(
            rejected,
            EventWriteError::Rejected { project_id: 7, .. }
        ));
        let validation = classify(7, ErrorTrackingError::Validation("too long".into()));
        assert!(matches!(validation, EventWriteError::Rejected { .. }));
    }

    #[test]
    fn a_full_disk_is_an_outage() {
        assert_eq!(sqlstate_kind("53100"), FailureKind::Outage);
        assert_eq!(sqlstate_kind("53200"), FailureKind::Outage);
        assert_eq!(sqlstate_kind("53300"), FailureKind::Outage);
    }

    #[test]
    fn a_lost_connection_is_an_outage() {
        assert_eq!(sqlstate_kind("08006"), FailureKind::Outage);
        assert_eq!(sqlstate_kind("08001"), FailureKind::Outage);
    }

    #[test]
    fn a_statement_timeout_or_shutdown_is_an_outage() {
        assert_eq!(sqlstate_kind("57014"), FailureKind::Outage);
        assert_eq!(sqlstate_kind("57P01"), FailureKind::Outage);
        assert_eq!(sqlstate_kind("57P03"), FailureKind::Outage);
    }

    #[test]
    fn a_read_only_failover_is_an_outage() {
        assert_eq!(sqlstate_kind("25006"), FailureKind::Outage);
        // Other transaction-state errors are about the statement.
        assert_eq!(sqlstate_kind("25001"), FailureKind::Rejected);
    }

    #[test]
    fn a_server_io_error_is_an_outage() {
        assert_eq!(sqlstate_kind("58030"), FailureKind::Outage);
    }

    #[test]
    fn deadlocks_and_serialization_failures_are_contention() {
        assert_eq!(sqlstate_kind("40P01"), FailureKind::Contended);
        assert_eq!(sqlstate_kind("40001"), FailureKind::Contended);
    }

    #[test]
    fn a_bad_row_is_rejected() {
        // String too long, not-null and check violations.
        assert_eq!(sqlstate_kind("22001"), FailureKind::Rejected);
        assert_eq!(sqlstate_kind("23502"), FailureKind::Rejected);
        assert_eq!(sqlstate_kind("23514"), FailureKind::Rejected);
    }
}
