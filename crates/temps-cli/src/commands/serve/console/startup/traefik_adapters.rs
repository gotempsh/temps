// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Adapters the serve wiring layer implements for Traefik discovery, which
//! cannot depend on the monitoring and domains crates directly.

use super::*;
use sea_orm::DatabaseTransaction;
use temps_deployments::services::traefik_discovery_service::{
    DiscoveredHostTlsProvisioner, EnsuredDomain, ImportedCert, TlsProvisionerError,
};
use temps_domains::tls::models::{Certificate, CertificateStatus};
use temps_domains::tls::repository::CertificateRepository;
use temps_domains::DomainService;

/// Fires a `TraefikContainerDrift` alarm for certificate drift (ADR-041 §2a).
pub(super) struct AlarmServiceDriftSink(pub(super) Arc<AlarmService>);
#[async_trait::async_trait]
impl DriftAlarmSink for AlarmServiceDriftSink {
    async fn notify_container_drift(
        &self,
        host: String,
        authorized_container: String,
        current_container: String,
    ) {
        use temps_monitoring::alarm_service::{AlarmSeverity, AlarmType, FireAlarmRequest};
        let detail = format!(
            "Host '{host}' is now served by container '{current}' but TLS was \
             authorized for container '{authorized}'. The certificate is still \
             valid but may be delivered to the wrong container if the new one is \
             not legitimate. Deauthorize and re-authorize once the correct \
             container is confirmed.",
            host = host,
            current = current_container,
            authorized = authorized_container,
        );
        let metadata = serde_json::json!({
            "host": host,
            "authorized_container": authorized_container,
            "current_container": current_container,
        });
        let request = FireAlarmRequest {
            project_id: None,
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: AlarmType::TraefikContainerDrift,
            severity: AlarmSeverity::Critical,
            title: format!("Certificate drift: {host}"),
            message: detail,
            metadata: Some(metadata),
        };
        if let Err(e) = self.0.fire_alarm(request).await {
            tracing::error!(
                host = %host,
                error = %e,
                "Failed to fire TraefikContainerDrift alarm; drift is still \
                 recorded in the database"
            );
        }
    }
}

/// Provisions TLS for discovered hosts through the domains crate (ADR-041 §8).
pub(super) struct TraefikTlsProvisioner {
    pub(super) domain_service: Arc<DomainService>,
    pub(super) cert_repo: Arc<dyn CertificateRepository>,
    pub(super) config_service: Arc<temps_config::ConfigService>,
    pub(super) dns_provider_service: Arc<temps_dns::services::DnsProviderService>,
}

impl TraefikTlsProvisioner {
    /// Read `letsencrypt.email` from settings — mirrors TlsService::get_acme_email.
    async fn get_acme_email(&self) -> String {
        if let Ok(settings) = self.config_service.get_settings().await {
            if let Some(email) = settings.letsencrypt.email {
                let email = email.trim().to_string();
                if !email.is_empty() {
                    return email;
                }
            }
        }
        String::new()
    }
}

#[async_trait::async_trait]
impl DiscoveredHostTlsProvisioner for TraefikTlsProvisioner {
    async fn ensure_acme_domain(
        &self,
        txn: &DatabaseTransaction,
        host: &str,
        challenge_type: &str,
    ) -> Result<EnsuredDomain, TlsProvisionerError> {
        let host = temps_domains::normalize_domain_name(host);
        let failed = |reason: String| TlsProvisionerError::Failed {
            host: host.clone(),
            reason,
        };
        let existing = temps_entities::domains::find_live(txn, &host)
            .await
            .map_err(|e| failed(e.to_string()))?;
        match existing {
            // No row yet: create one with the declared challenge type. If the
            // ACME challenge request fails later, it is deliberately left in
            // place, linked to the route's claim, so a retry reuses it.
            None => {
                let created = self
                    .domain_service
                    .create_domain_on(txn, &host, challenge_type)
                    .await
                    .map_err(|e| match e {
                        temps_domains::DomainServiceError::AlreadyExists { domain } => {
                            TlsProvisionerError::NameTaken { host: domain }
                        }
                        other => failed(other.to_string()),
                    })?;
                Ok(EnsuredDomain {
                    id: created.id,
                    created: true,
                })
            }
            // Row exists with a matching method: reuse it as-is.
            Some(row) if row.verification_method == challenge_type => Ok(EnsuredDomain {
                id: row.id,
                created: false,
            }),
            // Row exists but the stored method differs: 409.
            Some(row) => Err(TlsProvisionerError::VerificationMethodConflict {
                host: host.clone(),
                stored: row.verification_method,
                declared: challenge_type.to_string(),
            }),
        }
    }

    async fn request_acme_cert(
        &self,
        host: &str,
        domain_id: i32,
    ) -> Result<(), TlsProvisionerError> {
        let email = self.get_acme_email().await;
        self.domain_service
            .request_challenge_for_id(domain_id, &email)
            .await
            .map_err(|e| TlsProvisionerError::Failed {
                host: host.to_string(),
                reason: e.to_string(),
            })?;

        Ok(())
    }

    async fn save_imported_cert(
        &self,
        txn: &DatabaseTransaction,
        imported: ImportedCert<'_>,
        owned: Option<i32>,
    ) -> Result<i32, TlsProvisionerError> {
        let cert = Certificate {
            id: 0,
            domain: imported.host.to_string(),
            certificate_pem: imported.certificate_pem.to_string(),
            private_key_pem: imported.key_pem.to_string(),
            expiration_time: imported.not_after,
            last_renewed: Some(chrono::Utc::now()),
            is_wildcard: false,
            verification_method: imported.renewal_method.to_string(),
            status: CertificateStatus::Active,
        };
        self.cert_repo
            .save_certificate_owned(txn, cert, owned)
            .await
            .map(|saved| saved.id)
            .map_err(|e| TlsProvisionerError::Failed {
                host: imported.host.to_string(),
                reason: e.to_string(),
            })
    }

    async fn dns_zone_is_auto_managed(&self, host: &str) -> Result<bool, TlsProvisionerError> {
        self.dns_provider_service
            .find_provider_for_domain(host)
            .await
            .map(|found| found.is_some())
            .map_err(|e| TlsProvisionerError::Failed {
                host: host.to_string(),
                reason: e.to_string(),
            })
    }
}
