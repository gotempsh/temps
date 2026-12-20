// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Security event notifications.
//!
//! When a security-relevant write is audited, the instance's administrators
//! are told through the notification routes they already configured.
//!
//! - **What counts** is declared in `temps_core::security_events`: a list of
//!   audit operation types, each with the payload fields a notification may
//!   show. Nothing here names an operation.
//! - **Emission** ([`queue`]) happens on the audit write path and must never
//!   delay or fail the audited operation: the stored row is handed to a
//!   bounded queue with `try_send`. When the queue is full the event is
//!   dropped, counted and logged; the audit row stays the record.
//! - **Delivery** ([`dispatcher`]) is one background task that drains the
//!   queue, applies the settings and sends through the notification service,
//!   bypassing the throttle that batches repeated alerts, so one event cannot
//!   hide the next.
//! - **Settings** ([`settings`], [`handlers`]) turn individual notifications
//!   off. Changing them, or changing or removing a notification provider or
//!   route, is itself a security event that cannot be turned off,
//!   so an administrator can stop a notification but not without the others
//!   hearing about it. A destination such a change takes away is told
//!   directly ([`departed`]), since the routes after the change no longer
//!   reach it.
//! - **Sign-ins from a new network** ([`networks`]) remember a bounded number
//!   of networks per administrator.
//!
//! Load: administrators' writes and every sign-in, a few events a minute at
//! most on a busy instance. Memory: [`queue::SECURITY_EVENT_QUEUE_CAPACITY`]
//! queued events, each one audit payload. Saturation: new events are dropped
//! and counted; queued events are lost on shutdown.

pub mod departed;
pub mod dispatcher;
pub mod error;
pub mod handlers;
pub mod networks;
pub mod queue;
pub mod settings;

pub use dispatcher::{SecurityEventDispatcher, SecurityEventWorker};
pub use error::{SecurityEventDispatchError, SecurityNotificationSettingsError};
pub use handlers::{SecurityNotificationState, SecurityNotificationsApiDoc};
pub use networks::{SignInNetworkService, MAX_REMEMBERED_NETWORKS_PER_ACCOUNT};
pub use queue::{
    security_event_queue, SecurityEventQueue, SecurityEventStats, SECURITY_EVENT_QUEUE_CAPACITY,
};
pub use settings::SecurityNotificationSettingsService;
