// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Turning an SES receipt notification into stored mail.
//!
//! The public webhook verifies the SNS signature, stores the notification as
//! a receipt row ([`IngestQueue::accept`]) and only then answers 200: a
//! restart never loses mail SNS considers delivered. One worker reads each
//! message from S3, parses it, stores one row per recipient address with
//! its `email.received` event in the webhook outbox (one transaction, so a
//! restart cannot keep the mail and lose the event) and deletes the
//! receipt. A receipt that is
//! not finished (the process stopped, the hand-off was full, processing
//! failed) is picked up again by a sweep, until [`MAX_RECEIPT_ATTEMPTS`]
//! passes ended with an error. A pass cut short by a restart is not one of
//! them; [`MAX_RECEIPT_PASSES`] still bounds a receipt that never finishes.
//!
//! Every write is idempotent on (SES message ID, recipient), and each
//! recipient keeps the outcome it got first (stored or unrouted), so a
//! redelivery never stores, re-routes or announces a message twice.
//!
//! A message whose notification never came goes through the same worker: the
//! recovery sweep (`recovery.rs`) queues it, and `missed.rs` reads from the
//! stored object what the notification would have said.
//!
//! Load: received mail is control-plane volume. The hand-off holds at most
//! [`QUEUE_CAPACITY`] receipt IDs; the worker holds one message (at most
//! 40 MB, SES' own limit) at a time; the sweep reads at most
//! [`SWEEP_BATCH`] receipts and as many missed messages a minute.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, Condition, ConnectionTrait, DatabaseBackend,
    DatabaseConnection, DatabaseTransaction, EntityTrait, IntoActiveModel, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, Statement, TransactionTrait, TryInsertResult,
};
use temps_core::{EmailReceivedAttachment, EmailReceivedJob, Job, JobQueue};
use temps_email::ProviderService;
use temps_entities::{
    email_inbound_addresses, email_inbound_attachments, email_inbound_domains,
    email_inbound_handled, email_inbound_messages, email_inbound_missed, email_inbound_probes,
    email_inbound_receipts, email_inbound_unrouted, webhook_outbox,
};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::recovery::SETTLE_MINUTES;
use super::{AwsFactory, PROBE_PREFIX};
use crate::error::InboundError;
use crate::mime::{self, ParsedEmail, MAX_MESSAGE_BYTES};
use crate::notification::{parse_notification, ParsedNotification, ReceivedMail};
use crate::stored::{self, StoredObject};

mod missed;
pub(super) use missed::given_up;

/// Receipt IDs waiting for the worker. A full hand-off drops the ID, not
/// the receipt: the sweep picks it up.
pub const QUEUE_CAPACITY: usize = 128;
/// Failed passes before a receipt is left for diagnosis instead of retried.
pub const MAX_RECEIPT_ATTEMPTS: i32 = 5;
/// Passes started before a receipt is given up on even though none of them
/// recorded a failure: one that takes the process down every time.
pub const MAX_RECEIPT_PASSES: i32 = 2 * MAX_RECEIPT_ATTEMPTS;
/// Receipts the sweep hands to the worker per pass.
pub const SWEEP_BATCH: u64 = 50;
/// How often unfinished receipts are looked for.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// A receipt untouched this long is not in flight and is picked up again.
const STALE_AFTER_SECS: i64 = 120;
/// Receipts that ran out of attempts are kept this long, then deleted.
pub(super) const DEAD_RECEIPT_DAYS: i64 = 7;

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

