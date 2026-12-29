// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Round-trip test: send a probe from the provider to a throwaway address on
//! the receiving domain and report when (or where) it arrives.
//!
//! Runs only when someone clicks it. The probe address is never stored as
//! mail, logged as unrouted or announced; ingest only stamps the probe row.
//! It works in the SES sandbox, because the recipient domain is verified.

use std::sync::Arc;

use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, DatabaseConnection, EntityTrait, IntoActiveModel,
};
use temps_email::providers::SendEmailRequest;
use temps_email::ProviderService;
use temps_entities::{email_inbound_domains, email_inbound_probes};
use tracing::warn;
use uuid::Uuid;

use super::{is_active, AwsFactory, OBJECT_PREFIX, PROBE_PREFIX};
use crate::error::InboundError;

/// How long to wait for the probe before reporting where it stopped.
pub const PROBE_TIMEOUT_SECS: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeState {
    /// SES accepted the probe; waiting for it to come back.
    Waiting,
    Received,
    /// SES refused to send it.
    Failed,
    /// Sent, but not back within [`PROBE_TIMEOUT_SECS`].
    TimedOut,
}

#[derive(Debug, Clone)]
pub struct ProbeStatus {
    pub id: Uuid,
    pub inbound_domain_id: i32,
    pub recipient: String,
    pub state: ProbeState,
    pub sent_at: Option<temps_core::DBDateTime>,
    pub received_at: Option<temps_core::DBDateTime>,
    pub latency_ms: Option<i64>,
    /// What happened, and for a failure where it stopped and what to check.
    pub detail: String,
}

pub struct ProbeService {
    db: Arc<DatabaseConnection>,
    provider_service: Arc<ProviderService>,
    aws: Arc<dyn AwsFactory>,
}

