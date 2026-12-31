// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sender domains a project registers for itself.
//!
//! Granting an existing domain to a project needs instance authority, since
//! the domain may be shared. A caller confined to one project may instead
//! register a domain nobody has registered yet: it is created and granted to
//! that project only, in one operation.

use sea_orm::{sea_query::Expr, ColumnTrait, EntityTrait, QueryFilter};
use temps_entities::{email_domains, projects};
use tracing::{error, info};

use super::{CreateDomainRequest, DomainAuthority, DomainService, DomainWithDnsRecords};
use crate::errors::EmailError;
use crate::services::validation::is_valid_domain_name;

/// Lower-case a domain and drop surrounding whitespace and a trailing root
/// dot, so `Mail.Example.com.` and `mail.example.com` are the same domain.
fn normalize_domain(domain: &str) -> String {
    domain.trim().trim_end_matches('.').to_ascii_lowercase()
}

impl DomainService {
    /// Register a new sender domain and grant it to `project_id` only.
    ///
    /// Refuses a domain already registered in Temps under any provider,
    /// compared without regard to case: an existing domain may be shared, and
    /// only an administrator grants it to further projects. With no
    /// `provider_id` the single active provider is used. If the grant fails
    /// after the domain was created, the domain is removed again, including
    /// the provider identity this call created.
    pub async fn create_for_project(
        &self,
        project_id: i32,
        provider_id: Option<i32>,
        domain: &str,
    ) -> Result<DomainWithDnsRecords, EmailError> {
        let domain = normalize_domain(domain);
        if !is_valid_domain_name(&domain) {
            return Err(EmailError::Validation(format!(
                "'{domain}' is not a valid sender domain for project {project_id}: use a host \
                 name such as mail.example.com (internationalised names in their xn-- form)"
            )));
        }

        let project_exists = projects::Entity::find_by_id(project_id)
            .filter(projects::Column::IsDeleted.eq(false))
            .one(self.db.as_ref())
            .await?
            .is_some();
        if !project_exists {
            return Err(EmailError::ProjectNotFound(project_id));
        }

        // Stored names are compared in the same canonical form as `domain`:
        // an administrator may have registered `Example.test.` with its root
        // dot, which is the same domain.
        if let Some(existing) = email_domains::Entity::find()
            .filter(Expr::cust_with_values(
                "lower(rtrim(btrim(\"email_domains\".\"domain\"), '.')) = $1",
                [domain.clone()],
            ))
            .one(self.db.as_ref())
            .await?
        {
            return Err(EmailError::DomainAlreadyExists {
                domain,
                provider_id: existing.provider_id,
            });
        }

        let provider_id = match provider_id {
            Some(provider_id) => provider_id,
            None => self.only_active_provider_id(project_id, &domain).await?,
        };

        let created = self
            .create(CreateDomainRequest {
                provider_id,
                domain: domain.clone(),
            })
            .await?;

        if let Err(grant_error) = self.authorize_project(created.domain.id, project_id).await {
            error!(
                domain_id = created.domain.id,
                domain = %domain,
                project_id,
                error = %grant_error,
                "Granting a newly registered sender domain failed; removing the domain"
            );
            if let Err(cleanup_error) = self.delete(created.domain.id, true).await {
                error!(
                    domain_id = created.domain.id,
                    domain = %domain,
                    project_id,
                    error = %cleanup_error,
                    "Removing an ungranted sender domain failed"
                );
            }
            return Err(grant_error);
        }

        info!(
            domain_id = created.domain.id,
            domain = %domain,
            project_id,
            provider_id,
            "Registered sender domain for project"
        );
        Ok(created)
    }

    /// Verify a sender domain on behalf of a project it is granted to.
    ///
    /// A domain not granted to the project is reported as not found, so a
    /// project credential cannot probe which other domains exist.
    ///
    /// Only a provider whose verification checks DNS records proves the
    /// project controls the domain. A domain on an SMTP relay, which Temps
    /// would report verified on trust, is refused here and left pending until
    /// an administrator verifies it, so a project cannot send as a domain it
    /// merely named.
    pub async fn verify_for_project(
        &self,
        project_id: i32,
        domain_id: i32,
    ) -> Result<DomainWithDnsRecords, EmailError> {
        if !self
            .is_authorized_for_project(domain_id, project_id)
            .await?
        {
            return Err(EmailError::DomainNotFound(domain_id));
        }
        let domain = self.get(domain_id).await?;
        let provider = self.provider_service.get(domain.provider_id).await?;
        let provider_type = crate::providers::EmailProviderType::from_str(&provider.provider_type)?;
        if !provider_type.verification_proves_domain_control() {
            return Err(EmailError::DomainControlUnprovable {
                domain_id,
                domain: domain.domain,
                project_id,
                provider_type: provider_type.to_string(),
            });
        }
        self.verify(domain_id, DomainAuthority::Member).await
    }

