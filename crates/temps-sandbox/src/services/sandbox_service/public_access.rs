// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which parts of a sandbox's preview need no credential.
//!
//! The rules live on the sandbox row, so they survive restarts, pause and
//! resume, and go away with the sandbox. The proxy reads them through its
//! sandbox lookup cache, so a change takes effect within that cache's TTL
//! (30 s). Validation and matching live in
//! [`temps_workload::SandboxPublicAccess`]; this module only persists them.
//!
//! A sandbox that declared its ports (`CreateSandboxRequest::ports`) may
//! only have rules for those ports. One that declared none accepts any
//! port: the ports are not known up front, and a rule only ever affects the
//! address of the port it names.

use super::*;

use temps_workload::{PublicPortRule, SandboxPublicAccess};

/// A sandbox's public-access rules, as a caller reads them back: the row
/// they are on (for the access mode and allow-list reported alongside) and
/// the ports the sandbox declared.
#[derive(Debug, Clone)]
pub struct PublicAccessView {
    pub sandbox: sandboxes::Model,
    /// The ports the sandbox declared at create time. Empty when it
    /// declared none, in which case any port is accepted.
    pub declared_ports: Vec<u16>,
}

impl PublicAccessView {
    /// The rules themselves.
    pub fn access(&self) -> &SandboxPublicAccess {
        &self.sandbox.public_access.0
    }
}

/// The outcome of a public-access write: the view afterwards plus the rules
/// it replaced, for the caller's audit record.
#[derive(Debug, Clone)]
pub struct PublicAccessChange {
    pub previous: SandboxPublicAccess,
    pub view: PublicAccessView,
}

impl SandboxService {
    /// The sandbox's public-access rules, and the ports it declared.
    ///
    /// Read-only, and never wakes the sandbox: reading which paths are
    /// public does not need anything running.
    pub async fn public_access(
        &self,
        public_id_value: &str,
        caller: impl Into<SandboxCaller>,
    ) -> Result<PublicAccessView, SandboxError> {
        let row = self
            .find_accessible(public_id_value, caller, SandboxAction::Read)
            .await?
            .row;
        let declared_ports = ports_from_metadata(row.metadata.as_ref());
        Ok(PublicAccessView {
            sandbox: row,
            declared_ports,
        })
    }

    /// Replace every public-access rule.
    ///
    /// An empty rule list puts the whole sandbox back behind its
    /// `preview_access` mode. The whole list is replaced, so an omitted
    /// rule is removed — that is what makes this call idempotent, and why
    /// [`Self::set_public_port_rule`] exists for changing one port.
    pub async fn set_public_access(
        &self,
        public_id_value: &str,
        caller: impl Into<SandboxCaller>,
        requested: SandboxPublicAccess,
    ) -> Result<PublicAccessChange, SandboxError> {
        let change = self
            .write_public_access(public_id_value, caller, |_current, declared| {
                validate(public_id_value, requested.clone(), declared)
            })
            .await?;
        self.allow_public_port_certificates(&change.view).await;
        Ok(change)
    }

    /// The answer to a rule carries the address of its port, so that port's
    /// hostname may get a certificate, as for [`SandboxService::domain`].
    async fn allow_public_port_certificates(&self, view: &PublicAccessView) {
        for rule in &view.access().rules {
            self.allow_preview_certificate(view.sandbox.id, rule.port)
                .await;
        }
    }

    /// Set one port's rule, leaving every other port's alone.
    ///
    /// Replaces the rule for `rule.port` when there is one, so calling it
    /// twice with the same rule is a no-op rather than a duplicate.
    pub async fn set_public_port_rule(
        &self,
        public_id_value: &str,
        caller: impl Into<SandboxCaller>,
        rule: PublicPortRule,
    ) -> Result<PublicAccessChange, SandboxError> {
        let change = self
            .write_public_access(public_id_value, caller, |current, declared| {
                let mut rules: Vec<PublicPortRule> = current
                    .rules
                    .iter()
                    .filter(|existing| existing.port != rule.port)
                    .cloned()
                    .collect();
                rules.push(rule.clone());
                validate(public_id_value, SandboxPublicAccess { rules }, declared)
            })
            .await?;
        self.allow_public_port_certificates(&change.view).await;
        Ok(change)
    }

