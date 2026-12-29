// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Taking in a message whose notification never arrived. The recovery sweep
//! (`recovery.rs`) queues it; everything the notification would have said is
//! read from the stored object.

use super::super::recovery::SETTLE_MINUTES;
use super::*;
use sea_orm::sea_query::SimpleExpr;

impl IngestService {
    /// Process one queued message and delete it from the queue once it is
    /// taken in. One that is gone was finished by an earlier pass.
    pub async fn process_missed(&self, missed_id: i64) -> Result<(), InboundError> {
        let Some(missed) = email_inbound_missed::Entity::find_by_id(missed_id)
            .one(self.db.as_ref())
            .await?
        else {
            return Ok(());
        };
        if missed.failures >= MAX_RECEIPT_ATTEMPTS {
            return Ok(());
        }
        if missed.attempts >= MAX_RECEIPT_PASSES {
            // Given up here and not by the count alone: during the last pass
            // the message may still be taken in.
            let mut given_up = missed.into_active_model();
            given_up.failures = Set(MAX_RECEIPT_ATTEMPTS);
            given_up.last_error = Set(Some(format!(
                "none of {MAX_RECEIPT_PASSES} passes finished: Temps stopped during each of them"
            )));
            given_up.update(self.db.as_ref()).await?;
            return Ok(());
        }
        // Counted as a receipt's passes are (see `process_receipt`).
        let mut started = missed.clone().into_active_model();
        started.attempts = Set(missed.attempts + 1);
        let missed = started.update(self.db.as_ref()).await?;

        // One try a pass: a bucket full of unreadable objects must not hold
        // up the mail that is arriving now.
        match self.ingest_stored(&missed).await {
            Ok(()) => {
                // Gone already, unless there was nothing to take in.
                email_inbound_missed::Entity::delete_by_id(missed_id)
                    .exec(self.db.as_ref())
                    .await?;
                Ok(())
            }
            Err(error) => {
                let failures = failures_after(missed.failures, &error);
                let mut failed = missed.into_active_model();
                failed.failures = Set(failures);
                failed.last_error = Set(Some(error.to_string()));
                if let Err(db_error) = failed.update(self.db.as_ref()).await {
                    error!(missed_id, %db_error, "Could not record a recovery failure");
                }
                Err(error)
            }
        }
    }

    async fn ingest_stored(
        &self,
        missed: &email_inbound_missed::Model,
    ) -> Result<(), InboundError> {
        // Its notification may have come while it was queued, or a pass was
        // cut short after storing it. It may have been deleted since, too.
        let handled = email_inbound_handled::Entity::find_by_id((
            missed.inbound_domain_id,
            missed.ses_message_id.clone(),
        ))
        .one(self.db.as_ref())
        .await?;
        if handled.is_some() {
            return Ok(());
        }
        let domain = email_inbound_domains::Entity::find_by_id(missed.inbound_domain_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(InboundError::DomainNotFound {
                id: missed.inbound_domain_id,
            })?;
        let (Some(bucket), Some(topic_arn)) = (domain.bucket.clone(), domain.topic_arn.clone())
        else {
            return Err(InboundError::Precondition {
                domain: domain.domain,
                reason: "it has no bucket or topic; run setup again".to_string(),
            });
        };
        let key = &missed.s3_key;
        let provider =
            crate::services::load_provider(&self.provider_service, domain.provider_id).await?;
        let aws = self.aws.for_provider(&provider, &domain.region).await?;
        let raw = match aws.get_object(&bucket, key, MAX_MESSAGE_BYTES).await {
            Ok(raw) => raw,
            Err(error) if error.is_missing_object() => {
                // It expired, or its notification came after all and nobody
                // keeps the mail.
                debug!(
                    inbound_domain_id = domain.id,
                    key, "Stored message is gone; nothing to take in"
                );
                return Ok(());
            }
            Err(error) => {
                return Err(InboundError::MessageFetch {
                    bucket,
                    key: key.clone(),
                    reason: error.to_string(),
                })
            }
        };
        let mail = stored::received_mail(
            &raw,
            &StoredObject {
                ses_message_id: &missed.ses_message_id,
                topic_arn: &topic_arn,
                bucket: &bucket,
                key,
                stored_at: missed.stored_at,
            },
        )?;
        // Routing compares this with when an address was created, by this
        // host's clock, which may be behind S3's. An address made for another
        // project just after the mail came must not look older than it, so
        // one from within the largest difference AWS accepts does not count.
        let accepted_at = missed.stored_at - chrono::Duration::minutes(SETTLE_MINUTES);
        self.ingest_mail(&topic_arn, mail, Some(accepted_at), Some(raw))
            .await?;
        Ok(())
    }

    /// Up to `limit` queued messages that are not in flight and have attempts
    /// left, oldest first. Also deletes those that ran out of attempts long
    /// ago.
    pub async fn unfinished_missed(&self, limit: u64) -> Result<Vec<i64>, InboundError> {
        let now = chrono::Utc::now();
        email_inbound_missed::Entity::delete_many()
            .filter(given_up())
            .filter(
                email_inbound_missed::Column::UpdatedAt
                    .lt(now - chrono::Duration::days(DEAD_RECEIPT_DAYS)),
            )
            .exec(self.db.as_ref())
            .await?;
        Ok(email_inbound_missed::Entity::find()
            .select_only()
            .column(email_inbound_missed::Column::Id)
            .filter(given_up().not())
            .filter(
                email_inbound_missed::Column::UpdatedAt
                    .lt(now - chrono::Duration::seconds(STALE_AFTER_SECS)),
            )
            .order_by_asc(email_inbound_missed::Column::Id)
            .limit(limit)
            .into_tuple::<i64>()
            .all(self.db.as_ref())
            .await?)
    }
}

/// Queued messages that ran out of attempts.
pub(in crate::services) fn given_up() -> SimpleExpr {
    email_inbound_missed::Column::Failures.gte(MAX_RECEIPT_ATTEMPTS)
}
