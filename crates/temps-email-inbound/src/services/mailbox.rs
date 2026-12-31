// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Receiving addresses and the mail stored for them.

use std::sync::Arc;

use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, Condition, DatabaseConnection, DbErr,
    EntityTrait, FromQueryResult, IntoActiveModel, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect, TransactionTrait,
};
use temps_email::{services::DomainAuthority, ProviderService};
use temps_entities::{
    email_domain_projects, email_inbound_addresses, email_inbound_attachments,
    email_inbound_domains, email_inbound_messages, email_inbound_unrouted, projects,
};
use uuid::Uuid;

use super::{AwsFactory, VerdictFilter, PROBE_PREFIX};
use crate::error::InboundError;
use crate::mime::{self, MAX_MESSAGE_BYTES};

/// Clamp `page` (1-based) and `page_size` to the shared list bounds
/// (`temps_core::pagination`), so `(page - 1) * page_size` always fits.
pub fn normalize_pagination(page: Option<u64>, page_size: Option<u64>) -> (u64, u64) {
    (
        temps_core::pagination::clamp_page(page),
        temps_core::pagination::clamp_page_size(page_size),
    )
}

#[derive(Debug, Clone)]
pub struct AddressInput {
    pub inbound_domain_id: i32,
    pub project_id: i32,
    pub local_part: String,
    pub name: Option<String>,
    pub deliver_suspicious: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AddressUpdate {
    pub name: Option<Option<String>>,
    pub deliver_suspicious: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct AddressFilter {
    pub inbound_domain_id: Option<i32>,
    pub project_id: Option<i32>,
    /// Projects the caller may not see (team-based access).
    pub exclude_project_ids: Vec<i32>,
}

#[derive(Debug, Clone, Default)]
pub struct MessageFilter {
    pub project_id: Option<i32>,
    pub inbound_domain_id: Option<i32>,
    pub address_id: Option<i32>,
    /// Case-insensitive substring of the sender address.
    pub from: Option<String>,
    /// Only messages stored after this one, oldest first (a catch-up
    /// cursor). Ingest stores messages one at a time, so a message stored
    /// later never becomes visible with an earlier `created_at`.
    pub after: Option<Uuid>,
    /// Only messages with these SES verdicts.
    pub verdict: Option<VerdictFilter>,
    /// Projects the caller may not see (team-based access).
    pub exclude_project_ids: Vec<i32>,
}

/// A received message without its bodies, for lists.
#[derive(Debug, Clone, FromQueryResult)]
pub struct MessageSummary {
    pub id: Uuid,
    pub inbound_domain_id: i32,
    pub address_id: Option<i32>,
    pub project_id: i32,
    pub recipient: String,
    pub plus_tag: Option<String>,
    pub from_address: String,
    pub from_name: Option<String>,
    pub subject: Option<String>,
    pub size_bytes: i64,
    pub spam_verdict: Option<String>,
    pub virus_verdict: Option<String>,
    pub dmarc_verdict: Option<String>,
    pub spf_verdict: Option<String>,
    pub dkim_verdict: Option<String>,
    pub received_at: temps_core::DBDateTime,
}

#[derive(Debug, Clone)]
pub struct MessageWithAttachments {
    pub message: email_inbound_messages::Model,
    pub attachments: Vec<email_inbound_attachments::Model>,
}

pub struct MailboxService {
    db: Arc<DatabaseConnection>,
    provider_service: Arc<ProviderService>,
    aws: Arc<dyn AwsFactory>,
}

/// Validate and normalise an address' local part.
pub fn normalize_local_part(local_part: &str) -> Result<String, InboundError> {
    let local = local_part.trim().to_ascii_lowercase();
    let invalid = |reason: &str| InboundError::Validation {
        field: "local_part",
        reason: format!("'{local_part}' {reason}"),
    };
    if local.is_empty() || local.len() > 64 {
        return Err(invalid("must be 1-64 characters"));
    }
    if !local
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
    {
        return Err(invalid(
            "may contain only letters, digits, '.', '_' and '-' ('+tag' is added by senders, \
             not configured)",
        ));
    }
    if local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        return Err(invalid("may not start or end with '.' or contain '..'"));
    }
    if local.starts_with(PROBE_PREFIX) {
        return Err(invalid("uses the prefix reserved for round-trip tests"));
    }
    Ok(local)
}

impl MailboxService {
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

