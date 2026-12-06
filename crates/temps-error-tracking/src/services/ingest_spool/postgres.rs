// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Postgres [`ErrorEventWriter`]: enrich each event with its client's
//! geolocation and visitor, then store it through the normal ingestion path
//! (grouping, regression, alerts).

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
            Ok(receipt) if receipt.stored => {
                // Once-per-instance: "error tracking is in use here".
                self.telemetry.report_once(
                    "error_tracking_first_error",
                    temps_core::telemetry::TelemetryEvent::new(
                        temps_core::telemetry::TelemetryEventKind::ErrorTrackingFirstError,
                    ),
                );
                Ok(WriteOutcome::Stored)
            }
            Ok(_) => Ok(WriteOutcome::Duplicate),
            Err(error) => Err(classify(project_id, error)),
        }
    }
}

/// Map a storage failure to retry-until-reachable or count-towards-dead-letter.
pub(super) fn classify(project_id: i32, error: ErrorTrackingError) -> EventWriteError {
    let reason = error.to_string();
    match &error {
        ErrorTrackingError::Database(db) if is_outage(db) => {
            EventWriteError::Unavailable { project_id, reason }
        }
        _ => EventWriteError::Rejected { project_id, reason },
    }
}

/// Whether a database error means "the database cannot be reached right now"
/// rather than "this event cannot be stored". Retrying an outage is safe:
/// events are deduplicated by their SDK event id.
fn is_outage(error: &sea_orm::DbErr) -> bool {
    use sea_orm::sqlx::Error as SqlxError;
    use sea_orm::{DbErr, RuntimeErr};
    match error {
        DbErr::ConnectionAcquire(_) | DbErr::Conn(_) => true,
        DbErr::Query(RuntimeErr::SqlxError(inner)) | DbErr::Exec(RuntimeErr::SqlxError(inner)) => {
            match inner {
                SqlxError::Io(_)
                | SqlxError::PoolTimedOut
                | SqlxError::PoolClosed
                | SqlxError::WorkerCrashed => true,
                SqlxError::Database(db) => db.code().is_some_and(|code| {
                    // Serialization failure, deadlock, and the server shutting
                    // down or refusing connections.
                    matches!(
                        code.as_ref(),
                        "40001" | "40P01" | "57P01" | "57P02" | "57P03" | "53300"
                    )
                }),
                _ => false,
            }
        }
        _ => false,
    }
}

#[async_trait::async_trait]
impl ErrorEventWriter for PostgresErrorEventWriter {
    async fn write_batch(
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
    let Some(ip_service) = ip_address_service else {
        return;
    };
    match ip_service.get_or_create_ip(&ip).await {
        Ok(ip_info) => {
            let geo_id = ip_info.id;
            error_data.ip_geolocation_id = Some(geo_id);
            if let Some(db) = db {
                use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
                use temps_entities::visitor;
                match visitor::Entity::find()
                    .filter(visitor::Column::ProjectId.eq(error_data.project_id))
                    .filter(visitor::Column::IpAddressId.eq(geo_id))
                    .order_by_desc(visitor::Column::LastSeen)
                    .one(db.as_ref())
                    .await
                {
                    Ok(Some(found)) => error_data.visitor_id = Some(found.id),
                    Ok(None) => {}
                    Err(error) => {
                        tracing::debug!(project_id = error_data.project_id, %error, "Failed to look up visitor by IP");
                    }
                }
            }
        }
        Err(error) => {
            tracing::debug!(project_id = error_data.project_id, %error, "Failed to resolve IP geolocation");
        }
    }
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
}