    /// Remove one port's rule. Errors when the sandbox has none for that
    /// port, naming the ports it does have rules for.
    pub async fn remove_public_port_rule(
        &self,
        public_id_value: &str,
        caller: impl Into<SandboxCaller>,
        port: u16,
    ) -> Result<PublicAccessChange, SandboxError> {
        self.write_public_access(public_id_value, caller, |current, _declared| {
            if !current.rules.iter().any(|rule| rule.port == port) {
                return Err(SandboxError::PublicAccessRuleNotFound {
                    sandbox_id: public_id_value.to_string(),
                    port,
                    configured_ports: current.rules.iter().map(|rule| rule.port).collect(),
                });
            }
            Ok(SandboxPublicAccess {
                rules: current
                    .rules
                    .iter()
                    .filter(|rule| rule.port != port)
                    .cloned()
                    .collect(),
            })
        })
        .await
    }

    /// Read the row, let `decide` produce the new rules from the current
    /// ones, and write them — all inside one transaction that holds a row
    /// lock on the sandbox.
    ///
    /// The lock is what makes the single-rule calls safe: without it, two
    /// callers opening two different ports at the same time would both read
    /// the old list, each append their own rule and the second write would
    /// drop the first one, with nothing to tell either caller it happened.
    async fn write_public_access<F>(
        &self,
        public_id_value: &str,
        caller: impl Into<SandboxCaller>,
        decide: F,
    ) -> Result<PublicAccessChange, SandboxError>
    where
        F: FnOnce(&SandboxPublicAccess, &[u16]) -> Result<SandboxPublicAccess, SandboxError>,
    {
        // Authorization and existence first, outside the transaction: it
        // may consult the project access checker, which is not this
        // database's business and must not hold a row lock while it runs.
        // No wake: changing which paths are public does not need the
        // sandbox running, and a paused sandbox is exactly when an owner
        // sets this up.
        let authorized = self
            .find_accessible(public_id_value, caller, SandboxAction::Write)
            .await?
            .row;
        ensure_not_agent_run(&authorized)?;

        let txn = self.db.begin().await?;
        let locked = sandboxes::Entity::find_by_id(authorized.id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .filter(|row| row.status != row_status::DESTROYED)
            .ok_or_else(|| SandboxError::NotFound {
                sandbox_id: public_id_value.to_string(),
            })?;
        // A sandbox whose removal has started is not configured further: its
        // files may already be gone, and the rule would never be enforced.
        if locked.status == row_status::REMOVAL_PENDING {
            return Err(SandboxError::InvalidState {
                sandbox_id: public_id_value.to_string(),
                state: locked.status.clone(),
                operation: "change which of its ports and paths are public".into(),
            });
        }
        let declared = ports_from_metadata(locked.metadata.as_ref());
        let previous = locked.public_access.0.clone();
        let next = decide(&previous, &declared)?;
        if next == previous {
            // Nothing to write, nothing to record: the call is idempotent.
            txn.commit().await?;
            return Ok(PublicAccessChange {
                previous,
                view: PublicAccessView {
                    sandbox: locked,
                    declared_ports: declared,
                },
            });
        }
        let changes = sandboxes::ActiveModel {
            id: Set(locked.id),
            public_access: Set(sandboxes::StoredPublicAccess(next.clone())),
            ..Default::default()
        };
        // The row lock is still held, so its status cannot have moved since
        // the read above; the condition is the belt to that braces.
        let updated = row_status::update_when(&txn, changes, Expect::Live)
            .await?
            .ok_or_else(|| SandboxError::NotFound {
                sandbox_id: public_id_value.to_string(),
            })?;
        txn.commit().await?;

        self.record_event(
            updated.id,
            "public_access_changed",
            Some(serde_json::json!({
                "previous": previous,
                "public_access": next,
            })),
        )
        .await;
        Ok(PublicAccessChange {
            previous,
            view: PublicAccessView {
                sandbox: updated,
                declared_ports: declared,
            },
        })
    }
}

/// Validate and canonicalise rules for one sandbox, turning the workload
/// crate's error into this crate's.
fn validate(
    public_id_value: &str,
    requested: SandboxPublicAccess,
    declared_ports: &[u16],
) -> Result<SandboxPublicAccess, SandboxError> {
    requested
        .normalized(declared_ports)
        .map_err(|error| SandboxError::Validation {
            message: format!("public access for sandbox {public_id_value}: {error}"),
        })
}

#[cfg(test)]
mod tests {
    use super::super::tests::{preview_row_for_telemetry, preview_test_service_with_db};
    use super::*;
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase};