    /// Route `local_part` on a receiving domain to a project.
    ///
    /// An instance administrator may use any receiving domain. Anyone else
    /// may use one only for a project linked to its email domain
    /// (`email_domain_projects`): mail to the whole domain belongs to the
    /// instance, and being able to work on a project says nothing about it.
    /// This is the only place addresses are created, and an address never
    /// changes its domain or project afterwards. Addresses that already exist
    /// are not affected by the link.
    pub async fn create_address(
        &self,
        input: AddressInput,
        authority: DomainAuthority,
    ) -> Result<email_inbound_addresses::Model, InboundError> {
        let local_part = normalize_local_part(&input.local_part)?;
        let txn = self.db.begin().await?;
        let domain = email_inbound_domains::Entity::find_by_id(input.inbound_domain_id)
            .one(&txn)
            .await?;
        if authority == DomainAuthority::Member {
            // Locked until the address is stored, so a link being removed at
            // the same time either stops this request or comes after it.
            let linked = match &domain {
                Some(domain) => {
                    email_domain_projects::Entity::find_by_id((domain.domain_id, input.project_id))
                        .lock_shared()
                        .one(&txn)
                        .await?
                        .is_some()
                }
                None => false,
            };
            if !linked {
                return Err(InboundError::DomainNotLinked {
                    inbound_domain_id: input.inbound_domain_id,
                    project_id: input.project_id,
                });
            }
        }
        let domain = domain.ok_or(InboundError::DomainNotFound {
            id: input.inbound_domain_id,
        })?;
        let project_exists = projects::Entity::find_by_id(input.project_id)
            .filter(projects::Column::IsDeleted.eq(false))
            .one(&txn)
            .await?
            .is_some();
        if !project_exists {
            return Err(InboundError::ProjectNotFound {
                project_id: input.project_id,
            });
        }
        let name = input
            .name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty());
        let row = email_inbound_addresses::ActiveModel {
            inbound_domain_id: Set(domain.id),
            project_id: Set(input.project_id),
            local_part: Set(local_part.clone()),
            name: Set(name),
            deliver_suspicious: Set(input.deliver_suspicious),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .map_err(|error| match &error {
            DbErr::Query(_) | DbErr::Exec(_) if is_unique_violation(&error) => {
                InboundError::AddressExists {
                    domain: domain.domain.clone(),
                    local_part: local_part.clone(),
                }
            }
            _ => InboundError::Database(error),
        })?;
        txn.commit().await?;
        Ok(row)
    }

    pub async fn get_address(
        &self,
        id: i32,
    ) -> Result<email_inbound_addresses::Model, InboundError> {
        email_inbound_addresses::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?
            .ok_or(InboundError::AddressNotFound { id })
    }

    /// One page of addresses on a domain and/or of a project, with their
    /// domain, newest first, and the total count.
    pub async fn list_addresses(
        &self,
        filter: AddressFilter,
        page: u64,
        page_size: u64,
    ) -> Result<
        (
            Vec<(
                email_inbound_addresses::Model,
                Option<email_inbound_domains::Model>,
            )>,
            u64,
        ),
        InboundError,
    > {
        use email_inbound_addresses::Column as C;
        let mut condition = Condition::all();
        if let Some(id) = filter.inbound_domain_id {
            condition = condition.add(C::InboundDomainId.eq(id));
        }
        if let Some(id) = filter.project_id {
            condition = condition.add(C::ProjectId.eq(id));
        }
        if !filter.exclude_project_ids.is_empty() {
            condition = condition.add(C::ProjectId.is_not_in(filter.exclude_project_ids));
        }
        let total = email_inbound_addresses::Entity::find()
            .filter(condition.clone())
            .count(self.db.as_ref())
            .await?;
        let rows = email_inbound_addresses::Entity::find()
            .filter(condition)
            .find_also_related(email_inbound_domains::Entity)
            .order_by_desc(C::CreatedAt)
            .order_by_desc(C::Id)
            .offset((page - 1) * page_size)
            .limit(page_size)
            .all(self.db.as_ref())
            .await?;
        Ok((rows, total))
    }

    pub async fn update_address(
        &self,
        id: i32,
        update: AddressUpdate,
    ) -> Result<email_inbound_addresses::Model, InboundError> {
        let row = self.get_address(id).await?;
        let mut active = row.into_active_model();
        if let Some(name) = update.name {
            active.name = Set(name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()));
        }
        if let Some(flag) = update.deliver_suspicious {
            active.deliver_suspicious = Set(flag);
        }
        Ok(active.update(self.db.as_ref()).await?)
    }

