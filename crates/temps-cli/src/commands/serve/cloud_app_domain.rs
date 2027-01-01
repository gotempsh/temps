// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Applies the domain Temps Cloud points at a server it hosts, at the start of
//! `temps serve` (ADR-045 Amendment 4), and says what became of it.

use std::path::Path;

use temps_cloud::{CloudEnrollmentActor, SuppliedAppDomain};
use temps_core::plugin::ServiceRegistrationContext;
use tracing::{debug, error, info, warn};

pub(super) async fn apply(
    config: &temps_config::ConfigService,
    audit: &dyn temps_core::AuditLogger,
    bootstrap_file: &Path,
) {
    let outcome = temps_cloud::apply_supplied_app_domain(config, bootstrap_file).await;
    report(audit, &outcome).await;
}

/// The console's turn, just before it consumes and deletes the file. After a
/// normal start the domain is already saved and this changes nothing. In a
/// process that took over from a running one it is the only turn: without it
/// the domain would go with the file.
pub(super) async fn apply_before_the_file_is_consumed(
    service_context: &ServiceRegistrationContext,
    bootstrap_file: &Path,
) {
    let (Some(config), Some(audit)) = (
        service_context.get_service::<temps_config::ConfigService>(),
        service_context.get_service::<dyn temps_core::AuditLogger>(),
    ) else {
        error!("the settings or audit service is missing; Temps Cloud's domain was not applied");
        return;
    };
    let outcome = temps_cloud::apply_supplied_app_domain(&config, bootstrap_file).await;
    report(audit.as_ref(), &outcome).await;
    if matches!(outcome, SuppliedAppDomain::Applied { .. }) {
        warn!("applications are served under the new preview domain from the next restart");
    }
}

/// Log what became of the domain, and audit one that was saved.
async fn report(audit: &dyn temps_core::AuditLogger, outcome: &SuppliedAppDomain) {
    match outcome {
        SuppliedAppDomain::Applied { domain, .. } => info!(
            preview_domain = %domain,
            "preview domain set to the one Temps Cloud points at this server"
        ),
        SuppliedAppDomain::OperatorChose => {
            debug!("the operator set a preview domain; Temps Cloud's is not used")
        }
        SuppliedAppDomain::Refused { reason } => warn!(
            %reason,
            "the domain Temps Cloud supplied for applications was not used. Set a preview \
             domain in Settings"
        ),
        SuppliedAppDomain::Failed { reason } => error!(
            %reason,
            "the domain Temps Cloud supplied for applications could not be saved. Set a \
             preview domain in Settings"
        ),
        SuppliedAppDomain::NotSupplied | SuppliedAppDomain::Unchanged => {}
    }
    temps_cloud::record_app_domain_bootstrap_audit(
        audit,
        CloudEnrollmentActor::UnattendedBootstrap,
        outcome,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_core::{AuditLogger, AuditOperation};

    use super::*;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl AuditLogger for Recorder {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.0
                .lock()
                .expect("recorder")
                .push(operation.operation_type());
            Ok(())
        }
    }

    impl Recorder {
        fn recorded(&self) -> Vec<String> {
            self.0.lock().expect("recorder").clone()
        }
    }

    #[tokio::test]
    async fn only_a_domain_that_was_written_is_audited() {
        let recorder = Recorder::default();
        let reason = || "refused".to_string();
        for outcome in [
            SuppliedAppDomain::NotSupplied,
            SuppliedAppDomain::Unchanged,
            SuppliedAppDomain::OperatorChose,
            SuppliedAppDomain::Refused { reason: reason() },
            SuppliedAppDomain::Failed { reason: reason() },
        ] {
            report(&recorder, &outcome).await;
        }
        assert!(recorder.recorded().is_empty());

        let applied = SuppliedAppDomain::Applied {
            previous: None,
            domain: "k3x9mw.apps.example.com".to_string(),
            certificate_contact: None,
        };
        report(&recorder, &applied).await;
        assert_eq!(
            recorder.recorded(),
            vec![temps_cloud::CLOUD_APP_DOMAIN_SUPPLIED.to_string()]
        );
    }

    /// A process that took over from a running one has not applied the domain
    /// when its console is about to delete the file.
    #[tokio::test]
    async fn the_console_saves_a_domain_the_start_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir
            .path()
            .join(temps_cloud::CONSOLE_OIDC_BOOTSTRAP_FILENAME);
        std::fs::write(
            &file,
            r#"{"app_domain":{"domain":"k3x9mw.apps.example.com"}}"#,
        )
        .expect("fixture");
        let now = chrono::Utc::now();
        let row = temps_entities::settings::Model {
            id: 1,
            data: temps_config::AppSettings::default().to_json(),
            created_at: now,
            updated_at: now,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![row.clone()], vec![row]])
            .into_connection();
        let server = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/temps".to_string(),
            None,
            Some("127.0.0.1:8081".to_string()),
        )
        .expect("server config");
        let recorder = Arc::new(Recorder::default());
        let context = ServiceRegistrationContext::new();
        context.register_service::<dyn AuditLogger>(recorder.clone());
        context.register_service(Arc::new(temps_config::ConfigService::new(
            Arc::new(server),
            Arc::new(db),
        )));

        apply_before_the_file_is_consumed(&context, &file).await;

        assert_eq!(
            recorder.recorded(),
            vec![temps_cloud::CLOUD_APP_DOMAIN_SUPPLIED.to_string()]
        );
    }
}
