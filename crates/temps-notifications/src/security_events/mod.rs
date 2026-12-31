// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Security event notifications.
//!
//! When a security-relevant write is audited, the instance's administrators
//! are told through the destinations one of them approved for it.
//!
//! - **What counts** is declared in `temps_core::security_events`: a list of
//!   audit operation types, each with the payload fields a notification may
//!   show. Nothing here names an operation.
//! - **Emission** ([`queue`]) happens on the audit write path and must never
//!   delay or fail the audited operation: the stored row is handed to a
//!   bounded queue with `try_send`. When the queue is full the event is
//!   dropped, counted and logged; the audit row stays the record.
//! - **Delivery** ([`dispatcher`]) is one background task that drains the
//!   queue, applies the settings and sends to the approved destinations,
//!   without the throttle that batches repeated alerts, so one event cannot
//!   hide the next.
//! - **Destinations** ([`destinations`]) are approved by an administrator,
//!   and the notification routes play no part: routes and providers can be
//!   changed by accounts that may not see who did what on the instance. An
//!   approved provider can only be changed or deleted by an administrator,
//!   and never by the assistant.
//! - **Settings** ([`settings`], [`changes`], [`handlers`]) turn individual notifications
//!   off and approve destinations. Changing them, or changing or deleting an
//!   approved provider, is itself a security event that cannot be turned off,
//!   so an administrator can stop a notification but not without the others
//!   hearing about it. A destination such a change takes away is told
//!   directly ([`departed`]), since the change's own notification no longer
//!   reaches it.
//! - **What an administrator sees** ([`overview`]) is those settings with the
//!   destinations, and what is missing for a notification to reach one.
//! - **Sign-ins from a new network** ([`networks`]) remember a bounded number
//!   of networks per administrator.
//!
//! Load: administrators' writes and every sign-in, a few events a minute at
//! most on a busy instance. Memory: [`queue::SECURITY_EVENT_QUEUE_CAPACITY`]
//! queued events, each one audit payload. Saturation: new events are dropped
//! and counted; queued events are lost on shutdown.

pub mod changes;
pub mod departed;
pub mod destinations;
pub mod dispatcher;
pub mod error;
pub mod handlers;
pub mod networks;
pub mod overview;
pub mod queue;
pub mod settings;

pub use changes::SecurityNotificationChangeService;
pub use destinations::{SecurityDestinationId, SecurityEventDelivery};
pub use dispatcher::{SecurityEventDispatcher, SecurityEventWorker};
pub use error::{SecurityEventDispatchError, SecurityNotificationSettingsError};
pub use handlers::{SecurityNotificationState, SecurityNotificationsApiDoc};
pub use networks::{SignInNetworkService, MAX_REMEMBERED_NETWORKS_PER_ACCOUNT};
pub use queue::{
    security_event_queue, SecurityEventQueue, SecurityEventStats, SECURITY_EVENT_QUEUE_CAPACITY,
};
pub use settings::SecurityNotificationSettingsService;