    /// Delete an address. Mail already stored for it stays with its project.
    pub async fn delete_address(
        &self,
        id: i32,
    ) -> Result<email_inbound_addresses::Model, InboundError> {
        let row = self.get_address(id).await?;
        email_inbound_addresses::Entity::delete_by_id(id)
            .exec(self.db.as_ref())
            .await?;
        Ok(row)
    }

    /// One page of messages, newest first, and the total count.
    pub async fn list_messages(
        &self,
        filter: MessageFilter,
        page: u64,
        page_size: u64,
    ) -> Result<(Vec<MessageSummary>, u64), InboundError> {
        use email_inbound_messages::Column as C;
        let mut condition = Condition::all();
        if let Some(id) = filter.project_id {
            condition = condition.add(C::ProjectId.eq(id));
        }
        if let Some(id) = filter.inbound_domain_id {
            condition = condition.add(C::InboundDomainId.eq(id));
        }
        if let Some(id) = filter.address_id {
            condition = condition.add(C::AddressId.eq(id));
        }
        if !filter.exclude_project_ids.is_empty() {
            condition = condition.add(C::ProjectId.is_not_in(filter.exclude_project_ids.clone()));
        }
        if let Some(verdict) = filter.verdict {
            condition = condition.add(verdict.condition());
        }
        if let Some(from) = filter
            .from
            .as_deref()
            .map(str::trim)
            .filter(|f| !f.is_empty())
        {
            let pattern = format!(
                "%{}%",
                from.to_ascii_lowercase()
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            );
            condition = condition.add(C::FromAddress.like(pattern));
        }
        let mut base = email_inbound_messages::Entity::find().filter(condition.clone());
        if let Some(after) = filter.after {
            // The cursor must be a message this caller can see.
            let cursor: Option<(chrono::DateTime<chrono::Utc>, Uuid)> =
                email_inbound_messages::Entity::find()
                    .filter(condition)
                    .filter(C::Id.eq(after))
                    .select_only()
                    .columns([C::CreatedAt, C::Id])
                    .into_tuple()
                    .one(self.db.as_ref())
                    .await?;
            let (created_at, id) = cursor.ok_or(InboundError::MessageNotFound { id: after })?;
            base = base.filter(
                Condition::any().add(C::CreatedAt.gt(created_at)).add(
                    Condition::all()
                        .add(C::CreatedAt.eq(created_at))
                        .add(C::Id.gt(id)),
                ),
            );
        }
        let total = base.clone().count(self.db.as_ref()).await?;
        let mut rows = base.select_only().columns([
            C::Id,
            C::InboundDomainId,
            C::AddressId,
            C::ProjectId,
            C::Recipient,
            C::PlusTag,
            C::FromAddress,
            C::FromName,
            C::Subject,
            C::SizeBytes,
            C::SpamVerdict,
            C::VirusVerdict,
            C::DmarcVerdict,
            C::SpfVerdict,
            C::DkimVerdict,
            C::ReceivedAt,
        ]);
        rows = if filter.after.is_some() {
            rows.order_by_asc(C::CreatedAt)
                .order_by_asc(C::Id)
                .limit(page_size)
        } else {
            rows.order_by_desc(C::ReceivedAt)
                .order_by_desc(C::Id)
                .offset((page - 1) * page_size)
                .limit(page_size)
        };
        let rows = rows
            .into_model::<MessageSummary>()
            .all(self.db.as_ref())
            .await?;
        Ok((rows, total))
    }

    /// A message with its attachments. `project_id`, when given, must own it.
    pub async fn get_message(
        &self,
        id: Uuid,
        project_id: Option<i32>,
    ) -> Result<MessageWithAttachments, InboundError> {
        let message = email_inbound_messages::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?
            .filter(|m| project_id.is_none_or(|p| m.project_id == p))
            .ok_or(InboundError::MessageNotFound { id })?;
        let attachments = email_inbound_attachments::Entity::find()
            .filter(email_inbound_attachments::Column::MessageId.eq(id))
            .order_by_asc(email_inbound_attachments::Column::Id)
            .all(self.db.as_ref())
            .await?;
        Ok(MessageWithAttachments {
            message,
            attachments,
        })
    }

