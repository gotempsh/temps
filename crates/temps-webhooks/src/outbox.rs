// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Delivering outbox events to each subscribed webhook, at least once.
//!
//! A producer that must not lose an event inserts a `webhook_outbox` row in
//! the same transaction as the data it announces. The dispatcher claims due
//! rows and records, per webhook, in `webhook_outbox_targets`:
//!
//! - which webhooks the event is owed to: the project's enabled webhooks
//!   listening for its type that existed when the event was created (a
//!   webhook added later never receives a backlog);
//! - each webhook's own attempts, success or giving up. One endpoint being
//!   down neither holds back nor repeats delivery to the others.
//!
//! An event is settled when no webhook is still owed it. A pass cut short
//! by a restart is picked up again once its claim lapses, so a consumer can
//! see an event twice: every delivery of it carries the same event `id`.
//!
//! Load: control-plane volume. A pass reads at most [`BATCH`] events and
//! sends one attempt per pending target of each; the loop runs every
//! [`POLL_INTERVAL`] and when a producer wakes it. Settled rows are deleted
//! after [`KEEP_SETTLED_DAYS`].

use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DbErr, EntityTrait, IntoActiveModel,
    QueryFilter, QueryOrder, QuerySelect, Set,
};
use temps_entities::{webhook_outbox, webhook_outbox_targets, webhooks};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use crate::events::{WebhookEvent, WebhookEventType};
use crate::listener::email_received_event;
use crate::service::{WebhookError, WebhookService};

/// Attempts per webhook before the dispatcher gives up on it.
pub const MAX_ATTEMPTS: i32 = 6;
/// Wait after pass N before pass N+1; the last step repeats.
const BACKOFF_SECS: [i64; 5] = [60, 300, 900, 3_600, 10_800];
/// How long a claimed event is left alone. Longer than a pass can take:
/// each attempt is bounded by the delivery client's 30-second timeout.
const LEASE_SECS: i64 = 900;
/// An event older than this is given up on whatever its attempts.
const MAX_AGE_HOURS: i64 = 24;
/// Settled events are kept this long, then deleted.
const KEEP_SETTLED_DAYS: i64 = 7;
/// Events handled per pass.
const BATCH: u64 = 20;
/// How often the loop looks for due events without being woken.
pub const POLL_INTERVAL: Duration = Duration::from_secs(15);

/// What went wrong with one outbox event.
#[derive(Debug, thiserror::Error)]
pub enum OutboxError {
    #[error("Database error in the webhook outbox: {0}")]
    Database(#[from] DbErr),

    #[error(
        "Outbox event {event_id} has event type '{event_type}', which webhooks cannot deliver"
    )]
    UnknownEventType {
        event_id: String,
        event_type: String,
    },

    #[error("Outbox event {event_id} ({event_type}) has a payload that does not parse: {reason}")]
    Payload {
        event_id: String,
        event_type: String,
        reason: String,
    },

    #[error("Could not send outbox event {event_id} to webhook {webhook_id}: {source}")]
    Send {
        event_id: String,
        webhook_id: i32,
        #[source]
        source: WebhookError,
    },
}

/// One attempt as the dispatcher needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SentAttempt {
    /// Stable id of the delivery the attempt belongs to; `None` when the
    /// attempt could not be recorded, in which case nothing was sent.
    pub delivery_id: Option<i32>,
    pub success: bool,
}

/// Sending an attempt and reading a delivery's outcome. [`WebhookService`]
/// in production; tests substitute endpoints the SSRF guard would refuse.
#[async_trait]
pub trait OutboxSender: Send + Sync {
    /// Send `event` to `webhook`: a new delivery when `delivery_id` is
    /// `None`, otherwise the next attempt of that delivery.
    async fn send(
        &self,
        webhook: &webhooks::Model,
        event: &WebhookEvent,
        delivery_id: Option<i32>,
    ) -> Result<SentAttempt, WebhookError>;

    /// Whether any attempt of the delivery got a 2xx (a retry started from
    /// the console may have).
    async fn delivery_succeeded(
        &self,
        webhook_id: i32,
        delivery_id: i32,
    ) -> Result<bool, WebhookError>;
}