/// Recipients of a recovered message for whom it is not known whose address
/// it was. They get nothing and leave no trace of an outcome, so a
/// notification that still comes decides about them.
struct SetAside {
    recipients: Vec<String>,
    reason: InboundError,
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
        self.ingest_accepted(envelope_topic, body, None).await
    }

    /// [`Self::ingest`] for a notification Temps accepted at `accepted_at`.
    /// Only addresses that existed by then receive it: when processing is
    /// delayed (S3 unavailable, a restart), an address removed and created
    /// again in the meantime, possibly for another project, is not who the
    /// mail was sent to, so its recipient is logged as unrouted instead.
    /// Both times come from this host's clock, so no skew allowance is needed.
    ///
    /// The notification itself may be late too (SNS retries for about an
    /// hour), so an address created clearly after SES received the mail does
    /// not get it either. That time is from another clock, hence the
    /// allowance of [`SETTLE_MINUTES`].
    async fn ingest_accepted(
        &self,
        envelope_topic: &str,
        body: &str,
        accepted_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<IngestOutcome, InboundError> {
        let mail = match parse_notification(body)? {
            ParsedNotification::Ignored { reason } => {
                debug!(topic = envelope_topic, %reason, "Ignoring SES notification");
                return Ok(IngestOutcome::Ignored { reason });
            }
            ParsedNotification::Mail(mail) => *mail,
        };
        self.ingest_mail(envelope_topic, mail, accepted_at, None)
            .await
    }

    /// `stored` is the raw message when it was read already, because no
    /// notification announced it.
    async fn ingest_mail(
        &self,
        envelope_topic: &str,
        mail: ReceivedMail,
        accepted_at: Option<chrono::DateTime<chrono::Utc>>,
        stored: Option<Bytes>,
    ) -> Result<IngestOutcome, InboundError> {
        let recovered = stored.is_some();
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

        // A redelivered receipt keeps each recipient's first outcome: an
        // address registered (or removed) since then must not move mail
        // that was already logged as unrouted (or stored) elsewhere.
        let earlier_stored: HashSet<String> = email_inbound_messages::Entity::find()
            .select_only()
            .column(email_inbound_messages::Column::Recipient)
            .filter(email_inbound_messages::Column::SesMessageId.eq(mail.ses_message_id.clone()))
            .into_tuple::<String>()
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .collect();
        let earlier_unrouted: HashSet<String> = email_inbound_unrouted::Entity::find()
            .select_only()
            .column(email_inbound_unrouted::Column::Recipient)
            .filter(email_inbound_unrouted::Column::SesMessageId.eq(mail.ses_message_id.clone()))
            .into_tuple::<String>()
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .collect();

        // Stored and deleted since: this is the only trace of it.
        let earlier_handled: HashSet<String> =
            email_inbound_handled::Entity::find_by_id((domain.id, mail.ses_message_id.clone()))
                .one(self.db.as_ref())
                .await?
                .and_then(|handled| serde_json::from_value(handled.recipients).ok())
                .unwrap_or_default();

        let mut routed = Vec::new();
        let mut unrouted = Vec::new();
        let mut set_aside: Option<SetAside> = None;
        let mut probes = 0;
        let mut already_stored = 0;
        let mut already_unrouted = 0;
        for (recipient, base, tag) in parsed_recipients {
            if let Some(nonce) = base.strip_prefix(PROBE_PREFIX) {
                if let Ok(id) = Uuid::parse_str(nonce) {
                    probes += self.mark_probe_received(domain.id, id).await?;
                    continue;
                }
            }
            if earlier_stored.contains(&recipient) {
                already_stored += 1;
                continue;
            }
            if earlier_unrouted.contains(&recipient) {
                already_unrouted += 1;
                continue;
            }
            if earlier_handled.contains(&recipient) {
                already_stored += 1;
                continue;
            }
            let allowance = chrono::Duration::minutes(SETTLE_MINUTES);
            let existed_on_arrival = |address: &email_inbound_addresses::Model| {
                accepted_at.is_none_or(|accepted| address.created_at <= accepted)
                    && address.created_at <= mail.received_at + allowance
            };
            // A recovered message has S3's arrival time and an address this
            // host's creation time. Between clocks AWS still accepts, neither
            // order is certain, and the address may have been another
            // project's. The other recipients still get the message.
            if let (true, Some(arrived), Some(address)) =
                (recovered, accepted_at, addresses.get(&base))
            {
                let apart = (address.created_at - arrived).abs();
                if apart < allowance {
                    set_aside
                        .get_or_insert_with(|| SetAside {
                            recipients: Vec::new(),
                            reason: InboundError::AddressTooNew {
                                bucket: mail.bucket.clone(),
                                key: mail.key.clone(),
                                address_id: address.id,
                                minutes: SETTLE_MINUTES,
                            },
                        })
                        .recipients
                        .push(recipient);
                    continue;
                }
            }
            match addresses.get(&base).filter(|a| existed_on_arrival(a)) {
                Some(address) => routed.push(Routed {
                    recipient,
                    plus_tag: tag,
                    address: address.clone(),
                }),
                None => unrouted.push(recipient),
            }
        }

        // Nobody has an outcome yet, so the domain did not receive this mail.
        let settled = routed.len() + unrouted.len() + already_stored + already_unrouted + probes;
        let set_aside = match set_aside {
            Some(SetAside { reason, .. }) if settled == 0 => return Err(reason),
            set_aside => set_aside,
        };

        let unrouted_count = self.log_unrouted(&domain, &mail, &unrouted).await?;

        let (stored, duplicates) = if routed.is_empty() {
            // Nobody keeps this mail: discard the body (decision: unrouted
            // mail is logged, not kept), unless a stored message still
            // reads it (a redelivery after its address was removed).
            // Best-effort; the bucket's expiration rule removes it otherwise,
            // and always for a recovered message: its notification may still
            // come and name a recipient the stored header left out.
            if !recovered && !self.object_referenced(&mail).await? {
                self.delete_object(&domain, &mail).await;
            }
            let txn = self.db.begin().await?;
            finish(&txn, domain.id, &mail, recovered, set_aside.as_ref()).await?;
            txn.commit().await?;
            (0, already_stored)
        } else {
            let (stored, duplicates) = self
                .store(&domain, &mail, routed, stored, set_aside.as_ref())
                .await?;
            (stored, duplicates + already_stored)
        };

        info!(
            inbound_domain_id = domain.id,
            ses_message_id = %mail.ses_message_id,
            stored,
            duplicates,
            unrouted = unrouted_count,
            probes,
            recovered,
            "Received email processed"
        );
        if let Some(SetAside { reason, .. }) = set_aside {
            return Err(reason);
        }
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

    /// Whether a stored message reads `mail`'s raw object (its body and
    /// attachments are downloaded from it).
    async fn object_referenced(&self, mail: &ReceivedMail) -> Result<bool, InboundError> {
        Ok(email_inbound_messages::Entity::find()
            .filter(email_inbound_messages::Column::S3Bucket.eq(mail.bucket.clone()))
            .filter(email_inbound_messages::Column::S3Key.eq(mail.key.clone()))
            .count(self.db.as_ref())
            .await?
            > 0)
    }

    async fn delete_object(&self, domain: &email_inbound_domains::Model, mail: &ReceivedMail) {
        let provider = match self.provider_service.get(domain.provider_id).await {
            Ok(provider) => provider,
            Err(error) => {
                warn!(inbound_domain_id = domain.id, %error, "Cannot load provider to discard unrouted mail");
                return;
            }
        };
        match self.aws.for_provider(&provider, &domain.region).await {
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
        stored: Option<Bytes>,
        set_aside: Option<&SetAside>,
    ) -> Result<(usize, usize), InboundError> {
        let recovered = stored.is_some();
        let raw = match stored {
            Some(raw) => raw,
            None => {
                let provider =
                    crate::services::load_provider(&self.provider_service, domain.provider_id)
                        .await?;
                let aws = self.aws.for_provider(&provider, &domain.region).await?;
                aws.get_object(&mail.bucket, &mail.key, MAX_MESSAGE_BYTES)
                    .await
                    .map_err(|e| InboundError::MessageFetch {
                        bucket: mail.bucket.clone(),
                        key: mail.key.clone(),
                        reason: e.to_string(),
                    })?
            }
        };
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
                let job = EmailReceivedJob {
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
                };
                // The event is stored with the message, so a restart
                // between the two cannot lose it; the webhook outbox
                // delivers it to each subscribed webhook.
                webhook_outbox::ActiveModel {
                    event_id: Set(Uuid::new_v4().to_string()),
                    event_type: Set(EMAIL_RECEIVED.to_string()),
                    project_id: Set(target.address.project_id),
                    payload: Set(serde_json::to_value(&job).map_err(|e| {
                        InboundError::EventEncoding {
                            message_id: id,
                            reason: e.to_string(),
                        }
                    })?),
                    ..Default::default()
                }
                .insert(&txn)
                .await?;
                jobs.push(job);
            }
        }
        // With the message, so a restart or an error can neither store it
        // uncounted nor bring it back after it was deleted.
        finish(&txn, domain.id, mail, recovered, set_aside).await?;
        if recovered && inserted_count > 0 {
            super::recovery::count_recovered(&txn, domain.id).await?;
        }
        txn.commit().await?;

        for job in jobs {
            let message_id = job.message_id.clone();
            if let Err(error) = self.jobs.send(Job::EmailReceived(Box::new(job))).await {
                // Only a wake-up: the outbox's own poll still sends it.
                warn!(%message_id, %error, "Could not wake the webhook outbox for email.received");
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

    /// Store a verified SNS notification as a receipt. A redelivery of the
    /// same SNS message is stored once. Returns the receipt's ID, or `None`
    /// when it was already stored and is still pending.
    pub async fn accept(
        &self,
        topic_arn: &str,
        sns_message_id: &str,
        body: &str,
    ) -> Result<Option<i64>, InboundError> {
        // Stamped here, not left to the column default: `Entity::insert`
        // skips `before_save`, and routing compares `created_at` with
        // addresses' `created_at`, which this host's clock sets. The database
        // clock may differ from it.
        let now = chrono::Utc::now();
        let inserted =
            email_inbound_receipts::Entity::insert(email_inbound_receipts::ActiveModel {
                topic_arn: Set(topic_arn.to_string()),
                sns_message_id: Set(sns_message_id.to_string()),
                body: Set(body.to_string()),
                attempts: Set(0),
                failures: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            })
            .on_conflict(
                OnConflict::column(email_inbound_receipts::Column::SnsMessageId)
                    .do_nothing()
                    .to_owned(),
            )
            .do_nothing()
            .exec(self.db.as_ref())
            .await?;
        Ok(match inserted {
            TryInsertResult::Inserted(result) => Some(result.last_insert_id),
            _ => None,
        })
    }

    /// Process one stored receipt and delete it once the mail is stored. A
    /// receipt that is gone was finished by an earlier pass.
    pub async fn process_receipt(&self, receipt_id: i64) -> Result<(), InboundError> {
        let Some(receipt) = email_inbound_receipts::Entity::find_by_id(receipt_id)
            .one(self.db.as_ref())
            .await?
        else {
            return Ok(());
        };
        if receipt.failures >= MAX_RECEIPT_ATTEMPTS || receipt.attempts >= MAX_RECEIPT_PASSES {
            return Ok(());
        }
        // Count the pass as started (and touch `updated_at`, so the sweep
        // leaves it alone while it runs). Only a pass that ends with an
        // error counts against the retry limit: one cut short by a restart
        // is picked up again.
        let mut active = receipt.clone().into_active_model();
        active.attempts = Set(receipt.attempts + 1);
        active.update(self.db.as_ref()).await?;

        let retry = temps_core::retry::RetryConfig::new(3)
            .with_base_delay(Duration::from_secs(2))
            .with_max_delay(Duration::from_secs(20));
        let result = retry
            .retry_if(
                || {
                    self.ingest_accepted(
                        &receipt.topic_arn,
                        &receipt.body,
                        Some(receipt.created_at),
                    )
                },
                is_transient,
            )
            .await;
        match result {
            Ok(_) => {
                email_inbound_receipts::Entity::delete_by_id(receipt_id)
                    .exec(self.db.as_ref())
                    .await?;
                Ok(())
            }
            Err(error) => {
                let failures = failures_after(receipt.failures, &error);
                let mut active = receipt.clone().into_active_model();
                active.attempts = Set(receipt.attempts + 1);
                active.failures = Set(failures);
                active.last_error = Set(Some(error.to_string()));
                if let Err(db_error) = active.update(self.db.as_ref()).await {
                    error!(receipt_id, %db_error, "Could not record a receipt failure");
                }
                if failures >= MAX_RECEIPT_ATTEMPTS {
                    error!(
                        receipt_id,
                        failures,
                        %error,
                        "Received message could not be stored; giving up on this receipt"
                    );
                }
                Err(error)
            }
        }
    }

    /// Receipts that are not in flight and have attempts left, oldest
    /// first. Also deletes receipts that ran out of attempts long ago.
    pub async fn unfinished_receipts(&self) -> Result<Vec<i64>, InboundError> {
        let now = chrono::Utc::now();
        email_inbound_receipts::Entity::delete_many()
            .filter(
                Condition::any()
                    .add(email_inbound_receipts::Column::Failures.gte(MAX_RECEIPT_ATTEMPTS))
                    .add(email_inbound_receipts::Column::Attempts.gte(MAX_RECEIPT_PASSES)),
            )
            .filter(
                email_inbound_receipts::Column::UpdatedAt
                    .lt(now - chrono::Duration::days(DEAD_RECEIPT_DAYS)),
            )
            .exec(self.db.as_ref())
            .await?;
        Ok(email_inbound_receipts::Entity::find()
            .select_only()
            .column(email_inbound_receipts::Column::Id)
            .filter(email_inbound_receipts::Column::Failures.lt(MAX_RECEIPT_ATTEMPTS))
            .filter(email_inbound_receipts::Column::Attempts.lt(MAX_RECEIPT_PASSES))
            .filter(
                email_inbound_receipts::Column::UpdatedAt
                    .lt(now - chrono::Duration::seconds(STALE_AFTER_SECS)),
            )
            .order_by_asc(email_inbound_receipts::Column::Id)
            .limit(SWEEP_BATCH)
            .into_tuple::<i64>()
            .all(self.db.as_ref())
            .await?)
    }
}

/// Record that Temps finished with `mail`, in the transaction that stores it:
///
/// - Who it was handled for. Deleting the message later leaves its object in
///   the bucket, and neither the recovery sweep nor a late notification may
///   bring it back.
/// - If the sweep queued it, that is done too, or given up for the recipients
///   that were set aside, so the health check counts it.
/// - The domain receives. A recovered message arrived long before now.
async fn finish(
    txn: &DatabaseTransaction,
    domain_id: i32,
    mail: &ReceivedMail,
    recovered: bool,
    set_aside: Option<&SetAside>,
) -> Result<(), InboundError> {
    let recipients: Vec<&String> = mail
        .recipients
        .iter()
        .filter(|r| set_aside.is_none_or(|aside| !aside.recipients.contains(r)))
        .collect();
    txn.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO email_inbound_handled AS h \
             (inbound_domain_id, ses_message_id, arrived_at, recipients) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (inbound_domain_id, ses_message_id) DO UPDATE \
             SET recipients = h.recipients || excluded.recipients \
             WHERE NOT h.recipients @> excluded.recipients",
        [
            domain_id.into(),
            mail.ses_message_id.clone().into(),
            mail.received_at.into(),
            serde_json::json!(recipients).into(),
        ],
    ))
    .await?;
    let now = chrono::Utc::now();
    let queued = email_inbound_missed::Column::InboundDomainId
        .eq(domain_id)
        .and(email_inbound_missed::Column::SesMessageId.eq(mail.ses_message_id.clone()));
    if let Some(SetAside { reason, .. }) = set_aside {
        email_inbound_missed::Entity::update_many()
            .col_expr(
                email_inbound_missed::Column::Failures,
                Expr::value(MAX_RECEIPT_ATTEMPTS),
            )
            .col_expr(
                email_inbound_missed::Column::LastError,
                Expr::value(reason.to_string()),
            )
            .col_expr(email_inbound_missed::Column::UpdatedAt, Expr::value(now))
            .filter(queued)
            .exec(txn)
            .await?;
    } else {
        email_inbound_missed::Entity::delete_many()
            .filter(queued)
            .exec(txn)
            .await?;
    }
    let received_at = if recovered { mail.received_at } else { now };
    email_inbound_domains::Entity::update_many()
        .col_expr(
            email_inbound_domains::Column::LastReceivedAt,
            Expr::cust_with_values("GREATEST(last_received_at, $1)", [received_at]),
        )
        .col_expr(email_inbound_domains::Column::UpdatedAt, Expr::value(now))
        .filter(email_inbound_domains::Column::Id.eq(domain_id))
        .exec(txn)
        .await?;
    Ok(())
}

/// Failed passes after one more ended with `error`. What cannot be processed
/// now and never will be (malformed, for an unknown topic) is not retried.
fn failures_after(failures: i32, error: &InboundError) -> i32 {
    if is_transient(error) {
        failures + 1
    } else {
        MAX_RECEIPT_ATTEMPTS
    }
}

/// Failures a later attempt can fix: S3, the database or the provider.
fn is_transient(error: &InboundError) -> bool {
    matches!(
        error,
        InboundError::MessageFetch { .. } | InboundError::Database(_) | InboundError::Email { .. }
    )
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

/// Wire name of the event the webhook outbox delivers for stored mail.
const EMAIL_RECEIVED: &str = "email.received";

/// What the worker does next, by the ID of its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Work {
    Receipt(i64),
    /// A message without a notification.
    Missed(i64),
}

/// Mail that is arriving goes ahead of everything the recovery sweep found,
/// so a bucket that answers slowly delays a new message by one read at most.
/// `None` when the queue was dropped.
async fn next_work(
    receipts: &mut mpsc::Receiver<i64>,
    missed: &mut mpsc::Receiver<i64>,
) -> Option<Work> {
    tokio::select! {
        biased;
        id = receipts.recv() => id.map(Work::Receipt),
        id = missed.recv() => id.map(Work::Missed),
    }
}

/// Hand-off from the webhook to the single ingest worker. The receipt is
/// durable before it gets here; the channel only carries its ID.
pub struct IngestQueue {
    service: Arc<IngestService>,
    sender: mpsc::Sender<i64>,
    missed: mpsc::Sender<i64>,
    deferred: AtomicU64,
    failed: AtomicU64,
}

impl IngestQueue {
    /// Start the worker and the sweep. Dropping every `Arc<IngestQueue>`
    /// closes the channel and ends both.
    pub fn start(service: Arc<IngestService>) -> Arc<Self> {
        let (sender, mut receipts) = mpsc::channel::<i64>(QUEUE_CAPACITY);
        let (missed, mut missed_receiver) = mpsc::channel::<i64>(SWEEP_BATCH as usize);
        let queue = Arc::new(Self {
            service: service.clone(),
            sender,
            missed,
            deferred: AtomicU64::new(0),
            failed: AtomicU64::new(0),
        });
        let weak = Arc::downgrade(&queue);
        tokio::spawn(async move {
            while let Some(work) = next_work(&mut receipts, &mut missed_receiver).await {
                let receipt_id = match work {
                    Work::Receipt(id) => id,
                    Work::Missed(missed_id) => {
                        // Kept on the message's own row; the health check
                        // lists these on their own.
                        match service.process_missed(missed_id).await {
                            Err(error) if error.is_s3_failure() => {
                                warn!(missed_id, %error, "Could not read a stored message");
                            }
                            Err(error) => {
                                error!(missed_id, %error, "Could not take in a stored message");
                            }
                            Ok(()) => {}
                        }
                        continue;
                    }
                };
                if let Err(error) = service.process_receipt(receipt_id).await {
                    error!(receipt_id, %error, "Received message could not be stored");
                    if let Some(queue) = weak.upgrade() {
                        queue.failed.fetch_add(1, Ordering::Relaxed);
                    }
                    if let Ok(Some(receipt)) =
                        email_inbound_receipts::Entity::find_by_id(receipt_id)
                            .one(service.db.as_ref())
                            .await
                    {
                        service.record_failure(&receipt.topic_arn, &error).await;
                    }
                }
            }
            debug!("Inbound email worker stopped");
        });
        let weak = Arc::downgrade(&queue);
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(SWEEP_INTERVAL);
            loop {
                ticks.tick().await;
                let Some(queue) = weak.upgrade() else {
                    break;
                };
                match queue.service.unfinished_receipts().await {
                    Ok(ids) => {
                        for id in ids {
                            if queue.sender.try_send(id).is_err() {
                                break;
                            }
                        }
                    }
                    Err(error) => warn!(%error, "Could not look for unfinished email receipts"),
                }
                // Only once the worker took the last batch, so none of it is
                // queued twice.
                if queue.missed.capacity() < queue.missed.max_capacity() {
                    continue;
                }
                match queue.service.unfinished_missed(SWEEP_BATCH).await {
                    Ok(ids) => {
                        for id in ids {
                            if queue.missed.try_send(id).is_err() {
                                break;
                            }
                        }
                    }
                    Err(error) => error!(%error, "Could not look for missed messages to take in"),
                }
            }
            debug!("Inbound email sweep stopped");
        });
        queue
    }

    /// Store a verified notification, then hand it to the worker. `Ok`
    /// means the receipt is durable (answer 200); a full hand-off only
    /// defers it to the sweep. `Err` means it could not be stored (answer
    /// 503 so SNS retries).
    pub async fn accept(
        &self,
        topic_arn: &str,
        sns_message_id: &str,
        body: &str,
    ) -> Result<(), InboundError> {
        let Some(receipt_id) = self.service.accept(topic_arn, sns_message_id, body).await? else {
            return Ok(());
        };
        if self.sender.try_send(receipt_id).is_err() {
            self.deferred.fetch_add(1, Ordering::Relaxed);
            debug!(
                receipt_id,
                "Ingest hand-off full; the sweep picks the receipt up"
            );
        }
        Ok(())
    }

    /// Receipts the hand-off could not take at once (the sweep took them).
    pub fn deferred_count(&self) -> u64 {
        self.deferred.load(Ordering::Relaxed)
    }

    /// Processing passes that failed after retries.
    pub fn failed_count(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
pub(super) mod tests;
