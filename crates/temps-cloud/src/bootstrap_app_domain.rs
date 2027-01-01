// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The domain Temps Cloud points at a server it hosts, as the
//! `cloud-oidc.json` bootstrap file supplies it (ADR-045 Amendment 4).
//!
//! It is read on its own, before the rest of the file: the proxy reads the
//! preview domain and the certificate zone once, when it starts, and does not
//! wait for the console that applies and deletes the file.

use std::path::Path;

use serde::Deserialize;
use temps_config::{CloudAppDomain, ConfigService};

use crate::bootstrap_file::read_bootstrap_file;

/// What the bootstrap file's `app_domain` did. A file without the field -- and
/// every self-hosted instance, which never gets a file -- changes nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuppliedAppDomain {
    /// There is no file, or it names no domain.
    NotSupplied,
    /// `preview_domain` was unset, or what Cloud supplied before, and is now
    /// this.
    Applied {
        previous: Option<String>,
        domain: String,
        /// The certificate contact written with it, where there was none.
        certificate_contact: Option<String>,
    },
    /// Already this domain.
    Unchanged,
    /// The operator set another one; it stands.
    OperatorChose,
    /// Not a domain to use here.
    Refused { reason: String },
    /// Reading the file or saving the domain failed.
    Failed { reason: String },
}

#[derive(Deserialize)]
struct RawFile {
    #[serde(default)]
    app_domain: Option<serde_json::Value>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct AppDomain {
    domain: String,
    /// The address certificate orders for the domain name as their contact,
    /// until the operator sets one.
    #[serde(default)]
    certificate_contact: Option<String>,
}

/// The domain the file's bytes name. Bytes that are not JSON name none here:
/// applying the rest of the file reports that.
fn named_app_domain(bytes: &[u8]) -> Result<Option<AppDomain>, String> {
    let Some(raw) = serde_json::from_slice::<RawFile>(bytes)
        .ok()
        .and_then(|raw| raw.app_domain)
    else {
        return Ok(None);
    };
    let named: AppDomain =
        serde_json::from_value(raw).map_err(|error| format!("app_domain: {error}"))?;
    if !temps_config::is_public_app_domain(&named.domain) {
        return Err(format!(
            "{:?} is not a public domain name in lower case",
            named.domain
        ));
    }
    Ok(Some(named))
}

/// Save the domain the bootstrap file at `path` names, leaving the file for
/// [`crate::CloudService::apply_console_oidc_bootstrap_file`] to consume. Never
/// fails the start: the outcome says what to log.
pub async fn apply_supplied_app_domain(config: &ConfigService, path: &Path) -> SuppliedAppDomain {
    let bytes = match read_bootstrap_file(path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return SuppliedAppDomain::NotSupplied
        }
        Err(error) => {
            return SuppliedAppDomain::Failed {
                reason: format!("could not read {}: {error}", path.display()),
            }
        }
    };
    let named = match named_app_domain(&bytes) {
        Ok(None) => return SuppliedAppDomain::NotSupplied,
        Ok(Some(named)) => named,
        Err(reason) => return SuppliedAppDomain::Refused { reason },
    };
    let contact = named
        .certificate_contact
        .as_deref()
        .map(str::trim)
        .filter(|contact| !contact.is_empty());
    match config.apply_cloud_app_domain(&named.domain, contact).await {
        Ok(CloudAppDomain::Applied {
            previous,
            contact_set,
        }) => SuppliedAppDomain::Applied {
            previous,
            certificate_contact: contact.filter(|_| contact_set).map(str::to_string),
            domain: named.domain,
        },
        Ok(CloudAppDomain::Unchanged) => SuppliedAppDomain::Unchanged,
        Ok(CloudAppDomain::OperatorChose) => SuppliedAppDomain::OperatorChose,
        Ok(CloudAppDomain::PublicIngressInside { reason }) => SuppliedAppDomain::Refused { reason },
        Err(error) => SuppliedAppDomain::Failed {
            reason: error.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sea_orm::{DatabaseBackend, MockDatabase};

    use super::*;

    fn config(db: sea_orm::DatabaseConnection) -> ConfigService {
        let server = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/temps".to_string(),
            None,
            Some("127.0.0.1:8081".to_string()),
        )
        .expect("server config");
        ConfigService::new(Arc::new(server), Arc::new(db))
    }

    async fn apply(file: &str, db: sea_orm::DatabaseConnection) -> SuppliedAppDomain {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(crate::CONSOLE_OIDC_BOOTSTRAP_FILENAME);
        std::fs::write(&path, file).expect("fixture");
        let outcome = apply_supplied_app_domain(&config(db), &path).await;
        assert!(path.exists(), "the sign-in half still needs the file");
        outcome
    }

    fn no_queries() -> sea_orm::DatabaseConnection {
        MockDatabase::new(DatabaseBackend::Postgres).into_connection()
    }

    #[tokio::test]
    async fn a_named_domain_is_saved_and_the_file_is_kept() {
        let mut data = temps_config::AppSettings::default().to_json();
        data["letsencrypt"]["email"] = serde_json::json!(null);
        let now = chrono::Utc::now();
        let row = temps_entities::settings::Model {
            id: 1,
            data,
            created_at: now,
            updated_at: now,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![row.clone()], vec![row]])
            .into_connection();
        assert_eq!(
            apply(
                r#"{"issuer":"https://c","app_domain":{"domain":"k3x9mw.apps.example.com","certificate_contact":"certificates@example.com"}}"#,
                db
            )
            .await,
            SuppliedAppDomain::Applied {
                previous: None,
                domain: "k3x9mw.apps.example.com".to_string(),
                certificate_contact: Some("certificates@example.com".to_string()),
            }
        );
    }

