// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The feature inventory attached to `instance_started` and the daily
//! `instance_heartbeat`: one row count per feature, sent only as a
//! [`temps_core::telemetry::usage::count_bucket`] band.
//!
//! Thirteen `COUNT(*)` queries once a day (and once at start) on the control
//! plane, whatever the traffic. A count that fails (a table missing on this
//! build, a transient error) is left out rather than sent as zero.

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter, Select};
use temps_core::telemetry::usage::FeatureInventory;
use temps_entities::{
    ai_provider_keys, backup_schedules, dns_managed_domains, dns_providers, domains,
    email_providers, feature_flags, git_provider_connections, oidc_providers,
    project_custom_domains, sandboxes, status_monitors, status_pages,
};

async fn count<E>(db: &DatabaseConnection, query: Select<E>) -> Option<u64>
where
    E: EntityTrait,
    E::Model: Sync,
{
    match query.count(db).await {
        Ok(count) => Some(count),
        Err(error) => {
            tracing::debug!(
                entity = std::any::type_name::<E>(),
                error = %error,
                "telemetry inventory count unavailable; omitted"
            );
            None
        }
    }
}

/// Read the inventory. Never fails: unreadable counts are `None`.
pub(super) async fn feature_inventory(db: &DatabaseConnection) -> FeatureInventory {
    FeatureInventory {
        sandboxes: count(
            db,
            sandboxes::Entity::find().filter(sandboxes::Column::Status.ne("destroyed")),
        )
        .await,
        dns_providers: count(db, dns_providers::Entity::find()).await,
        dns_managed_domains: count(db, dns_managed_domains::Entity::find()).await,
        custom_domains: count(db, project_custom_domains::Entity::find()).await,
        tls_certificates: count(
            db,
            domains::Entity::find()
                .filter(domains::live())
                .filter(domains::Column::Certificate.is_not_null()),
        )
        .await,
        backup_schedules: count(db, backup_schedules::Entity::find()).await,
        monitors: count(db, status_monitors::Entity::find()).await,
        feature_flags: count(db, feature_flags::Entity::find()).await,
        email_providers: count(db, email_providers::Entity::find()).await,
        status_pages: count(db, status_pages::Entity::find()).await,
        ai_gateway_providers: count(db, ai_provider_keys::Entity::find()).await,
        oidc_providers: count(db, oidc_providers::Entity::find()).await,
        git_providers: count(db, git_provider_connections::Entity::find()).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase};
    use std::collections::BTreeMap;

    fn count_row(n: i64) -> BTreeMap<String, sea_orm::Value> {
        BTreeMap::from([("num_items".to_string(), sea_orm::Value::BigInt(Some(n)))])
    }

    #[tokio::test]
    async fn every_count_is_read_and_a_failed_one_is_omitted() {
        let mut db = MockDatabase::new(DatabaseBackend::Postgres);
        // Thirteen counts in field order; the second fails.
        db = db.append_query_results([vec![count_row(3)]]);
        db = db.append_query_errors([DbErr::Custom("relation does not exist".into())]);
        for n in 2..=12 {
            db = db.append_query_results([vec![count_row(n * 10)]]);
        }
        let inventory = feature_inventory(&db.into_connection()).await;
        assert_eq!(inventory.sandboxes, Some(3));
        assert_eq!(inventory.dns_providers, None);
        assert_eq!(inventory.dns_managed_domains, Some(20));
        assert_eq!(inventory.git_providers, Some(120));
    }
}
