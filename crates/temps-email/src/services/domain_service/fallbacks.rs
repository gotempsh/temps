// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The providers that send a domain's email when its own does not.
//!
//! The domain is registered and verified at each of them on its own: a
//! provider signs (DKIM) with keys of its own, so an email it sends passes
//! only once its records are published.

use sea_orm::{QuerySelect, TransactionTrait};
use temps_entities::{email_domain_fallbacks, email_providers};

use super::*;

/// Fallback providers one domain can have.
pub const MAX_FALLBACK_PROVIDERS: usize = 3;

/// A fallback provider of a domain and the DNS records it asks for.
#[derive(Debug, Clone)]
pub struct FallbackProvider {
    pub fallback: email_domain_fallbacks::Model,
    pub provider: email_providers::Model,
    pub dns_records: Vec<FallbackDnsRecord>,
}

/// A DNS record of a fallback provider, and what to do when another provider
/// of the domain already needs something else at the same name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackDnsRecord {
    pub record: DnsRecord,
    pub note: Option<String>,
    /// What to publish instead of `record.value`.
    pub combined_value: Option<String>,
}

/// Request to add a fallback provider to a domain.
#[derive(Debug, Clone)]
pub struct AddFallbackRequest {
    pub provider_id: i32,
    /// The domain is at the provider already: look it up, do not register it.
    pub existing: bool,
    /// The provider's id of a domain that is there already (Scaleway).
    pub provider_identity_id: Option<String>,
}

