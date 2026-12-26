// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Every place the database keeps a value [`EncryptionService`] sealed.
//!
//! One key protects these values, and a stored value does not say which key
//! sealed it. Anything that has to visit all of them (checking that a key opens
//! an installation's data, or replacing the key) therefore needs a list that is
//! complete. This is that list, and three tests keep it so:
//!
//! - `call_sites_tests` fails when a source file seals a value and is not
//!   accounted for, and when nothing writes a column listed here;
//! - `encrypted_columns_tests` in `temps-migrations` compares the list with the
//!   migrated schema: a column that no longer exists, and a column whose name
//!   says it holds a secret but that is neither here nor in [`NOT_ENCRYPTED`],
//!   both fail;
//! - the same file checks that every column can be addressed by primary key.
//!
//! When you add a column: seal it with `EncryptionService`, add it to
//! [`ENCRYPTED_COLUMNS`], and the tests tell you what else is missing.
//!
//! [`EncryptionService`]: super::EncryptionService

use serde_json::Value;

use super::keys::KeyPurpose;

/// A column that holds sealed values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncryptedColumn {
    pub table: &'static str,
    pub column: &'static str,
    pub placement: Placement,
    pub binding: Binding,
    /// Which data key seals it. A [`JsonField`] can differ.
    pub purpose: KeyPurpose,
}

impl EncryptedColumn {
    const fn sealed_for(self, purpose: KeyPurpose) -> Self {
        Self { purpose, ..self }
    }

    /// The purposes of the values in this column.
    pub fn purposes(&self) -> Vec<KeyPurpose> {
        match self.placement {
            Placement::Whole(_) | Placement::WhenTrue(_) => vec![self.purpose],
            Placement::Json(fields) => fields
                .iter()
                .map(|field| field.purpose.unwrap_or(self.purpose))
                .collect(),
        }
    }
}

/// Where in the column the sealed value is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// The column is the value.
    Whole(Form),
    /// The column is the sealed value in rows where this boolean column is
    /// true, and plain in the others.
    WhenTrue(&'static str),
    /// The values are inside a JSON document.
    Json(&'static [JsonField]),
}

/// How a sealed value is told apart from a plain one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// Always sealed: a value that does not open is damaged, or was sealed
    /// with another key.
    Sealed,
    /// Sealed behind this marker. A value without it was written before the
    /// column was encrypted, and is plain.
    Marked(&'static str),
    /// Some writers seal it and others do not, and nothing in the value says
    /// which: a value that does not open may be plain.
    SealedOrPlain,
}

/// A sealed string inside a JSON document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonField {
    /// Object keys from the root. [`ANY_KEY`] stands for every key, and an
    /// empty path for the document itself.
    pub path: &'static [&'static str],
    pub form: Form,
    /// Which data key seals it, when that is not the column's.
    pub purpose: Option<KeyPurpose>,
}

/// Matches every key of an object in [`JsonField::path`].
pub const ANY_KEY: &str = "*";

/// What the value is tied to besides the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binding {
    /// Only the key is needed to open it.
    KeyOnly,
    /// A project's data key, bound to the row's `project_id` and `id`
    /// ([`super::project_keys::project_key_binding`]).
    ProjectKey,
    /// Sealed with associated data its owner computes from the row
    /// (`encrypt_with_aad`): only the owning crate can open or replace it.
    Row(&'static str),
}

const fn whole(table: &'static str, column: &'static str) -> EncryptedColumn {
    EncryptedColumn {
        table,
        column,
        placement: Placement::Whole(Form::Sealed),
        binding: Binding::KeyOnly,
        purpose: KeyPurpose::ProviderCredentials,
    }
}

const fn placed(
    table: &'static str,
    column: &'static str,
    placement: Placement,
) -> EncryptedColumn {
    EncryptedColumn {
        table,
        column,
        placement,
        binding: Binding::KeyOnly,
        purpose: KeyPurpose::ProviderCredentials,
    }
}

