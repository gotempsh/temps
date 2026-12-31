// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The audit actor for a command run on the server's own host.
//!
//! `temps reset-admin-password` and its siblings write to the database with
//! the installation's database URL, not through an authenticated session.
//! Whoever ran one had a shell on the host; which person that was is not
//! known, so the audit row carries no user and its payload says so with this
//! actor instead of leaving a reader to guess why the user is missing.

use serde::Serialize;

/// The user agent stored with every audit row a host command writes.
pub const HOST_COMMAND_USER_AGENT: &str = "temps-host-command";

/// What acted, for an audit row no user account is behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostActorKind {
    HostCommand,
}

/// Serialized as the `actor` field of the audit payload:
/// `{"kind":"host_command","command":"temps reset-admin-password"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostCommandActor {
    pub kind: HostActorKind,
    /// The subcommand, as documented. Static on purpose: arguments can carry
    /// passwords and database URLs, so they can never be put here.
    pub command: &'static str,
}

impl HostCommandActor {
    pub const fn new(command: &'static str) -> Self {
        Self {
            kind: HostActorKind::HostCommand,
            command,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The console reads these exact keys (`web/src/lib/host-audit-actor.ts`).
    #[test]
    fn the_actor_names_the_command_and_no_user() {
        assert_eq!(
            serde_json::to_value(HostCommandActor::new("temps api-key")).unwrap(),
            serde_json::json!({ "kind": "host_command", "command": "temps api-key" })
        );
    }
}