#[async_trait]
impl OutboxSender for WebhookService {
    async fn send(
        &self,
        webhook: &webhooks::Model,
        event: &WebhookEvent,
        delivery_id: Option<i32>,
    ) -> Result<SentAttempt, WebhookError> {
        let result = self.send_event_attempt(webhook, event, delivery_id).await?;
        Ok(SentAttempt {
            delivery_id: (result.attempt_id != 0).then_some(result.delivery_id),
            success: result.success,
        })
    }

    async fn delivery_succeeded(
        &self,
        webhook_id: i32,
        delivery_id: i32,
    ) -> Result<bool, WebhookError> {
        self.any_attempt_succeeded(webhook_id, delivery_id).await
    }
}

/// Claims due outbox events and delivers them, one webhook at a time.
pub struct OutboxDispatcher {
    db: Arc<DatabaseConnection>,
    sender: Arc<dyn OutboxSender>,
    /// One pass at a time: the loop and a wake-up must not interleave.
    pass: tokio::sync::Mutex<()>,
    wake: Notify,
    task: StdMutex<Option<JoinHandle<()>>>,
}

impl OutboxDispatcher {
    pub fn new(db: Arc<DatabaseConnection>, sender: Arc<dyn OutboxSender>) -> Self {
        Self {
            db,
            sender,
            pass: tokio::sync::Mutex::new(()),
            wake: Notify::new(),
            task: StdMutex::new(None),
        }
    }

    /// Start the loop. It ends when the last `Arc` to the dispatcher drops.
    pub fn start(self: &Arc<Self>) {
        let weak: Weak<Self> = Arc::downgrade(self);
        let handle = tokio::spawn(async move {
            loop {
                let Some(dispatcher) = weak.upgrade() else {
                    break;
                };
                if let Err(error) = dispatcher.dispatch_due().await {
                    error!(%error, "Webhook outbox pass failed");
                }
                let woken = tokio::select! {
                    _ = dispatcher.wake.notified() => true,
                    _ = tokio::time::sleep(POLL_INTERVAL) => false,
                };
                debug!(woken, "Webhook outbox loop running again");
            }
        });
        if let Ok(mut task) = self.task.lock() {
            if let Some(previous) = task.replace(handle) {
                previous.abort();
            }
        }
    }

    /// Ask the loop to look for due events now (a producer committed one).
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Handle every due event, up to [`BATCH`]. Returns how many this pass
    /// claimed. An event that fails is logged and retried on a later pass.
    pub async fn dispatch_due(&self) -> Result<usize, OutboxError> {
        let _pass = self.pass.lock().await;
        let now = Utc::now();
        let removed = webhook_outbox::Entity::delete_many()
            .filter(
                webhook_outbox::Column::SettledAt
                    .lt(now - chrono::Duration::days(KEEP_SETTLED_DAYS)),
            )
            .exec(self.db.as_ref())
            .await?;
        if removed.rows_affected > 0 {
            debug!(
                removed = removed.rows_affected,
                "Deleted settled webhook outbox events"
            );
        }
        let due: Vec<i64> = webhook_outbox::Entity::find()
            .select_only()
            .column(webhook_outbox::Column::Id)
            .filter(webhook_outbox::Column::SettledAt.is_null())
            .filter(webhook_outbox::Column::NextAttemptAt.lte(now))
            .order_by_asc(webhook_outbox::Column::NextAttemptAt)
            .order_by_asc(webhook_outbox::Column::Id)
            .limit(BATCH)
            .into_tuple()
            .all(self.db.as_ref())
            .await?;
        let mut claimed = 0;
        for id in due {
            match self.dispatch_one(id).await {
                Ok(true) => claimed += 1,
                Ok(false) => {}
                Err(error) => {
                    error!(outbox_id = id, %error, "Could not dispatch webhook outbox event")
                }
            }
        }
        Ok(claimed)
    }