    async fn only_active_provider_id(
        &self,
        project_id: i32,
        domain: &str,
    ) -> Result<i32, EmailError> {
        let providers = self.provider_service.list_active().await?;
        match providers.as_slice() {
            [provider] => Ok(provider.id),
            [] => Err(EmailError::Validation(format!(
                "No active email provider is configured, so {domain} cannot be registered for \
                 project {project_id}: an administrator must add one under Settings > Email"
            ))),
            several => Err(EmailError::Validation(format!(
                "{} active email providers are configured: pass provider_id to choose which one \
                 registers {domain} for project {project_id}",
                several.len()
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{EmailProviderType, SmtpCredentials, SmtpEncryption};
    use crate::services::{CreateProviderRequest, ProviderCredentials, ProviderService};
    use sea_orm::{
        ActiveModelTrait, ActiveValue::Set, ConnectionTrait, DatabaseBackend, Statement,
    };
    use std::sync::Arc;
    use temps_entities::email_domain_projects;
    use temps_test_utils::TestDatabase;

    async fn setup() -> Option<(TestDatabase, DomainService, ProviderService)> {
        let db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) => {
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) {
                    eprintln!("Skipping Docker-dependent project sender-domain test: {error}");
                    return None;
                }
                panic!("Project sender-domain test database or migrations failed: {error}");
            }
        };
        let key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let encryption = Arc::new(temps_core::EncryptionService::new(key).unwrap());
        let provider_service = ProviderService::new(db.db.clone(), encryption);
        let domain_service = DomainService::new(db.db.clone(), Arc::new(provider_service.clone()));
        Some((db, domain_service, provider_service))
    }

    /// An SMTP provider registers identities without any network call.
    async fn create_smtp_provider(service: &ProviderService) -> i32 {
        service
            .create(CreateProviderRequest {
                name: format!("Relay {}", uuid::Uuid::new_v4()),
                provider_type: EmailProviderType::Smtp,
                region: String::new(),
                credentials: ProviderCredentials::Smtp(SmtpCredentials {
                    host: "127.0.0.1".to_string(),
                    port: 2525,
                    username: None,
                    password: None,
                    encryption: SmtpEncryption::None,
                    accept_invalid_certs: false,
                }),
            })
            .await
            .unwrap()
            .id
    }

    async fn create_project(db: &TestDatabase) -> i32 {
        let slug = format!("sender-domain-{}", uuid::Uuid::new_v4());
        let row = db
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "INSERT INTO projects \
                     (name,repo_name,repo_owner,directory,main_branch,preset,created_at,updated_at,slug) \
                     VALUES ('Sender Domain Test','sender-domain','tests','.','main','python',now(),now(),'{slug}') \
                     RETURNING id"
                ),
            ))
            .await
            .unwrap()
            .unwrap();
        row.try_get("", "id").unwrap()
    }

    async fn grant_count(db: &TestDatabase, project_id: i32) -> usize {
        email_domain_projects::Entity::find()
            .filter(email_domain_projects::Column::ProjectId.eq(project_id))
            .all(db.db.as_ref())
            .await
            .unwrap()
            .len()
    }

    #[test]
    fn domains_are_compared_lower_case_without_a_root_dot() {
        assert_eq!(
            normalize_domain("  Mail.Example.COM. "),
            "mail.example.com".to_string()
        );
    }

    #[tokio::test]
    async fn registered_domain_is_granted_to_its_project_only() {
        let Some((db, service, providers)) = setup().await else {
            return;
        };
        create_smtp_provider(&providers).await;
        let project = create_project(&db).await;
        let other_project = create_project(&db).await;

        let created = service
            .create_for_project(project, None, "Mail.Example.test.")
            .await
            .unwrap();

        assert_eq!(created.domain.domain, "mail.example.test");
        assert!(service
            .is_authorized_for_project(created.domain.id, project)
            .await
            .unwrap());
        assert!(!service
            .is_authorized_for_project(created.domain.id, other_project)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn an_existing_domain_is_refused_whatever_its_case_and_nothing_is_granted() {
        let Some((db, service, providers)) = setup().await else {
            return;
        };
        let provider_id = create_smtp_provider(&providers).await;
        let project = create_project(&db).await;
        let shared = email_domains::ActiveModel {
            provider_id: Set(provider_id),
            domain: Set("shared.example.test".to_string()),
            status: Set("verified".to_string()),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        for name in ["shared.example.test", "SHARED.example.test"] {
            let refused = service.create_for_project(project, None, name).await;
            assert!(
                matches!(&refused, Err(EmailError::DomainAlreadyExists { domain, provider_id: id })
                    if domain == "shared.example.test" && *id == provider_id),
                "{name}: {refused:?}"
            );
        }
        assert_eq!(grant_count(&db, project).await, 0);
        assert!(!service
            .is_authorized_for_project(shared.id, project)
            .await
            .unwrap());
        assert_eq!(service.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_missing_project_or_invalid_name_creates_nothing() {
        let Some((db, service, providers)) = setup().await else {
            return;
        };
        create_smtp_provider(&providers).await;
        let project = create_project(&db).await;

        assert!(matches!(
            service
                .create_for_project(i32::MAX, None, "mail.example.test")
                .await,
            Err(EmailError::ProjectNotFound(id)) if id == i32::MAX
        ));
        for invalid in ["", "localhost", "user@example.test", "bad domain.test"] {
            assert!(
                matches!(
                    service.create_for_project(project, None, invalid).await,
                    Err(EmailError::Validation(_))
                ),
                "{invalid}"
            );
        }
        assert!(service.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn without_a_provider_id_exactly_one_active_provider_is_required() {
        let Some((db, service, providers)) = setup().await else {
            return;
        };
        let project = create_project(&db).await;

        let none = service
            .create_for_project(project, None, "mail.example.test")
            .await;
        assert!(
            matches!(&none, Err(EmailError::Validation(message)) if message.contains("No active email provider")),
            "{none:?}"
        );

        create_smtp_provider(&providers).await;
        let second = create_smtp_provider(&providers).await;
        let several = service
            .create_for_project(project, None, "mail.example.test")
            .await;
        assert!(
            matches!(&several, Err(EmailError::Validation(message)) if message.contains("pass provider_id")),
            "{several:?}"
        );
        assert!(service.list().await.unwrap().is_empty());

        let chosen = service
            .create_for_project(project, Some(second), "mail.example.test")
            .await
            .unwrap();
        assert_eq!(chosen.domain.provider_id, second);
    }

    #[tokio::test]
    async fn verifying_a_domain_not_granted_to_the_project_is_not_found() {
        let Some((db, service, providers)) = setup().await else {
            return;
        };
        let provider_id = create_smtp_provider(&providers).await;
        let project = create_project(&db).await;
        let other_project = create_project(&db).await;
        let owned = service
            .create_for_project(other_project, Some(provider_id), "owned.example.test")
            .await
            .unwrap();

        assert!(matches!(
            service.verify_for_project(project, owned.domain.id).await,
            Err(EmailError::DomainNotFound(id)) if id == owned.domain.id
        ));

        // The owning project reaches the provider check, which an SMTP relay
        // cannot pass: see the test below.
        assert!(matches!(
            service
                .verify_for_project(other_project, owned.domain.id)
                .await,
            Err(EmailError::DomainControlUnprovable { .. })
        ));
    }

    /// An SMTP relay cannot check DNS, so a project cannot verify a domain on
    /// one itself: it stays pending, and therefore sends nothing, until an
    /// administrator verifies it.
    #[tokio::test]
    async fn a_project_cannot_self_verify_a_domain_on_an_smtp_relay() {
        let Some((db, service, providers)) = setup().await else {
            return;
        };
        let provider_id = create_smtp_provider(&providers).await;
        let project = create_project(&db).await;
        let owned = service
            .create_for_project(project, Some(provider_id), "relay.example.test")
            .await
            .unwrap();
        assert_eq!(owned.domain.status, "pending");

        match service.verify_for_project(project, owned.domain.id).await {
            Err(EmailError::DomainControlUnprovable {
                domain_id,
                project_id,
                provider_type,
                ..
            }) => {
                assert_eq!(domain_id, owned.domain.id);
                assert_eq!(project_id, project);
                assert_eq!(provider_type, "smtp");
            }
            other => panic!("expected DomainControlUnprovable, got {other:?}"),
        }
        assert_eq!(
            service.get(owned.domain.id).await.unwrap().status,
            "pending"
        );

        // An administrator's verification is unchanged.
        let verified = service
            .verify(owned.domain.id, DomainAuthority::InstanceAdmin)
            .await
            .unwrap();
        assert_eq!(verified.domain.status, "verified");
    }

    #[test]
    fn only_providers_that_check_dns_prove_domain_control() {
        use crate::providers::EmailProviderType;
        assert!(EmailProviderType::Ses.verification_proves_domain_control());
        assert!(EmailProviderType::Scaleway.verification_proves_domain_control());
        assert!(!EmailProviderType::Smtp.verification_proves_domain_control());
    }
}
