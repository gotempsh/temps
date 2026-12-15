// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Turning an SES receipt notification into stored mail.
//!
//! The public webhook verifies the SNS signature and hands the notification
//! to [`IngestQueue`] (bounded; full means 503 so SNS retries later). One
//! worker reads each message from S3, parses it and stores one row per
//! recipient address, then publishes `email.received`.
//!
//! Every write is idempotent on (SES message ID, recipient), so an SNS
//! redelivery never stores or announces a message twice.
//!
//! Load: received mail is control-plane volume. The queue holds at most
//! [`QUEUE_CAPACITY`] notifications of a few KB each; the worker holds one
//! message (at most 40 MB, SES' own limit) at a time.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait,
    IntoActiveModel, QueryFilter, TransactionTrait, TryInsertResult,
};
use temps_core::{EmailReceivedAttachment, EmailReceivedJob, Job, JobQueue};
use temps_email::ProviderService;
use temps_entities::{
    email_inbound_addresses, email_inbound_attachments, email_inbound_domains,
    email_inbound_messages, email_inbound_probes, email_inbound_unrouted,
};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::{AwsFactory, PROBE_PREFIX};
use crate::error::InboundError;
use crate::mime::{self, ParsedEmail, MAX_MESSAGE_BYTES};
use crate::notification::{parse_notification, ParsedNotification, ReceivedMail};

/// Notifications waiting for the worker before the webhook answers 503.
pub const QUEUE_CAPACITY: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    Ignored {
        reason: String,
    },
    Processed {
        stored: usize,
        duplicates: usize,
        unrouted: usize,
        probes: usize,
    },
}

pub struct IngestService {
    db: Arc<DatabaseConnection>,
    provider_service: Arc<ProviderService>,
    aws: Arc<dyn AwsFactory>,
    jobs: Arc<dyn JobQueue>,
}

struct Routed {
    recipient: String,
    plus_tag: Option<String>,
    address: email_inbound_addresses::Model,
}