const fn bound(
    table: &'static str,
    column: &'static str,
    associated_data: &'static str,
) -> EncryptedColumn {
    EncryptedColumn {
        table,
        column,
        placement: Placement::Whole(Form::Sealed),
        binding: Binding::Row(associated_data),
        purpose: KeyPurpose::EnvironmentSecrets,
    }
}

const fn field(path: &'static [&'static str]) -> JsonField {
    JsonField {
        path,
        form: Form::Sealed,
        purpose: None,
    }
}

const AGENT_CONFIG: Placement = Placement::Json(&[JsonField {
    path: &[],
    form: Form::Marked("temps-encrypted-agent-config-v1:"),
    purpose: None,
}]);

const WORKFLOW_PAYLOAD: &str = "run, step and field of the payload; a value starting with `pk1:` \
                                is sealed with its project's key (`workflow_project_keys`) instead";

const WORKFLOW_DEV_MESSAGE: &str = "environment, request and direction of the message";

/// Every encrypted column, by table.
pub const ENCRYPTED_COLUMNS: &[EncryptedColumn] = &[
    whole("access_services", "credential_encrypted"),
    whole("agent_secrets", "encrypted_value").sealed_for(KeyPurpose::EnvironmentSecrets),
    whole("ai_gateway_objects", "byok_key_encrypted"),
    placed(
        "ai_pending_actions",
        "params",
        Placement::Json(&[field(&["__temps_encrypted_v1"])]),
    ),
    whole("ai_provider_keys", "api_key_encrypted"),
    whole("ai_secret_slots", "ciphertext"),
    whole("analytics_identity_salts", "salt"),
    whole("approval_requests", "request_body_encrypted"),
    whole("approval_requests", "sealed_details_encrypted"),
    whole("ci_build_executor", "config_encrypted"),
    whole("ci_builds", "executor_encrypted"),
    whole("ci_builds", "spec_encrypted"),
    // Sealed despite its name, until the CLI collects it.
    whole("cli_login_sessions", "api_key_plaintext"),
    whole("cloudflare_access_providers", "api_token_encrypted"),
    whole("delivery_profiles", "bunny_api_key_encrypted"),
    placed(
        "deployment_jobs",
        "job_config",
        Placement::Json(&[
            field(&["build_args_encrypted"]),
            field(&["environment_variables_encrypted"]),
            field(&["environment_vars_encrypted"]),
            field(&["remote_environment_variables_encrypted"]),
            field(&["secrets_encrypted"]),
        ]),
    )
    .sealed_for(KeyPurpose::EnvironmentSecrets),
    whole("deployment_tokens", "encrypted_token"),
    whole("dns_providers", "credentials"),
    whole("domains", "private_key").sealed_for(KeyPurpose::Certificates),
    whole("email_providers", "credentials"),
    placed("env_vars", "value", Placement::WhenTrue("is_encrypted"))
        .sealed_for(KeyPurpose::EnvironmentSecrets),
    whole("environment_postgres_logins", "password_encrypted"),
    whole("external_service_tls", "private_key_encrypted").sealed_for(KeyPurpose::Certificates),
    whole("external_services", "config"),
    whole("gate_keys", "private_key_encrypted").sealed_for(KeyPurpose::NodeCredentials),
    whole("git_provider_connections", "access_token"),
    whole("git_provider_connections", "refresh_token"),
    // A sealed and a plain token are both read.
    placed(
        "git_providers",
        "auth_config",
        Placement::Json(&[JsonField {
            path: &["token"],
            form: Form::SealedOrPlain,
            purpose: None,
        }]),
    ),
    placed(
        "git_providers",
        "webhook_secret",
        Placement::Whole(Form::SealedOrPlain),
    ),
    whole("http_checks", "encrypted_credential"),
    whole("http_checks", "encrypted_spec"),
    whole("ingress_connectors", "secret_encrypted"),
    placed(
        "ingress_connectors",
        "settings",
        Placement::Json(&[field(&["setup_secrets"])]),
    ),
    whole(
        "managed_service_certificate_authorities",
        "private_key_encrypted",
    )
    .sealed_for(KeyPurpose::Certificates),
    whole("node_pairings", "secret_encrypted").sealed_for(KeyPurpose::NodeCredentials),
    whole("nodes", "token_encrypted").sealed_for(KeyPurpose::NodeCredentials),
    whole("notification_providers", "config"),
    whole("oidc_providers", "client_secret_encrypted"),
    whole("project_agents", "api_key_encrypted"),
    placed("project_agents", "mcp_servers_config", AGENT_CONFIG),
    placed("project_agents", "tools_config", AGENT_CONFIG),
    whole("project_dsns", "forward_dsn_encrypted"),
    whole("project_group_env_vars", "value").sealed_for(KeyPurpose::EnvironmentSecrets),
    placed(
        "project_mcp_definitions",
        "config",
        Placement::Json(&[
            JsonField {
                path: &["env", ANY_KEY],
                form: Form::Marked("temps-encrypted-v1:"),
                purpose: None,
            },
            JsonField {
                path: &["headers", ANY_KEY],
                form: Form::Marked("temps-encrypted-v1:"),
                purpose: None,
            },
        ]),
    ),
    whole("project_postgres_logins", "password_encrypted"),
    whole("projects", "bitbucket_webhook_token"),
    whole("projects", "generic_webhook_token"),
    whole("projects", "gitea_webhook_signing_token"),
    whole("projects", "github_webhook_signing_token"),
    whole("projects", "gitlab_webhook_signing_token"),
    whole("registry_logins", "password_encrypted"),
    whole("restore_runs", "restored_login_encrypted"),
    whole("revenue_integrations", "webhook_signing_secret_encrypted"),
    whole("s3_sources", "access_key_id"),
    whole("s3_sources", "secret_key"),
    whole("s3_sources", "session_token"),
    whole("sandbox_access_authorities", "ca_key_encrypted").sealed_for(KeyPurpose::Certificates),
    whole("sandbox_access_authorities", "session_key_encrypted")
        .sealed_for(KeyPurpose::Certificates),
    whole("sandbox_access_authorities", "snapshot_key_encrypted")
        .sealed_for(KeyPurpose::Certificates),
    whole("secrets", "value").sealed_for(KeyPurpose::EnvironmentSecrets),
    placed(
        "settings",
        "data",
        Placement::Json(&[
            field(&["agent_sandbox", "api_key_encrypted"]),
            field(&[
                "agent_sandbox",
                "providers",
                ANY_KEY,
                "credentials_encrypted",
            ]),
            field(&["geo", "maxmind_license_key_encrypted"]),
            JsonField {
                path: &["multi_node", "cluster_ca_key_encrypted"],
                form: Form::Sealed,
                purpose: Some(KeyPurpose::Certificates),
            },
            field(&["otel_ingest", "s3_archive", "access_key_encrypted"]),
            field(&["otel_ingest", "s3_archive", "secret_key_encrypted"]),
        ]),
    ),
    whole("stateless_cloud_link_state", "ciphertext"),
    whole("stateless_control_plane", "secret_verifier"),
    whole("status_monitors", "request_encrypted"),
    whole("status_page_webhooks", "secret_encrypted"),
    whole("template_instantiations", "secrets").sealed_for(KeyPurpose::EnvironmentSecrets),
    whole("tls_acme_certificates", "private_key").sealed_for(KeyPurpose::Certificates),
    placed(
        "users",
        "mfa_secret",
        Placement::Whole(Form::Marked("enc:v1:")),
    ),
    whole("webhooks", "secret"),
    bound(
        "workflow_dev_requests",
        "request_encrypted",
        WORKFLOW_DEV_MESSAGE,
    ),
    bound(
        "workflow_dev_requests",
        "response_encrypted",
        WORKFLOW_DEV_MESSAGE,
    ),
    bound("workflow_events", "payload_encrypted", WORKFLOW_PAYLOAD),
    EncryptedColumn {
        table: "workflow_project_keys",
        column: "wrapped_key",
        placement: Placement::Whole(Form::Sealed),
        binding: Binding::ProjectKey,
        purpose: KeyPurpose::EnvironmentSecrets,
    },
    bound("workflow_runs", "error_encrypted", WORKFLOW_PAYLOAD),
    bound("workflow_runs", "input_encrypted", WORKFLOW_PAYLOAD),
    bound("workflow_runs", "output_encrypted", WORKFLOW_PAYLOAD),
    bound("workflow_steps", "error_encrypted", WORKFLOW_PAYLOAD),
    bound("workflow_steps", "result_encrypted", WORKFLOW_PAYLOAD),
    // Written by releases before previews had their own access page.
    whole("workspace_sessions", "preview_password_encrypted"),
];

