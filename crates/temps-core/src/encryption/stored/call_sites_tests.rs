// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Every source file that seals a value says where the value is stored, so a
//! column with an unremarkable name cannot stay out of the registry.

use super::{Binding, Placement, ENCRYPTED_COLUMNS};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The columns each file writes sealed values to, as `table.column`.
const WRITERS: &[(&str, &[&str])] = &[
    (
        "temps-ai-agents/src/handlers/ai_provider_login.rs",
        &["settings.data"],
    ),
    (
        "temps-ai-agents/src/handlers/ai_providers.rs",
        &["settings.data"],
    ),
    (
        "temps-ai-agents/src/handlers/trigger.rs",
        &["settings.data"],
    ),
    (
        "temps-ai-agents/src/services/config_service.rs",
        &[
            "project_agents.api_key_encrypted",
            "project_agents.mcp_servers_config",
            "project_agents.tools_config",
        ],
    ),
    (
        "temps-ai-agents/src/services/definition_service.rs",
        &["project_mcp_definitions.config"],
    ),
    (
        "temps-ai-agents/src/services/secret_service.rs",
        &["agent_secrets.encrypted_value"],
    ),
    (
        "temps-ai-chat/src/secret_slots.rs",
        &["ai_secret_slots.ciphertext"],
    ),
    (
        "temps-ai-chat/src/sensitive.rs",
        &["ai_pending_actions.params"],
    ),
    (
        "temps-ai-gateway/src/services/provider_key_service.rs",
        &[
            "ai_gateway_objects.byok_key_encrypted",
            "ai_provider_keys.api_key_encrypted",
        ],
    ),
    (
        "temps-analytics/src/cookieless.rs",
        &["analytics_identity_salts.salt"],
    ),
    (
        "temps-auth/src/approvals/service/mod.rs",
        &[
            "approval_requests.request_body_encrypted",
            "approval_requests.sealed_details_encrypted",
        ],
    ),
    (
        "temps-auth/src/cli_device_handler.rs",
        &["cli_login_sessions.api_key_plaintext"],
    ),
    ("temps-auth/src/mfa_guard.rs", &["users.mfa_secret"]),
    (
        "temps-auth/src/oidc_service.rs",
        &["oidc_providers.client_secret_encrypted"],
    ),
    (
        "temps-auth/src/oidc_service/provider_change.rs",
        &["oidc_providers.client_secret_encrypted"],
    ),
    (
        "temps-backup/src/services/backup/s3_sources.rs",
        &["s3_sources.access_key_id", "s3_sources.secret_key"],
    ),
    (
        "temps-backup/src/services/restore.rs",
        &[
            "external_services.config",
            "restore_runs.restored_login_encrypted",
        ],
    ),
    (
        "temps-ci-tokens/src/services/ci_dispatch.rs",
        &[
            "ci_build_executor.config_encrypted",
            "ci_builds.executor_encrypted",
            "ci_builds.spec_encrypted",
        ],
    ),
    (
        "temps-ci-tokens/src/services/deployment_token_service/mod.rs",
        &["deployment_tokens.encrypted_token"],
    ),
    ("temps-cli/src/commands/domain.rs", &["domains.private_key"]),
    (
        "temps-cli/src/commands/serve/stateless.rs",
        &["stateless_control_plane.secret_verifier"],
    ),
    (
        "temps-cli/src/commands/setup.rs",
        &[
            "dns_providers.credentials",
            "domains.private_key",
            "git_provider_connections.access_token",
            "git_providers.auth_config",
            "git_providers.webhook_secret",
        ],
    ),
    (
        "temps-cloud-client/src/state.rs",
        &["stateless_cloud_link_state.ciphertext"],
    ),
    ("temps-config/src/app_settings/mod.rs", &["settings.data"]),
    (
        "temps-config/src/app_settings/otel_backup.rs",
        &["settings.data"],
    ),
    ("temps-config/src/cluster_ca.rs", &["settings.data"]),
    (
        "temps-deployments/src/services/sensitive_envelope.rs",
        &["deployment_jobs.job_config"],
    ),
    (
        "temps-dns/src/services/domain_delivery.rs",
        &["delivery_profiles.bunny_api_key_encrypted"],
    ),
    (
        "temps-dns/src/services/provider_service.rs",
        &["dns_providers.credentials"],
    ),
    (
        "temps-domains/src/domain_service.rs",
        &["domains.private_key", "tls_acme_certificates.private_key"],
    ),
    (
        "temps-domains/src/tls/repository.rs",
        &["domains.private_key"],
    ),
    (
        "temps-email/src/services/provider_service.rs",
        &["email_providers.credentials"],
    ),
    (
        "temps-entities/src/s3_sources.rs",
        &[
            "s3_sources.access_key_id",
            "s3_sources.secret_key",
            "s3_sources.session_token",
        ],
    ),
    (
        "temps-environments/src/services/env_var_encryption_backfill.rs",
        &["env_vars.value"],
    ),
    (
        "temps-environments/src/services/env_var_service.rs",
        &["env_vars.value"],
    ),
    (
        "temps-environments/src/services/secret_service/mod.rs",
        &["secrets.value"],
    ),
    (
        "temps-error-tracking/src/sentry/forwarding/settings.rs",
        &["project_dsns.forward_dsn_encrypted"],
    ),
    (
        "temps-git/src/services/git_provider_manager/connections.rs",
        &[
            "git_provider_connections.access_token",
            "git_provider_connections.refresh_token",
        ],
    ),
    (
        "temps-git/src/services/git_provider_manager/providers.rs",
        &[
            "git_provider_connections.access_token",
            "git_providers.webhook_secret",
        ],
    ),
    (
        "temps-git/src/services/git_provider_manager/reauthorize.rs",
        &[
            "git_provider_connections.access_token",
            "git_provider_connections.refresh_token",
        ],
    ),
    (
        "temps-git/src/services/git_provider_manager/tokens.rs",
        &[
            "git_provider_connections.access_token",
            "git_provider_connections.refresh_token",
        ],
    ),
    (
        "temps-git/src/services/host_import.rs",
        &["git_provider_connections.access_token"],
    ),
    (
        "temps-ingress/src/reachability/access_service.rs",
        &["cloudflare_access_providers.api_token_encrypted"],
    ),
    (
        "temps-ingress/src/service.rs",
        &[
            "ingress_connectors.secret_encrypted",
            "ingress_connectors.settings",
        ],
    ),
    (
        "temps-ingress/src/service/ensure.rs",
        &["ingress_connectors.secret_encrypted"],
    ),
    (
        "temps-monitoring/src/http_checks/automatic.rs",
        &["http_checks.encrypted_spec"],
    ),
    (
        "temps-monitoring/src/http_checks/mod.rs",
        &[
            "http_checks.encrypted_credential",
            "http_checks.encrypted_spec",
        ],
    ),
    (
        "temps-nodes/src/handlers/nodes.rs",
        &["nodes.token_encrypted"],
    ),
    (
        "temps-nodes/src/services/node_pairing_admin.rs",
        &["node_pairings.secret_encrypted"],
    ),
    (
        "temps-notifications/src/services.rs",
        &["notification_providers.config"],
    ),
    ("temps-otel/src/plugin.rs", &["settings.data"]),
    (
        "temps-project-groups/src/env_vars.rs",
        &["project_group_env_vars.value"],
    ),
    (
        "temps-project-groups/src/instantiation.rs",
        &["template_instantiations.secrets"],
    ),
    (
        "temps-projects/src/services/env_vars.rs",
        &["env_vars.value"],
    ),
    (
        "temps-projects/src/services/project/templates.rs",
        &["env_vars.value"],
    ),
    (
        "temps-projects/src/services/project/webhooks.rs",
        &["projects.generic_webhook_token"],
    ),
    (
        "temps-projects/src/services/project/webhooks/bitbucket.rs",
        &["projects.bitbucket_webhook_token"],
    ),
    (
        "temps-projects/src/services/project/webhooks/gitea.rs",
        &["projects.gitea_webhook_signing_token"],
    ),
    (
        "temps-projects/src/services/project/webhooks/github.rs",
        &["projects.github_webhook_signing_token"],
    ),
    (
        "temps-projects/src/services/project/webhooks/gitlab.rs",
        &["projects.gitlab_webhook_signing_token"],
    ),
    (
        "temps-providers/src/managed_tls.rs",
        &[
            "external_service_tls.private_key_encrypted",
            "managed_service_certificate_authorities.private_key_encrypted",
        ],
    ),
    (
        "temps-providers/src/postgres_lifecycle.rs",
        &["external_services.config"],
    ),
    (
        "temps-providers/src/services/manager/cluster_auth.rs",
        &["external_services.config"],
    ),
    (
        "temps-providers/src/services/manager/crud.rs",
        &["external_services.config"],
    ),
    (
        "temps-providers/src/services/manager/environment_postgres_login.rs",
        &["environment_postgres_logins.password_encrypted"],
    ),
    (
        "temps-providers/src/services/manager/import.rs",
        &["external_services.config"],
    ),
    (
        "temps-providers/src/services/manager/lifecycle.rs",
        &["external_services.config"],
    ),
    (
        "temps-providers/src/services/manager/persistence.rs",
        &["external_services.config"],
    ),
    (
        "temps-providers/src/services/manager/project_postgres_login.rs",
        &["project_postgres_logins.password_encrypted"],
    ),
    (
        "temps-providers/src/services/manager/runtime_limits.rs",
        &["external_services.config"],
    ),
    (
        "temps-registry-logins/src/services/login_service.rs",
        &["registry_logins.password_encrypted"],
    ),
    (
        "temps-registry-logins/src/services/settings_copy.rs",
        &["registry_logins.password_encrypted"],
    ),
    (
        "temps-revenue/src/service/integration.rs",
        &["revenue_integrations.webhook_signing_secret_encrypted"],
    ),
    (
        "temps-routes/src/gate.rs",
        &["gate_keys.private_key_encrypted"],
    ),
    (
        "temps-service-access/src/authority/mod.rs",
        &[
            "sandbox_access_authorities.ca_key_encrypted",
            "sandbox_access_authorities.session_key_encrypted",
            "sandbox_access_authorities.snapshot_key_encrypted",
        ],
    ),
    (
        "temps-service-access/src/service.rs",
        &["access_services.credential_encrypted"],
    ),
    (
        "temps-status-page/src/services/checks/service.rs",
        &["status_monitors.request_encrypted"],
    ),
    (
        "temps-status-page/src/services/webhooks/service.rs",
        &["status_page_webhooks.secret_encrypted"],
    ),
    ("temps-webhooks/src/service.rs", &["webhooks.secret"]),
    (
        "temps-workflows/src/dev.rs",
        &[
            "workflow_dev_requests.request_encrypted",
            "workflow_dev_requests.response_encrypted",
        ],
    ),
    (
        "temps-workflows/src/payload.rs",
        &[
            "workflow_events.payload_encrypted",
            "workflow_runs.error_encrypted",
            "workflow_runs.input_encrypted",
            "workflow_runs.output_encrypted",
            "workflow_steps.error_encrypted",
            "workflow_steps.result_encrypted",
        ],
    ),
    (
        "temps-workflows/src/project_keys.rs",
        &["workflow_project_keys.wrapped_key"],
    ),
];