impl DomainService {
    /// The fallback providers of a domain, in the order they are tried.
    pub(crate) async fn fallbacks(
        &self,
        domain_id: i32,
    ) -> Result<Vec<(email_domain_fallbacks::Model, email_providers::Model)>, EmailError> {
        let rows = email_domain_fallbacks::Entity::find()
            .filter(email_domain_fallbacks::Column::DomainId.eq(domain_id))
            .order_by_asc(email_domain_fallbacks::Column::Position)
            .order_by_asc(email_domain_fallbacks::Column::CreatedAt)
            .find_also_related(email_providers::Entity)
            .all(self.db.as_ref())
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(fallback, provider)| Some((fallback, provider?)))
            .collect())
    }

    /// The fallback providers of a domain with their DNS records, as last read
    /// from each provider.
    pub async fn list_fallbacks(
        &self,
        domain_id: i32,
    ) -> Result<Vec<FallbackProvider>, EmailError> {
        let domain = self.get(domain_id).await?;
        let mut before = self.build_dns_records(&domain);
        let mut listed = Vec::new();
        for (fallback, provider) in self.fallbacks(domain_id).await? {
            let records: Vec<DnsRecord> = serde_json::from_value(fallback.dns_records.clone())?;
            listed.push(FallbackProvider {
                dns_records: beside(&before, &records),
                fallback,
                provider,
            });
            before.extend(records);
        }
        Ok(listed)
    }

    /// Register the domain at another provider, tried after the ones it has.
    ///
    /// It sends nothing until [`Self::verify_fallback`] finds the domain
    /// verified there. Taking over a domain the provider cannot check (SMTP)
    /// needs an administrator, as for the domain's own provider.
    pub async fn add_fallback(
        &self,
        domain_id: i32,
        request: AddFallbackRequest,
        authority: DomainAuthority,
    ) -> Result<FallbackProvider, EmailError> {
        let provider_id = request.provider_id;
        let domain = self.get(domain_id).await?;
        let provider = self.provider_service.get(provider_id).await?;
        // Before the provider is contacted; checked again when it is stored.
        self.refuse_fallback(self.db.as_ref(), &domain, provider_id)
            .await?;
        let trust_confirmed_at = if request.existing {
            Self::require_domain_trust(&provider, &domain.domain, authority)?
        } else {
            None
        };
        let instance = self
            .provider_service
            .create_provider_instance(&provider)
            .await?;

        let mut row = email_domain_fallbacks::ActiveModel {
            domain_id: Set(domain_id),
            provider_id: Set(provider_id),
            trust_confirmed_at: Set(trust_confirmed_at),
            ..Default::default()
        };
        // The identity this call created, removed again if it is not stored.
        let mut created = None;
        if request.existing {
            let details = instance
                .get_identity_details(&domain.domain, request.provider_identity_id.as_deref())
                .await?;
            let (status, verification_error, last_verified_at) =
                Self::resolved_status_fields(&details);
            row.status = Set(status);
            row.verification_error = Set(verification_error);
            row.last_verified_at = Set(last_verified_at);
            row.provider_identity_id = Set(request.provider_identity_id);
            row.dns_records = Set(stored_records(
                details.spf_record,
                details.dkim_records,
                details.mx_record,
            )?);
        } else {
            let identity = instance.create_identity(&domain.domain).await?;
            row.status = Set("pending".to_string());
            row.provider_identity_id = Set(Some(identity.provider_identity_id.clone()));
            row.dns_records = Set(stored_records(
                identity.spf_record,
                identity.dkim_records,
                identity.mx_record,
            )?);
            created = Some(identity.provider_identity_id);
        }

        if let Err(error) = self.store_fallback(&domain, row).await {
            if let Some(identity_id) = created {
                self.release_fallback_identity(
                    instance.as_ref(),
                    &domain,
                    provider_id,
                    &identity_id,
                )
                .await;
            }
            return Err(error);
        }
        info!(
            domain_id,
            provider_id, "Added a fallback provider to an email domain"
        );
        self.fallback(domain_id, provider_id).await
    }

    /// Check the domain at a fallback provider. It sends once verified.
    pub async fn verify_fallback(
        &self,
        domain_id: i32,
        provider_id: i32,
        authority: DomainAuthority,
    ) -> Result<FallbackProvider, EmailError> {
        let domain = self.get(domain_id).await?;
        let FallbackProvider {
            fallback, provider, ..
        } = self.fallback(domain_id, provider_id).await?;
        let trust_confirmed_at = Self::require_domain_trust(&provider, &domain.domain, authority)?;
        let instance = self
            .provider_service
            .create_provider_instance(&provider)
            .await?;
        let details = refresh_identity_details(
            instance.as_ref(),
            &domain.domain,
            fallback.provider_identity_id.as_deref(),
        )
        .await?;

        let (status, verification_error, last_verified_at) = Self::resolved_status_fields(&details);
        let mut row: email_domain_fallbacks::ActiveModel = fallback.into();
        row.status = Set(status);
        row.verification_error = Set(verification_error);
        if last_verified_at.is_some() {
            row.last_verified_at = Set(last_verified_at);
        }
        if trust_confirmed_at.is_some() {
            row.trust_confirmed_at = Set(trust_confirmed_at);
        }
        row.dns_records = Set(stored_records(
            details.spf_record,
            details.dkim_records,
            details.mx_record,
        )?);
        match row.update(self.db.as_ref()).await {
            Ok(_) => {}
            Err(sea_orm::DbErr::RecordNotUpdated) => {
                return Err(EmailError::FallbackNotFound {
                    domain_id,
                    provider_id,
                })
            }
            Err(error) => return Err(error.into()),
        }
        self.fallback(domain_id, provider_id).await
    }

    /// Stop using a fallback provider. `delete_from_provider` also removes the
    /// domain there; that failing is reported after it was removed here.
    pub async fn remove_fallback(
        &self,
        domain_id: i32,
        provider_id: i32,
        delete_from_provider: bool,
    ) -> Result<(), EmailError> {
        let domain = self.get(domain_id).await?;
        let found = self.fallback(domain_id, provider_id).await?;
        let removed = email_domain_fallbacks::Entity::delete_by_id((domain_id, provider_id))
            .exec(self.db.as_ref())
            .await?;
        if removed.rows_affected == 0 {
            return Err(EmailError::FallbackNotFound {
                domain_id,
                provider_id,
            });
        }
        info!(
            domain_id,
            provider_id, "Removed a fallback provider from an email domain"
        );
        if delete_from_provider {
            self.delete_fallback_identity(&domain.domain, &found.fallback, &found.provider)
                .await
                .map_err(|error| EmailError::ProviderCleanupFailed {
                    domain: domain.domain,
                    reason: error.to_string(),
                })?;
        }
        Ok(())
    }

    /// Try the fallback providers in the order of `provider_ids`, which names
    /// each of them once.
    pub async fn order_fallbacks(
        &self,
        domain_id: i32,
        provider_ids: &[i32],
    ) -> Result<Vec<FallbackProvider>, EmailError> {
        let transaction = self.db.begin().await?;
        lock_domain(&transaction, domain_id).await?;
        let mut current: Vec<i32> = email_domain_fallbacks::Entity::find()
            .select_only()
            .column(email_domain_fallbacks::Column::ProviderId)
            .filter(email_domain_fallbacks::Column::DomainId.eq(domain_id))
            .into_tuple()
            .all(&transaction)
            .await?;
        let mut wanted = provider_ids.to_vec();
        current.sort_unstable();
        wanted.sort_unstable();
        if current != wanted {
            return Err(EmailError::Validation(format!(
                "The order must name each fallback provider of email domain {domain_id} once; \
                 it has {current:?}"
            )));
        }
        for (position, provider_id) in (0i32..).zip(provider_ids) {
            email_domain_fallbacks::ActiveModel {
                domain_id: Set(domain_id),
                provider_id: Set(*provider_id),
                position: Set(position),
                ..Default::default()
            }
            .update(&transaction)
            .await?;
        }
        transaction.commit().await?;
        self.list_fallbacks(domain_id).await
    }

    async fn fallback(
        &self,
        domain_id: i32,
        provider_id: i32,
    ) -> Result<FallbackProvider, EmailError> {
        self.list_fallbacks(domain_id)
            .await?
            .into_iter()
            .find(|found| found.fallback.provider_id == provider_id)
            .ok_or(EmailError::FallbackNotFound {
                domain_id,
                provider_id,
            })
    }

    async fn refuse_fallback<C: sea_orm::ConnectionTrait>(
        &self,
        db: &C,
        domain: &email_domains::Model,
        provider_id: i32,
    ) -> Result<i32, EmailError> {
        let rows = email_domain_fallbacks::Entity::find()
            .filter(email_domain_fallbacks::Column::DomainId.eq(domain.id))
            .all(db)
            .await?;
        if domain.provider_id == provider_id
            || rows.iter().any(|row| row.provider_id == provider_id)
        {
            return Err(EmailError::DomainAlreadyExists {
                domain: domain.domain.clone(),
                provider_id,
            });
        }
        if rows.len() >= MAX_FALLBACK_PROVIDERS {
            return Err(EmailError::Validation(format!(
                "Email domain '{}' already has {MAX_FALLBACK_PROVIDERS} fallback providers, the \
                 most a domain can have",
                domain.domain
            )));
        }
        Ok(rows.iter().map(|row| row.position + 1).max().unwrap_or(0))
    }

    async fn store_fallback(
        &self,
        domain: &email_domains::Model,
        mut row: email_domain_fallbacks::ActiveModel,
    ) -> Result<(), EmailError> {
        let provider_id = *row.provider_id.as_ref();
        let transaction = self.db.begin().await?;
        lock_domain(&transaction, domain.id).await?;
        let position = self
            .refuse_fallback(&transaction, domain, provider_id)
            .await?;
        row.position = Set(position);
        row.insert(&transaction).await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Remove an identity registered for a fallback that was not stored. Kept
    /// when a row may refer to it: another request may have added the same
    /// provider, and a failed commit may have been stored.
    async fn release_fallback_identity(
        &self,
        instance: &dyn EmailProvider,
        domain: &email_domains::Model,
        provider_id: i32,
        identity_id: &str,
    ) {
        match self.fallback(domain.id, provider_id).await {
            Err(EmailError::FallbackNotFound { .. } | EmailError::DomainNotFound(_)) => {}
            Ok(_) => return,
            Err(error) => {
                error!(domain_id = domain.id, provider_id, %error, "Keeping the identity of a fallback provider: whether it was stored cannot be read");
                return;
            }
        }
        if let Err(error) = instance
            .delete_identity(&domain.domain, Some(identity_id))
            .await
        {
            error!(domain_id = domain.id, provider_id, %error, "Failed to remove the identity of a fallback provider that was not stored");
        }
    }

    pub(super) async fn delete_fallback_identity(
        &self,
        domain: &str,
        fallback: &email_domain_fallbacks::Model,
        provider: &email_providers::Model,
    ) -> Result<(), EmailError> {
        self.provider_service
            .create_provider_instance(provider)
            .await?
            .delete_identity(domain, fallback.provider_identity_id.as_deref())
            .await
    }
}