    /// The project that owns a message, for authorization.
    pub async fn message_project(&self, id: Uuid) -> Result<i32, InboundError> {
        #[derive(FromQueryResult)]
        struct Owner {
            project_id: i32,
        }
        email_inbound_messages::Entity::find_by_id(id)
            .select_only()
            .column(email_inbound_messages::Column::ProjectId)
            .into_model::<Owner>()
            .one(self.db.as_ref())
            .await?
            .map(|o| o.project_id)
            .ok_or(InboundError::MessageNotFound { id })
    }

    /// Delete a received message. The raw object in S3 expires with the
    /// bucket's rule.
    pub async fn delete_message(&self, id: Uuid) -> Result<(), InboundError> {
        let result = email_inbound_messages::Entity::delete_by_id(id)
            .exec(self.db.as_ref())
            .await?;
        if result.rows_affected == 0 {
            return Err(InboundError::MessageNotFound { id });
        }
        Ok(())
    }

    /// Decoded bytes, content type and file name of one attachment, read from
    /// the raw message in S3.
    pub async fn attachment(
        &self,
        message_id: Uuid,
        attachment_id: i32,
    ) -> Result<(Vec<u8>, String, Option<String>), InboundError> {
        let message = email_inbound_messages::Entity::find_by_id(message_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(InboundError::MessageNotFound { id: message_id })?;
        let attachment = email_inbound_attachments::Entity::find_by_id(attachment_id)
            .filter(email_inbound_attachments::Column::MessageId.eq(message_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(InboundError::AttachmentNotFound {
                message_id,
                attachment_id,
            })?;
        let domain = self.domain(message.inbound_domain_id).await?;
        let provider =
            crate::services::load_provider(&self.provider_service, domain.provider_id).await?;
        let aws = self.aws.for_provider(&provider, &domain.region).await?;
        let raw = aws
            .get_object(&message.s3_bucket, &message.s3_key, MAX_MESSAGE_BYTES)
            .await
            .map_err(|e| InboundError::MessageFetch {
                bucket: message.s3_bucket.clone(),
                key: message.s3_key.clone(),
                reason: e.to_string(),
            })?;
        mime::extract_attachment(&raw, attachment.part_index).ok_or(
            InboundError::AttachmentNotFound {
                message_id,
                attachment_id,
            },
        )
    }

    /// One page of unrouted-mail log entries for a domain, newest first.
    pub async fn list_unrouted(
        &self,
        inbound_domain_id: i32,
        page: u64,
        page_size: u64,
    ) -> Result<(Vec<email_inbound_unrouted::Model>, u64), InboundError> {
        self.domain(inbound_domain_id).await?;
        let base = email_inbound_unrouted::Entity::find()
            .filter(email_inbound_unrouted::Column::InboundDomainId.eq(inbound_domain_id));
        let total = base.clone().count(self.db.as_ref()).await?;
        let rows = base
            .order_by_desc(email_inbound_unrouted::Column::ReceivedAt)
            .order_by_desc(email_inbound_unrouted::Column::Id)
            .offset((page - 1) * page_size)
            .limit(page_size)
            .all(self.db.as_ref())
            .await?;
        Ok((rows, total))
    }
}

fn is_unique_violation(error: &DbErr) -> bool {
    matches!(
        error.sql_err(),
        Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_parts_are_lowercased_and_validated() {
        assert_eq!(normalize_local_part(" Support ").unwrap(), "support");
        assert_eq!(
            normalize_local_part("no-reply.bot_1").unwrap(),
            "no-reply.bot_1"
        );
        for bad in ["", "a+b", "a b", ".a", "a.", "a..b", "temps-probe-x", "ü"] {
            let error = normalize_local_part(bad).unwrap_err();
            assert!(
                matches!(
                    error,
                    InboundError::Validation {
                        field: "local_part",
                        ..
                    }
                ),
                "{bad}: {error}"
            );
        }
        assert!(normalize_local_part(&"a".repeat(65)).is_err());
    }

    #[test]
    fn pagination_defaults_and_clamps() {
        assert_eq!(normalize_pagination(None, None), (1, 20));
        assert_eq!(normalize_pagination(Some(0), Some(0)), (1, 1));
        assert_eq!(normalize_pagination(Some(3), Some(1000)), (3, 100));
        // A huge page is capped, so its offset cannot overflow.
        let (page, size) = normalize_pagination(Some(u64::MAX), Some(100));
        assert_eq!(page, temps_core::config::MAX_PAGE);
        assert!((page - 1)
            .checked_mul(size)
            .is_some_and(|o| i64::try_from(o).is_ok()));
    }
}
