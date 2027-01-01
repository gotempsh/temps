// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The `preview_domain` Temps Cloud supplies to a server it hosts (ADR-045
//! Amendment 4): when it is written, and how a settings save treats it.

use sea_orm::{EntityTrait, QuerySelect, TransactionTrait};
use temps_entities::settings;

use super::{ConfigService, ConfigServiceError, DEFAULT_LOCAL_DOMAIN};
use crate::public_ingress::{normalize_preview_domain, preview_namespace_conflict, url_host};
use crate::settings_guard::store_settings_document;
use crate::AppSettings;

/// Whether `domain` is one nobody chose: empty, or the local one every
/// installation starts with.
pub fn is_unset_preview_domain(domain: &str) -> bool {
    let domain = normalize_preview_domain(domain);
    domain.is_empty() || domain == DEFAULT_LOCAL_DOMAIN
}

/// The preview domain's counterpart of
/// [`super::rebase_on_cloud_external_url`]: the marker in `settings` is never
/// written and only tells what the caller read. A save whose snapshot predates
/// Cloud's write carries the domain Cloud replaced, which it must not put back,
/// nor the missing certificate contact Cloud may have filled in.
pub fn rebase_on_cloud_app_domain(settings: &mut AppSettings, locked: &AppSettings) {
    let read = std::mem::replace(
        &mut settings.cloud.supplied_preview_domain,
        locked.cloud.supplied_preview_domain.clone(),
    );
    if read == locked.cloud.supplied_preview_domain {
        return;
    }
    if is_unset_preview_domain(&settings.preview_domain)
        || Some(settings.preview_domain.as_str()) == read.as_deref()
    {
        settings.preview_domain = locked.preview_domain.clone();
    }
    keep_certificate_contact(settings, locked);
}

/// Keep the certificate contact where a save made from a document older than
/// Cloud's write would drop it: no certificate is ordered without one.
pub fn keep_certificate_contact(settings: &mut AppSettings, locked: &AppSettings) {
    let email = &mut settings.letsencrypt.email;
    if email.as_deref().is_none_or(|email| email.trim().is_empty()) {
        email.clone_from(&locked.letsencrypt.email);
    }
}

/// What [`ConfigService::apply_cloud_app_domain`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudAppDomain {
    /// Written, over nothing or over what Cloud supplied before.
    Applied {
        previous: Option<String>,
        /// Whether the certificate contact was unset and was written too.
        contact_set: bool,
    },
    /// Already this domain.
    Unchanged,
    /// The operator set another one; it stands.
    OperatorChose,
    /// The public ingress hostname is inside it; nothing is written.
    PublicIngressInside { reason: String },
}

impl ConfigService {
    /// Set `preview_domain` to the domain Temps Cloud points at this server,
    /// unless the operator chose one: only while it is unset, or still what
    /// Cloud supplied before. One locked transaction over the raw document,
    /// like [`Self::apply_cloud_external_url`].
    ///
    /// `certificate_contact` fills `letsencrypt.email` when that is unset:
    /// without a contact no certificate is ordered for the domain. It is
    /// written only together with the domain, so an operator who clears it
    /// later is asked for one of their own.
    pub async fn apply_cloud_app_domain(
        &self,
        domain: &str,
        certificate_contact: Option<&str>,
    ) -> Result<CloudAppDomain, ConfigServiceError> {
        let transaction = self.db.begin().await?;
        let query = settings::Entity::find_by_id(1);
        let query = if self.is_postgres() {
            query.lock_exclusive()
        } else {
            query
        };
        let existing = query.one(&transaction).await?;
        let mut document = existing
            .as_ref()
            .map(|model| model.data.clone())
            .unwrap_or_else(|| AppSettings::default().to_json());
        // From the raw document: parsed, one unreadable section would hide it.
        let ingress_conflict = document
            .get("public_ingress_url")
            .and_then(serde_json::Value::as_str)
            .and_then(url_host)
            .and_then(|host| preview_namespace_conflict(&host, domain));
        let fields =
            document
                .as_object_mut()
                .ok_or(ConfigServiceError::MalformedSettingsSection {
                    section: "settings",
                })?;
        let current = match fields.get("preview_domain") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(value)) if is_unset_preview_domain(value) => None,
            Some(serde_json::Value::String(value)) => Some(value.clone()),
            // Not a value this build wrote: not Cloud's to replace either.
            Some(_) => {
                return Err(ConfigServiceError::MalformedSettingsSection {
                    section: "preview_domain",
                })
            }
        };
        let supplied = section(fields, "cloud")?
            .get("supplied_preview_domain")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        if current.is_some() && current != supplied {
            transaction.rollback().await?;
            return Ok(CloudAppDomain::OperatorChose);
        }
        if current.as_deref() == Some(domain) {
            transaction.rollback().await?;
            return Ok(CloudAppDomain::Unchanged);
        }
        if let Some(conflict) = ingress_conflict {
            transaction.rollback().await?;
            return Ok(CloudAppDomain::PublicIngressInside {
                reason: conflict.to_string(),
            });
        }
        section(fields, "cloud")?.insert(
            "supplied_preview_domain".to_string(),
            serde_json::Value::String(domain.to_string()),
        );
        fields.insert(
            "preview_domain".to_string(),
            serde_json::Value::String(domain.to_string()),
        );
        let mut contact_set = false;
        if let Some(contact) = certificate_contact {
            let letsencrypt = section(fields, "letsencrypt")?;
            let has_contact = letsencrypt
                .get("email")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|email| !email.trim().is_empty());
            if !has_contact {
                letsencrypt.insert(
                    "email".to_string(),
                    serde_json::Value::String(contact.to_string()),
                );
                contact_set = true;
            }
        }
        store_settings_document(&transaction, existing, document).await?;
        transaction.commit().await?;
        self.invalidate_settings_cache().await;
        Ok(CloudAppDomain::Applied {
            previous: current,
            contact_set,
        })
    }
}

