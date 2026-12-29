// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sentry Ingestion Service
//!
//! Handles Sentry SDK event ingestion including:
//! - DSN authentication
//! - Envelope parsing
//! - Event mapping
//! - Error storage

use std::sync::Arc;
use thiserror::Error;

use temps_sentry_protocol::event::{Event, EventId};

use super::{
    dsn_service::DSNService,
    envelope::{Envelope, EnvelopeItem, ItemType},
    mapper,
    types::ProjectDSN,
};
use crate::services::error_tracking_service::ErrorTrackingService;

#[derive(Error, Debug)]
pub enum SentryIngestionError {
    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),
    #[error("Not found")]
    NotFound,
    #[error("Validation error: {0}")]
    Validation(String),
    #[error("Error tracking error: {0}")]
    ErrorTracking(String),
    #[error("Unauthorized: Invalid DSN")]
    Unauthorized,
    #[error("Invalid envelope: {0}")]
    InvalidEnvelope(String),
    #[error("Mapping error: {0}")]
    Mapping(String),
}

impl From<super::mapper::SentryMappingError> for SentryIngestionError {
    fn from(err: super::mapper::SentryMappingError) -> Self {
        SentryIngestionError::Mapping(err.to_string())
    }
}

impl From<super::envelope::EnvelopeError> for SentryIngestionError {
    fn from(err: super::envelope::EnvelopeError) -> Self {
        SentryIngestionError::InvalidEnvelope(err.to_string())
    }
}

impl From<super::types::SentryIngesterError> for SentryIngestionError {
    fn from(err: super::types::SentryIngesterError) -> Self {
        match err {
            super::types::SentryIngesterError::Database(e) => SentryIngestionError::Database(e),
            super::types::SentryIngesterError::ProjectNotFound => SentryIngestionError::NotFound,
            super::types::SentryIngesterError::InvalidDSN => SentryIngestionError::Unauthorized,
            super::types::SentryIngesterError::Validation(msg) => {
                SentryIngestionError::Validation(msg)
            }
        }
    }
}

#[derive(Clone)]
pub struct SentryIngestionService {
    error_tracking_service: Arc<ErrorTrackingService>,
    dsn_service: Arc<DSNService>,
}

impl SentryIngestionService {
    pub fn new(
        error_tracking_service: Arc<ErrorTrackingService>,
        dsn_service: Arc<DSNService>,
    ) -> Self {
        Self {
            error_tracking_service,
            dsn_service,
        }
    }

    /// Process Sentry envelope with DSN authentication
    pub async fn process_envelope(
        &self,
        project_id: i32,
        public_key: &str,
        envelope_data: &[u8],
    ) -> Result<Vec<String>, SentryIngestionError> {
        // 1. Validate DSN and get environment/deployment context
        let dsn_record = self
            .dsn_service
            .validate_dsn(project_id, public_key)
            .await?;

        let envelope = Envelope::from_slice(envelope_data)?;
        let envelope_id = envelope.event_id();
        // Decode everything first, so a broken item stores nothing.
        let mut events = Vec::new();
        for (header, item) in envelope.into_items() {
            match item {
                EnvelopeItem::Event(event) => events.push(event),
                EnvelopeItem::Other(payload) if header.ty == ItemType::Transaction => {
                    events.push(serde_json::from_slice(payload).map_err(|e| {
                        SentryIngestionError::InvalidEnvelope(format!(
                            "Failed to parse transaction: {e}"
                        ))
                    })?);
                }
                EnvelopeItem::Other(_) => {
                    tracing::debug!(item = header.ty.name(), "Envelope item not stored here");
                }
            }
        }

        let mut event_ids = Vec::new();
        for event in events {
            event_ids.push(self.store(&dsn_record, event, envelope_id).await?);
        }

        Ok(event_ids)
    }

    /// Process single JSON event (for /store/ endpoint)
    pub async fn process_json_event(
        &self,
        project_id: i32,
        public_key: &str,
        event_json: serde_json::Value,
    ) -> Result<String, SentryIngestionError> {
        // 1. Validate DSN
        let dsn_record = self
            .dsn_service
            .validate_dsn(project_id, public_key)
            .await?;

        self.store(&dsn_record, event_json, None).await
    }

    /// Store one event and return its id. An id in the envelope header wins
    /// over the event's own.
    async fn store(
        &self,
        dsn: &ProjectDSN,
        event: serde_json::Value,
        envelope_id: Option<EventId>,
    ) -> Result<String, SentryIngestionError> {
        let event_id = Event::new(&event)
            .and_then(|event| envelope_id.or_else(|| event.id()))
            .ok_or_else(|| SentryIngestionError::Validation("Event missing ID".to_string()))?
            .to_string();
        let error_data = mapper::convert_sentry_event_to_error_data(
            event,
            dsn.project_id,
            dsn.environment_id,
            dsn.deployment_id,
        )?;

        // Inbound filters (ADR 111, D1.4) drop it before storage; the event
        // is acknowledged as Sentry acknowledges a filtered one.
        if self
            .error_tracking_service
            .inbound_filter_drop(&error_data)
            .is_none()
        {
            self.error_tracking_service
                .process_error_event(error_data)
                .await
                .map_err(|e| SentryIngestionError::ErrorTracking(e.to_string()))?;
        }
        Ok(event_id)
    }
}