/// Sealed values kept outside the database, which a list of columns cannot
/// cover.
pub const OUTSIDE_THE_DATABASE: &[&str] = &[
    "the cloud link state file in the data directory (`temps-cloud-client`); a stateless control \
     plane keeps it in `stateless_cloud_link_state` instead",
    "workflow payloads over the inline limit, in blob storage under `workflow_runs.*_blob_key` \
     and `workflow_steps.result_blob_key`, bound like the inline ones",
];

/// Why a column whose name suggests a secret is not in [`ENCRYPTED_COLUMNS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotEncrypted {
    /// A hash, or the visible start or hint of a value.
    Derived,
    /// Compared with what a client presents or handed to it, so it is stored
    /// as it is.
    Presented,
    /// Not a secret: a state, an identifier, a public challenge.
    NotSecret,
    /// A data key, sealed by a key provider (`super::keys`): replaced together
    /// with the installation key, not with the values.
    DataKey,
}

/// Columns whose name says they hold a secret and that hold no sealed value.
pub const NOT_ENCRYPTED: &[(&str, &str, NotEncrypted)] = &[
    ("access_sessions", "agent_token_hash", NotEncrypted::Derived),
    ("acme_orders", "token", NotEncrypted::NotSecret),
    ("agent_secrets", "secret_type", NotEncrypted::NotSecret),
    (
        "ai_gateway_objects",
        "credential_scope",
        NotEncrypted::NotSecret,
    ),
    (
        "autofix_incidents",
        "owner_api_key_source",
        NotEncrypted::NotSecret,
    ),
    ("deployment_tokens", "token_hash", NotEncrypted::Derived),
    ("deployment_tokens", "token_prefix", NotEncrypted::Derived),
    ("domains", "dns_challenge_token", NotEncrypted::NotSecret),
    ("domains", "http_challenge_token", NotEncrypted::NotSecret),
    (
        "encryption_data_key_wraps",
        "wrapped_key",
        NotEncrypted::DataKey,
    ),
    (
        "environments",
        "credential_delivery",
        NotEncrypted::NotSecret,
    ),
    ("feature_flags", "salt", NotEncrypted::NotSecret),
    ("http_checks", "lease_token", NotEncrypted::NotSecret),
    (
        "node_enrollment_tokens",
        "token_hash",
        NotEncrypted::Derived,
    ),
    ("nodes", "token_hash", NotEncrypted::Derived),
    (
        "oidc_login_states",
        "pkce_verifier",
        NotEncrypted::Presented,
    ),
    (
        "project_autofix_settings",
        "owner_api_key_source",
        NotEncrypted::NotSecret,
    ),
    ("project_agents", "webhook_token", NotEncrypted::Presented),
    ("project_dsns", "secret_key", NotEncrypted::Presented),
    ("projects", "instantiation_token", NotEncrypted::NotSecret),
    ("restore_runs", "resume_token", NotEncrypted::NotSecret),
    (
        "revenue_integrations",
        "webhook_path_token",
        NotEncrypted::Presented,
    ),
    ("s3_sources", "worker_credentials", NotEncrypted::NotSecret),
    ("sandboxes", "preview_password_hash", NotEncrypted::Derived),
    ("sandboxes", "preview_password_hint", NotEncrypted::Derived),
    ("sessions", "session_token", NotEncrypted::Presented),
    ("shield_bypass_tokens", "token_hash", NotEncrypted::Derived),
    (
        "status_page_subscribers",
        "confirm_token_hash",
        NotEncrypted::Derived,
    ),
    (
        "status_page_subscribers",
        "unsubscribe_token_hash",
        NotEncrypted::Derived,
    ),
    ("status_pages", "password_hash", NotEncrypted::Derived),
    (
        "template_instantiations",
        "claim_token",
        NotEncrypted::NotSecret,
    ),
    ("users", "email_verification_token", NotEncrypted::Presented),
    ("users", "mfa_recovery_codes", NotEncrypted::Derived),
    ("users", "password_hash", NotEncrypted::Derived),
    ("users", "password_reset_token", NotEncrypted::Presented),
    ("workflow_credentials", "token_hash", NotEncrypted::Derived),
    (
        "workflow_credentials",
        "token_prefix",
        NotEncrypted::Derived,
    ),
    (
        "workspace_sessions",
        "preview_password_hash",
        NotEncrypted::Derived,
    ),
    (
        "workspace_sessions",
        "preview_password_hint",
        NotEncrypted::Derived,
    ),
];

