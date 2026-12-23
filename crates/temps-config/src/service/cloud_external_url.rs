// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The `external_url` Temps Cloud supplies to a control plane it hosts
//! (ADR-045 Amendment 3): when it is written, and how a settings save treats it.

use chrono::Utc;
use sea_orm::{ActiveModelTrait, EntityTrait, QuerySelect, Set, TransactionTrait};
use temps_entities::settings;

use super::{ConfigService, ConfigServiceError};
use crate::AppSettings;

/// What Temps Cloud supplied is recorded by
/// [`ConfigService::apply_cloud_external_url`] alone, so the marker in
/// `settings` is never written. It only tells what the caller read: a save
/// whose snapshot predates Cloud's write still carries the marker of then. The
/// `external_url` it read is the one Cloud replaced, so writing it back would
/// undo Cloud's. Only a value that is neither unset nor that earlier one is the
/// caller's choice.
pub fn rebase_on_cloud_external_url(settings: &mut AppSettings, locked: &AppSettings) {
    let read = std::mem::replace(
        &mut settings.cloud.supplied_external_url,
        locked.cloud.supplied_external_url.clone(),
    );
    if read == locked.cloud.supplied_external_url {
        return;
    }
    let chosen = settings
        .external_url
        .as_deref()
        .filter(|url| !url.trim().is_empty() && Some(*url) != read.as_deref());
    if chosen.is_none() {
        settings.external_url = locked.external_url.clone();
    }
}

/// What [`ConfigService::apply_cloud_external_url`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudExternalUrl {
    /// Written, over nothing or over what Cloud supplied before.
    Applied { previous: Option<String> },
    /// Already this address.
    Unchanged,
    /// The operator set another one; it stands.
    OperatorChose,
    /// Something on this instance already answers at the hostname; nothing is
    /// written.
    HostnameInUse {
        hostname: String,
        claimed_by: String,
    },
}