const COOKIE: &str = "sealed with the cookie key, which protects no stored value";
const RECIPIENT: &str = "sealed for one node or request with that recipient's key";
const SERVICE: &str = "the encryption service itself";
const KEY_PROVIDER: &str = "data keys sealed by the key service, kept as wraps and not as values";
const REENCRYPTION: &str = "seals the registered columns again, whichever they are";

/// Files that call an `encrypt` which stores nothing under the installation
/// key.
const OTHERS: &[(&str, &str)] = &[
    ("temps-auth/src/handlers.rs", COOKIE),
    ("temps-auth/src/oidc_handler.rs", COOKIE),
    ("temps-auth/src/plugin_page.rs", COOKIE),
    ("temps-config/src/data_keys/guard.rs", REENCRYPTION),
    ("temps-config/src/reencryption.rs", REENCRYPTION),
    ("temps-config/src/vault_key_provider.rs", KEY_PROVIDER),
    ("temps-core/src/cookie_crypto.rs", COOKIE),
    ("temps-core/src/ecies.rs", RECIPIENT),
    ("temps-core/src/encryption.rs", SERVICE),
    ("temps-core/src/encryption/keys.rs", SERVICE),
    ("temps-core/src/encryption/project_keys.rs", SERVICE),
    ("temps-core/src/encryption/saves.rs", SERVICE),
    ("temps-core/src/preview_grant.rs", COOKIE),
    ("temps-core/src/sealed_request.rs", RECIPIENT),
    ("temps-external-plugins/src/actor.rs", COOKIE),
    ("temps-nodes/src/services/edge_routes.rs", RECIPIENT),
    ("temps-proxy/src/preview_auth.rs", COOKIE),
    ("temps-proxy/src/proxy/visitor.rs", COOKIE),
    ("temps-routes/src/route_sync.rs", RECIPIENT),
    ("temps-routes/src/shield_sync.rs", RECIPIENT),
];