impl Form {
    /// The part of `value` that was sealed, or `None` when the value is empty
    /// or known to be plain.
    pub fn sealed_part<'a>(&self, value: &'a str) -> Option<&'a str> {
        let sealed = match self {
            Form::Sealed | Form::SealedOrPlain => value,
            Form::Marked(marker) => value.strip_prefix(marker)?,
        };
        (!sealed.is_empty()).then_some(sealed)
    }
}

impl JsonField {
    /// The sealed values this field has in `document`, without their marker.
    pub fn sealed<'a>(&self, document: &'a Value) -> Vec<&'a str> {
        let mut reached = vec![document];
        for key in self.path {
            reached = reached
                .into_iter()
                .filter_map(Value::as_object)
                .flat_map(|object| {
                    object
                        .iter()
                        .filter(|(name, _)| *key == ANY_KEY || name.as_str() == *key)
                        .map(|(_, value)| value)
                })
                .collect();
        }
        reached
            .into_iter()
            .filter_map(Value::as_str)
            .filter_map(|value| self.form.sealed_part(value))
            .collect()
    }
}

#[cfg(test)]
mod call_sites_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn a_column_is_listed_once_and_never_on_both_lists() {
        let mut seen = BTreeSet::new();
        for column in ENCRYPTED_COLUMNS {
            assert!(
                seen.insert((column.table, column.column)),
                "{}.{} is listed twice",
                column.table,
                column.column
            );
        }
        for (table, column, _) in NOT_ENCRYPTED {
            assert!(
                seen.insert((table, column)),
                "{table}.{column} is listed twice, or as both encrypted and not"
            );
        }
    }

    #[test]
    fn a_json_field_finds_every_value_it_names() {
        let settings = serde_json::json!({
            "agent_sandbox": { "providers": {
                "one": { "credentials_encrypted": "sealed-one" },
                "two": { "credentials_encrypted": "sealed-two" },
                "unset": { "credentials_encrypted": null },
                "blank": { "credentials_encrypted": "" },
            }},
        });
        let providers = field(&[
            "agent_sandbox",
            "providers",
            ANY_KEY,
            "credentials_encrypted",
        ]);
        assert_eq!(providers.sealed(&settings), ["sealed-one", "sealed-two"]);
        assert!(field(&["geo", "maxmind_license_key_encrypted"])
            .sealed(&settings)
            .is_empty());
    }

    #[test]
    fn a_marked_field_leaves_plain_values_of_an_older_release_alone() {
        let config = serde_json::json!({
            "env": { "NEW": "temps-encrypted-v1:sealed", "OLD": "plain" },
        });
        let env = JsonField {
            path: &["env", ANY_KEY],
            form: Form::Marked("temps-encrypted-v1:"),
            purpose: None,
        };
        assert_eq!(env.sealed(&config), ["sealed"]);

        let whole_document = JsonField {
            path: &[],
            form: Form::Marked("temps-encrypted-agent-config-v1:"),
            purpose: None,
        };
        let sealed = serde_json::json!("temps-encrypted-agent-config-v1:sealed");
        assert_eq!(whole_document.sealed(&sealed), ["sealed"]);
        assert!(whole_document.sealed(&config).is_empty());
    }
}