    /// One pass over one event. `false` when another pass holds it.
    async fn dispatch_one(&self, id: i64) -> Result<bool, OutboxError> {
        use webhook_outbox::Column as C;
        let now = Utc::now();
        let claim = webhook_outbox::Entity::update_many()
            .col_expr(C::Passes, Expr::col(C::Passes).add(1))
            .col_expr(
                C::NextAttemptAt,
                Expr::value(now + chrono::Duration::seconds(LEASE_SECS)),
            )
            .filter(C::Id.eq(id))
            .filter(C::SettledAt.is_null())
            .filter(C::NextAttemptAt.lte(now))
            .exec(self.db.as_ref())
            .await?;
        if claim.rows_affected == 0 {
            return Ok(false);
        }
        let Some(row) = webhook_outbox::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?
        else {
            return Ok(false);
        };

        let event = match event_for(&row) {
            Ok(event) => event,
            Err(error) => {
                // It will never parse: stop retrying it.
                self.give_up_all(row.id, now).await?;
                self.settle(row, now).await?;
                return Err(error);
            }
        };
        let expired = now - row.created_at > chrono::Duration::hours(MAX_AGE_HOURS);
        if expired {
            warn!(event_id = %row.event_id, "Webhook outbox event is too old; giving up on undelivered webhooks");
            self.give_up_all(row.id, now).await?;
            self.settle(row, now).await?;
            return Ok(true);
        }
        self.add_targets(&row, event.event_type).await?;

        let targets = webhook_outbox_targets::Entity::find()
            .filter(webhook_outbox_targets::Column::OutboxId.eq(row.id))
            .filter(webhook_outbox_targets::Column::DeliveredAt.is_null())
            .filter(webhook_outbox_targets::Column::GaveUpAt.is_null())
            .find_also_related(webhooks::Entity)
            .all(self.db.as_ref())
            .await?;
        let mut pending = 0;
        for (target, webhook) in targets {
            match self.attempt(&row, &event, target, webhook).await {
                Ok(true) => {}
                Ok(false) => pending += 1,
                Err(error) => {
                    pending += 1;
                    error!(event_id = %row.event_id, %error, "Webhook outbox attempt failed");
                }
            }
        }

        if pending == 0 {
            self.settle(row, now).await?;
        } else {
            let step = usize::try_from(row.passes.max(1) - 1)
                .unwrap_or(0)
                .min(BACKOFF_SECS.len() - 1);
            let next = Utc::now() + chrono::Duration::seconds(BACKOFF_SECS[step]);
            let mut active = row.into_active_model();
            active.next_attempt_at = Set(next);
            active.update(self.db.as_ref()).await?;
        }
        Ok(true)
    }

    /// One attempt for one webhook. `true` when the target is finished
    /// (delivered or given up on).
    async fn attempt(
        &self,
        row: &webhook_outbox::Model,
        event: &WebhookEvent,
        target: webhook_outbox_targets::Model,
        webhook: Option<webhooks::Model>,
    ) -> Result<bool, OutboxError> {
        let now = Utc::now();
        let Some(webhook) = webhook.filter(|w| w.enabled && listens_for(w, event.event_type))
        else {
            info!(
                event_id = %row.event_id,
                webhook_id = target.webhook_id,
                "Webhook stopped listening for this event; not delivering it"
            );
            let mut active = target.into_active_model();
            active.gave_up_at = Set(Some(now));
            active.update(self.db.as_ref()).await?;
            return Ok(true);
        };
        let send_error = |source| OutboxError::Send {
            event_id: row.event_id.clone(),
            webhook_id: webhook.id,
            source,
        };
        if let Some(delivery_id) = target.delivery_id {
            if self
                .sender
                .delivery_succeeded(webhook.id, delivery_id)
                .await
                .map_err(send_error)?
            {
                let mut active = target.into_active_model();
                active.delivered_at = Set(Some(now));
                active.update(self.db.as_ref()).await?;
                return Ok(true);
            }
        }
        let sent = self
            .sender
            .send(&webhook, event, target.delivery_id)
            .await
            .map_err(send_error)?;
        let attempts = target.attempts + i32::from(sent.delivery_id.is_some());
        let delivery_id = sent.delivery_id.or(target.delivery_id);
        let delivered = sent.success && sent.delivery_id.is_some();
        let gave_up = !delivered && attempts >= MAX_ATTEMPTS;
        if gave_up {
            warn!(
                event_id = %row.event_id,
                webhook_id = webhook.id,
                attempts,
                "Giving up on delivering a webhook outbox event"
            );
        }
        let mut active = target.into_active_model();
        active.attempts = Set(attempts);
        active.delivery_id = Set(delivery_id);
        if delivered {
            active.delivered_at = Set(Some(now));
        }
        if gave_up {
            active.gave_up_at = Set(Some(now));
        }
        active.update(self.db.as_ref()).await?;
        Ok(delivered || gave_up)
    }