/// Columns still read that no code writes any more.
const WRITTEN_BY_OLDER_RELEASES: &[&str] = &["workspace_sessions.preview_password_encrypted"];

/// Calls that seal a value with a key, on whichever type.
const SEALING_CALLS: &[&str] = &[
    ".encrypt(",
    ".encrypt_string(",
    ".encrypt_with_aad(",
    ".encrypt_with_installation_key(",
    ".encrypt_for(",
    ".encrypt_string_for(",
    ".encrypt_for_with_aad(",
    ".encrypt_in(",
    ".encrypt_string_in(",
    ".create_project_data_key(",
];

const ADD_IT: &str = "add the column to ENCRYPTED_COLUMNS in \
                      crates/temps-core/src/encryption/stored.rs, and the file to WRITERS in \
                      call_sites_tests.rs next to it";

fn crates_directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn is_test_file(path: &str) -> bool {
    path.contains("/tests/")
        || path.contains("/examples/")
        || path.ends_with("/tests.rs")
        || path.ends_with("_tests.rs")
        || path.ends_with("_test.rs")
        || path.contains("test_support")
        || path.contains("/temps-test-")
}

/// `source` without its inline test modules and comment lines.
fn production_code(source: &str) -> String {
    let lines: Vec<&str> = source.lines().collect();
    let opens_test_module = |index: usize| {
        let line = lines[index];
        line.starts_with("#[cfg(")
            && line.contains("test")
            && lines[index + 1..]
                .iter()
                .find(|next| !next.starts_with("#["))
                .is_some_and(|next| next.contains("mod ") && next.ends_with('{'))
    };
    let mut code = String::new();
    let mut in_test_module = false;
    for (index, line) in lines.iter().enumerate() {
        if in_test_module {
            // As rustfmt writes the end of a module at the top level.
            in_test_module = *line != "}";
        } else if opens_test_module(index) {
            in_test_module = true;
        } else if !line.trim_start().starts_with("//") {
            code.push_str(line);
            code.push('\n');
        }
    }
    code
}