impl IngestService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        provider_service: Arc<ProviderService>,
        aws: Arc<dyn AwsFactory>,
        jobs: Arc<dyn JobQueue>,
    ) -> Self {
        Self {
            db,
            provider_service,
            aws,
            jobs,
        }
    }

    /// Process one notification `body` delivered on `envelope_topic`.
    pub async fn ingest(
        &self,
        envelope_topic: &str,
        body: &str,
    ) -> Result<IngestOutcome, InboundError> {
        let mail = match parse_notification(body)? {
            ParsedNotification::Ignored { reason } => {
                debug!(topic = envelope_topic, %reason, "Ignoring SES notification");
                return Ok(IngestOutcome::Ignored { reason });
            }
            ParsedNotification::Mail(mail) => *mail,
        };
        if mail.topic_arn != envelope_topic {
            return Err(InboundError::InvalidNotification {
                reason: format!(
                    "message {} names topic {} but arrived on {envelope_topic}",
                    mail.ses_message_id, mail.topic_arn
                ),
            });
        }
        let domain = email_inbound_domains::Entity::find()
            .filter(email_inbound_domains::Column::TopicArn.eq(envelope_topic))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| InboundError::InvalidNotification {
                reason: format!("topic {envelope_topic} is not bound to a receiving domain"),
            })?;
        if domain.bucket.as_deref() != Some(mail.bucket.as_str()) {
            return Err(InboundError::InvalidNotification {
                reason: format!(
                    "message {} is in bucket {}, but '{}' stores mail in {}",
                    mail.ses_message_id,
                    mail.bucket,
                    domain.domain,
                    domain.bucket.as_deref().unwrap_or("no bucket")
                ),
            });
        }

        // Classify every recipient before touching S3.
        let mut locals = Vec::new();
        let mut parsed_recipients = Vec::new();
        for recipient in &mail.recipients {
            let Some((local, recipient_domain)) = recipient.rsplit_once('@') else {
                warn!(%recipient, "Skipping a recipient without '@'");
                continue;
            };
            if !recipient_domain.eq_ignore_ascii_case(&domain.domain) {
                debug!(%recipient, domain = %domain.domain, "Recipient on another domain");
                continue;
            }
            let (base, tag) = mime::split_plus_tag(local);
            locals.push(base.clone());
            parsed_recipients.push((recipient.clone(), base, tag));
        }
        let addresses: HashMap<String, email_inbound_addresses::Model> =
            email_inbound_addresses::Entity::find()
                .filter(email_inbound_addresses::Column::InboundDomainId.eq(domain.id))
                .filter(email_inbound_addresses::Column::LocalPart.is_in(locals))
                .all(self.db.as_ref())
                .await?
                .into_iter()
                .map(|a| (a.local_part.clone(), a))
                .collect();

        let mut routed = Vec::new();
        let mut unrouted = Vec::new();
        let mut probes = 0;
        for (recipient, base, tag) in parsed_recipients {
            if let Some(nonce) = base.strip_prefix(PROBE_PREFIX) {
                if let Ok(id) = Uuid::parse_str(nonce) {
                    probes += self.mark_probe_received(domain.id, id).await?;
                    continue;
                }
            }
            match addresses.get(&base) {
                Some(address) => routed.push(Routed {
                    recipient,
                    plus_tag: tag,
                    address: address.clone(),
                }),
                None => unrouted.push(recipient),
            }
        }

        let unrouted_count = self.log_unrouted(&domain, &mail, &unrouted).await?;

        let (stored, duplicates) = if routed.is_empty() {
            // Nobody keeps this mail: discard the body (decision: unrouted
            // mail is logged, not kept). Best-effort; the bucket's
            // expiration rule removes it otherwise.
            self.delete_object(&domain, &mail).await;
            (0, 0)
        } else {
            self.store(&domain, &mail, routed).await?
        };

        let mut active = domain.clone().into_active_model();
        active.last_received_at = Set(Some(chrono::Utc::now()));
        active.update(self.db.as_ref()).await?;

        info!(
            inbound_domain_id = domain.id,
            ses_message_id = %mail.ses_message_id,
            stored,
            duplicates,
            unrouted = unrouted_count,
            probes,
            "Received email processed"
        );
        Ok(IngestOutcome::Processed {
            stored,
            duplicates,
            unrouted: unrouted_count,
            probes,
        })
    }

    async fn mark_probe_received(&self, domain_id: i32, id: Uuid) -> Result<usize, InboundError> {
        let result = email_inbound_probes::Entity::update_many()
            .col_expr(
                email_inbound_probes::Column::ReceivedAt,
                sea_orm::sea_query::Expr::value(chrono::Utc::now()),
            )
            .filter(email_inbound_probes::Column::Id.eq(id))
            .filter(email_inbound_probes::Column::InboundDomainId.eq(domain_id))
            .filter(email_inbound_probes::Column::ReceivedAt.is_null())
            .exec(self.db.as_ref())
            .await?;
        Ok(result.rows_affected as usize)
    }

    async fn log_unrouted(
        &self,
        domain: &email_inbound_domains::Model,
        mail: &ReceivedMail,
        recipients: &[String],
    ) -> Result<usize, InboundError> {
        let mut logged = 0;
        let from = mail
            .header_from
            .clone()
            .or_else(|| mail.envelope_from.clone())
            .unwrap_or_default();
        for recipient in recipients {
            let row = email_inbound_unrouted::ActiveModel {
                inbound_domain_id: Set(domain.id),
                ses_message_id: Set(mail.ses_message_id.clone()),
                recipient: Set(recipient.clone()),
                from_address: Set(from.clone()),
                subject: Set(mail.subject.clone()),
                spam_verdict: Set(mail.spam_verdict.clone()),
                virus_verdict: Set(mail.virus_verdict.clone()),
                received_at: Set(mail.received_at),
                ..Default::default()
            };
            let result = email_inbound_unrouted::Entity::insert(row)
                .on_conflict(
                    OnConflict::columns([
                        email_inbound_unrouted::Column::SesMessageId,
                        email_inbound_unrouted::Column::Recipient,
                    ])
                    .do_nothing()
                    .to_owned(),
                )
                .do_nothing()
                .exec(self.db.as_ref())
                .await?;
            if matches!(result, TryInsertResult::Inserted(_)) {
                logged += 1;
            }
        }
        Ok(logged)
    }

    async fn delete_object(&self, domain: &email_inbound_domains::Model, mail: &ReceivedMail) {
        let provider = match self.provider_service.get(domain.provider_id).await {
            Ok(provider) => provider,
            Err(error) => {
                warn!(inbound_domain_id = domain.id, %error, "Cannot load provider to discard unrouted mail");
                return;
            }
        };
        match self.aws.for_provider(&provider).await {
            Ok(aws) => {
                if let Err(error) = aws.delete_object(&mail.bucket, &mail.key).await {
                    warn!(
                        inbound_domain_id = domain.id,
                        key = %mail.key,
                        %error,
                        "Could not delete unrouted mail from S3; the bucket's expiration rule will"
                    );
                }
            }
            Err(error) => {
                warn!(inbound_domain_id = domain.id, %error, "No AWS client for unrouted mail")
            }
        }
    }

    async fn store(
        &self,
        domain: &email_inbound_domains::Model,
        mail: &ReceivedMail,
        routed: Vec<Routed>,
    ) -> Result<(usize, usize), InboundError> {
        let provider = self
            .provider_service
            .get(domain.provider_id)
            .await
            .map_err(|_| InboundError::ProviderNotFound {
                provider_id: domain.provider_id,
            })?;
        let aws = self.aws.for_provider(&provider).await?;
        let raw = aws
            .get_object(&mail.bucket, &mail.key, MAX_MESSAGE_BYTES)
            .await
            .map_err(|e| InboundError::MessageFetch {
                bucket: mail.bucket.clone(),
                key: mail.key.clone(),
                reason: e.to_string(),
            })?;
        let parsed = mime::parse_message(&raw).unwrap_or_else(|| {
            warn!(key = %mail.key, "Received message did not parse as MIME; keeping headers only");
            ParsedEmail::default()
        });
        let from = parsed.from.clone();
        let from_address = from
            .as_ref()
            .map(|f| f.address.clone())
            .or_else(|| mail.header_from.clone())
            .or_else(|| mail.envelope_from.clone())
            .unwrap_or_default();
        let from_name = from.and_then(|f| f.name);
        let subject = parsed.subject.clone().or_else(|| mail.subject.clone());

        let txn = self.db.begin().await?;
        let mut jobs = Vec::new();
        let mut inserted_count = 0;
        let mut duplicates = 0;
        for target in routed {
            let id = Uuid::new_v4();
            let row = email_inbound_messages::ActiveModel {
                id: Set(id),
                inbound_domain_id: Set(domain.id),
                address_id: Set(Some(target.address.id)),
                project_id: Set(target.address.project_id),
                recipient: Set(target.recipient.clone()),
                plus_tag: Set(target.plus_tag.clone()),
                ses_message_id: Set(mail.ses_message_id.clone()),
                message_id_header: Set(parsed.message_id.clone()),
                in_reply_to: Set(parsed.in_reply_to.clone()),
                from_address: Set(from_address.clone()),
                from_name: Set(from_name.clone()),
                reply_to: Set(parsed.reply_to.clone()),
                to_addresses: Set(serde_json::json!(parsed.to)),
                cc_addresses: Set(serde_json::json!(parsed.cc)),
                subject: Set(subject.clone()),
                text_body: Set(parsed.text_body.clone()),
                html_body: Set(parsed.html_body.clone()),
                body_truncated: Set(parsed.body_truncated),
                s3_bucket: Set(mail.bucket.clone()),
                s3_key: Set(mail.key.clone()),
                size_bytes: Set(raw.len() as i64),
                spam_verdict: Set(mail.spam_verdict.clone()),
                virus_verdict: Set(mail.virus_verdict.clone()),
                spf_verdict: Set(mail.spf_verdict.clone()),
                dkim_verdict: Set(mail.dkim_verdict.clone()),
                dmarc_verdict: Set(mail.dmarc_verdict.clone()),
                received_at: Set(mail.received_at),
                ..Default::default()
            };
            let inserted = email_inbound_messages::Entity::insert(row)
                .on_conflict(
                    OnConflict::columns([
                        email_inbound_messages::Column::SesMessageId,
                        email_inbound_messages::Column::Recipient,
                    ])
                    .do_nothing()
                    .to_owned(),
                )
                .do_nothing()
                .exec(&txn)
                .await?;
            if !matches!(inserted, TryInsertResult::Inserted(_)) {
                duplicates += 1;
                continue;
            }
            inserted_count += 1;
            if !parsed.attachments.is_empty() {
                email_inbound_attachments::Entity::insert_many(parsed.attachments.iter().map(
                    |a| email_inbound_attachments::ActiveModel {
                        message_id: Set(id),
                        part_index: Set(a.part_index),
                        filename: Set(a.filename.clone()),
                        content_type: Set(a.content_type.clone()),
                        content_id: Set(a.content_id.clone()),
                        size_bytes: Set(a.size_bytes),
                        ..Default::default()
                    },
                ))
                .exec(&txn)
                .await?;
            }
            if should_announce(mail, &target.address) {
                jobs.push(EmailReceivedJob {
                    project_id: target.address.project_id,
                    message_id: id.to_string(),
                    inbound_domain_id: domain.id,
                    address_id: Some(target.address.id),
                    recipient: target.recipient,
                    plus_tag: target.plus_tag,
                    from_address: from_address.clone(),
                    from_name: from_name.clone(),
                    to: parsed.to.clone(),
                    cc: parsed.cc.clone(),
                    subject: subject.clone(),
                    spam_verdict: mail.spam_verdict.clone(),
                    virus_verdict: mail.virus_verdict.clone(),
                    spf_verdict: mail.spf_verdict.clone(),
                    dkim_verdict: mail.dkim_verdict.clone(),
                    dmarc_verdict: mail.dmarc_verdict.clone(),
                    attachments: parsed
                        .attachments
                        .iter()
                        .map(|a| EmailReceivedAttachment {
                            filename: a.filename.clone(),
                            content_type: a.content_type.clone(),
                            size_bytes: a.size_bytes,
                        })
                        .collect(),
                    message_path: format!("/api/email-inbound/messages/{id}"),
                    received_at: mail.received_at,
                });
            }
        }
        txn.commit().await?;

        for job in jobs {
            let message_id = job.message_id.clone();
            if let Err(error) = self.jobs.send(Job::EmailReceived(Box::new(job))).await {
                // Degrade: the mail is stored and visible; only the event is lost.
                error!(%message_id, %error, "Could not publish email.received");
            }
        }
        Ok((inserted_count, duplicates))
    }

    /// Record on the domain that a notification could not be processed, so
    /// the health check shows it.
    pub async fn record_failure(&self, topic_arn: &str, error: &InboundError) {
        let result = async {
            if let Some(row) = email_inbound_domains::Entity::find()
                .filter(email_inbound_domains::Column::TopicArn.eq(topic_arn))
                .one(self.db.as_ref())
                .await?
            {
                let mut active = row.into_active_model();
                active.last_error = Set(Some(format!(
                    "{}: could not store a received message: {error}",
                    chrono::Utc::now().format("%Y-%m-%d %H:%M:%SZ")
                )));
                active.update(self.db.as_ref()).await?;
            }
            Ok::<_, sea_orm::DbErr>(())
        }
        .await;
        if let Err(db_error) = result {
            error!(%db_error, "Could not record an ingest failure");
        }
    }
}

