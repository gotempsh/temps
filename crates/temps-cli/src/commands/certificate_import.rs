// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Storing a certificate the operator brought, shared by
//! `temps domain import` and `temps setup --wildcard-domain-cert`.

use chrono::{DateTime, Utc};
use sea_orm::{ActiveModelTrait, EntityTrait, QueryFilter, QuerySelect, Set, TransactionTrait};
use temps_core::host_actor::HostCommandActor;
use temps_entities::domains;

use crate::host_audit::{self, operations as audit};

pub(super) struct ImportedCertificate<'a> {
    pub domain: &'a str,
    pub certificate_pem: &'a str,
    /// Already encrypted with the server's key.
    pub encrypted_private_key: String,
    pub expiration_time: DateTime<Utc>,
}

/// Store `certificate` on its domain, creating the domain when there is none,
/// with the audit record of the import in the same transaction. Returns the
/// domain and whether it already existed.
///
/// An existing domain is only written to with `overwrite`.
pub(super) async fn store(
    db: &sea_orm::DatabaseConnection,
    actor: HostCommandActor,
    certificate: ImportedCertificate<'_>,
    overwrite: bool,
) -> anyhow::Result<(domains::Model, bool)> {
    let ImportedCertificate {
        domain,
        certificate_pem,
        encrypted_private_key,
        expiration_time,
    } = certificate;
    let now = Utc::now();
    let txn = db.begin().await?;
    // Locked, so of two imports at once the second sees, and records, the
    // certificate of the first.
    let existing = domains::Entity::find()
        .filter(domains::live_named([domain]))
        .lock_exclusive()
        .one(&txn)
        .await?;
    let existed = existing.is_some();
    let had_certificate = existing
        .as_ref()
        .is_some_and(|domain| domain.certificate.is_some());

    let stored = if let Some(existing) = existing {
        if !overwrite {
            return Err(anyhow::anyhow!(
                "Domain '{domain}' already exists. Use --force to overwrite."
            ));
        }
        let mut update: domains::ActiveModel = existing.into();
        update.certificate = Set(Some(certificate_pem.to_string()));
        update.private_key = Set(Some(encrypted_private_key));
        update.expiration_time = Set(Some(expiration_time));
        update.status = Set("active".to_string());
        update.last_renewed = Set(Some(now));
        // An imported certificate ends any failed ACME or on-demand streak.
        update.clear_certificate_failure();
        update.verification_method = Set("manual".to_string());
        update.updated_at = Set(now);
        let updated = update.update(&txn).await?;
        // An order placed before this import is never finalized over it.
        temps_entities::acme_orders::supersede_pending(&txn, updated.id).await?;
        updated
    } else {
        domains::ActiveModel {
            domain: Set(domain.to_string()),
            certificate: Set(Some(certificate_pem.to_string())),
            private_key: Set(Some(encrypted_private_key)),
            expiration_time: Set(Some(expiration_time)),
            status: Set("active".to_string()),
            is_wildcard: Set(domain.starts_with("*.")),
            verification_method: Set("manual".to_string()),
            last_renewed: Set(Some(now)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&txn)
        .await?
    };

    let audited = host_audit::insert(
        &txn,
        &audit::CertificateImportedAudit {
            actor,
            domain_id: stored.id,
            domain: stored.domain.clone(),
            replaced: had_certificate,
            expires_at: expiration_time,
        },
    )
    .await;
    txn.commit().await?;
    audited.report();
    Ok((stored, existed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_audit::tests::{drop_audit_table, host_rows, test_db, wait_for_lock_wait};

    fn certificate(domain: &str) -> ImportedCertificate<'_> {
        ImportedCertificate {
            domain,
            certificate_pem: "certificate-pem",
            encrypted_private_key: "encrypted-private-key".to_string(),
            expiration_time: Utc::now() + chrono::Duration::days(90),
        }
    }

    #[tokio::test]
    async fn an_import_is_recorded_and_a_refused_one_is_not() {
        let Some(test_db) = test_db().await else {
            return;
        };
        let db = test_db.db.as_ref();
        let import = |overwrite| {
            store(
                db,
                audit::DOMAIN_IMPORT,
                certificate("*.example.com"),
                overwrite,
            )
        };

        let (created, existed) = import(false).await.unwrap();
        assert!(created.is_wildcard);
        assert!(!existed);
        let refused = import(false).await.unwrap_err().to_string();
        assert!(refused.contains("--force"), "{refused}");
        let (updated, existed) = import(true).await.unwrap();
        assert_eq!(updated.id, created.id);
        assert!(existed);

        let rows = host_rows(db, "temps domain import").await;
        assert_eq!(rows.len(), 2, "{rows:?}");
        for ((operation, data), replaced) in rows.iter().zip([false, true]) {
            assert_eq!(operation, "DOMAIN_CERTIFICATE_IMPORTED");
            assert_eq!(data["domain_id"], created.id);
            assert_eq!(data["domain"], "*.example.com");
            assert_eq!(data["replaced"], replaced);
            let text = data.to_string();
            assert!(!text.contains("private-key"), "{text}");
            assert!(!text.contains("certificate-pem"), "{text}");
        }
    }

    /// A domain still waiting for its first certificate has none to replace.
    #[tokio::test]
    async fn the_first_certificate_of_a_pending_domain_replaces_nothing() {
        let Some(test_db) = test_db().await else {
            return;
        };
        let db = test_db.db.as_ref();
        domains::ActiveModel {
            domain: Set("pending.example.com".to_string()),
            status: Set("pending".to_string()),
            is_wildcard: Set(false),
            verification_method: Set("http-01".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();

        let (_, existed) = store(
            db,
            audit::DOMAIN_IMPORT,
            certificate("pending.example.com"),
            true,
        )
        .await
        .unwrap();
        assert!(existed);
        let rows = host_rows(db, "temps domain import").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1["replaced"], false);
    }

    /// Another import stores the first certificate while this one waits.
    #[tokio::test]
    async fn a_certificate_stored_meanwhile_is_recorded_as_replaced() {
        let Some(test_db) = test_db().await else {
            return;
        };
        let db = test_db.db.as_ref();
        let pending = domains::ActiveModel {
            domain: Set("busy.example.com".to_string()),
            status: Set("pending".to_string()),
            is_wildcard: Set(false),
            verification_method: Set("http-01".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        let other = db.begin().await.unwrap();
        let mut first: domains::ActiveModel = pending.into();
        first.certificate = Set(Some("first-certificate".to_string()));
        first.update(&other).await.unwrap();

        let import = store(
            db,
            audit::DOMAIN_IMPORT,
            certificate("busy.example.com"),
            true,
        );
        let (imported, ()) = tokio::join!(import, async {
            wait_for_lock_wait(db).await;
            other.commit().await.unwrap();
        });
        imported.unwrap();
        let rows = host_rows(db, "temps domain import").await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].1["replaced"], true);
    }

    #[tokio::test]
    async fn an_import_succeeds_without_an_audit_table() {
        let Some(test_db) = test_db().await else {
            return;
        };
        let db = test_db.db.as_ref();
        drop_audit_table(db).await;
        let (stored, _) = store(
            db,
            audit::DOMAIN_IMPORT,
            certificate("import.example.com"),
            false,
        )
        .await
        .unwrap();
        assert!(domains::Entity::find_by_id(stored.id)
            .one(db)
            .await
            .unwrap()
            .is_some());
    }
}