/// The object stored under `name`, created when it is absent or `null`.
fn section<'a>(
    fields: &'a mut serde_json::Map<String, serde_json::Value>,
    name: &'static str,
) -> Result<&'a mut serde_json::Map<String, serde_json::Value>, ConfigServiceError> {
    let value = fields.entry(name).or_insert(serde_json::Value::Null);
    if value.is_null() {
        *value = serde_json::Value::Object(serde_json::Map::new());
    }
    value
        .as_object_mut()
        .ok_or(ConfigServiceError::MalformedSettingsSection { section: name })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sea_orm::{DatabaseBackend, MockDatabase};

    use super::super::tests::{settings_row, test_config};
    use super::*;

    const DOMAIN: &str = "k3x9mw.apps.example.com";
    const OLD: &str = "b7t2qd.apps.example.com";
    const CONTACT: &str = "certificates@example.com";

    /// Runs `apply_cloud_app_domain` against a stored row and returns the
    /// outcome with the document it wrote, if it wrote one.
    async fn apply_over(
        edit: impl FnOnce(&mut serde_json::Value),
    ) -> (Result<CloudAppDomain, ConfigServiceError>, Option<String>) {
        let mut row = settings_row("localho.st");
        row.data["rate_limiting"] = serde_json::json!("not-an-object");
        edit(&mut row.data);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![row.clone()], vec![row]])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db.clone());
        let outcome = svc.apply_cloud_app_domain(DOMAIN, Some(CONTACT)).await;
        drop(svc);
        let written = Arc::try_unwrap(db)
            .expect("test should release database connection")
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            // Postgres literals escape the document's quotes.
            .map(|statement| statement.to_string().replace("\\\"", "\""))
            .find(|sql| sql.starts_with("UPDATE "));
        (outcome, written)
    }

    #[tokio::test]
    async fn a_cloud_domain_is_written_only_where_the_operator_chose_none() {
        for (current, supplied, previous) in [
            (serde_json::json!("localho.st"), None, None),
            (serde_json::json!("*.LocalHo.st."), None, None),
            (serde_json::json!(null), None, None),
            (serde_json::json!(" "), None, None),
            // Cleared by the operator after Cloud set it: handed back.
            (serde_json::json!("localho.st"), Some(OLD), None),
            (serde_json::json!(OLD), Some(OLD), Some(OLD.to_string())),
        ] {
            let (outcome, written) = apply_over(|data| {
                data["preview_domain"] = current.clone();
                data["cloud"]["supplied_preview_domain"] = serde_json::json!(supplied);
                data["letsencrypt"]["email"] = serde_json::json!(null);
            })
            .await;
            assert_eq!(
                outcome.expect("applied"),
                CloudAppDomain::Applied {
                    previous,
                    contact_set: true
                },
                "{current}"
            );
            let sql = written.expect("settings update statement");
            for kept in [
                format!(r#""preview_domain":"{DOMAIN}""#),
                format!(r#""supplied_preview_domain":"{DOMAIN}""#),
                format!(r#""email":"{CONTACT}""#),
                "not-an-object".to_string(),
            ] {
                assert!(sql.contains(&kept), "{kept}: {sql}");
            }
        }
    }

    #[tokio::test]
    async fn an_operators_domain_is_never_replaced() {
        for supplied in [None, Some(DOMAIN)] {
            let (outcome, written) = apply_over(|data| {
                data["preview_domain"] = serde_json::json!("apps.example.org");
                data["cloud"]["supplied_preview_domain"] = serde_json::json!(supplied);
            })
            .await;
            assert_eq!(outcome.expect("kept"), CloudAppDomain::OperatorChose);
            assert_eq!(written, None);
        }
        let (outcome, written) = apply_over(|data| {
            data["preview_domain"] = serde_json::json!(DOMAIN);
            data["cloud"]["supplied_preview_domain"] = serde_json::json!(DOMAIN);
            // Cleared since: the operator is asked for their own.
            data["letsencrypt"]["email"] = serde_json::json!(null);
        })
        .await;
        assert_eq!(outcome.expect("unchanged"), CloudAppDomain::Unchanged);
        assert_eq!(written, None);

        let (outcome, written) =
            apply_over(|data| data["preview_domain"] = serde_json::json!(7)).await;
        assert!(matches!(
            outcome,
            Err(ConfigServiceError::MalformedSettingsSection {
                section: "preview_domain"
            })
        ));
        assert_eq!(written, None);
    }

    #[tokio::test]
    async fn an_operators_certificate_contact_is_kept() {
        let (outcome, written) =
            apply_over(|data| data["letsencrypt"]["email"] = serde_json::json!("ops@example.org"))
                .await;
        assert_eq!(
            outcome.expect("applied"),
            CloudAppDomain::Applied {
                previous: None,
                contact_set: false
            }
        );
        let sql = written.expect("settings update statement");
        assert!(sql.contains("ops@example.org"), "{sql}");
        assert!(!sql.contains(CONTACT), "{sql}");
    }

    #[tokio::test]
    async fn a_domain_holding_the_public_ingress_hostname_is_refused() {
        let (outcome, written) = apply_over(|data| {
            data["public_ingress_url"] = serde_json::json!(format!("https://hooks.{DOMAIN}"))
        })
        .await;
        assert!(matches!(
            outcome.expect("refused, not failed"),
            CloudAppDomain::PublicIngressInside { .. }
        ));
        assert_eq!(written, None);
    }

    /// Through the locked write, for the caller that checks nothing itself.
    #[tokio::test]
    async fn a_stored_save_from_before_clouds_write_keeps_domain_and_contact() {
        let mut locked = settings_row(DOMAIN);
        locked.data["cloud"]["supplied_preview_domain"] = serde_json::json!(DOMAIN);
        locked.data["letsencrypt"]["email"] = serde_json::json!(CONTACT);
        let db = MockDatabase::new(DatabaseBackend::Sqlite)
            .append_query_results(vec![vec![locked]; 4])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        let stale = AppSettings::default();
        assert_eq!(stale.letsencrypt.email, None);
        svc.update_settings(stale).await.expect("stale save");
        let saved = svc.get_settings().await.expect("published settings");
        assert_eq!(saved.preview_domain, DOMAIN);
        assert_eq!(saved.letsencrypt.email.as_deref(), Some(CONTACT));
    }

    #[test]
    fn a_save_from_before_clouds_write_does_not_undo_it() {
        let state = |domain: &str, supplied: Option<&str>| {
            let mut settings = AppSettings {
                preview_domain: domain.to_string(),
                ..Default::default()
            };
            settings.cloud.supplied_preview_domain = supplied.map(str::to_string);
            settings
        };
        let own = "apps.example.org";
        for (domain, read, kept) in [
            // Read before Cloud wrote: unset, or Cloud's earlier domain.
            ("localho.st", None, DOMAIN),
            ("", None, DOMAIN),
            (OLD, Some(OLD), DOMAIN),
            // The operator's own choice, made meanwhile, stands.
            (own, None, own),
            (own, Some(OLD), own),
            // Read after: a change, or clearing it, is the caller's.
            ("localho.st", Some(DOMAIN), "localho.st"),
            (own, Some(DOMAIN), own),
        ] {
            let mut settings = state(domain, read);
            rebase_on_cloud_app_domain(&mut settings, &state(DOMAIN, Some(DOMAIN)));
            assert_eq!(settings.preview_domain, kept, "{domain:?} {read:?}");
            assert_eq!(
                settings.cloud.supplied_preview_domain.as_deref(),
                Some(DOMAIN)
            );
        }

        let own_contact = "ops@example.org";
        for (email, read, kept) in [
            (None, None, Some(CONTACT)),
            (Some(" "), Some(OLD), Some(CONTACT)),
            (Some(own_contact), None, Some(own_contact)),
            // Read after Cloud's write: cleared by the caller.
            (None, Some(DOMAIN), None),
        ] {
            let mut locked = state(DOMAIN, Some(DOMAIN));
            locked.letsencrypt.email = Some(CONTACT.to_string());
            let mut settings = state("localho.st", read);
            settings.letsencrypt.email = email.map(str::to_string);
            rebase_on_cloud_app_domain(&mut settings, &locked);
            assert_eq!(
                settings.letsencrypt.email.as_deref(),
                kept,
                "{email:?} {read:?}"
            );
        }
    }
}