/// Whether to publish `email.received`: never for mail that failed the virus
/// scan; for spam or a DMARC failure only if the address opts in.
fn should_announce(mail: &ReceivedMail, address: &email_inbound_addresses::Model) -> bool {
    let failed = |v: &Option<String>| v.as_deref() == Some("FAIL");
    if failed(&mail.virus_verdict) {
        return false;
    }
    if failed(&mail.spam_verdict) || failed(&mail.dmarc_verdict) {
        return address.deliver_suspicious;
    }
    true
}

/// A notification waiting for the worker.
#[derive(Debug)]
pub struct IngestItem {
    pub topic_arn: String,
    pub body: String,
}

/// The queue was full; the webhook answers 503 so SNS retries later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueRejected;

/// Bounded hand-off from the webhook to the single ingest worker.
pub struct IngestQueue {
    sender: mpsc::Sender<IngestItem>,
    rejected: AtomicU64,
    failed: AtomicU64,
}

impl IngestQueue {
    /// Start the worker. Dropping every `Arc<IngestQueue>` closes the
    /// channel and ends it.
    pub fn start(service: Arc<IngestService>) -> Arc<Self> {
        let (sender, mut receiver) = mpsc::channel::<IngestItem>(QUEUE_CAPACITY);
        let queue = Arc::new(Self {
            sender,
            rejected: AtomicU64::new(0),
            failed: AtomicU64::new(0),
        });
        let weak = Arc::downgrade(&queue);
        tokio::spawn(async move {
            let retry = temps_core::retry::RetryConfig::new(3)
                .with_base_delay(Duration::from_secs(2))
                .with_max_delay(Duration::from_secs(20));
            while let Some(item) = receiver.recv().await {
                let result = retry
                    .retry_if(
                        || service.ingest(&item.topic_arn, &item.body),
                        |error: &InboundError| {
                            matches!(
                                error,
                                InboundError::MessageFetch { .. }
                                    | InboundError::Database(_)
                                    | InboundError::Email { .. }
                            )
                        },
                    )
                    .await;
                if let Err(error) = result {
                    error!(topic = %item.topic_arn, %error, "Received message could not be stored");
                    if let Some(queue) = weak.upgrade() {
                        queue.failed.fetch_add(1, Ordering::Relaxed);
                    }
                    service.record_failure(&item.topic_arn, &error).await;
                }
            }
            debug!("Inbound email worker stopped");
        });
        queue
    }

    pub fn submit(&self, item: IngestItem) -> Result<(), QueueRejected> {
        self.sender.try_send(item).map_err(|_| {
            self.rejected.fetch_add(1, Ordering::Relaxed);
            QueueRejected
        })
    }

    /// Notifications refused because the queue was full (SNS retried them).
    pub fn rejected_count(&self) -> u64 {
        self.rejected.load(Ordering::Relaxed)
    }

    /// Notifications that failed after retries.
    pub fn failed_count(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests;
