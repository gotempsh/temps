// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A DSN's forward target: set, cleared and read, encrypted at rest and
//! masked when shown.

use std::sync::Arc;

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement};
use thiserror::Error;

use super::{
    parse_forward_dsn, EnvelopeForwarder, ForwardDsnError, ForwardStatus, ForwardTransport,
};
use crate::sentry::DSNService;

/// Why a DSN's forwarding could not be read or changed.
#[derive(Debug, Error)]
pub enum DsnForwardingError {
    #[error("DSN {dsn_id} of project {project_id} not found")]
    DsnNotFound { project_id: i32, dsn_id: i32 },
    #[error("forward DSN for DSN {dsn_id} refused: {source}")]
    InvalidTarget {
        dsn_id: i32,
        #[source]
        source: ForwardDsnError,
    },
    #[error("forward DSN for DSN {dsn_id} refused: {reason}")]
    UnreachableTarget { dsn_id: i32, reason: String },
    #[error("DSN {dsn_id} cannot forward to itself")]
    SelfTarget { dsn_id: i32 },
    #[error("forward DSN for DSN {dsn_id} could not be encrypted or decrypted: {detail}")]
    Encryption { dsn_id: i32, detail: String },
    #[error("database error reading or writing forwarding of DSN {dsn_id}: {source}")]
    Database {
        dsn_id: i32,
        #[source]
        source: DbErr,
    },
    #[error("database error listing forwarding DSNs (page {page}): {source}")]
    ListDatabase {
        page: u64,
        #[source]
        source: DbErr,
    },
}

/// One DSN that forwards, with its project and what forwarding did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardingDsn {
    pub project_id: i32,
    pub project_name: String,
    pub project_slug: String,
    pub dsn_id: i32,
    pub dsn_name: String,
    /// The target's host; `None` when the stored target cannot be read.
    pub host: Option<String>,
    pub status: ForwardStatus,
}

/// A page of forwarding DSNs, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardingDsnPage {
    pub items: Vec<ForwardingDsn>,
    pub page: u64,
    pub page_size: u64,
    pub total: u64,
}

/// A DSN's forwarding, as shown: the target with its key masked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardingSetting {
    pub project_id: i32,
    pub dsn_id: i32,
    /// `https://***@host/<project id>`; `None` when not forwarding.
    pub target: Option<String>,
    pub host: Option<String>,
    pub status: ForwardStatus,
    /// Whether session replays are forwarded with the rest. A cookieless
    /// project keeps no replay (ADR 109 D3), so it forwards none; when the
    /// project's mode cannot be read, ingest forwards none either.
    pub replay_forwarded: bool,
}

pub struct DsnForwardingService {
    db: Arc<DatabaseConnection>,
    encryption: Arc<temps_core::EncryptionService>,
    dsn_service: Arc<DSNService>,
    forwarder: Arc<EnvelopeForwarder>,
    transport: Arc<dyn ForwardTransport>,
    cookieless: Arc<temps_analytics::cookieless::CookielessIdentity>,
}