/// Production Rust sources below `crates/`, by path relative to it.
fn sources() -> BTreeMap<String, String> {
    let root = crates_directory();
    let mut pending: Vec<PathBuf> = std::fs::read_dir(&root)
        .expect("the crates directory is next to this crate")
        .map(|entry| {
            entry
                .expect("a readable crate directory")
                .path()
                .join("src")
        })
        .filter(|directory| directory.is_dir())
        .collect();
    let mut sources = BTreeMap::new();
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).expect("a readable source directory") {
            let path = entry.expect("a readable directory entry").path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let name = path
                .strip_prefix(&root)
                .expect("a path below the crates directory")
                .to_string_lossy()
                .replace('\\', "/");
            if !name.ends_with(".rs") || is_test_file(&name) {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("a readable source file");
            sources.insert(name, production_code(&source));
        }
    }
    sources
}

#[test]
fn every_file_that_seals_a_value_says_where_it_is_stored() {
    let accounted: BTreeSet<&str> = WRITERS
        .iter()
        .map(|(file, _)| *file)
        .chain(OTHERS.iter().map(|(file, _)| *file))
        .collect();
    assert_eq!(
        accounted.len(),
        WRITERS.len() + OTHERS.len(),
        "a file is listed twice"
    );

    let sealing: BTreeSet<String> = sources()
        .into_iter()
        .filter(|(_, code)| SEALING_CALLS.iter().any(|call| code.contains(call)))
        .map(|(file, _)| file)
        .collect();

    let missing: Vec<&String> = sealing
        .iter()
        .filter(|file| !accounted.contains(file.as_str()))
        .collect();
    assert!(
        missing.is_empty(),
        "these files seal a value nobody accounts for; {ADD_IT}: {missing:#?}"
    );
    let stale: Vec<&&str> = accounted
        .iter()
        .filter(|file| !sealing.contains(**file))
        .collect();
    assert!(
        stale.is_empty(),
        "these files no longer seal anything, or have moved: {stale:#?}"
    );
}

#[test]
fn every_registered_column_has_a_writer_and_every_writer_a_registered_column() {
    let registered: BTreeSet<String> = ENCRYPTED_COLUMNS
        .iter()
        .map(|column| format!("{}.{}", column.table, column.column))
        .collect();
    let written: BTreeSet<String> = WRITERS
        .iter()
        .flat_map(|(_, columns)| columns.iter())
        .chain(WRITTEN_BY_OLDER_RELEASES)
        .map(|column| column.to_string())
        .collect();
    let unregistered: Vec<&String> = written.difference(&registered).collect();
    assert!(
        unregistered.is_empty(),
        "sealed values are written to columns that are not registered; {ADD_IT}: {unregistered:#?}"
    );
    let unwritten: Vec<&String> = registered.difference(&written).collect();
    assert!(
        unwritten.is_empty(),
        "nothing writes these registered columns: {unwritten:#?}"
    );
}