    /// Owe the event to every enabled webhook of the project that listens
    /// for its type and existed when the event was created.
    async fn add_targets(
        &self,
        row: &webhook_outbox::Model,
        event_type: WebhookEventType,
    ) -> Result<(), OutboxError> {
        let subscribers: Vec<webhook_outbox_targets::ActiveModel> = webhooks::Entity::find()
            .filter(webhooks::Column::ProjectId.eq(row.project_id))
            .filter(webhooks::Column::Enabled.eq(true))
            .filter(webhooks::Column::CreatedAt.lte(row.created_at))
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .filter(|w| listens_for(w, event_type))
            .map(|w| webhook_outbox_targets::ActiveModel {
                outbox_id: Set(row.id),
                webhook_id: Set(w.id),
                delivery_id: Set(None),
                attempts: Set(0),
                delivered_at: Set(None),
                gave_up_at: Set(None),
                ..Default::default()
            })
            .collect();
        if subscribers.is_empty() {
            return Ok(());
        }
        webhook_outbox_targets::Entity::insert_many(subscribers)
            .on_conflict(
                OnConflict::columns([
                    webhook_outbox_targets::Column::OutboxId,
                    webhook_outbox_targets::Column::WebhookId,
                ])
                .do_nothing()
                .to_owned(),
            )
            .do_nothing()
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    async fn give_up_all(&self, outbox_id: i64, now: DateTime<Utc>) -> Result<(), OutboxError> {
        webhook_outbox_targets::Entity::update_many()
            .col_expr(webhook_outbox_targets::Column::GaveUpAt, Expr::value(now))
            .filter(webhook_outbox_targets::Column::OutboxId.eq(outbox_id))
            .filter(webhook_outbox_targets::Column::DeliveredAt.is_null())
            .filter(webhook_outbox_targets::Column::GaveUpAt.is_null())
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    async fn settle(
        &self,
        row: webhook_outbox::Model,
        now: DateTime<Utc>,
    ) -> Result<(), OutboxError> {
        let mut active = row.into_active_model();
        active.settled_at = Set(Some(now));
        active.update(self.db.as_ref()).await?;
        Ok(())
    }
}

impl Drop for OutboxDispatcher {
    fn drop(&mut self) {
        if let Ok(mut task) = self.task.lock() {
            if let Some(handle) = task.take() {
                handle.abort();
            }
        }
    }
}

fn listens_for(webhook: &webhooks::Model, event_type: WebhookEventType) -> bool {
    serde_json::from_str::<Vec<WebhookEventType>>(&webhook.events)
        .map(|events| events.contains(&event_type))
        .unwrap_or(false)
}

/// The event as every webhook receives it, on every attempt: its `id` and
/// `timestamp` come from the outbox row, not from the pass.
fn event_for(row: &webhook_outbox::Model) -> Result<WebhookEvent, OutboxError> {
    let unknown = || OutboxError::UnknownEventType {
        event_id: row.event_id.clone(),
        event_type: row.event_type.clone(),
    };
    let event_type = WebhookEventType::from_str(&row.event_type).ok_or_else(unknown)?;
    let mut event = match event_type {
        WebhookEventType::EmailReceived => {
            let job: temps_core::EmailReceivedJob = serde_json::from_value(row.payload.clone())
                .map_err(|e| OutboxError::Payload {
                    event_id: row.event_id.clone(),
                    event_type: row.event_type.clone(),
                    reason: e.to_string(),
                })?;
            email_received_event(&job)
        }
        _ => return Err(unknown()),
    };
    event.id = row.event_id.clone();
    event.timestamp = row.created_at;
    event.project_id = Some(row.project_id);
    Ok(event)
}

#[cfg(test)]
mod tests;
