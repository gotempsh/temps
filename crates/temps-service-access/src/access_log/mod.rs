// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The per-request access log of vault credential use by sandboxes, and the
//! two alarms counted from it (ADR-132 §4 and §5).
//!
//! The data plane on this host emits one audit event per request through the
//! credential proxy. [`AccessLogShipper`] takes each batch off its batcher
//! without waiting, the writer resolves every event's grant to its sandbox,
//! project, session, service and vault and stores it in
//! `vault_access_events`, and [`AccessLogService`] reads it back for
//! administrators.
//!
//! Sandboxes on worker nodes are not covered yet: their data plane still only
//! summarises each batch in a log line on the worker.

mod alerts;
mod error;
mod event;
mod query;
mod resolve;
mod store;
mod writer;

pub use alerts::{
    AlarmSink, VaultAlarm, ALERT_WINDOW_SECS, DENIED_THRESHOLD, MAX_ALERT_KEYS, REJECTED_THRESHOLD,
};
pub use error::AccessLogError;
pub use event::{
    api_key_consumer_id, sandbox_consumer_id, AccessEvent, DETAIL_ALLOWLIST, DROPPED_ACTION,
};
pub use query::{
    AccessLogCoverage, AccessLogService, VaultAccessEventList, VaultAccessEventQuery,
    VaultAccessEventResponse, DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE,
};
pub use resolve::GRANT_CACHE_CAPACITY;
pub use writer::{AccessLogRuntime, AccessLogShipper, DropCounter, CHANNEL_BATCHES};

#[cfg(test)]
mod tests;