/// Files that seal without naming a column: what they write is bound to more
/// than its column, or they seal whichever columns there are.
const BOUND_TO_THEIR_OWNER: &[&str] = &[
    "temps-workflows/src/dev.rs",
    "temps-workflows/src/payload.rs",
    "temps-workflows/src/project_keys.rs",
];

/// The string literals in `code` that name a column of the registry, with the
/// section of a document cut off.
fn places_named(code: &str) -> BTreeSet<(String, String)> {
    let mut named = BTreeSet::new();
    for entry in ENCRYPTED_COLUMNS {
        let column = format!("{}.{}", entry.table, entry.column);
        for (at, _) in code.match_indices(&format!("\"{column}")) {
            let literal = code[at + 1..].split('"').next().unwrap_or_default();
            if literal == column || literal.starts_with(&format!("{column}/")) {
                named.insert((column.clone(), literal.to_string()));
            }
        }
    }
    named
}

/// A sealed value says which column it is for, and the column says which key.
/// One sealed without a place opens in any column of its key, and one sealed
/// for another column than it is stored in is reported as damaged.
#[test]
fn a_file_names_the_columns_it_seals_values_for() {
    let sources = sources();
    let mut problems = Vec::new();
    for (file, columns) in WRITERS {
        if BOUND_TO_THEIR_OWNER.contains(file) {
            continue;
        }
        // A crate's own helper names the column, in a file listed as well.
        let code = sources[*file].replace("self.encrypt(", "");
        let through_a_helper = code.len() < sources[*file].len();
        let code = code.as_str();
        for call in SEALING_CALLS {
            if !call.contains("_in(") && code.contains(call) {
                problems.push(format!(
                    "{file} calls {call}) and names no column; use encrypt_in or encrypt_string_in"
                ));
            }
        }
        let named = places_named(code);
        let named_columns: BTreeSet<&str> =
            named.iter().map(|(column, _)| column.as_str()).collect();
        let declared: BTreeSet<&str> = columns.iter().copied().collect();
        if named_columns != declared && !(named.is_empty() && through_a_helper) {
            problems.push(format!(
                "{file} seals for {named_columns:?}, and is listed for {declared:?}"
            ));
        }
        for (_, place) in &named {
            // A section named at the call is checked when it runs.
            if !place.contains('{') && super::purpose_of(place).is_none() {
                problems.push(format!("{file} names {place}, which is no place"));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Only the workflow files leave the column out, and a column without a place
/// is bound to its row.
#[test]
fn only_values_bound_to_their_owner_name_no_column() {
    let without_place: BTreeSet<String> = ENCRYPTED_COLUMNS
        .iter()
        .filter(|entry| entry.binding != Binding::KeyOnly)
        .map(|entry| format!("{}.{}", entry.table, entry.column))
        .collect();
    let written: BTreeSet<String> = WRITERS
        .iter()
        .filter(|(file, _)| BOUND_TO_THEIR_OWNER.contains(file))
        .flat_map(|(_, columns)| columns.iter().map(|column| column.to_string()))
        .collect();
    assert_eq!(without_place, written);
}

/// The keys the registry names inside `table.column`.
fn json_keys(table: &str, column: &str) -> BTreeSet<&'static str> {
    ENCRYPTED_COLUMNS
        .iter()
        .filter(|entry| entry.table == table && entry.column == column)
        .flat_map(|entry| match entry.placement {
            Placement::Json(fields) => fields,
            Placement::Whole(_) | Placement::WhenTrue(_) => &[],
        })
        .filter_map(|field| field.path.last().copied())
        .collect()
}

#[test]
fn every_encrypted_setting_is_registered() {
    let registered = json_keys("settings", "data");
    let mut declared = BTreeSet::new();
    for (file, code) in sources() {
        if !file.starts_with("temps-config/src/app_settings/") {
            continue;
        }
        for line in code.lines() {
            let Some(name) = line
                .trim()
                .strip_prefix("pub ")
                .and_then(|rest| rest.split(':').next())
            else {
                continue;
            };
            if name.ends_with("_encrypted") && line.contains("String") {
                declared.insert(name.to_string());
            }
        }
    }
    let registered: BTreeSet<String> = registered.into_iter().map(str::to_string).collect();
    assert_eq!(
        declared, registered,
        "the encrypted fields of the settings document and the registry differ"
    );
}

/// The deployment job fields are named at the call, not in a type.
#[test]
fn every_encrypted_job_field_is_registered() {
    let registered: BTreeSet<String> = json_keys("deployment_jobs", "job_config")
        .into_iter()
        .map(str::to_string)
        .collect();
    let mut sealed = BTreeSet::new();
    for (file, code) in sources() {
        if !file.starts_with("temps-deployments/src/") {
            continue;
        }
        for call in ["seal_sensitive_field(", "write_sealed("] {
            for (_, rest) in code
                .match_indices(call)
                .map(|(at, call)| code.split_at(at + call.len()))
            {
                let arguments = rest.split(");").next().unwrap_or_default();
                if let Some(name) = arguments.split('"').nth(1) {
                    sealed.insert(format!("{name}_encrypted"));
                }
            }
        }
    }
    assert_eq!(
        sealed, registered,
        "the sealed fields of a deployment job and the registry differ"
    );
}

#[test]
fn an_inline_test_module_and_comments_are_not_production_code() {
    let source = "fn seal() {}\n// .encrypt(\n#[cfg(test)]\n#[allow(unused)]\nmod tests {\n    \
                  x.encrypt(\n}\n";
    assert_eq!(production_code(source), "fn seal() {}\n");
    // A test module in the middle of a file hides nothing after it.
    let after = format!("{source}fn after() {{ x.encrypt( }}\n");
    assert_eq!(
        production_code(&after),
        "fn seal() {}\nfn after() { x.encrypt( }\n"
    );
    let declared = "#[cfg(test)]\nmod tests;\nfn seal() { x.encrypt( }\n";
    assert!(production_code(declared).contains(".encrypt("));
}

/// The files that, on their own, encrypt a value that is stored already or
/// make a key that has to last, and what in them stops that while the
/// encryption key is not known to be the installation's own. With the wrong
/// key file such a step damages what the right one would still open.
const ASK_FOR_THE_KEY: &[(&str, &str)] = &[
    (
        "temps-ai-agents/src/services/config_service.rs",
        "check_key(",
    ),
    (
        "temps-ai-agents/src/services/definition_service.rs",
        "check_key(",
    ),
    (
        "temps-ai-agents/src/services/legacy_encryption.rs",
        "installation_key_is_recorded(",
    ),
    (
        "temps-auth/src/mfa_guard.rs",
        "installation_key_is_recorded(",
    ),
    (
        "temps-cli/src/commands/cloud_telemetry_backfill.rs",
        "installation_key_is_recorded(",
    ),
    ("temps-cloud-client/src/link.rs", "unless_plain("),
    ("temps-cloud/src/plugin.rs", "installation_key_is_recorded("),
    (
        "temps-config/src/cluster_ca.rs",
        "encryption_key_is_doubted(",
    ),
    ("temps-domains/src/tls/repository.rs", "replaceable_values("),
    (
        "temps-environments/src/services/env_var_encryption_backfill.rs",
        "installation_key_is_recorded(",
    ),
    (
        "temps-environments/src/services/env_var_service.rs",
        "installation_key_is_recorded(",
    ),
    (
        "temps-git/src/services/git_provider_manager/tokens.rs",
        "installation_key_is_doubted(",
    ),
    ("temps-otel/src/plugin.rs", "encryption_key_is_recorded("),
    (
        "temps-providers/src/managed_tls.rs",
        "installation_key_is_doubted(",
    ),
    (
        "temps-registry-logins/src/services/settings_copy.rs",
        "installation_key_is_recorded(",
    ),
    ("temps-routes/src/gate.rs", "installation_key_is_doubted("),
    (
        "temps-workflows/src/project_keys.rs",
        "installation_key_is_doubted(",
    ),
];

/// How many calls seal a value in each file of [`WRITERS`]. A new one has to be looked at once,
/// also in a file that sealed something before.
const CALLS: &[(&str, usize)] = &[
    ("temps-ai-agents/src/handlers/ai_provider_login.rs", 1),
    ("temps-ai-agents/src/handlers/ai_providers.rs", 3),
    ("temps-ai-agents/src/handlers/trigger.rs", 1),
    ("temps-ai-agents/src/services/config_service.rs", 4),
    ("temps-ai-agents/src/services/definition_service.rs", 1),
    ("temps-ai-agents/src/services/secret_service.rs", 1),
    ("temps-ai-chat/src/secret_slots.rs", 1),
    ("temps-ai-chat/src/sensitive.rs", 1),
    ("temps-ai-gateway/src/services/provider_key_service.rs", 3),
    ("temps-analytics/src/cookieless.rs", 1),
    ("temps-auth/src/approvals/service/mod.rs", 2),
    ("temps-auth/src/cli_device_handler.rs", 1),
    ("temps-auth/src/mfa_guard.rs", 1),
    ("temps-auth/src/oidc_service.rs", 2),
    ("temps-auth/src/oidc_service/provider_change.rs", 1),
    ("temps-backup/src/services/backup/s3_sources.rs", 2),
    ("temps-backup/src/services/restore.rs", 3),
    ("temps-ci-tokens/src/services/ci_dispatch.rs", 3),
    (
        "temps-ci-tokens/src/services/deployment_token_service/mod.rs",
        5,
    ),
    ("temps-cli/src/commands/domain.rs", 1),
    ("temps-cli/src/commands/serve/stateless.rs", 1),
    ("temps-cli/src/commands/setup.rs", 5),
    ("temps-cloud-client/src/state.rs", 1),
    ("temps-config/src/app_settings/mod.rs", 1),
    ("temps-config/src/app_settings/otel_backup.rs", 1),
    ("temps-config/src/cluster_ca.rs", 2),
    ("temps-deployments/src/services/sensitive_envelope.rs", 1),
    ("temps-dns/src/services/domain_delivery.rs", 1),
    ("temps-dns/src/services/provider_service.rs", 2),
    ("temps-domains/src/domain_service.rs", 1),
    ("temps-domains/src/tls/repository.rs", 2),
    ("temps-email/src/services/provider_service.rs", 2),
    ("temps-entities/src/s3_sources.rs", 3),
    (
        "temps-environments/src/services/env_var_encryption_backfill.rs",
        1,
    ),
    ("temps-environments/src/services/env_var_service.rs", 1),
    ("temps-environments/src/services/secret_service/mod.rs", 2),
    ("temps-error-tracking/src/sentry/forwarding/settings.rs", 1),
    (
        "temps-git/src/services/git_provider_manager/connections.rs",
        2,
    ),
    (
        "temps-git/src/services/git_provider_manager/providers.rs",
        2,
    ),
    (
        "temps-git/src/services/git_provider_manager/reauthorize.rs",
        2,
    ),
    ("temps-git/src/services/git_provider_manager/tokens.rs", 5),
    ("temps-git/src/services/host_import.rs", 1),
    ("temps-ingress/src/reachability/access_service.rs", 1),
    ("temps-ingress/src/service.rs", 3),
    ("temps-ingress/src/service/ensure.rs", 1),
    ("temps-monitoring/src/http_checks/automatic.rs", 1),
    ("temps-monitoring/src/http_checks/mod.rs", 2),
    ("temps-nodes/src/handlers/nodes.rs", 1),
    ("temps-nodes/src/services/node_pairing_admin.rs", 1),
    ("temps-notifications/src/services.rs", 2),
    ("temps-otel/src/plugin.rs", 1),
    ("temps-project-groups/src/env_vars.rs", 3),
    ("temps-project-groups/src/instantiation.rs", 1),
    ("temps-projects/src/services/env_vars.rs", 1),
    ("temps-projects/src/services/project/templates.rs", 1),
    ("temps-projects/src/services/project/webhooks.rs", 1),
    (
        "temps-projects/src/services/project/webhooks/bitbucket.rs",
        1,
    ),
    ("temps-projects/src/services/project/webhooks/gitea.rs", 1),
    ("temps-projects/src/services/project/webhooks/github.rs", 1),
    ("temps-projects/src/services/project/webhooks/gitlab.rs", 1),
    ("temps-providers/src/managed_tls.rs", 2),
    ("temps-providers/src/postgres_lifecycle.rs", 1),
    ("temps-providers/src/services/manager/cluster_auth.rs", 2),
    ("temps-providers/src/services/manager/crud.rs", 1),
    (
        "temps-providers/src/services/manager/environment_postgres_login.rs",
        1,
    ),
    ("temps-providers/src/services/manager/import.rs", 1),
    ("temps-providers/src/services/manager/lifecycle.rs", 1),
    ("temps-providers/src/services/manager/persistence.rs", 1),
    (
        "temps-providers/src/services/manager/project_postgres_login.rs",
        1,
    ),
    ("temps-providers/src/services/manager/runtime_limits.rs", 1),
    ("temps-registry-logins/src/services/login_service.rs", 3),
    ("temps-registry-logins/src/services/settings_copy.rs", 2),
    ("temps-revenue/src/service/integration.rs", 2),
    ("temps-routes/src/gate.rs", 1),
    ("temps-service-access/src/authority/mod.rs", 1),
    ("temps-service-access/src/service.rs", 1),
    ("temps-status-page/src/services/checks/service.rs", 3),
    ("temps-status-page/src/services/webhooks/service.rs", 1),
    ("temps-webhooks/src/service.rs", 2),
    ("temps-workflows/src/dev.rs", 1),
    ("temps-workflows/src/payload.rs", 1),
    ("temps-workflows/src/project_keys.rs", 1),
];

/// Files that encrypt what Temps makes itself, also with a key that opens none
/// of the secrets people entered ([`crate::saves::MadeByTemps`]). None of them may
/// write a column people enter secrets into this way: those show whether the key
/// is the right one, and a value of that key would speak for it.
const MADE_BY_TEMPS: &[(&str, usize)] = &[
    ("temps-ai-chat/src/sensitive.rs", 1),
    ("temps-analytics/src/cookieless.rs", 1),
    ("temps-auth/src/approvals/service/mod.rs", 2),
    ("temps-auth/src/cli_device_handler.rs", 1),
    ("temps-backup/src/services/restore.rs", 1),
    ("temps-ci-tokens/src/services/ci_dispatch.rs", 2),
    (
        "temps-ci-tokens/src/services/deployment_token_service/mod.rs",
        5,
    ),
    ("temps-deployments/src/services/sensitive_envelope.rs", 1),
    ("temps-domains/src/domain_service.rs", 1),
    ("temps-domains/src/tls/repository.rs", 1),
    ("temps-service-access/src/authority/mod.rs", 1),
];

#[test]
fn a_new_call_for_what_temps_makes_itself_is_looked_at() {
    let found: Vec<(String, usize)> = sources()
        .into_iter()
        .map(|(file, code)| {
            let calls = code.matches(".made_by_temps()").count();
            (file, calls)
        })
        .filter(|(_, calls)| *calls > 0)
        .collect();
    let listed: Vec<(String, usize)> = MADE_BY_TEMPS
        .iter()
        .map(|(file, calls)| (file.to_string(), *calls))
        .collect();
    assert_eq!(
        found, listed,
        "`made_by_temps` is for values nobody entered, that can be made again. If the new call \
         is for one, correct MADE_BY_TEMPS"
    );
}

const LOOK_AT_IT: &str = "If the new call runs without someone entering the value, and what it \
                          seals is stored already or has to last, first ask \
                          temps_config::installation_key_is_recorded: with the wrong key file \
                          the value would be lost once the right one is back. Add the file to \
                          ASK_FOR_THE_KEY then. In any case correct the number in CALLS";

#[test]
fn a_new_call_that_seals_a_value_is_looked_at() {
    let listed: BTreeMap<&str, usize> = CALLS.iter().copied().collect();
    let stores_nothing: BTreeSet<&str> = OTHERS.iter().map(|(file, _)| *file).collect();
    let found: BTreeMap<String, usize> = sources()
        .into_iter()
        .filter(|(file, _)| !stores_nothing.contains(file.as_str()))
        .map(|(file, code)| {
            let calls = SEALING_CALLS.iter().map(|call| code.matches(call).count());
            (file, calls.sum())
        })
        .filter(|(_, calls)| *calls > 0)
        .collect();
    let differ: Vec<String> = found
        .iter()
        .filter(|(path, calls)| listed.get(path.as_str()) != Some(*calls))
        .map(|(path, calls)| format!("{path} has {calls}"))
        .chain(
            listed
                .keys()
                .filter(|path| !found.contains_key(**path))
                .map(|path| format!("{path} has none")),
        )
        .collect();
    assert!(
        differ.is_empty(),
        "The calls that seal a value changed: {differ:?}. {LOOK_AT_IT}"
    );
}

#[test]
fn a_step_that_seals_by_itself_asks_whether_the_key_is_the_right_one() {
    let sources = sources();
    for (path, question) in ASK_FOR_THE_KEY {
        let code = sources
            .get(*path)
            .unwrap_or_else(|| panic!("{path} is gone: correct ASK_FOR_THE_KEY"));
        assert!(
            code.matches(question).count() > code.matches(&format!("fn {question}")).count(),
            "{path} no longer calls {question}..): with the wrong encryption_key file it would \
             damage stored values"
        );
    }
}
