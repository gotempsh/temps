// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a user's external AI harness has connected to this instance.
//!
//! The console's "Let your AI operate Temps" onboarding mints a dedicated
//! admin key named [`AI_HARNESS_KEY_NAME`] and then waits for the harness to
//! authenticate. The CLI's `temps login` falls back to the browser device
//! flow when it is not handed a usable key, and that flow mints a separate
//! `cli-device:` key: the harness then works, but the dedicated key is never
//! used. Deriving the state here, from the key rows themselves, lets the
//! console recognise that path instead of waiting forever on a key nothing
//! will ever send.
//!
//! The welcome step never creates the dedicated key: it hands the agent a
//! prompt that runs `temps login`, or the Claude app an extension with an MCP
//! key ([`MCP_CLIENT_KEY_PREFIX`]). Without a dedicated key, the most recently
//! used of those agent credentials is what proves an agent connected.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use temps_core::UtcDateTime;
use temps_entities::api_keys;
use utoipa::ToSchema;

/// Name of the dedicated key the AI onboarding page creates.
pub const AI_HARNESS_KEY_NAME: &str = "Temps AI harness";

/// Name prefix of keys minted by the CLI's browser device-login flow
/// (`temps login` without `--api-key`).
pub const CLI_DEVICE_KEY_PREFIX: &str = "cli-device:";

/// Name prefix of keys minted for an MCP client: by `temps mcp add`
/// (`mcp-<client>-<date>`) and by the console for the Claude app extension.
pub const MCP_CLIENT_KEY_PREFIX: &str = "mcp-";

/// Console route where the harness connection is set up.
pub const AI_HARNESS_SETUP_PATH: &str = "/setup/ai";

/// Where the harness onboarding stands for the calling user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AiHarnessState {
    /// No usable dedicated key exists: nothing has been started, or the key
    /// was deactivated or expired before it was ever used.
    Missing,
    /// The dedicated key exists and no credential has proven the harness
    /// connected yet.
    Waiting,
    /// A credential set up for the harness has authenticated a request.
    Connected,
}

/// Which credential proved the harness connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AiHarnessCredentialKind {
    /// The dedicated key the onboarding page created.
    DedicatedKey,
    /// A key minted by a browser-approved `temps login`.
    CliLogin,
    /// A key minted for an MCP client (`temps mcp add`, the Claude app
    /// extension).
    McpClient,
}

/// Which agent credential a key is, by the name its minting flow gives it.
/// `None` for every other key: a key someone created by hand proves nothing.
pub fn agent_credential_kind(name: &str) -> Option<AiHarnessCredentialKind> {
    if name.starts_with(CLI_DEVICE_KEY_PREFIX) {
        Some(AiHarnessCredentialKind::CliLogin)
    } else if name.starts_with(MCP_CLIENT_KEY_PREFIX) {
        Some(AiHarnessCredentialKind::McpClient)
    } else {
        None
    }
}

/// The kind and last use of `candidate` when it is an agent credential that
/// has authenticated a request and still can: active, not expired (an
/// expired key is rejected, so an agent holding it gets 401), account-wide
/// (an agent operating Temps is not confined to one project), minted by an
/// agent flow, and used.
fn used_agent_credential(
    candidate: &api_keys::Model,
) -> Option<(AiHarnessCredentialKind, UtcDateTime)> {
    if !candidate.is_active || candidate.project_id.is_some() || expired(candidate) {
        return None;
    }
    Some((
        agent_credential_kind(&candidate.name)?,
        candidate.last_used_at?,
    ))
}

/// Whether `key` is past its expiry, after which authentication rejects it.
pub(crate) fn expired(key: &api_keys::Model) -> bool {
    key.expires_at
        .is_some_and(|expires_at| expires_at <= Utc::now())
}

/// The credential that authenticated the harness. Never carries the secret,
/// only the identifiers the API-key list already shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AiHarnessCredential {
    pub id: i32,
    pub name: String,
    pub key_prefix: String,
    pub kind: AiHarnessCredentialKind,
    #[schema(value_type = String, format = "date-time", example = "2026-01-01T00:00:00Z")]
    pub last_used_at: UtcDateTime,
}

