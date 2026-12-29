// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Finding received mail whose notification never arrived.
//!
//! SES stores each message in the bucket and announces it through SNS, which
//! gives up after about an hour. Mail that came while Temps could not be
//! reached for longer stays in the bucket until it expires. This sweep, at
//! start and every hour, lists each domain's bucket and queues every object
//! nothing in the database names for the ingest worker, which treats it like
//! any other mail (retries, routing, events), so a notification that still
//! arrives cannot store the message twice.
//!
//! What it leaves alone:
//! - objects stored before Temps received mail for the domain, or already
//!   compared by an earlier scan (`swept_through`);
//! - messages Temps finished with, also when they were deleted since
//!   (`email_inbound_handled`);
//! - objects of the last [`SETTLE_MINUTES`], whose notification may be on
//!   its way.
//!
//! Bounds: a run looks at [`Limits::pages`] pages of 1,000 keys per domain
//! for at most [`Limits::time`], one page in memory at a time, and keeps at
//! most [`Limits::waiting`] recovered messages waiting for the worker. A
//! scan that reaches one of them continues at the same key in the next run.
//! One that can no longer continue (paused until its time range was swept or
//! expired) is dropped for a new one, and a bucket nobody listed for
//! [`OVERDUE_HOURS`] hours shows in the health check whatever the cause.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{ArrayType, Expr, OnConflict};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseBackend,
    DatabaseConnection, DatabaseTransaction, EntityTrait, IntoActiveModel, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, QueryTrait, Statement, Value,
};
use temps_email::ProviderService;
use temps_entities::{
    email_inbound_domains, email_inbound_handled, email_inbound_missed, email_inbound_receipts,
    email_inbound_recovery,
};
use tracing::{debug, error, info, warn};

use super::ingest::{given_up, DEAD_RECEIPT_DAYS, MAX_RECEIPT_ATTEMPTS, MAX_RECEIPT_PASSES};
use super::{AwsFactory, OBJECT_PREFIX};
use crate::aws::{InboundAws, ObjectSummary};
use crate::error::InboundError;
use crate::notification::{notified_message_id, SETUP_NOTIFICATION_KEY};

/// Objects younger than this are left to their notification. AWS refuses
/// requests from a clock more than 15 minutes off, so comparing this host's
/// clock with S3's times within this margin cannot skip an object.
pub const SETTLE_MINUTES: i64 = 15;

/// Notification bodies read at once: SNS allows 256 KB each.
const BODIES_AT_ONCE: usize = 20;

/// Without a listing for this long (runs are hourly) something is wrong.
pub(super) const OVERDUE_HOURS: i64 = 3;

/// How much one run may do for one domain.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub pages: usize,
    /// Keys per page (S3 returns at most 1,000).
    pub page_size: i32,
    /// Recovered messages waiting for the worker at any time.
    pub waiting: u64,
    pub time: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            pages: 50,
            page_size: 1000,
            waiting: 500,
            time: Duration::from_secs(120),
        }
    }
}

/// What the sweep found for one domain, for the health check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryStatus {
    /// Last time the bucket was listed.
    pub last_swept_at: Option<DateTime<Utc>>,
    /// Why the bucket could not be listed, if the last run failed.
    pub last_error: Option<String>,
    /// Messages stored since the domain receives.
    pub recovered: i64,
    pub last_recovered_at: Option<DateTime<Utc>>,
    /// Found, and waiting for the worker.
    pub waiting: u64,
    /// Found in the last days, but could not be taken in.
    pub unrecoverable: u64,
    /// Why, for the latest of them.
    pub unrecoverable_reason: Option<String>,
}

pub struct RecoveryService {
    db: Arc<DatabaseConnection>,
    provider_service: Arc<ProviderService>,
    aws: Arc<dyn AwsFactory>,
    limits: Limits,
}