impl ProbeService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        provider_service: Arc<ProviderService>,
        aws: Arc<dyn AwsFactory>,
    ) -> Self {
        Self {
            db,
            provider_service,
            aws,
        }
    }

    async fn domain(&self, id: i32) -> Result<email_inbound_domains::Model, InboundError> {
        email_inbound_domains::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?
            .ok_or(InboundError::DomainNotFound { id })
    }

    /// Send a probe and return its initial status.
    pub async fn start(&self, inbound_domain_id: i32) -> Result<ProbeStatus, InboundError> {
        let domain = self.domain(inbound_domain_id).await?;
        if !is_active(&domain) {
            return Err(InboundError::Precondition {
                domain: domain.domain.clone(),
                reason: format!(
                    "receiving is not set up yet (status: {}); finish setup before testing it",
                    domain.status
                ),
            });
        }
        let provider =
            crate::services::load_provider(&self.provider_service, domain.provider_id).await?;
        let id = Uuid::new_v4();
        let recipient = format!("{PROBE_PREFIX}{}@{}", id.simple(), domain.domain);
        let row = email_inbound_probes::ActiveModel {
            id: Set(id),
            inbound_domain_id: Set(domain.id),
            recipient: Set(recipient.clone()),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await?;

        let send = async {
            let instance = self
                .provider_service
                .create_provider_instance(&provider)
                .await?;
            instance
                .send(&SendEmailRequest {
                    from: format!("temps-roundtrip@{}", domain.domain),
                    from_name: Some("Temps round-trip test".to_string()),
                    to: vec![recipient.clone()],
                    cc: None,
                    bcc: None,
                    reply_to: None,
                    subject: format!("Temps round-trip test {}", id.simple()),
                    html: None,
                    text: Some(
                        "This message tests that mail sent to this domain reaches Temps. \
                         It is not stored."
                            .to_string(),
                    ),
                    headers: None,
                    in_reply_to: None,
                    references: None,
                    attachments: Vec::new(),
                })
                .await
        }
        .await;

        let mut active = row.into_active_model();
        match send {
            Ok(response) => {
                active.sent_at = Set(Some(chrono::Utc::now()));
                active.provider_message_id = Set(Some(response.message_id));
            }
            Err(error) => {
                warn!(inbound_domain_id, %error, "Round-trip probe could not be sent");
                active.error = Set(Some(format!(
                    "SES did not accept the probe from temps-roundtrip@{}: {error}",
                    domain.domain
                )));
            }
        }
        let row = active.update(self.db.as_ref()).await?;
        self.status_of(row, &domain).await
    }

    pub async fn status(
        &self,
        inbound_domain_id: i32,
        id: Uuid,
    ) -> Result<ProbeStatus, InboundError> {
        let row = email_inbound_probes::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?
            .filter(|p| p.inbound_domain_id == inbound_domain_id)
            .ok_or(InboundError::ProbeNotFound { id })?;
        let domain = self.domain(inbound_domain_id).await?;
        self.status_of(row, &domain).await
    }

    async fn status_of(
        &self,
        row: email_inbound_probes::Model,
        domain: &email_inbound_domains::Model,
    ) -> Result<ProbeStatus, InboundError> {
        let now = chrono::Utc::now();
        let (state, detail) = match (&row.error, row.sent_at, row.received_at) {
            (Some(error), _, _) => (ProbeState::Failed, error.clone()),
            (None, Some(sent), Some(received)) => (
                ProbeState::Received,
                format!(
                    "Works: the probe reached Temps {:.1} s after SES accepted it",
                    (received - sent).num_milliseconds() as f64 / 1000.0
                ),
            ),
            (None, Some(sent), None) if (now - sent).num_seconds() >= PROBE_TIMEOUT_SECS => {
                (ProbeState::TimedOut, self.diagnose(domain, sent).await)
            }
            (None, _, _) => (
                ProbeState::Waiting,
                "SES accepted the probe; waiting for it to arrive".to_string(),
            ),
        };
        Ok(ProbeStatus {
            id: row.id,
            inbound_domain_id: row.inbound_domain_id,
            recipient: row.recipient,
            state,
            sent_at: row.sent_at,
            received_at: row.received_at,
            latency_ms: match (row.sent_at, row.received_at) {
                (Some(s), Some(r)) => Some((r - s).num_milliseconds()),
                _ => None,
            },
            detail,
        })
    }

    /// Where a probe that never came back stopped.
    async fn diagnose(
        &self,
        domain: &email_inbound_domains::Model,
        sent_at: temps_core::DBDateTime,
    ) -> String {
        let not_notified = format!(
            "SES accepted the probe at {}, but no receipt notification reached Temps within \
             {PROBE_TIMEOUT_SECS} s.",
            sent_at.format("%H:%M:%S UTC")
        );
        let Some(bucket) = domain.bucket.as_deref() else {
            return format!("{not_notified} Setup has not created the bucket yet; run setup again");
        };
        let listed = async {
            let provider = self.provider_service.get(domain.provider_id).await.ok()?;
            let aws = self
                .aws
                .for_provider(&provider, &domain.region)
                .await
                .ok()?;
            aws.list_objects(bucket, OBJECT_PREFIX, 1000).await.ok()
        }
        .await;
        match listed {
            Some(objects)
                if objects.iter().any(|o| {
                    o.last_modified_unix
                        .is_some_and(|t| t >= sent_at.timestamp())
                }) =>
            {
                format!(
                    "{not_notified} A message was stored in s3://{bucket} after the probe was \
                     sent, so SES received it, but the notification did not reach this \
                     instance: check the SNS subscription and that AWS can reach the webhook \
                     (see the checks above)"
                )
            }
            Some(_) => format!(
                "{not_notified} Nothing new was stored in s3://{bucket}, so the mail did not \
                 reach Temps' receipt rule: check the MX record and that the rule is in the \
                 active rule set (see the checks above)"
            ),
            None => format!("{not_notified} See the checks above for the first failing step"),
        }
    }
}