/// `GET /api-keys/ai-harness/status`: the caller's AI harness connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AiHarnessStatusResponse {
    pub status: AiHarnessState,
    /// The dedicated harness key, when one exists (active or not).
    pub key_id: Option<i32>,
    #[schema(value_type = Option<String>, format = "date-time", example = "2026-01-01T00:00:00Z")]
    pub key_created_at: Option<UtcDateTime>,
    /// Set when `status` is `connected`.
    pub connected_via: Option<AiHarnessCredential>,
    /// Why the status is not `connected`, in words the console can show.
    pub reason: Option<String>,
    /// Console route that resolves `reason`.
    pub setup_path: Option<String>,
}

/// Derive the harness status from the dedicated key and an agent credential
/// (a device-login or MCP-client key; see
/// [`crate::apikey_service::ApiKeyService::ai_harness_status`] for the query
/// that selects it).
///
/// With a dedicated key, only an agent credential created after it counts,
/// so a login from before the setup started cannot finish it. Without one,
/// the agent credential most recently used counts: the welcome step connects
/// agents that way and never creates the dedicated key.
pub fn derive_ai_harness_status(
    harness_key: Option<&api_keys::Model>,
    agent_key: Option<&api_keys::Model>,
) -> AiHarnessStatusResponse {
    let Some(key) = harness_key else {
        // The caller selects the row for one user; there is no dedicated key
        // here to compare its owner against.
        if let Some((agent, (kind, last_used_at))) =
            agent_key.and_then(|agent| used_agent_credential(agent).map(|used| (agent, used)))
        {
            return AiHarnessStatusResponse {
                status: AiHarnessState::Connected,
                key_id: None,
                key_created_at: None,
                connected_via: Some(AiHarnessCredential {
                    id: agent.id,
                    name: agent.name.clone(),
                    key_prefix: agent.key_prefix.clone(),
                    kind,
                    last_used_at,
                }),
                reason: None,
                setup_path: None,
            };
        }
        return AiHarnessStatusResponse {
            status: AiHarnessState::Missing,
            key_id: None,
            key_created_at: None,
            connected_via: None,
            reason: Some(format!(
                "No agent has logged in yet, and no '{AI_HARNESS_KEY_NAME}' API key exists"
            )),
            setup_path: Some(AI_HARNESS_SETUP_PATH.to_string()),
        };
    };

    let missing = |reason: String| AiHarnessStatusResponse {
        status: AiHarnessState::Missing,
        key_id: Some(key.id),
        key_created_at: Some(key.created_at),
        connected_via: None,
        reason: Some(reason),
        setup_path: Some(format!("/settings/keys/{}", key.id)),
    };

    if !key.is_active {
        return missing(format!(
            "The '{AI_HARNESS_KEY_NAME}' API key (id {}) is deactivated; reactivate or delete it",
            key.id
        ));
    }

    let connected = |via: &api_keys::Model, kind, last_used_at| AiHarnessStatusResponse {
        status: AiHarnessState::Connected,
        key_id: Some(key.id),
        key_created_at: Some(key.created_at),
        connected_via: Some(AiHarnessCredential {
            id: via.id,
            name: via.name.clone(),
            key_prefix: via.key_prefix.clone(),
            kind,
            last_used_at,
        }),
        reason: None,
        setup_path: None,
    };

    if !expired(key) {
        if let Some(last_used_at) = key.last_used_at {
            return connected(key, AiHarnessCredentialKind::DedicatedKey, last_used_at);
        }
    }

    // Unused or expired: a later agent credential that still works proves
    // the agent connects, whatever became of the dedicated key. The caller
    // selects this row; re-check the invariants here so a broader query can
    // never turn an unrelated or earlier credential into proof.
    if let Some(agent) =
        agent_key.filter(|agent| agent.user_id == key.user_id && agent.created_at >= key.created_at)
    {
        if let Some((kind, last_used_at)) = used_agent_credential(agent) {
            return connected(agent, kind, last_used_at);
        }
    }

    if expired(key) {
        return missing(if key.last_used_at.is_some() {
            format!(
                "The '{AI_HARNESS_KEY_NAME}' API key (id {}) has expired, so the agent using it is rejected; create a new one",
                key.id
            )
        } else {
            format!(
                "The '{AI_HARNESS_KEY_NAME}' API key (id {}) expired before it was used; delete it and create a new one",
                key.id
            )
        });
    }

    AiHarnessStatusResponse {
        status: AiHarnessState::Waiting,
        key_id: Some(key.id),
        key_created_at: Some(key.created_at),
        connected_via: None,
        reason: Some(format!(
            "The '{AI_HARNESS_KEY_NAME}' API key (id {}) has not authenticated a request yet",
            key.id
        )),
        setup_path: Some(AI_HARNESS_SETUP_PATH.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn key(id: i32, name: &str) -> api_keys::Model {
        let created_at = Utc::now() - Duration::hours(1);
        api_keys::Model {
            allowed_cidrs: None,
            id,
            name: name.to_string(),
            key_hash: format!("hash-{id}"),
            key_prefix: format!("tk_{id:05}"),
            user_id: 7,
            created_by_user_id: None,
            role_type: "admin".to_string(),
            permissions: None,
            is_active: true,
            expires_at: None,
            rotated_at: None,
            last_used_at: None,
            created_at,
            updated_at: created_at,
            service_id: None,
            project_id: None,
            environment_id: None,
            bundle_id: None,
        }
    }

    fn harness() -> api_keys::Model {
        key(1, AI_HARNESS_KEY_NAME)
    }

    fn cli_login_after(harness: &api_keys::Model) -> api_keys::Model {
        let mut cli = key(2, "cli-device:laptop-1767225600");
        cli.created_at = harness.created_at + Duration::minutes(2);
        cli.last_used_at = Some(cli.created_at + Duration::seconds(5));
        cli
    }

    #[test]
    fn no_dedicated_key_is_missing_and_points_at_setup() {
        let status = derive_ai_harness_status(None, None);
        assert_eq!(status.status, AiHarnessState::Missing);
        assert_eq!(status.key_id, None);
        assert_eq!(status.setup_path.as_deref(), Some(AI_HARNESS_SETUP_PATH));
    }

    /// The welcome step connects agents with `temps login` or an MCP key and
    /// never creates the dedicated key.
    #[test]
    fn without_a_dedicated_key_a_used_agent_credential_is_connected() {
        let mut login = key(2, "cli-device:laptop-1767225600");
        login.last_used_at = Some(login.created_at);
        let mut mcp = key(3, "mcp-claude-app-2026-11-25T10-00-00Z");
        mcp.role_type = "reader".to_string();
        mcp.last_used_at = Some(mcp.created_at);

        for (agent, kind) in [
            (login, AiHarnessCredentialKind::CliLogin),
            (mcp, AiHarnessCredentialKind::McpClient),
        ] {
            let status = derive_ai_harness_status(None, Some(&agent));
            assert_eq!(status.status, AiHarnessState::Connected, "{}", agent.name);
            let via = status
                .connected_via
                .expect("connected names its credential");
            assert_eq!(via.kind, kind);
            assert_eq!(via.id, agent.id);
            assert_eq!(status.key_id, None);
            assert_eq!(status.reason, None);
        }
    }

    /// `temps mcp add` keys get the default lifetime; once one expires the agent
    /// holding it gets 401, so it no longer proves a connection.
    #[test]
    fn an_expired_agent_credential_or_dedicated_key_is_not_connected() {
        let mut mcp = key(3, "mcp-claude-app-2026-11-25T10-00-00Z");
        mcp.last_used_at = Some(mcp.created_at);
        mcp.expires_at = Some(Utc::now() - Duration::minutes(1));
        let status = derive_ai_harness_status(None, Some(&mcp));
        assert_eq!(status.status, AiHarnessState::Missing);
        assert_eq!(status.connected_via, None);

        let harness = harness();
        let mut login = cli_login_after(&harness);
        login.expires_at = Some(Utc::now() - Duration::seconds(1));
        let status = derive_ai_harness_status(Some(&harness), Some(&login));
        assert_eq!(status.status, AiHarnessState::Waiting);

        let mut used = harness.clone();
        used.last_used_at = Some(used.created_at);
        used.expires_at = Some(Utc::now() - Duration::seconds(1));
        let status = derive_ai_harness_status(Some(&used), None);
        assert_eq!(status.status, AiHarnessState::Missing);
        assert!(status.reason.as_deref().unwrap_or("").contains("expired"));

        // Not yet expired still counts.
        mcp.expires_at = Some(Utc::now() + Duration::days(30));
        let status = derive_ai_harness_status(None, Some(&mcp));
        assert_eq!(status.status, AiHarnessState::Connected);
    }

    /// A dedicated key used once and then expired does not hide the newer
    /// MCP key the agent connects with now.
    #[test]
    fn an_expired_dedicated_key_gives_way_to_a_later_working_agent_key() {
        let mut used = harness();
        used.last_used_at = Some(used.created_at);
        used.expires_at = Some(Utc::now() - Duration::minutes(1));
        let mut mcp = key(3, "mcp-claude-code-2026-11-26-a1b2c3");
        mcp.created_at = used.created_at + Duration::minutes(10);
        mcp.last_used_at = Some(mcp.created_at + Duration::seconds(5));
        let status = derive_ai_harness_status(Some(&used), Some(&mcp));
        assert_eq!(status.status, AiHarnessState::Connected);
        assert_eq!(status.connected_via.map(|via| via.id), Some(3));

        // One from before the dedicated key still proves nothing.
        mcp.created_at = used.created_at - Duration::minutes(10);
        let status = derive_ai_harness_status(Some(&used), Some(&mcp));
        assert_eq!(status.status, AiHarnessState::Missing);
        assert!(status
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("has expired"));
    }

    #[test]
    fn without_a_dedicated_key_unused_revoked_scoped_or_manual_keys_are_missing() {
        let unused = key(2, "mcp-claude-app-2026-11-25T10-00-00Z");

        let mut revoked = key(3, "cli-device:laptop-1");
        revoked.last_used_at = Some(revoked.created_at);
        revoked.is_active = false;

        let mut scoped = key(4, "mcp-cursor-2026-11-25");
        scoped.last_used_at = Some(scoped.created_at);
        scoped.project_id = Some(4);

        let mut manual = key(5, "ci deploy key");
        manual.last_used_at = Some(manual.created_at);

        for candidate in [unused, revoked, scoped, manual] {
            let status = derive_ai_harness_status(None, Some(&candidate));
            assert_eq!(
                status.status,
                AiHarnessState::Missing,
                "{} must not mark an agent connected",
                candidate.name
            );
        }
    }

    #[test]
    fn mcp_client_key_used_after_the_dedicated_key_counts_as_connected() {
        let key = harness();
        let mut mcp = cli_login_after(&key);
        mcp.name = "mcp-claude-app-2026-11-25T10-00-00Z".to_string();
        let status = derive_ai_harness_status(Some(&key), Some(&mcp));
        assert_eq!(status.status, AiHarnessState::Connected);
        assert_eq!(
            status.connected_via.map(|via| via.kind),
            Some(AiHarnessCredentialKind::McpClient)
        );
    }

    #[test]
    fn agent_credential_kind_follows_the_minting_flow_prefix() {
        assert_eq!(
            agent_credential_kind("cli-device:laptop-1"),
            Some(AiHarnessCredentialKind::CliLogin)
        );
        assert_eq!(
            agent_credential_kind("mcp-claude-desktop-2026-11-25"),
            Some(AiHarnessCredentialKind::McpClient)
        );
        assert_eq!(agent_credential_kind(AI_HARNESS_KEY_NAME), None);
        assert_eq!(agent_credential_kind("my mcp key"), None);
    }

    #[test]
    fn unused_dedicated_key_is_waiting_and_names_the_key() {
        let status = derive_ai_harness_status(Some(&harness()), None);
        assert_eq!(status.status, AiHarnessState::Waiting);
        assert_eq!(status.key_id, Some(1));
        assert!(status.reason.as_deref().is_some_and(|r| r.contains("id 1")));
    }

    #[test]
    fn used_dedicated_key_is_connected_through_itself() {
        let mut key = harness();
        let used = key.created_at + Duration::minutes(1);
        key.last_used_at = Some(used);
        let status = derive_ai_harness_status(Some(&key), None);
        assert_eq!(status.status, AiHarnessState::Connected);
        let via = status
            .connected_via
            .expect("connected names its credential");
        assert_eq!(via.kind, AiHarnessCredentialKind::DedicatedKey);
        assert_eq!(via.id, 1);
        assert_eq!(via.last_used_at, used);
        assert_eq!(status.reason, None);
    }

    #[test]
    fn device_login_used_after_the_dedicated_key_counts_as_connected() {
        let key = harness();
        let cli = cli_login_after(&key);
        let status = derive_ai_harness_status(Some(&key), Some(&cli));
        assert_eq!(status.status, AiHarnessState::Connected);
        let via = status
            .connected_via
            .expect("connected names its credential");
        assert_eq!(via.kind, AiHarnessCredentialKind::CliLogin);
        assert_eq!(via.id, 2);
        assert_eq!(via.key_prefix, "tk_00002");
        assert_eq!(status.key_id, Some(1));
    }

    #[test]
    fn device_login_that_predates_the_dedicated_key_is_not_proof() {
        let key = harness();
        let mut cli = cli_login_after(&key);
        cli.created_at = key.created_at - Duration::days(3);
        let status = derive_ai_harness_status(Some(&key), Some(&cli));
        assert_eq!(status.status, AiHarnessState::Waiting);
    }

    #[test]
    fn unused_revoked_scoped_or_foreign_logins_are_not_proof() {
        let key = harness();
        let unused = cli_login_after(&key);
        let mut unused = unused;
        unused.last_used_at = None;

        let mut revoked = cli_login_after(&key);
        revoked.is_active = false;

        let mut scoped = cli_login_after(&key);
        scoped.project_id = Some(4);

        let mut other_user = cli_login_after(&key);
        other_user.user_id = 8;

        let mut manual = cli_login_after(&key);
        manual.name = "ci deploy key".to_string();

        for candidate in [unused, revoked, scoped, other_user, manual] {
            let status = derive_ai_harness_status(Some(&key), Some(&candidate));
            assert_eq!(
                status.status,
                AiHarnessState::Waiting,
                "{} must not mark the harness connected",
                candidate.name
            );
        }
    }

    #[test]
    fn deactivated_dedicated_key_is_missing_and_links_to_the_key() {
        let mut key = harness();
        key.is_active = false;
        key.last_used_at = Some(key.created_at);
        let status = derive_ai_harness_status(Some(&key), None);
        assert_eq!(status.status, AiHarnessState::Missing);
        assert_eq!(status.key_id, Some(1));
        assert_eq!(status.setup_path.as_deref(), Some("/settings/keys/1"));
    }

    #[test]
    fn dedicated_key_that_expired_unused_is_missing_not_waiting_forever() {
        let mut key = harness();
        key.expires_at = Some(Utc::now() - Duration::minutes(1));
        let status = derive_ai_harness_status(Some(&key), None);
        assert_eq!(status.status, AiHarnessState::Missing);
        assert!(status
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("expired")));
    }

    #[test]
    fn status_serializes_as_snake_case_strings() {
        let key = harness();
        let cli = cli_login_after(&key);
        let json = serde_json::to_value(derive_ai_harness_status(Some(&key), Some(&cli)))
            .expect("status serializes");
        assert_eq!(json["status"], "connected");
        assert_eq!(json["connected_via"]["kind"], "cli_login");
        assert!(json["connected_via"].get("key_hash").is_none());
    }
}
