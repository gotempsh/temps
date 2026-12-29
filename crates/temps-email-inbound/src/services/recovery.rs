// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Finding received mail whose notification never arrived.
//!
//! SES stores each message in the bucket and announces it through SNS, which
//! gives up after about an hour. Mail that came while Temps could not be
//! reached for longer stays in the bucket until it expires. This sweep, at
//! start and every hour, lists each domain's bucket and creates a receipt
//! for every object nothing in the database names; the ingest worker then
//! treats it like any other (retries, routing, events), so a notification
//! that still arrives cannot store the message twice.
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

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{ArrayType, Expr, OnConflict};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseBackend,
    DatabaseConnection, EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter, QueryOrder,
    Statement, TransactionTrait, Value,
};
use temps_email::ProviderService;
use temps_entities::{
    email_inbound_domains, email_inbound_handled, email_inbound_receipts, email_inbound_recovery,
};
use tracing::{debug, error, info, warn};

use super::ingest::{given_up, ses_message_id};
use super::{AwsFactory, OBJECT_PREFIX};
use crate::aws::{InboundAws, ObjectSummary};
use crate::error::InboundError;
use crate::notification::SETUP_NOTIFICATION_KEY;

/// Objects younger than this are left to their notification. AWS refuses
/// requests from a clock more than 15 minutes off, so comparing this host's
/// clock with S3's times within this margin cannot skip an object.
pub const SETTLE_MINUTES: i64 = 15;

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
            .saturating_sub(waiting(self.db.as_ref(), topic_arn).await?);
        let mut after = state.scan_after_key.clone();
        let mut found = 0;
        let mut finished = false;
        let mut listed = false;
        for _ in 0..self.limits.pages {
            if room == 0 || Instant::now() >= deadline {
                break;
            }
            let page = self.page(aws.as_ref(), bucket, after.as_deref()).await?;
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
            self.create_receipts(domain.id, topic_arn, missing, now)
                .await?;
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
            // The worker has not finished what earlier runs found. Not a
            // sweep: if it stays like this, the health check says so.
            debug!(
                inbound_domain_id = domain.id,
                "Too many recovered messages waiting; not looking for more"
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
        // A receipt names its message in the notification's JSON, whatever
        // its shape; one from this sweep has the ID alone as its body.
        let unnamed: std::collections::HashSet<String> = self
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
                 AND NOT EXISTS (SELECT 1 FROM email_inbound_receipts r \
                     WHERE r.topic_arn = $3 AND strpos(r.body, k.id) > 0)",
                [
                    Value::Array(ArrayType::String, Some(Box::new(ids))),
                    domain_id.into(),
                    topic_arn.into(),
                ],
            ))
            .await?
            .iter()
            .map(|row| row.try_get::<String>("", "id"))
            .collect::<Result<_, _>>()?;
        Ok(candidates
            .into_iter()
            .filter(|(object, _)| unnamed.contains(ses_message_id(&object.key)))
            .collect())
    }

    async fn create_receipts(
        &self,
        domain_id: i32,
        topic_arn: &str,
        messages: Vec<(ObjectSummary, DateTime<Utc>)>,
        now: DateTime<Utc>,
    ) -> Result<(), InboundError> {
        if messages.is_empty() {
            return Ok(());
        }
        let rows = messages.into_iter().map(|(object, stored_at)| {
            let id = ses_message_id(&object.key).to_string();
            email_inbound_receipts::ActiveModel {
                topic_arn: Set(topic_arn.to_string()),
                // SNS' own IDs are UUIDs, so this cannot be one of them.
                sns_message_id: Set(format!("recovered:{domain_id}:{id}")),
                body: Set(id),
                s3_key: Set(Some(object.key)),
                attempts: Set(0),
                failures: Set(0),
                // Routing compares this with the addresses' creation: mail
                // never reaches an address made after it arrived.
                created_at: Set(stored_at),
                updated_at: Set(now),
                ..Default::default()
            }
        });
        email_inbound_receipts::Entity::insert_many(rows)
            .on_conflict(
                OnConflict::column(email_inbound_receipts::Column::SnsMessageId)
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

/// Receipts from the sweep on `topic_arn` the worker still has to finish.
async fn waiting(db: &DatabaseConnection, topic_arn: &str) -> Result<u64, InboundError> {
    Ok(recovered_receipts(topic_arn)
        .filter(given_up().not())
        .count(db)
        .await?)
}

fn recovered_receipts(topic_arn: &str) -> sea_orm::Select<email_inbound_receipts::Entity> {
    email_inbound_receipts::Entity::find()
        .filter(email_inbound_receipts::Column::TopicArn.eq(topic_arn))
        .filter(email_inbound_receipts::Column::S3Key.is_not_null())
}

/// Delete a finished receipt the sweep created, counting its message when
/// this is what stored it.
pub(super) async fn finish_receipt(
    db: &DatabaseConnection,
    receipt: &email_inbound_receipts::Model,
    stored: bool,
) -> Result<(), InboundError> {
    let txn = db.begin().await?;
    if stored {
        email_inbound_recovery::Entity::update_many()
            .col_expr(
                email_inbound_recovery::Column::RecoveredMessages,
                Expr::col(email_inbound_recovery::Column::RecoveredMessages).add(1),
            )
            .col_expr(
                email_inbound_recovery::Column::LastRecoveredAt,
                Expr::value(Utc::now()),
            )
            .filter(
                email_inbound_recovery::Column::InboundDomainId.in_subquery(
                    sea_orm::sea_query::Query::select()
                        .column(email_inbound_domains::Column::Id)
                        .from(email_inbound_domains::Entity)
                        .and_where(
                            email_inbound_domains::Column::TopicArn.eq(receipt.topic_arn.clone()),
                        )
                        .to_owned(),
                ),
            )
            .exec(&txn)
            .await?;
    }
    email_inbound_receipts::Entity::delete_by_id(receipt.id)
        .exec(&txn)
        .await?;
    txn.commit().await?;
    Ok(())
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
    if let Some(topic_arn) = &domain.topic_arn {
        status.waiting = waiting(db, topic_arn).await?;
        let failed = recovered_receipts(topic_arn).filter(given_up());
        status.unrecoverable = failed.clone().count(db).await?;
        if status.unrecoverable > 0 {
            status.unrecoverable_reason = failed
                .order_by_desc(email_inbound_receipts::Column::UpdatedAt)
                .one(db)
                .await?
                .and_then(|receipt| receipt.last_error);
        }
    }
    Ok(status)
}

#[cfg(test)]
mod tests;
