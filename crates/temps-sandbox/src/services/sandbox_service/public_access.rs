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
        self.write_public_access(public_id_value, caller, |_current, declared| {
            validate(public_id_value, requested.clone(), declared)
        })
        .await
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
        self.write_public_access(public_id_value, caller, |current, declared| {
            let mut rules: Vec<PublicPortRule> = current
                .rules
                .iter()
                .filter(|existing| existing.port != rule.port)
                .cloned()
                .collect();
            rules.push(rule.clone());
            validate(public_id_value, SandboxPublicAccess { rules }, declared)
        })
        .await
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