/// Lock the domain, so that its fallbacks are counted and ordered by one
/// request at a time.
async fn lock_domain(db: &sea_orm::DatabaseTransaction, domain_id: i32) -> Result<(), EmailError> {
    email_domains::Entity::find_by_id(domain_id)
        .lock_exclusive()
        .one(db)
        .await?
        .ok_or(EmailError::DomainNotFound(domain_id))?;
    Ok(())
}

fn stored_records(
    spf: Option<DnsRecord>,
    dkim: Vec<DnsRecord>,
    mx: Option<DnsRecord>,
) -> Result<serde_json::Value, EmailError> {
    let records: Vec<DnsRecord> = spf.into_iter().chain(dkim).chain(mx).collect();
    Ok(serde_json::to_value(records)?)
}

/// `records` next to the ones of the providers `before`: a name can hold one
/// SPF policy, and the bounce address one MX.
fn beside(before: &[DnsRecord], records: &[DnsRecord]) -> Vec<FallbackDnsRecord> {
    let is_spf = |record: &DnsRecord| temps_dns::spf::is_policy(&record.value);
    records
        .iter()
        .map(|record| {
            let same_name = || {
                before.iter().filter(|other| {
                    other.record_type == record.record_type
                        && other.name.eq_ignore_ascii_case(&record.name)
                        && !other.value.eq_ignore_ascii_case(&record.value)
                })
            };
            let (note, combined_value) = if is_spf(record) {
                let others: Vec<&str> = same_name()
                    .filter(|other| is_spf(other))
                    .map(|other| other.value.as_str())
                    .collect();
                if others.is_empty() {
                    (None, None)
                } else {
                    (
                        Some(
                            "A name can have only one SPF record: publish this one, which covers \
                             every provider, instead of one for each"
                                .to_string(),
                        ),
                        Some(combined_spf(&others, &record.value)),
                    )
                }
            } else if let Some(other) = (record.record_type == "MX")
                .then(|| same_name().next())
                .flatten()
            {
                (
                    Some(format!(
                        "Keep the MX record for {}: this name can have only one. This provider \
                         still sends, and uses its own address for bounces",
                        other.value
                    )),
                    None,
                )
            } else {
                (None, None)
            };
            FallbackDnsRecord {
                record: record.clone(),
                note,
                combined_value,
            }
        })
        .collect()
}

/// One SPF policy with the terms of `others` and `policy`, ending as the first
/// of them does.
fn combined_spf(others: &[&str], policy: &str) -> String {
    let mut terms: Vec<&str> = vec!["v=spf1"];
    let mut all = None;
    for term in others
        .iter()
        .copied()
        .chain([policy])
        .flat_map(|policy| policy.split_whitespace().skip(1))
    {
        if term.trim_start_matches(['+', '-', '~', '?']) == "all" {
            all.get_or_insert(term);
        } else if !terms.contains(&term) {
            terms.push(term);
        }
    }
    terms.extend(all);
    terms.join(" ")
}

#[cfg(test)]
mod tests;