impl RecoveryService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        provider_service: Arc<ProviderService>,
        aws: Arc<dyn AwsFactory>,
    ) -> Self {
        Self {
            db,
            provider_service,
            aws,
            limits: Limits::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Compare every receiving domain's bucket with the database. Returns
    /// how many messages were handed to the worker. A domain whose bucket
    /// cannot be listed keeps the reason and does not stop the others.
    pub async fn run_once(&self) -> Result<u64, InboundError> {
        let domains = email_inbound_domains::Entity::find()
            .filter(email_inbound_domains::Column::Bucket.is_not_null())
            .filter(email_inbound_domains::Column::TopicArn.is_not_null())
            .order_by_asc(email_inbound_domains::Column::Id)
            .all(self.db.as_ref())
            .await?;
        let mut found = 0;
        for domain in domains {
            match self.sweep(&domain).await {
                Ok(count) => found += count,
                Err(error) => {
                    warn!(
                        inbound_domain_id = domain.id,
                        %error,
                        "Could not look for received mail without a notification"
                    );
                    self.record_error(domain.id, &error).await;
                }
            }
        }
        Ok(found)
    }

    async fn sweep(&self, domain: &email_inbound_domains::Model) -> Result<u64, InboundError> {
        let (Some(bucket), Some(topic_arn)) = (&domain.bucket, &domain.topic_arn) else {
            return Ok(0);
        };
        let now = Utc::now();
        let mut state = self.state(domain).await?;
        let keep_from = now - chrono::Duration::days(domain.retention_days.into());
        self.forget_handled(domain.id, state.swept_through, keep_from)
            .await?;

        let settled = |at: DateTime<Utc>| at - chrono::Duration::minutes(SETTLE_MINUTES);
        let oldest = state.swept_through.max(keep_from);
        // An unfinished scan goes on, unless all it still looks for was swept
        // by another run or has expired (a long pause, a shorter retention).
        let resumed = state
            .scan_started_at
            .filter(|at| state.scan_after_key.is_some() && settled(*at) > oldest);
        if resumed.is_none() {
            state.scan_after_key = None;
        }
        let started_at = resumed.unwrap_or(now);
        let newest = settled(started_at);
        if newest <= oldest {
            // Nothing old enough yet: just set up, or just swept.
            return Ok(0);
        }

        let provider =
            crate::services::load_provider(&self.provider_service, domain.provider_id).await?;
        let aws = self.aws.for_provider(&provider, &domain.region).await?;
        let deadline = Instant::now() + self.limits.time;
        let mut room = self
            .limits
            .waiting
            .saturating_sub(waiting(self.db.as_ref(), domain.id).await?);
        let mut after = state.scan_after_key.clone();
        let mut found = 0;
        let mut finished = false;
        let mut listed = false;
        for _ in 0..self.limits.pages {
            if room == 0 || Instant::now() >= deadline {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let page = self.page(aws.as_ref(), bucket, after.as_deref());
            let Ok(page) = tokio::time::timeout(left, page).await else {
                break;
            };
            let page = page?;
            listed = true;
            let last = page.objects.last().map(|object| object.key.clone());
            let mut missing = self
                .without_a_trace(domain.id, topic_arn, page.objects, oldest, newest)
                .await?;
            // More than the worker may have waiting: take what fits and go
            // on after the last one taken in the next run.
            let cut = missing.len() as u64 > room;
            missing.truncate(usize::try_from(room).unwrap_or(usize::MAX));
            room -= missing.len() as u64;
            found += missing.len() as u64;
            let resume_after = if cut {
                missing.last().map(|(object, _)| object.key.clone())
            } else {
                last
            };
            self.queue(domain.id, missing, now).await?;
            finished = !cut && !page.more;
            after = resume_after.or(after);
            if finished {
                break;
            }
            self.update_state(
                &state,
                email_inbound_recovery::ActiveModel {
                    scan_started_at: Set(Some(started_at)),
                    scan_after_key: Set(after.clone()),
                    ..Default::default()
                },
            )
            .await?;
        }

        if !listed {
            // The worker has not finished what earlier runs found, or S3 did
            // not answer in time. Not a sweep: if it stays like this, the
            // health check says so.
            debug!(
                inbound_domain_id = domain.id,
                room, "Did not look for received mail without a notification this time"
            );
            return Ok(0);
        }
        let mut changes = email_inbound_recovery::ActiveModel {
            last_swept_at: Set(Some(now)),
            last_error: Set(None),
            ..Default::default()
        };
        if finished {
            changes.swept_through = Set(newest);
            changes.scan_started_at = Set(None);
            changes.scan_after_key = Set(None);
        }
        self.update_state(&state, changes).await?;
        if found > 0 {
            info!(
                inbound_domain_id = domain.id,
                found, "Found received mail without a notification; taking it in"
            );
        } else {
            debug!(
                inbound_domain_id = domain.id,
                finished, "No received mail without a notification"
            );
        }
        Ok(found)
    }

    async fn page(
        &self,
        aws: &dyn InboundAws,
        bucket: &str,
        after: Option<&str>,
    ) -> Result<crate::aws::ObjectPage, InboundError> {
        aws.list_objects_after(bucket, OBJECT_PREFIX, after, self.limits.page_size)
            .await
            .map_err(|error| InboundError::BucketList {
                bucket: bucket.to_string(),
                reason: error.to_string(),
            })
    }

    /// The domain's row, created with the time it was set up: whatever is in
    /// the bucket from before belongs to an earlier setup.
    async fn state(
        &self,
        domain: &email_inbound_domains::Model,
    ) -> Result<email_inbound_recovery::Model, InboundError> {
        email_inbound_recovery::Entity::insert(email_inbound_recovery::ActiveModel {
            inbound_domain_id: Set(domain.id),
            swept_through: Set(domain.created_at),
            ..Default::default()
        })
        .on_conflict(
            OnConflict::column(email_inbound_recovery::Column::InboundDomainId)
                .do_nothing()
                .to_owned(),
        )
        .do_nothing()
        .exec(self.db.as_ref())
        .await?;
        email_inbound_recovery::Entity::find_by_id(domain.id)
            .one(self.db.as_ref())
            .await?
            .ok_or(InboundError::DomainNotFound { id: domain.id })
    }

    /// Records of finished messages are only needed for objects a scan may
    /// still look at.
    async fn forget_handled(
        &self,
        domain_id: i32,
        swept_through: DateTime<Utc>,
        keep_from: DateTime<Utc>,
    ) -> Result<(), InboundError> {
        // A day of margin: the arrival time in a notification is SES', the
        // one of an object S3's.
        let needed_from = (swept_through - chrono::Duration::days(1)).max(keep_from);
        email_inbound_handled::Entity::delete_many()
            .filter(email_inbound_handled::Column::InboundDomainId.eq(domain_id))
            .filter(email_inbound_handled::Column::ArrivedAt.lt(needed_from))
            // A message queued just as its notification was processed still
            // needs its record, however long it waits.
            .filter(
                email_inbound_handled::Column::SesMessageId.not_in_subquery(
                    missed(domain_id)
                        .select_only()
                        .column(email_inbound_missed::Column::SesMessageId)
                        .into_query(),
                ),
            )
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// The messages among `objects` that arrived after `oldest`, up to
    /// `newest`, and that nothing in the database names.
    async fn without_a_trace(
        &self,
        domain_id: i32,
        topic_arn: &str,
        objects: Vec<ObjectSummary>,
        oldest: DateTime<Utc>,
        newest: DateTime<Utc>,
    ) -> Result<Vec<(ObjectSummary, DateTime<Utc>)>, InboundError> {
        let candidates: Vec<(ObjectSummary, DateTime<Utc>)> = objects
            .into_iter()
            .filter(|object| !object.key.ends_with(SETUP_NOTIFICATION_KEY))
            .filter(|object| !ses_message_id(&object.key).is_empty())
            .filter_map(|object| {
                let stored_at = DateTime::from_timestamp(object.last_modified_unix?, 0)?;
                (stored_at > oldest && stored_at <= newest).then_some((object, stored_at))
            })
            .collect();
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Value> = candidates
            .iter()
            .map(|(object, _)| ses_message_id(&object.key).into())
            .collect();
        let mut unnamed: HashSet<String> = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT k.id AS id FROM unnest($1::text[]) AS k(id) \
                 WHERE NOT EXISTS (SELECT 1 FROM email_inbound_messages m \
                     WHERE m.ses_message_id = k.id AND m.inbound_domain_id = $2) \
                 AND NOT EXISTS (SELECT 1 FROM email_inbound_unrouted u \
                     WHERE u.ses_message_id = k.id AND u.inbound_domain_id = $2) \
                 AND NOT EXISTS (SELECT 1 FROM email_inbound_handled h \
                     WHERE h.ses_message_id = k.id AND h.inbound_domain_id = $2) \
                 AND NOT EXISTS (SELECT 1 FROM email_inbound_missed q \
                     WHERE q.ses_message_id = k.id AND q.inbound_domain_id = $2)",
                [
                    Value::Array(ArrayType::String, Some(Box::new(ids))),
                    domain_id.into(),
                ],
            ))
            .await?
            .iter()
            .map(|row| row.try_get::<String>("", "id"))
            .collect::<Result<_, _>>()?;
        self.leave_out_notified(topic_arn, &mut unnamed).await?;
        Ok(candidates
            .into_iter()
            .filter(|(object, _)| unnamed.contains(ses_message_id(&object.key)))
            .collect())
    }

    /// Remove the messages a notification still waiting for the worker is
    /// about (not one that was given up: the message is tried once more). The database finds the notifications that contain an ID
    /// anywhere; only the message they announce counts, because the rest of
    /// them (subject, headers) is written by senders.
    async fn leave_out_notified(
        &self,
        topic_arn: &str,
        ids: &mut HashSet<String>,
    ) -> Result<(), InboundError> {
        if ids.is_empty() {
            return Ok(());
        }
        let wanted = ids.iter().map(|id| id.clone().into()).collect();
        let receipts = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT r.id AS id FROM email_inbound_receipts r WHERE r.topic_arn = $2 \
                 AND r.failures < $3 AND r.attempts < $4 \
                 AND EXISTS (SELECT 1 FROM unnest($1::text[]) AS k(id) \
                     WHERE strpos(r.body, k.id) > 0)",
                [
                    Value::Array(ArrayType::String, Some(Box::new(wanted))),
                    topic_arn.into(),
                    MAX_RECEIPT_ATTEMPTS.into(),
                    MAX_RECEIPT_PASSES.into(),
                ],
            ))
            .await?
            .iter()
            .map(|row| row.try_get::<i64>("", "id"))
            .collect::<Result<Vec<_>, _>>()?;
        for receipts in receipts.chunks(BODIES_AT_ONCE) {
            let bodies = email_inbound_receipts::Entity::find()
                .select_only()
                .column(email_inbound_receipts::Column::Body)
                .filter(email_inbound_receipts::Column::Id.is_in(receipts.iter().copied()))
                .into_tuple::<String>()
                .all(self.db.as_ref())
                .await?;
            for id in bodies.iter().filter_map(|body| notified_message_id(body)) {
                ids.remove(&id);
            }
        }
        Ok(())
    }

    async fn queue(
        &self,
        domain_id: i32,
        messages: Vec<(ObjectSummary, DateTime<Utc>)>,
        now: DateTime<Utc>,
    ) -> Result<(), InboundError> {
        if messages.is_empty() {
            return Ok(());
        }
        let rows =
            messages
                .into_iter()
                .map(|(object, stored_at)| email_inbound_missed::ActiveModel {
                    inbound_domain_id: Set(domain_id),
                    ses_message_id: Set(ses_message_id(&object.key).to_string()),
                    s3_key: Set(object.key),
                    stored_at: Set(stored_at),
                    attempts: Set(0),
                    failures: Set(0),
                    updated_at: Set(now),
                    ..Default::default()
                });
        email_inbound_missed::Entity::insert_many(rows)
            .on_conflict(
                OnConflict::columns([
                    email_inbound_missed::Column::InboundDomainId,
                    email_inbound_missed::Column::SesMessageId,
                ])
                .do_nothing()
                .to_owned(),
            )
            .do_nothing()
            .exec_without_returning(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// Write `changes` unless another run finished a scan since `state` was
    /// read: an older cursor must not replace its result.
    async fn update_state(
        &self,
        state: &email_inbound_recovery::Model,
        changes: email_inbound_recovery::ActiveModel,
    ) -> Result<(), InboundError> {
        email_inbound_recovery::Entity::update_many()
            .set(changes)
            .filter(email_inbound_recovery::Column::InboundDomainId.eq(state.inbound_domain_id))
            .filter(email_inbound_recovery::Column::SweptThrough.eq(state.swept_through))
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    async fn record_error(&self, domain_id: i32, error: &InboundError) {
        let result = async {
            if let Some(row) = email_inbound_recovery::Entity::find_by_id(domain_id)
                .one(self.db.as_ref())
                .await?
            {
                let mut active = row.into_active_model();
                active.last_error = Set(Some(error.to_string()));
                active.update(self.db.as_ref()).await?;
            }
            Ok::<_, sea_orm::DbErr>(())
        }
        .await;
        if let Err(db_error) = result {
            error!(inbound_domain_id = domain_id, %db_error, "Could not record a sweep failure");
        }
    }
}

/// Messages found for a domain that the worker still has to finish.
async fn waiting(db: &DatabaseConnection, domain_id: i32) -> Result<u64, InboundError> {
    Ok(missed(domain_id).filter(given_up().not()).count(db).await?)
}

fn missed(domain_id: i32) -> sea_orm::Select<email_inbound_missed::Entity> {
    email_inbound_missed::Entity::find()
        .filter(email_inbound_missed::Column::InboundDomainId.eq(domain_id))
}

/// Count a message this sweep found, in the transaction that stores it.
pub(super) async fn count_recovered(
    txn: &DatabaseTransaction,
    domain_id: i32,
) -> Result<(), InboundError> {
    email_inbound_recovery::Entity::update_many()
        .col_expr(
            email_inbound_recovery::Column::RecoveredMessages,
            Expr::col(email_inbound_recovery::Column::RecoveredMessages).add(1),
        )
        .col_expr(
            email_inbound_recovery::Column::LastRecoveredAt,
            Expr::value(Utc::now()),
        )
        .filter(email_inbound_recovery::Column::InboundDomainId.eq(domain_id))
        .exec(txn)
        .await?;
    Ok(())
}

/// The SES message ID in an object's key: SES names each object after it.
fn ses_message_id(key: &str) -> &str {
    key.strip_prefix(OBJECT_PREFIX).unwrap_or(key)
}

/// What the sweep has found for `domain` so far.
pub(super) async fn status(
    db: &DatabaseConnection,
    domain: &email_inbound_domains::Model,
) -> Result<RecoveryStatus, InboundError> {
    let mut status = RecoveryStatus::default();
    if let Some(row) = email_inbound_recovery::Entity::find_by_id(domain.id)
        .one(db)
        .await?
    {
        status.last_swept_at = row.last_swept_at;
        status.last_error = row.last_error;
        status.recovered = row.recovered_messages;
        status.last_recovered_at = row.last_recovered_at;
    }
    status.waiting = waiting(db, domain.id).await?;
    let failed = missed(domain.id).filter(given_up()).filter(
        email_inbound_missed::Column::UpdatedAt
            .gte(Utc::now() - chrono::Duration::days(DEAD_RECEIPT_DAYS)),
    );
    status.unrecoverable = failed.clone().count(db).await?;
    if status.unrecoverable > 0 {
        status.unrecoverable_reason = failed
            .order_by_desc(email_inbound_missed::Column::UpdatedAt)
            .one(db)
            .await?
            .and_then(|message| message.last_error);
    }
    Ok(status)
}

#[cfg(test)]
mod tests;