    /// None of these reaches the settings row: no query is queued.
    #[tokio::test]
    async fn without_a_usable_domain_nothing_is_written() {
        for file in [
            r#"{"issuer":"https://c"}"#,
            r#"{"app_domain":null}"#,
            "not json",
        ] {
            assert_eq!(
                apply(file, no_queries()).await,
                SuppliedAppDomain::NotSupplied,
                "{file}"
            );
        }
        for domain in [
            "\"apps.example.com\"",
            r#"{"certificate_contact":"a@example.com"}"#,
            r#"{"domain":"localho.st"}"#,
            r#"{"domain":"*.apps.example.com"}"#,
            r#"{"domain":"Apps.Example.com"}"#,
            r#"{"domain":"https://apps.example.com"}"#,
            r#"{"domain":"192-168-1-20.sslip.io"}"#,
            r#"{"domain":"203.0.113.5"}"#,
            r#"{"domain":"apps.internal"}"#,
            r#"{"domain":"-apps.example.com"}"#,
            r#"{"domain":""}"#,
        ] {
            let file = format!(r#"{{"app_domain":{domain}}}"#);
            assert!(
                matches!(
                    apply(&file, no_queries()).await,
                    SuppliedAppDomain::Refused { .. }
                ),
                "{file}"
            );
        }
        // Reported, not read whole nor taken for a file without a domain.
        assert!(matches!(
            apply(&" ".repeat(1024 * 1024), no_queries()).await,
            SuppliedAppDomain::Failed { .. }
        ));
        let missing = std::path::Path::new("/nonexistent/cloud-oidc.json");
        assert_eq!(
            apply_supplied_app_domain(&config(no_queries()), missing).await,
            SuppliedAppDomain::NotSupplied
        );
    }

    #[tokio::test]
    async fn a_domain_that_cannot_be_saved_is_reported() {
        assert!(matches!(
            apply(
                r#"{"app_domain":{"domain":"k3x9mw.apps.example.com"}}"#,
                no_queries()
            )
            .await,
            SuppliedAppDomain::Failed { .. }
        ));
    }
}