impl ConfigService {
    /// Set `external_url` to the address Temps Cloud serves this control
    /// plane's console under (ADR-045 Amendment 3), unless the operator chose
    /// one: only while it is unset, or still what Cloud supplied before. One locked
    /// transaction over the raw document, like
    /// [`Self::grant_bootstrap_telemetry_consent`] and for the same reason.
    ///
    /// `application_use` is the route table's word on `url`'s hostname
    /// (`RouteTableRefresher::application_serving_host`), or why it has none.
    /// The caller asks first: the table loads on a connection of its own, which
    /// the transaction must not wait for while it holds one. It only matters
    /// when there is an address to write.
    pub async fn apply_cloud_external_url(
        &self,
        url: &str,
        application_use: Result<Option<String>, Box<dyn std::error::Error + Send + Sync>>,
    ) -> Result<CloudExternalUrl, ConfigServiceError> {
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
        let fields =
            document
                .as_object_mut()
                .ok_or(ConfigServiceError::MalformedSettingsSection {
                    section: "settings",
                })?;
        let current = match fields.get("external_url") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(value)) if value.trim().is_empty() => None,
            Some(serde_json::Value::String(value)) => Some(value.clone()),
            // Not a value this build wrote: not Cloud's to replace either.
            Some(_) => {
                return Err(ConfigServiceError::MalformedSettingsSection {
                    section: "external_url",
                })
            }
        };
        let cloud = fields
            .entry("cloud")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if cloud.is_null() {
            *cloud = serde_json::Value::Object(serde_json::Map::new());
        }
        let cloud = cloud
            .as_object_mut()
            .ok_or(ConfigServiceError::MalformedSettingsSection { section: "cloud" })?;
        let supplied = cloud
            .get("supplied_external_url")
            .and_then(serde_json::Value::as_str);
        if current.is_some() && current.as_deref() != supplied {
            transaction.rollback().await?;
            return Ok(CloudExternalUrl::OperatorChose);
        }
        if current.as_deref() == Some(url) {
            transaction.rollback().await?;
            return Ok(CloudExternalUrl::Unchanged);
        }
        // The console host becomes a reserved hostname, so it must be nobody
        // else's: no application's, and no stored record's. Claims of the
        // latter take this lock too.
        let host = url.strip_prefix("https://").unwrap_or(url);
        let claimed_by = match application_use {
            Err(source) => {
                transaction.rollback().await?;
                return Err(ConfigServiceError::HostnameUnverifiable {
                    hostname: host.to_string(),
                    source,
                });
            }
            Ok(Some(application)) => Some(application),
            Ok(None) if self.is_postgres() => {
                temps_entities::status_page_domains::lock_hostname_claim(&transaction, host)
                    .await?;
                Self::hostname_claimed_by_on(&transaction, host)
                    .await?
                    .map(str::to_string)
            }
            Ok(None) => None,
        };
        if let Some(claimed_by) = claimed_by {
            transaction.rollback().await?;
            return Ok(CloudExternalUrl::HostnameInUse {
                hostname: host.to_string(),
                claimed_by,
            });
        }
        cloud.insert(
            "supplied_external_url".to_string(),
            serde_json::Value::String(url.to_string()),
        );
        fields.insert(
            "external_url".to_string(),
            serde_json::Value::String(url.to_string()),
        );
        let now = Utc::now();
        if let Some(model) = existing {
            let mut active: settings::ActiveModel = model.into();
            active.data = Set(document);
            active.updated_at = Set(now);
            active.update(&transaction).await?;
        } else {
            settings::ActiveModel {
                id: Set(1),
                data: Set(document),
                created_at: Set(now),
                updated_at: Set(now),
            }
            .insert(&transaction)
            .await?;
        }
        transaction.commit().await?;
        self.invalidate_settings_cache().await;
        Ok(CloudExternalUrl::Applied { previous: current })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sea_orm::{DatabaseBackend, MockDatabase};

    use super::super::tests::{settings_row, test_config};
    use super::*;

    /// Runs `apply_cloud_external_url` against a stored row and returns the
    /// outcome with the document it wrote, if it wrote one.
    async fn cloud_external_url_over(
        external_url: serde_json::Value,
        supplied: Option<&str>,
        application_use: Result<Option<String>, Box<dyn std::error::Error + Send + Sync>>,
    ) -> (Result<CloudExternalUrl, ConfigServiceError>, Option<String>) {
        let mut row = settings_row("kept.example.com");
        row.data["rate_limiting"] = serde_json::json!("not-an-object");
        row.data["external_url"] = external_url;
        row.data["cloud"]["supplied_external_url"] = serde_json::json!(supplied);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // The row, nothing claiming the hostname, the row written.
                .append_query_results([vec![row.clone()]])
                .append_query_results(vec![
                    Vec::<temps_entities::status_page_domains::Model>::new();
                    4
                ])
                .append_query_results([vec![row]])
                // The hostname claim lock.
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db.clone());
        let outcome = svc
            .apply_cloud_external_url("https://plane.console.example.com", application_use)
            .await;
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

    /// Cloud's address fills an unset setting and replaces only what Cloud
    /// supplied, writing nothing else of the document.
    #[tokio::test]
    async fn a_cloud_external_url_is_written_only_where_the_operator_chose_none() {
        let old = "https://old.console.example.com";
        for (current, supplied, previous) in [
            (serde_json::json!(null), None, None),
            (serde_json::json!("  "), None, None),
            // Cleared by the operator after Cloud set it: handed back.
            (serde_json::json!(null), Some(old), None),
            (serde_json::json!(old), Some(old), Some(old.to_string())),
        ] {
            let (outcome, written) =
                cloud_external_url_over(current.clone(), supplied, Ok(None)).await;
            assert_eq!(
                outcome.expect("applied"),
                CloudExternalUrl::Applied { previous },
                "{current}"
            );
            let sql = written.expect("settings update statement");
            for kept in [
                r#""external_url":"https://plane.console.example.com""#,
                r#""supplied_external_url":"https://plane.console.example.com""#,
                "kept.example.com",
                "not-an-object",
            ] {
                assert!(sql.contains(kept), "{kept}: {sql}");
            }
        }
    }

    /// Every kind of hostname claim is checked, under the lock claims take.
    #[tokio::test]
    async fn a_cloud_external_url_never_takes_a_hostname_in_use() {
        let now = Utc::now();
        let free = Vec::<temps_entities::status_page_domains::Model>::new;
        let route = temps_entities::custom_routes::Model {
            id: 1,
            domain: "plane.console.example.com".to_string(),
            host: "127.0.0.1".to_string(),
            port: 3000,
            created_at: now,
            updated_at: now,
            enabled: true,
            domain_id: None,
            route_type: Default::default(),
        };
        let binding = temps_entities::status_page_domains::Model {
            id: 1,
            status_page_id: Some(1),
            hostname: "plane.console.example.com".to_string(),
            verification_method: "dns".to_string(),
            domain_id: None,
            detached_at: None,
            certificate_operation_until: None,
            created_at: now,
            updated_at: now,
        };
        for claimed_by in ["a custom route", "a status page custom domain"] {
            let mut row = settings_row("kept.example.com");
            row.data["external_url"] = serde_json::json!(null);
            // Project domains, then environment domains, then the claim.
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![row]])
                .append_query_results([free(), free()])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }]);
            let db = if claimed_by == "a custom route" {
                db.append_query_results([vec![route.clone()]])
            } else {
                db.append_query_results([free()])
                    .append_query_results([vec![binding.clone()]])
            };
            let db = Arc::new(db.into_connection());
            let svc = ConfigService::new(test_config(), db.clone());
            assert_eq!(
                svc.apply_cloud_external_url("https://plane.console.example.com", Ok(None))
                    .await
                    .expect("refused, not failed"),
                CloudExternalUrl::HostnameInUse {
                    hostname: "plane.console.example.com".to_string(),
                    claimed_by: claimed_by.to_string(),
                }
            );
            drop(svc);
            let sql: Vec<String> = Arc::try_unwrap(db)
                .expect("test should release database connection")
                .into_transaction_log()
                .iter()
                .flat_map(|transaction| transaction.statements())
                .map(ToString::to_string)
                .collect();
            let lock = sql.iter().position(|sql| sql.contains("hostname-claim:"));
            let check = sql
                .iter()
                .position(|sql| sql.contains("project_custom_domains"));
            assert!(lock.is_some() && lock < check, "{sql:?}");
            assert!(!sql.iter().any(|sql| sql.starts_with("UPDATE ")), "{sql:?}");
        }
    }

    /// A hostname generated for an environment is in no domain record; only
    /// the route table knows it. Not knowing is not "free".
    #[tokio::test]
    async fn a_cloud_external_url_never_takes_an_applications_hostname() {
        let application = "an environment's generated hostname".to_string();
        let (outcome, written) =
            cloud_external_url_over(serde_json::json!(null), None, Ok(Some(application.clone())))
                .await;
        assert_eq!(
            outcome.expect("refused, not failed"),
            CloudExternalUrl::HostnameInUse {
                hostname: "plane.console.example.com".to_string(),
                claimed_by: application.clone(),
            }
        );
        assert_eq!(written, None);

        let unknown = || Err("route load timed out".into());
        let (outcome, written) =
            cloud_external_url_over(serde_json::json!(null), None, unknown()).await;
        let error = outcome.expect_err("not verified");
        for part in ["plane.console.example.com", "route load timed out"] {
            assert!(error.to_string().contains(part), "{error}");
        }
        let source = std::error::Error::source(&error).expect("the route table's own error");
        assert_eq!(source.to_string(), "route load timed out");
        assert_eq!(written, None);

        // With nothing to write, neither answer matters.
        for application_use in [Ok(Some(application)), unknown()] {
            let (outcome, written) = cloud_external_url_over(
                serde_json::json!("https://temps.example.org"),
                None,
                application_use,
            )
            .await;
            assert_eq!(
                outcome.expect("the operator's stands"),
                CloudExternalUrl::OperatorChose
            );
            assert_eq!(written, None);
        }
    }

    #[test]
    fn a_save_from_before_clouds_write_does_not_undo_it() {
        let state = |url: Option<&str>, supplied: Option<&str>| {
            let mut settings = AppSettings {
                external_url: url.map(str::to_string),
                ..Default::default()
            };
            settings.cloud.supplied_external_url = supplied.map(str::to_string);
            settings
        };
        let (old, new) = (
            "https://old.console.example.com",
            "https://new.console.example.com",
        );
        let own = "https://temps.example.org";
        for (url, read, stored, kept) in [
            // Read before Cloud wrote: unset, or Cloud's earlier address.
            (None, None, Some(new), Some(new)),
            (Some(""), None, Some(new), Some(new)),
            (Some(old), Some(old), Some(new), Some(new)),
            // The operator's own choice, made meanwhile, stands.
            (Some(own), None, Some(new), Some(own)),
            (Some(own), Some(old), Some(new), Some(own)),
            // Read after: a change, or clearing it, is the caller's.
            (None, Some(new), Some(new), None),
            (Some(own), Some(new), Some(new), Some(own)),
        ] {
            let mut settings = state(url, read);
            rebase_on_cloud_external_url(&mut settings, &state(stored, stored));
            assert_eq!(settings.external_url.as_deref(), kept, "{url:?} {read:?}");
            assert_eq!(settings.cloud.supplied_external_url.as_deref(), stored);
        }
    }

    #[tokio::test]
    async fn an_operators_external_url_is_never_replaced() {
        let own = "https://temps.example.org";
        for supplied in [None, Some("https://plane.console.example.com")] {
            let (outcome, written) =
                cloud_external_url_over(serde_json::json!(own), supplied, Ok(None)).await;
            assert_eq!(outcome.expect("kept"), CloudExternalUrl::OperatorChose);
            assert!(written.is_none(), "{written:?}");
        }
        let current = "https://plane.console.example.com";
        let (outcome, written) =
            cloud_external_url_over(serde_json::json!(current), Some(current), Ok(None)).await;
        assert_eq!(outcome.expect("unchanged"), CloudExternalUrl::Unchanged);
        assert!(written.is_none(), "{written:?}");

        let (outcome, written) =
            cloud_external_url_over(serde_json::json!(7), None, Ok(None)).await;
        assert!(matches!(
            outcome,
            Err(ConfigServiceError::MalformedSettingsSection {
                section: "external_url"
            })
        ));
        assert!(written.is_none(), "{written:?}");
    }
}