impl DsnForwardingService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        encryption: Arc<temps_core::EncryptionService>,
        dsn_service: Arc<DSNService>,
        forwarder: Arc<EnvelopeForwarder>,
        transport: Arc<dyn ForwardTransport>,
        cookieless: Arc<temps_analytics::cookieless::CookielessIdentity>,
    ) -> Self {
        Self {
            db,
            encryption,
            dsn_service,
            forwarder,
            transport,
            cookieless,
        }
    }

    /// The DSN's forwarding and what it did since the server started.
    pub async fn get(
        &self,
        project_id: i32,
        dsn_id: i32,
    ) -> Result<ForwardingSetting, DsnForwardingError> {
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT forward_dsn_encrypted FROM project_dsns WHERE id = $1 AND project_id = $2",
                [dsn_id.into(), project_id.into()],
            ))
            .await
            .map_err(|source| DsnForwardingError::Database { dsn_id, source })?
            .ok_or(DsnForwardingError::DsnNotFound { project_id, dsn_id })?;
        let encrypted: Option<String> = row
            .try_get("", "forward_dsn_encrypted")
            .map_err(|source| DsnForwardingError::Database { dsn_id, source })?;
        let target = match encrypted {
            Some(encrypted) => {
                let dsn = self
                    .encryption
                    .decrypt_string(&encrypted)
                    .map_err(|error| DsnForwardingError::Encryption {
                        dsn_id,
                        detail: error.to_string(),
                    })?;
                Some(
                    parse_forward_dsn(&dsn)
                        .map_err(|source| DsnForwardingError::InvalidTarget { dsn_id, source })?,
                )
            }
            None => None,
        };
        // The same decision ingest makes before forwarding an envelope.
        let replay_forwarded = match self.cookieless.identity_mode(project_id).await {
            Ok(mode) => !mode.is_cookieless(),
            Err(error) => {
                tracing::warn!(
                    project_id,
                    dsn_id,
                    "visitor identity mode unavailable; reporting replays as not forwarded: {error}"
                );
                false
            }
        };
        Ok(ForwardingSetting {
            project_id,
            dsn_id,
            replay_forwarded,
            host: target.as_ref().map(|target| target.host.clone()),
            target: target.as_ref().map(|target| target.masked()),
            status: self.forwarder.status(dsn_id),
        })
    }

    /// Every DSN of a live project that forwards, newest first: one page,
    /// `page` from 1 and `page_size` clamped to 1..=100. Only the page's
    /// targets are decrypted; one that cannot be is listed without a host.
    pub async fn list_forwarding(
        &self,
        page: u64,
        page_size: u64,
    ) -> Result<ForwardingDsnPage, DsnForwardingError> {
        let page = temps_core::pagination::clamp_page(Some(page));
        let page_size = page_size.clamp(1, 100);
        let offset = (page - 1).saturating_mul(page_size);
        let database = |source| DsnForwardingError::ListDatabase { page, source };
        const FROM: &str = "FROM project_dsns d JOIN projects p ON p.id = d.project_id \
             WHERE d.forward_dsn_encrypted IS NOT NULL AND p.deleted_at IS NULL";
        let total: i64 = self
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!("SELECT COUNT(*) AS total {FROM}"),
            ))
            .await
            .map_err(database)?
            .map(|row| row.try_get("", "total"))
            .transpose()
            .map_err(database)?
            .unwrap_or(0);
        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!(
                    "SELECT d.id, d.name, d.project_id, d.forward_dsn_encrypted, \
                     p.name AS project_name, p.slug AS project_slug {FROM} \
                     ORDER BY d.created_at DESC, d.id DESC LIMIT $1 OFFSET $2"
                ),
                [(page_size as i64).into(), (offset as i64).into()],
            ))
            .await
            .map_err(database)?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let dsn_id: i32 = row.try_get("", "id").map_err(database)?;
            let encrypted: String = row.try_get("", "forward_dsn_encrypted").map_err(database)?;
            let host = match self
                .encryption
                .decrypt_string(&encrypted)
                .map_err(|error| error.to_string())
                .and_then(|dsn| parse_forward_dsn(&dsn).map_err(|error| error.to_string()))
            {
                Ok(target) => Some(target.host),
                Err(error) => {
                    tracing::warn!(
                        dsn_id,
                        "forward target unreadable; listed without a host: {error}"
                    );
                    None
                }
            };
            items.push(ForwardingDsn {
                project_id: row.try_get("", "project_id").map_err(database)?,
                project_name: row.try_get("", "project_name").map_err(database)?,
                project_slug: row.try_get("", "project_slug").map_err(database)?,
                dsn_id,
                dsn_name: row.try_get("", "name").map_err(database)?,
                host,
                status: self.forwarder.status(dsn_id),
            });
        }
        Ok(ForwardingDsnPage {
            items,
            page,
            page_size,
            total: total.max(0) as u64,
        })
    }

    /// Every forwarding DSN's counters added up.
    pub fn totals(&self) -> super::ForwardTotals {
        self.forwarder.totals()
    }

    /// Forward the DSN's envelopes to `forward_dsn`, or stop with `None`.
    /// The target must be a public host that resolves to public addresses.
    pub async fn set(
        &self,
        project_id: i32,
        dsn_id: i32,
        forward_dsn: Option<&str>,
    ) -> Result<ForwardingSetting, DsnForwardingError> {
        let mut new_target_dsn = None;
        let encrypted = match forward_dsn.map(str::trim).filter(|dsn| !dsn.is_empty()) {
            Some(dsn) => {
                let target = parse_forward_dsn(dsn)
                    .map_err(|source| DsnForwardingError::InvalidTarget { dsn_id, source })?;
                new_target_dsn = Some(target.dsn.clone());
                self.transport
                    .check_target(&target)
                    .await
                    .map_err(|reason| DsnForwardingError::UnreachableTarget { dsn_id, reason })?;
                Some((
                    self.encryption
                        .encrypt_string_in("project_dsns.forward_dsn_encrypted", &target.dsn)
                        .map_err(|error| DsnForwardingError::Encryption {
                            dsn_id,
                            detail: error.to_string(),
                        })?,
                    target.public_key,
                ))
            }
            None => None,
        };
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT public_key, forward_dsn_encrypted FROM project_dsns \
                 WHERE id = $1 AND project_id = $2",
                [dsn_id.into(), project_id.into()],
            ))
            .await
            .map_err(|source| DsnForwardingError::Database { dsn_id, source })?
            .ok_or(DsnForwardingError::DsnNotFound { project_id, dsn_id })?;
        let public_key: String = row
            .try_get("", "public_key")
            .map_err(|source| DsnForwardingError::Database { dsn_id, source })?;
        let previous_encrypted: Option<String> = row
            .try_get("", "forward_dsn_encrypted")
            .map_err(|source| DsnForwardingError::Database { dsn_id, source })?;
        // A target that cannot be decrypted any more is treated as different.
        let previous_target_dsn = previous_encrypted
            .and_then(|encrypted| self.encryption.decrypt_string(&encrypted).ok())
            .and_then(|dsn| parse_forward_dsn(&dsn).ok())
            .map(|target| target.dsn);
        let target_changed = previous_target_dsn != new_target_dsn;
        if encrypted
            .as_ref()
            .is_some_and(|(_, target_key)| *target_key == public_key)
        {
            return Err(DsnForwardingError::SelfTarget { dsn_id });
        }
        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE project_dsns SET forward_dsn_encrypted = $1, updated_at = NOW() \
                 WHERE id = $2 AND project_id = $3",
                [
                    encrypted.map(|(ciphertext, _)| ciphertext).into(),
                    dsn_id.into(),
                    project_id.into(),
                ],
            ))
            .await
            .map_err(|source| DsnForwardingError::Database { dsn_id, source })?;
        if target_changed {
            self.forwarder.reset(dsn_id, new_target_dsn.is_some());
        }
        // Ingest reads the target from the cached DSN row.
        self.dsn_service.invalidate_public_key(&public_key).await;
        self.get(project_id, dsn_id).await
    }
}
