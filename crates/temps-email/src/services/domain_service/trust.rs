// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who may put a sender domain into use when its provider cannot check who
//! controls it.

use std::collections::HashSet;

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
use temps_core::DBDateTime;
use temps_entities::{email_domains, email_providers};

use super::DomainService;
use crate::errors::EmailError;
use crate::providers::EmailProviderType;

/// On whose authority an email domain is put to use.
///
/// Verifying or importing a sender domain asks only where verification proves
/// nothing (see [`EmailProviderType::verification_proves_domain_control`]):
/// there the domain is taken on trust, and only whoever administers the
/// instance can give it. Routing a receiving domain's mail to a project always
/// asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomainAuthority {
    /// Administers the whole instance.
    InstanceAdmin,
    /// Everyone else, whatever email permissions they hold.
    Member,
}

impl DomainService {
    /// Refuse to take `domain` on trust from anyone but an administrator.
    /// Runs before the provider is contacted and before anything is stored.
    ///
    /// Returns when the domain was confirmed, for `trust_confirmed_at`:
    /// now on a provider that takes it on trust, and `None` where the provider
    /// checks for itself.
    pub(super) fn require_domain_trust(
        provider: &email_providers::Model,
        domain: &str,
        authority: DomainAuthority,
    ) -> Result<Option<DBDateTime>, EmailError> {
        let provider_type = EmailProviderType::from_str(&provider.provider_type)?;
        if provider_type.verification_proves_domain_control() {
            return Ok(None);
        }
        match authority {
            DomainAuthority::InstanceAdmin => Ok(Some(chrono::Utc::now())),
            DomainAuthority::Member => Err(EmailError::DomainTrustNeedsAdministrator {
                domain: domain.to_string(),
                provider_id: provider.id,
                provider_type: provider_type.to_string(),
            }),
        }
    }

    /// Which of `domains` an administrator should look at: they send, their
    /// provider cannot check who controls them, and no administrator has
    /// confirmed them. This only reports; they keep sending.
    ///
    /// Uses the stored status, so pass rows as read from the database. One
    /// query at most, and none when no row can qualify.
    pub async fn needing_review(
        &self,
        domains: &[email_domains::Model],
    ) -> Result<HashSet<i32>, EmailError> {
        let candidates: Vec<&email_domains::Model> = domains
            .iter()
            .filter(|domain| domain.status == "verified" && domain.trust_confirmed_at.is_none())
            .collect();
        if candidates.is_empty() {
            return Ok(HashSet::new());
        }

        let provider_ids: HashSet<i32> =
            candidates.iter().map(|domain| domain.provider_id).collect();
        let unchecked: HashSet<i32> = email_providers::Entity::find()
            .select_only()
            .column(email_providers::Column::Id)
            .column(email_providers::Column::ProviderType)
            .filter(email_providers::Column::Id.is_in(provider_ids))
            .into_tuple::<(i32, String)>()
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .filter(|(_, provider_type)| {
                EmailProviderType::from_str(provider_type)
                    .is_ok_and(|kind| !kind.verification_proves_domain_control())
            })
            .map(|(id, _)| id)
            .collect();

        Ok(candidates
            .into_iter()
            .filter(|domain| unchecked.contains(&domain.provider_id))
            .map(|domain| domain.id)
            .collect())
    }
}