    const SANDBOX: &str = "sbx_deadbeef01234567";

    /// A running sandbox owned by user 1 that declared ports 3000 and 8080,
    /// with `rules`.
    fn row(rules: Vec<PublicPortRule>) -> sandboxes::Model {
        sandboxes::Model {
            metadata: Some(serde_json::json!({"ports": [3000, 8080]})),
            public_access: sandboxes::StoredPublicAccess(SandboxPublicAccess { rules }),
            ..preview_row_for_telemetry()
        }
    }

    fn both_ports() -> Vec<PublicPortRule> {
        vec![
            PublicPortRule::paths(3000, &["/api/hook"]),
            PublicPortRule::whole_port(8080),
        ]
    }

    /// The SQL of every statement the service ran, values inlined, with the
    /// quotes inside string literals unescaped so JSON reads as written.
    fn statements(db: Arc<DatabaseConnection>) -> Vec<String> {
        let Ok(db) = Arc::try_unwrap(db) else {
            panic!("the service still holds the connection");
        };
        db.into_transaction_log()
            .into_iter()
            .flat_map(|txn| txn.statements().to_vec())
            .map(|statement| statement.to_string().replace("\\\"", "\""))
            .collect()
    }

    fn the_update(statements: &[String]) -> &str {
        statements
            .iter()
            .find(|sql| sql.starts_with("UPDATE"))
            .map(String::as_str)
            .unwrap_or_else(|| panic!("no UPDATE in {statements:?}"))
    }

    #[tokio::test]
    async fn setting_one_port_keeps_the_other_ports_rule() {
        let written = vec![
            PublicPortRule::paths(3000, &["/api/events/*"]),
            PublicPortRule::whole_port(8080),
        ];
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // find_accessible, the locked read, the write.
                .append_query_results([
                    vec![row(both_ports())],
                    vec![row(both_ports())],
                    vec![row(written)],
                ])
                .into_connection(),
        );
        let service = preview_test_service_with_db(db.clone());
        let change = service
            .set_public_port_rule(SANDBOX, 1, PublicPortRule::paths(3000, &["/api/events/*"]))
            .await
            .expect("the owner may change a rule");
        assert_eq!(change.previous.rules, both_ports());
        drop(service);

        let statements = statements(db);
        let update = the_update(&statements);
        // Port 3000's paths are replaced; port 8080's rule is untouched.
        assert!(update.contains("/api/events/*"), "{update}");
        assert!(!update.contains("/api/hook"), "{update}");
        assert!(update.contains(r#"{"port":8080}"#), "{update}");
    }

    #[tokio::test]
    async fn removing_one_port_keeps_the_other_ports_rule() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([
                    vec![row(both_ports())],
                    vec![row(both_ports())],
                    vec![row(vec![PublicPortRule::whole_port(8080)])],
                ])
                .into_connection(),
        );
        let service = preview_test_service_with_db(db.clone());
        service
            .remove_public_port_rule(SANDBOX, 1, 3000)
            .await
            .expect("the owner may remove a rule");
        drop(service);

        let statements = statements(db);
        let update = the_update(&statements);
        assert!(update.contains(r#"{"rules":[{"port":8080}]}"#), "{update}");
        assert!(!update.contains(r#""port":3000"#), "{update}");
    }

    #[tokio::test]
    async fn a_failed_write_is_reported_and_records_nothing() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![row(both_ports())], vec![row(both_ports())]])
                .append_query_errors([DbErr::Custom("connection reset".into())])
                .into_connection(),
        );
        let service = preview_test_service_with_db(db.clone());
        let error = service
            .set_public_port_rule(SANDBOX, 1, PublicPortRule::whole_port(3000))
            .await
            .expect_err("the write failed");
        assert!(
            matches!(error, SandboxError::Database(_)),
            "the database error is surfaced, not swallowed: {error:?}"
        );
        drop(service);

        // The transaction was never committed, and the change was not
        // recorded as if it had happened.
        let statements = statements(db);
        assert!(
            !statements.iter().any(|sql| sql.contains("sandbox_events")),
            "{statements:?}"
        );
    }
}
