// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Finding the `domains` row a challenge operation is about.

use sea_orm::{EntityTrait, QueryFilter};
use temps_entities::domains;

use super::{DomainService, DomainServiceError};

/// How a challenge operation finds its `domains` row.
#[derive(Debug, Clone, Copy)]
pub(super) enum DomainLookup<'a> {
    /// By hostname: the row currently holding that name.
    Name(&'a str),
    /// By primary key: exactly that row, or `NotFound`.
    Id(i32),
}

impl std::fmt::Display for DomainLookup<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Name(name) => f.write_str(name),
            Self::Id(id) => write!(f, "domain id {id}"),
        }
    }
}

impl DomainService {
    pub(super) async fn find_domain(
        &self,
        target: DomainLookup<'_>,
    ) -> Result<domains::Model, DomainServiceError> {
        match target {
            DomainLookup::Name(name) => domains::Entity::find()
                .filter(domains::live_named([name]))
                .one(self.db.as_ref())
                .await?
                .ok_or_else(|| DomainServiceError::NotFound(name.to_string())),
            DomainLookup::Id(id) => {
                let row = domains::Entity::find_by_id(id)
                    .one(self.db.as_ref())
                    .await?
                    .ok_or_else(|| DomainServiceError::NotFound(format!("domain id {id}")))?;
                // Every caller issues a certificate: never for a duplicate,
                // which nothing serves.
                if row.superseded_at.is_some() {
                    let live = domains::find_live(self.db.as_ref(), &row.domain)
                        .await?
                        .map(|live| (live.id, live.domain));
                    return Err(DomainServiceError::Superseded {
                        domain_id: row.id,
                        domain: row.domain,
                        live,
                    });
                }
                Ok(row)
            }
        }
    }
}
