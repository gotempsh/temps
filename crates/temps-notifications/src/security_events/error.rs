// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::DbErr;
use temps_core::audit::AuditError;
use temps_core::notifications::NotificationError as CoreNotificationError;
use temps_core::security_events::SecurityEventClassifyError;

use crate::routing::NotificationRouteError;

/// Failure to read or change which security notifications are sent.
#[derive(Debug, thiserror::Error)]
pub enum SecurityNotificationSettingsError {
    #[error("'{key}' is not a security notification")]
    UnknownEvent { key: String },

    #[error("Security notification '{key}' is listed more than once in the request")]
    DuplicateEvent { key: String },

    #[error(
        "Security notification '{key}' cannot be turned off: it reports changes to where security notifications go"
    )]
    CannotBeTurnedOff { key: String },

    #[error("The request names no security notification to change")]
    NoEvents,

    #[error("Failed to {operation} security notification settings: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: DbErr,
    },

    /// The change was not stored: its audit record, which is what tells the
    /// other administrators, could not be written.
    #[error(
        "Security notification settings not changed (turning on {turned_on:?}, off {turned_off:?}): \
         its audit record could not be written: {source}"
    )]
    NotRecorded {
        turned_on: Vec<&'static str>,
        turned_off: Vec<&'static str>,
        #[source]
        source: AuditError,
    },

    #[error("Failed to check where {severity} security notifications are delivered: {source}")]
    Delivery {
        severity: &'static str,
        #[source]
        source: NotificationRouteError,
    },
}

impl SecurityNotificationSettingsError {
    pub(crate) fn database(operation: &'static str) -> impl FnOnce(DbErr) -> Self {
        move |source| Self::Database { operation, source }
    }
}

/// Failure to turn one audited event into a notification. The audited write
/// has already succeeded; this is only ever logged and counted.
#[derive(Debug, thiserror::Error)]
pub enum SecurityEventDispatchError {
    #[error("audit log entry {audit_log_id} could not be read as a security event: {source}")]
    Classify {
        audit_log_id: i32,
        #[source]
        source: SecurityEventClassifyError,
    },

    #[error(
        "could not load the setting of security notification '{event_key}' for audit log entry {audit_log_id}: {source}"
    )]
    Settings {
        event_key: &'static str,
        audit_log_id: i32,
        #[source]
        source: SecurityNotificationSettingsError,
    },

    #[error("could not load user {user_id} named by audit log entry {audit_log_id}: {source}")]
    Actor {
        user_id: i32,
        audit_log_id: i32,
        #[source]
        source: DbErr,
    },

    #[error(
        "could not record the sign-in network of user {user_id} for audit log entry {audit_log_id}: {source}"
    )]
    SignInNetwork {
        user_id: i32,
        audit_log_id: i32,
        #[source]
        source: DbErr,
    },

    #[error(
        "could not send security notification '{event_key}' for audit log entry {audit_log_id}: {source}"
    )]
    Send {
        event_key: &'static str,
        audit_log_id: i32,
        #[source]
        source: CoreNotificationError,
    },

    #[error(
        "sending security notification for audit log entry {audit_log_id} ({operation_type}) took longer than {timeout_secs}s and was abandoned"
    )]
    TimedOut {
        audit_log_id: i32,
        operation_type: String,
        timeout_secs: u64,
    },
}
