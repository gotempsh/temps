// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::externalsvc::{
    garage::{
        fill_missing_parameters as fill_missing_garage_parameters, DEFAULT_GARAGE_IMAGE,
        GARAGE_ADMIN_PORT, GARAGE_S3_PORT,
    },
    is_empty_parameter_value as is_empty_value,
    managed_s3::{parse_bucket_parameter, ManagedS3BackendKind},
    mariadb::{validate_immutable_mariadb_image, MariaDbSizeProfile, MARIADB_DEFAULT_IMAGE},
    rustfs::DEFAULT_RUSTFS_IMAGE,
    s3::S3ServerKind,
    ServiceResourceLimits,
};
use serde_json::{json, Value as JsonValue};
use std::collections::HashMap;

// ─────────────────────────────────────────────────────────────────────
// Credential validators (defense in depth)
//
// These guard the boundary between user-supplied input and the bash
// scripts + psql `-d`/`-U` invocations that postgres_cluster.rs and
// services.rs build. The actual scripts use parameter binding where
// they can, but two paths are unsafe by design:
//
//   1. `node_command` interpolates `${POSTGRES_USER}` and
//      `${POSTGRES_PASSWORD}` into a SQL heredoc via shell variable
//      expansion. A password containing `'` breaks the SQL; a crafted
//      password ("'; ALTER ROLE postgres SUPERUSER PASSWORD 'pwn'; --")
//      injects DDL.
//   2. `enable_cluster_wal_archiving` calls `psql -d <database>`.
//      libpq treats `-d` values containing `=` as a connstring (not a
//      database name), so `database = "host=evil.com user=postgres"`
//      is a connection redirect.
//
// The cleanest fix would be parameter binding everywhere. That's a
// bigger refactor; this validator is the wide net that catches the
// payloads that exploit those holes today.
// ─────────────────────────────────────────────────────────────────────

/// Match a Postgres SQL identifier: starts with letter/underscore, then
/// letters/digits/underscores, max 63 bytes (Postgres `NAMEDATALEN-1`).
/// Deliberately stricter than what Postgres accepts (no quoting, no
/// dots, no `=`) so we never have to worry about libpq parsing the
/// value as a connstring or the bash scripts breaking on edge cases.
fn is_valid_pg_identifier(s: &str) -> bool {
    if s.is_empty() || s.len() > 63 {
        return false;
    }
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() && first != '_' {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Reject characters that break the bash heredoc + SQL literal that
/// `node_command` builds:
///   - `'` and `\\` would terminate the SQL string literal early
///   - `\0` is rejected by libpq anyway and corrupts shell strings
///   - newlines could close a heredoc on certain inputs
///   - `$` triggers shell expansion inside the bash script
///
/// We do allow most printable special characters so users can pick
/// strong passwords (e.g. `!@#%^&*()_+-=[]{}|:,./?`). Auto-generated
/// passwords stay base64url-safe so they pass trivially.
fn is_valid_pg_password(s: &str) -> Result<(), String> {
    if s.is_empty() {
        return Err("password cannot be empty".to_string());
    }
    if s.len() > 256 {
        return Err("password too long (max 256 characters)".to_string());
    }
    for (i, c) in s.chars().enumerate() {
        match c {
            '\'' => return Err(format!("password contains a single quote at position {} — choose a password without ' or \\", i)),
            '\\' => return Err(format!("password contains a backslash at position {} — choose a password without ' or \\", i)),
            '\0' => return Err("password contains a null byte".to_string()),
            '\n' | '\r' => return Err("password contains a newline".to_string()),
            '$' => return Err(format!("password contains '$' at position {} — disallowed because the cluster startup script uses shell expansion", i)),
            c if c.is_control() => return Err(format!("password contains control character (U+{:04X}) at position {}", c as u32, i)),
            _ => {}
        }
    }
    Ok(())
}

/// Strict validator for the `username` and `database` params on
/// Postgres services (standalone and cluster). See module-level
/// rationale.
fn validate_postgres_credentials(params: &HashMap<String, JsonValue>) -> Result<(), String> {
    // An empty name means "use the default", which `auto_generate_missing` fills.
    if let Some(JsonValue::String(user)) =
        params.get("username").filter(|v| !is_empty_value(Some(v)))
    {
        if !is_valid_pg_identifier(user) {
            return Err(format!(
                "invalid 'username' {:?}: must match ^[A-Za-z_][A-Za-z0-9_]{{0,62}}$ (Postgres identifier rules; we deliberately reject quoted/dotted names to keep the cluster startup script and psql -U safe)",
                user
            ));
        }
    }
    if let Some(JsonValue::String(db)) = params.get("database").filter(|v| !is_empty_value(Some(v)))
    {
        if !is_valid_pg_identifier(db) {
            return Err(format!(
                "invalid 'database' {:?}: must match ^[A-Za-z_][A-Za-z0-9_]{{0,62}}$ — values containing '=' would be parsed by libpq as a connstring, redirecting psql to a different host",
                db
            ));
        }
    }
    if let Some(JsonValue::String(pw)) = params.get("password") {
        // Empty string is a sentinel meaning "auto-generate me later" —
        // the `auto_generate_missing` step (which runs immediately after
        // validation) fills it with a `generate_secure_password()` value.
        // Treating empty as a validation failure here would block the
        // auto-generate flow that both the UI and the schema documentation
        // explicitly promise users.
        if !pw.is_empty() {
            validate_managed_password_length("password", pw)?;
            is_valid_pg_password(pw).map_err(|reason| format!("invalid 'password': {}", reason))?;
        }
    }
    Ok(())
}

fn is_valid_mariadb_identifier(s: &str) -> bool {
    if s.is_empty() || s.len() > 63 {
        return false;
    }
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() && first != '_' {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn validate_mariadb_password(label: &str, s: &str) -> Result<(), String> {
    if s.is_empty() {
        return Ok(());
    }
    validate_managed_password_length(label, s)?;
    if s.len() > 256 {
        return Err(format!("{} too long (max 256 characters)", label));
    }
    for (i, c) in s.chars().enumerate() {
        match c {
            '\'' => {
                return Err(format!(
                    "{} contains a single quote at position {}",
                    label, i
                ))
            }
            '\\' => return Err(format!("{} contains a backslash at position {}", label, i)),
            '\0' => return Err(format!("{} contains a null byte", label)),
            '\n' | '\r' => return Err(format!("{} contains a newline", label)),
            c if c.is_control() => {
                return Err(format!(
                    "{} contains control character (U+{:04X}) at position {}",
                    label, c as u32, i
                ))
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_mariadb_credentials(params: &HashMap<String, JsonValue>) -> Result<(), String> {
    if let Some(JsonValue::String(user)) = params.get("username") {
        if !user.is_empty() && !is_valid_mariadb_identifier(user) {
            return Err(format!(
                "invalid 'username' {:?}: must match ^[A-Za-z_][A-Za-z0-9_]{{0,62}}$",
                user
            ));
        }
    }
    if let Some(JsonValue::String(db)) = params.get("database") {
        if !db.is_empty() && !is_valid_mariadb_identifier(db) {
            return Err(format!(
                "invalid 'database' {:?}: must match ^[A-Za-z_][A-Za-z0-9_]{{0,62}}$",
                db
            ));
        }
    }
    if let Some(JsonValue::String(pw)) = params.get("password") {
        validate_mariadb_password("password", pw)?;
    }
    if let Some(JsonValue::String(pw)) = params.get("root_password") {
        validate_mariadb_password("root_password", pw)?;
    }
    Ok(())
}

fn mariadb_size_profile_from_params(
    params: &HashMap<String, JsonValue>,
) -> Result<MariaDbSizeProfile, String> {
    match params.get("size_profile") {
        value if is_empty_value(value) => Ok(MariaDbSizeProfile::Small),
        Some(JsonValue::String(profile)) => MariaDbSizeProfile::parse(profile).ok_or_else(|| {
            format!(
                "invalid 'size_profile' {:?}: expected one of small, standard, dedicated",
                profile
            )
        }),
        Some(other) => Err(format!(
            "invalid 'size_profile' {:?}: expected a string",
            other
        )),
        None => Ok(MariaDbSizeProfile::Small),
    }
}

fn validate_service_resource_limits(params: &HashMap<String, JsonValue>) -> Result<(), String> {
    let Some(resources) = params.get("resources") else {
        return Ok(());
    };
    if resources.is_null() {
        return Ok(());
    }
    let limits: ServiceResourceLimits = serde_json::from_value(resources.clone())
        .map_err(|e| format!("invalid 'resources' block: {}", e))?;
    limits
        .validate()
        .map_err(|e| format!("invalid 'resources' block: {}", e))
}

/// Reject a set of internal-only fields that must never arrive from the
/// client on a create request.
///
/// Each key in `forbidden` maps to a field that is populated exclusively by
/// server-side logic:
///
/// - `container_name` — set only by `import_from_container()`.  A client
///   supplying it could redirect every Docker operation to an existing
///   container — including another tenant's, since Docker names are global
///   and predictable (`{service}-{slug}`).  This is an IDOR.
///
/// - `metrics_ingest_key` / `metrics_ingest_url` — set only by the internal
///   `store_and_apply_ingest_key` path when metrics are enabled.  A client
///   supplying both at creation time makes the RustFS container push OTLP
///   metrics (with a client-controlled bearer token) to a client-controlled
///   URL from inside the Docker bridge network — SSRF and metrics-stream
///   poisoning.
///
/// `validate_for_update` already blocks these via its updateable-keys
/// allowlist; this closes the matching gap on create.
fn reject_internal_only_keys(
    params: &HashMap<String, JsonValue>,
    forbidden: &[&str],
) -> Result<(), String> {
    for &key in forbidden {
        if params.contains_key(key) {
            return Err(format!(
                "'{key}' cannot be set by the client — it is assigned internally only"
            ));
        }
    }
    Ok(())
}

fn reject_non_loopback_host(params: &HashMap<String, JsonValue>) -> Result<(), String> {
    let Some(host) = params.get("host").and_then(JsonValue::as_str) else {
        return Ok(());
    };
    if matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") {
        return Ok(());
    }
    Err(format!(
        "'host' must target the managed service on loopback, got '{host}'"
    ))
}

/// JSON Schema of the `buckets` parameter, shared by every managed S3 backend.
fn buckets_schema() -> JsonValue {
    json!({
        "type": "array",
        "items": { "type": "string", "pattern": "^[a-z0-9][a-z0-9-]*[a-z0-9]$", "minLength": 3, "maxLength": 32 },
        "maxItems": crate::externalsvc::managed_s3::MAX_MANAGED_S3_BUCKETS,
        "uniqueItems": true,
        "description": "Bucket names every linked project environment receives (3-32 chars: a-z, 0-9, '-'). The first is exposed as S3_BUCKET and each as S3_BUCKET_<NAME>. Leave empty for one bucket per environment (updateable)."
    })
}

/// `backend` must name the engine the strategy configures (or be absent), and
/// `buckets` must be a valid bucket list. Rejecting a mismatch here keeps a
/// `backend: garage` request from being configured with RustFS defaults.
fn validate_managed_s3_selection(
    params: &HashMap<String, JsonValue>,
    expected: ManagedS3BackendKind,
) -> Result<(), String> {
    match params.get("backend") {
        None | Some(JsonValue::Null) => {}
        Some(JsonValue::String(value)) => {
            let backend = ManagedS3BackendKind::parse(value).map_err(|e| e.to_string())?;
            if backend != expected {
                return Err(format!(
                    "'backend' is '{backend}' but these parameters configure the {expected} backend"
                ));
            }
        }
        Some(other) => return Err(format!("'backend' must be a string, got {other}")),
    }
    parse_bucket_parameter(params.get("buckets")).map_err(|e| e.to_string())?;
    Ok(())
}

/// Validate and canonicalise a `buckets` update (trimmed, lower-cased, de-duplicated).
fn normalize_buckets_update(updates: &mut HashMap<String, JsonValue>) -> Result<(), String> {
    let Some(value) = updates.get("buckets") else {
        return Ok(());
    };
    let buckets = parse_bucket_parameter(Some(value)).map_err(|e| e.to_string())?;
    updates.insert(
        "buckets".to_string(),
        JsonValue::Array(buckets.into_iter().map(JsonValue::String).collect()),
    );
    Ok(())
}

fn reject_known_cross_engine_image(
    params: &HashMap<String, JsonValue>,
    incompatible_marker: &str,
    expected_engine: &str,
) -> Result<(), String> {
    let Some(image) = params.get("docker_image").and_then(JsonValue::as_str) else {
        return Ok(());
    };
    if image.to_ascii_lowercase().contains(incompatible_marker) {
        return Err(format!(
            "Docker image '{image}' is incompatible with {expected_engine}; choose an image that implements the {expected_engine} server command contract"
        ));
    }
    Ok(())
}

/// Parameters that hold a host port. Every engine publishes `port`; the
/// S3-compatible ones publish a second one for their console or admin API.
const PORT_PARAMETERS: &[&str] = &["port", "console_port", "admin_port"];

/// The shape a managed service name must have, checked before anything is
/// written or any container and volume is created (#2455).
///
/// Every container and volume of a managed service is named after it
/// (`redis-<name>`, `mariadb_data_<name>`), and Docker accepts only
/// `[a-zA-Z0-9][a-zA-Z0-9_.-]*` for both. An empty name used to create a
/// service whose container was `redis-` and whose volume was `redis_data_`,
/// and a name with a space or a slash reached Docker and came back as a 500
/// with a raw daemon message.
///
/// Only a *write* is checked. A service stored under a name that predates
/// this rule still loads, lists, starts and deletes; the rule applies when
/// the operator creates or renames one.
pub fn validate_service_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(
            "'name' is required: a managed service's containers and volumes are named after it"
                .to_string(),
        );
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
    {
        return Err(format!(
            "'name' contains {bad:?}, which Docker does not accept in a container or volume \
             name; use letters, digits, '-', '_' and '.' only"
        ));
    }
    Ok(())
}

/// The first host port parameter whose value differs between `before` and
/// `after` (a service's stored and edited parameters), if any. A changed host
/// port means a new container (#2454).
pub fn changed_port_parameter(
    before: &HashMap<String, JsonValue>,
    after: &HashMap<String, JsonValue>,
) -> Option<&'static str> {
    PORT_PARAMETERS
        .iter()
        .copied()
        .find(|key| before.get(*key) != after.get(*key))
}

/// `current` with every host port set back to its value in `before`, or
/// `None` when no host port differs. For an edited port that was not applied
/// (#2555 review): the service goes back to being stored with the port its
/// container is bound to, so nothing connects to the edited one.
pub fn ports_set_back(
    before: &HashMap<String, JsonValue>,
    current: &HashMap<String, JsonValue>,
) -> Option<HashMap<String, JsonValue>> {
    let mut restored = current.clone();
    let mut changed = false;
    for &key in PORT_PARAMETERS {
        if before.get(key) == current.get(key) {
            continue;
        }
        changed = true;
        match before.get(key) {
            Some(value) => {
                restored.insert(key.to_string(), value.clone());
            }
            None => {
                restored.remove(key);
            }
        }
    }
    changed.then_some(restored)
}

/// The host ports [`ports_set_back`] puts back: each host port parameter
/// that differs between `before` and `current`, with its value in `before`
/// as text (empty when it had none). What a client is told is stored again.
pub fn ports_put_back(
    before: &HashMap<String, JsonValue>,
    current: &HashMap<String, JsonValue>,
) -> std::collections::BTreeMap<String, String> {
    PORT_PARAMETERS
        .iter()
        .filter(|key| before.get(**key) != current.get(**key))
        .map(|key| {
            let value = match before.get(*key) {
                Some(JsonValue::String(port)) => port.clone(),
                Some(JsonValue::Null) | None => String::new(),
                Some(other) => other.to_string(),
            };
            (key.to_string(), value)
        })
        .collect()
}

/// Every host port in `params` is a port number a container can be published
/// on, checked before Docker is asked to bind it (#2455).
///
/// A port is stored as a string, the way creation stores it, but a client may
/// send a JSON number; both are accepted and both must name a port in
/// 1-65535. An absent or empty value means "assign me one" and is left to
/// `auto_generate_missing`.
pub fn validate_port_parameters(params: &HashMap<String, JsonValue>) -> Result<(), String> {
    for &key in PORT_PARAMETERS {
        let Some(value) = params.get(key).filter(|v| !is_empty_value(Some(v))) else {
            continue;
        };
        let port = match value {
            JsonValue::String(port) => port.clone(),
            JsonValue::Number(port) => port.to_string(),
            other => {
                return Err(format!(
                    "'{key}' must be a TCP port number between 1 and 65535, got {other}"
                ))
            }
        };
        match port.parse::<u16>() {
            Ok(parsed) if parsed > 0 => {}
            _ => {
                return Err(format!(
                    "'{key}' must be a TCP port number between 1 and 65535, got {port:?}"
                ))
            }
        }
    }
    Ok(())
}

/// Shortest password accepted for a managed service, matching what the
/// engines' parameter schemas document. Below it the Redis engine used to
/// discard the operator's password and generate one instead, so a service
/// was created with a password its creator never chose and did not know.
pub const MIN_MANAGED_PASSWORD_LEN: usize = 8;

/// `label` is long enough to be stored as given. An empty value is the
/// documented "generate one for me" sentinel and is left to
/// `auto_generate_missing`.
fn validate_managed_password_length(label: &str, password: &str) -> Result<(), String> {
    if !password.is_empty() && password.chars().count() < MIN_MANAGED_PASSWORD_LEN {
        return Err(format!(
            "'{label}' must be at least {MIN_MANAGED_PASSWORD_LEN} characters, or left empty \
             for one to be generated"
        ));
    }
    Ok(())
}

/// Strategy for validating and managing parameters for a specific service type
pub trait ParameterStrategy: Send + Sync {
    /// Validate parameters for service creation - ensures all required parameters are present
    fn validate_for_creation(&self, params: &HashMap<String, JsonValue>) -> Result<(), String>;

    /// Auto-generate missing optional parameters (port, docker_image, etc.)
    fn auto_generate_missing(&self, params: &mut HashMap<String, JsonValue>) -> Result<(), String>;

    /// Validate parameters for update - ensures only updateable parameters are being changed
    fn validate_for_update(&self, updates: &HashMap<String, JsonValue>) -> Result<(), String>;

    /// List of parameter keys that can be updated after service creation
    fn updateable_keys(&self) -> Vec<&'static str>;

    /// List of parameter keys that are read-only after service creation
    fn readonly_keys(&self) -> Vec<&'static str>;

    /// Merge updates into existing parameters, rejecting any readonly parameter changes
    fn merge_updates(
        &self,
        existing: &mut HashMap<String, JsonValue>,
        updates: HashMap<String, JsonValue>,
    ) -> Result<(), String>;

    /// Get JSON schema for this service's parameters (for UI validation)
    fn get_schema(&self) -> Option<JsonValue>;

    /// Friendly name for error messages
    fn service_name(&self) -> &'static str;
}

/// Database name a PostgreSQL service gets when creation does not name one;
/// the same value the engine's published parameter schema documents.
pub const POSTGRES_DEFAULT_DATABASE: &str = "postgres";
/// Username a PostgreSQL service gets when creation does not name one.
pub const POSTGRES_DEFAULT_USERNAME: &str = "postgres";

/// PostgreSQL parameter strategy
pub struct PostgresParameterStrategy;

impl ParameterStrategy for PostgresParameterStrategy {
    fn validate_for_creation(&self, params: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(params)?;
        // `server_tls_*` are injected by the control plane from the TLS record
        // (ADR 093) and never stored with the parameters.
        reject_internal_only_keys(
            params,
            &["container_name", "server_tls_mode", "server_tls_material"],
        )?;
        reject_non_loopback_host(params)?;
        // `database` and `username` default to the documented
        // `POSTGRES_DEFAULT_DATABASE` / `POSTGRES_DEFAULT_USERNAME`, and the
        // password is auto-generated, all in `auto_generate_missing`.
        // When supplied, validate it can't break the cluster startup
        // script or be parsed as a libpq connstring (see module docs).
        validate_postgres_credentials(params)?;
        Ok(())
    }

    fn auto_generate_missing(&self, params: &mut HashMap<String, JsonValue>) -> Result<(), String> {
        if is_empty_value(params.get("database")) {
            params.insert(
                "database".to_string(),
                JsonValue::String(POSTGRES_DEFAULT_DATABASE.to_string()),
            );
        }
        if is_empty_value(params.get("username")) {
            params.insert(
                "username".to_string(),
                JsonValue::String(POSTGRES_DEFAULT_USERNAME.to_string()),
            );
        }

        // Auto-assign port if not provided
        if is_empty_value(params.get("port")) {
            if let Some(port) = find_available_port(5432) {
                params.insert("port".to_string(), JsonValue::String(port.to_string()));
            }
        }

        // Default docker_image if not provided
        if is_empty_value(params.get("docker_image")) {
            params.insert(
                "docker_image".to_string(),
                JsonValue::String("gotempsh/postgres-walg:18-bookworm".to_string()),
            );
        }

        // Auto-generate password if not provided
        if is_empty_value(params.get("password")) {
            params.insert(
                "password".to_string(),
                JsonValue::String(generate_secure_password()),
            );
        }

        Ok(())
    }

    fn validate_for_update(&self, updates: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(updates)?;
        for key in updates.keys() {
            if !self.updateable_keys().contains(&key.as_str()) {
                return Err(format!(
                    "Cannot update parameter '{}' for PostgreSQL. Read-only parameters: {}. Updateable parameters: {}",
                    key,
                    self.readonly_keys().join(", "),
                    self.updateable_keys().join(", ")
                ));
            }
        }
        Ok(())
    }

    fn updateable_keys(&self) -> Vec<&'static str> {
        vec!["port", "docker_image", "max_connections", "ssl_mode"]
    }

    fn readonly_keys(&self) -> Vec<&'static str> {
        vec!["database", "username", "password", "host"]
    }

    fn merge_updates(
        &self,
        existing: &mut HashMap<String, JsonValue>,
        updates: HashMap<String, JsonValue>,
    ) -> Result<(), String> {
        self.validate_for_update(&updates)?;

        for (key, value) in updates {
            existing.insert(key, value);
        }
        Ok(())
    }

    fn get_schema(&self) -> Option<JsonValue> {
        Some(json!({
            "type": "object",
            "title": "PostgreSQL Parameters",
            "required": [],
            "properties": {
                "database": {
                    "type": "string",
                    "description": "Database name (read-only after creation)",
                    "example": "myapp_db",
                    "default": POSTGRES_DEFAULT_DATABASE
                },
                "username": {
                    "type": "string",
                    "description": "Database user (read-only after creation)",
                    "example": "postgres",
                    "default": POSTGRES_DEFAULT_USERNAME
                },
                "password": {
                    "type": "string",
                    "description": format!(
                        "User password (read-only after creation, at least {MIN_MANAGED_PASSWORD_LEN} characters, auto-generated if not provided)"
                    ),
                    "minLength": MIN_MANAGED_PASSWORD_LEN,
                    "example": "secure_password"
                },
                "host": {
                    "type": "string",
                    "description": "Host address (read-only after creation)",
                    "default": "localhost"
                },
                "port": {
                    "type": "integer",
                    "description": "Port (updateable)",
                    "default": 5432
                },
                "max_connections": {
                    "type": "integer",
                    "description": "Maximum connections (updateable)",
                    "default": 100
                },
                "docker_image": {
                    "type": "string",
                    "description": "Docker image (updateable, e.g., gotempsh/postgres-walg:18-bookworm)",
                    "default": "gotempsh/postgres-walg:18-bookworm"
                }
            },
            "readonly": ["database", "username", "password", "host"]
        }))
    }

    fn service_name(&self) -> &'static str {
        "PostgreSQL"
    }
}

/// MariaDB parameter strategy
pub struct MariaDbParameterStrategy;

impl ParameterStrategy for MariaDbParameterStrategy {
    fn validate_for_creation(&self, params: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(params)?;
        reject_internal_only_keys(params, &["container_name"])?;
        reject_non_loopback_host(params)?;
        // Absent/empty is fine here -- `auto_generate_missing` (which runs
        // after this) fills it with `MARIADB_DEFAULT_IMAGE`, the pinned
        // managed WAL-G image, same as every other optional field on this
        // strategy. A caller-supplied image, including that default sent
        // back from the schema, is held to the immutable-digest bar.
        if let Some(image) = params
            .get("docker_image")
            .and_then(JsonValue::as_str)
            .filter(|image| !image.trim().is_empty())
        {
            validate_immutable_mariadb_image(image)?;
        }
        validate_mariadb_credentials(params)?;
        mariadb_size_profile_from_params(params)?;
        validate_service_resource_limits(params)?;
        Ok(())
    }

    fn auto_generate_missing(&self, params: &mut HashMap<String, JsonValue>) -> Result<(), String> {
        if is_empty_value(params.get("host")) {
            params.insert(
                "host".to_string(),
                JsonValue::String("localhost".to_string()),
            );
        }

        if is_empty_value(params.get("database")) {
            params.insert("database".to_string(), JsonValue::String("app".to_string()));
        }

        if is_empty_value(params.get("username")) {
            params.insert("username".to_string(), JsonValue::String("app".to_string()));
        }

        if is_empty_value(params.get("port")) {
            if let Some(port) = find_available_port(3306) {
                params.insert("port".to_string(), JsonValue::String(port.to_string()));
            }
        }

        if is_empty_value(params.get("docker_image")) {
            params.insert(
                "docker_image".to_string(),
                JsonValue::String(MARIADB_DEFAULT_IMAGE.to_string()),
            );
        }

        let size_profile = mariadb_size_profile_from_params(params)?;
        if is_empty_value(params.get("size_profile")) {
            params.insert(
                "size_profile".to_string(),
                JsonValue::String(size_profile.as_str().to_string()),
            );
        }

        if is_empty_value(params.get("resources")) {
            let resources = serde_json::to_value(size_profile.default_resource_limits())
                .map_err(|e| format!("failed to serialize MariaDB default resources: {}", e))?;
            params.insert("resources".to_string(), resources);
        }

        if is_empty_value(params.get("password")) {
            params.insert(
                "password".to_string(),
                JsonValue::String(generate_secure_password()),
            );
        }

        if is_empty_value(params.get("root_password")) {
            params.insert(
                "root_password".to_string(),
                JsonValue::String(generate_secure_password()),
            );
        }

        Ok(())
    }

    fn validate_for_update(&self, updates: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(updates)?;
        for key in updates.keys() {
            if !self.updateable_keys().contains(&key.as_str()) {
                return Err(format!(
                    "Cannot update parameter '{}' for MariaDB. Read-only parameters: {}. Updateable parameters: {}",
                    key,
                    self.readonly_keys().join(", "),
                    self.updateable_keys().join(", ")
                ));
            }
        }
        if let Some(image) = updates.get("docker_image") {
            let image = image.as_str().ok_or_else(|| {
                "MariaDB docker_image must be a string containing an immutable digest".to_string()
            })?;
            validate_immutable_mariadb_image(image)?;
        }
        Ok(())
    }

    fn updateable_keys(&self) -> Vec<&'static str> {
        vec!["port", "docker_image"]
    }

    fn readonly_keys(&self) -> Vec<&'static str> {
        vec![
            "host",
            "database",
            "username",
            "password",
            "root_password",
            "size_profile",
            "resources",
        ]
    }

    fn merge_updates(
        &self,
        existing: &mut HashMap<String, JsonValue>,
        updates: HashMap<String, JsonValue>,
    ) -> Result<(), String> {
        self.validate_for_update(&updates)?;

        for (key, value) in updates {
            existing.insert(key, value);
        }
        Ok(())
    }

    fn get_schema(&self) -> Option<JsonValue> {
        Some(json!({
            "type": "object",
            "title": "MariaDB Parameters",
            "properties": {
                "database": {
                    "type": "string",
                    "description": "Initial database name (read-only after creation)",
                    "default": "app"
                },
                "username": {
                    "type": "string",
                    "description": "Application database user (read-only after creation)",
                    "default": "app"
                },
                "password": {
                    "type": "string",
                    "description": "Application user password (read-only after creation, auto-generated if not provided)",
                    "example": "secure_password"
                },
                "root_password": {
                    "type": "string",
                    "description": "Root password used by Temps for provisioning (read-only after creation, auto-generated if not provided)",
                    "example": "secure_root_password"
                },
                "host": {
                    "type": "string",
                    "description": "Host address (read-only after creation)",
                    "default": "localhost"
                },
                "port": {
                    "type": "integer",
                    "description": "Port (updateable)",
                    "default": 3306
                },
                "docker_image": {
                    "type": "string",
                    "description": "MariaDB image (updateable), an immutable repository@sha256:<64-hex-digest> reference. Defaults to the managed MariaDB 11.4 image with WAL-G, which supports logical and physical backups and continuous archiving.",
                    "default": MARIADB_DEFAULT_IMAGE
                },
                "size_profile": {
                    "type": "string",
                    "description": "Managed MariaDB resource/tuning profile. A MariaDB service is shared; linked projects get separate databases inside it.",
                    "default": "small",
                    "enum": ["small", "standard", "dedicated"]
                }
            },
            "required": ["docker_image"],
            "readonly": ["host", "database", "username", "password", "root_password", "size_profile", "resources"]
        }))
    }

    fn service_name(&self) -> &'static str {
        "MariaDB"
    }
}

/// Redis parameter strategy
pub struct RedisParameterStrategy;

impl ParameterStrategy for RedisParameterStrategy {
    fn validate_for_creation(&self, params: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(params)?;
        reject_internal_only_keys(params, &["container_name"])?;
        reject_non_loopback_host(params)?;
        // A password shorter than the minimum used to be dropped silently and
        // replaced by a generated one, so the service ran with a password its
        // creator never chose (#2455).
        if let Some(JsonValue::String(password)) = params.get("password") {
            validate_managed_password_length("password", password)?;
        }
        // Redis requires no other parameter for creation
        Ok(())
    }

    fn auto_generate_missing(&self, params: &mut HashMap<String, JsonValue>) -> Result<(), String> {
        // Auto-assign port if not provided
        if is_empty_value(params.get("port")) {
            if let Some(port) = find_available_port(6379) {
                params.insert("port".to_string(), JsonValue::String(port.to_string()));
            }
        }

        // Default docker_image if not provided
        if is_empty_value(params.get("docker_image")) {
            params.insert(
                "docker_image".to_string(),
                JsonValue::String(crate::externalsvc::redis::DEFAULT_REDIS_IMAGE.to_string()),
            );
        }

        Ok(())
    }

    fn validate_for_update(&self, updates: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(updates)?;
        for key in updates.keys() {
            if !self.updateable_keys().contains(&key.as_str()) {
                return Err(format!(
                    "Cannot update parameter '{}' for Redis. Read-only parameters: {}. Updateable parameters: {}",
                    key,
                    self.readonly_keys().join(", "),
                    self.updateable_keys().join(", ")
                ));
            }
        }
        Ok(())
    }

    fn updateable_keys(&self) -> Vec<&'static str> {
        vec!["port", "docker_image"]
    }

    fn readonly_keys(&self) -> Vec<&'static str> {
        vec!["password"]
    }

    fn merge_updates(
        &self,
        existing: &mut HashMap<String, JsonValue>,
        updates: HashMap<String, JsonValue>,
    ) -> Result<(), String> {
        self.validate_for_update(&updates)?;

        for (key, value) in updates {
            existing.insert(key, value);
        }
        Ok(())
    }

    fn get_schema(&self) -> Option<JsonValue> {
        Some(json!({
            "type": "object",
            "title": "Redis Parameters",
            "properties": {
                "password": {
                    "type": "string",
                    "description": format!(
                        "Redis password (read-only after creation, at least {MIN_MANAGED_PASSWORD_LEN} characters, auto-generated if not provided)"
                    ),
                    "minLength": MIN_MANAGED_PASSWORD_LEN,
                    "example": "secure_password"
                },
                "port": {
                    "type": "integer",
                    "description": "Port (updateable)",
                    "default": 6379
                },
                "docker_image": {
                    "type": "string",
                    "description": format!(
                        "Docker image (updateable, e.g., {})",
                        crate::externalsvc::redis::DEFAULT_REDIS_IMAGE
                    ),
                    "default": crate::externalsvc::redis::DEFAULT_REDIS_IMAGE
                }
            },
            "readonly": ["password"]
        }))
    }

    fn service_name(&self) -> &'static str {
        "Redis"
    }
}

/// S3 parameter strategy (RustFS-backed by default)
pub struct S3ParameterStrategy;

impl ParameterStrategy for S3ParameterStrategy {
    fn validate_for_creation(&self, params: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(params)?;
        // service_type "s3" validates here but the container is created via
        // RustfsService, which deserializes params into RustfsInputConfig.
        // Reject all internal-only fields that RustfsInputConfig exposes so
        // that neither the direct rustfs/blob path nor this s3 path can be
        // used to supply a client-controlled OTLP target (SSRF) or bearer
        // token (metrics-stream poisoning).
        reject_internal_only_keys(
            params,
            &["container_name", "metrics_ingest_key", "metrics_ingest_url"],
        )?;
        reject_non_loopback_host(params)?;
        reject_known_cross_engine_image(params, "minio/minio", "RustFS")?;
        validate_managed_s3_selection(params, ManagedS3BackendKind::Rustfs)?;
        Ok(())
    }

    fn auto_generate_missing(&self, params: &mut HashMap<String, JsonValue>) -> Result<(), String> {
        // Auto-assign port if not provided
        if is_empty_value(params.get("port")) {
            if let Some(port) = find_available_port(9000) {
                params.insert("port".to_string(), JsonValue::String(port.to_string()));
            }
        }

        // Auto-assign console_port if not provided
        // IMPORTANT: Start search AFTER the API port to avoid assigning the same port
        if is_empty_value(params.get("console_port")) {
            let api_port: u16 = params
                .get("port")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .unwrap_or(9000);
            // Start searching from max(api_port + 1, 9001) to ensure different port
            let console_start = std::cmp::max(api_port + 1, 9001);
            if let Some(port) = find_available_port(console_start) {
                params.insert(
                    "console_port".to_string(),
                    JsonValue::String(port.to_string()),
                );
            }
        }

        // Default docker_image if not provided (RustFS - high-performance S3-compatible storage)
        if is_empty_value(params.get("docker_image")) {
            params.insert(
                "docker_image".to_string(),
                JsonValue::String(DEFAULT_RUSTFS_IMAGE.to_string()),
            );
        }

        // Default host if not provided
        if is_empty_value(params.get("host")) {
            params.insert(
                "host".to_string(),
                JsonValue::String("localhost".to_string()),
            );
        }

        // Default region if not provided
        if is_empty_value(params.get("region")) {
            params.insert(
                "region".to_string(),
                JsonValue::String("us-east-1".to_string()),
            );
        }

        // Auto-generate access_key if not provided
        if is_empty_value(params.get("access_key")) {
            params.insert(
                "access_key".to_string(),
                JsonValue::String(generate_access_key()),
            );
        }

        // Auto-generate secret_key if not provided
        if is_empty_value(params.get("secret_key")) {
            params.insert(
                "secret_key".to_string(),
                JsonValue::String(generate_secret_key()),
            );
        }

        Ok(())
    }

    fn validate_for_update(&self, updates: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(updates)?;
        for key in updates.keys() {
            if !self.updateable_keys().contains(&key.as_str()) {
                return Err(format!(
                    "Cannot update parameter '{}' for S3. Read-only parameters: {}. Updateable parameters: {}",
                    key,
                    self.readonly_keys().join(", "),
                    self.updateable_keys().join(", ")
                ));
            }
        }
        Ok(())
    }

    fn updateable_keys(&self) -> Vec<&'static str> {
        vec!["port", "console_port", "docker_image", "buckets"]
    }

    fn readonly_keys(&self) -> Vec<&'static str> {
        vec!["backend", "access_key", "secret_key", "host", "region"]
    }

    fn merge_updates(
        &self,
        existing: &mut HashMap<String, JsonValue>,
        mut updates: HashMap<String, JsonValue>,
    ) -> Result<(), String> {
        self.validate_for_update(&updates)?;
        normalize_buckets_update(&mut updates)?;

        for (key, value) in updates {
            if key == "buckets" && matches!(&value, JsonValue::Array(a) if a.is_empty()) {
                existing.remove("buckets");
            } else {
                existing.insert(key, value);
            }
        }
        Ok(())
    }

    fn get_schema(&self) -> Option<JsonValue> {
        Some(json!({
            "type": "object",
            "title": "S3 Parameters",
            "properties": {
                "backend": {
                    "type": "string",
                    "description": "Managed S3-compatible storage engine. RustFS is the default; Garage is a lightweight alternative.",
                    "enum": ["rustfs", "garage"],
                    "default": "rustfs"
                },
                "buckets": buckets_schema(),
                "access_key": {
                    "type": "string",
                    "description": "Access key (read-only after creation, auto-generated)",
                    "example": "AKIAIOSFODNN7EXAMPLE"
                },
                "secret_key": {
                    "type": "string",
                    "description": "Secret key (read-only after creation, auto-generated)",
                    "example": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
                },
                "host": {
                    "type": "string",
                    "description": "Host address (read-only after creation)",
                    "default": "localhost"
                },
                "region": {
                    "type": "string",
                    "description": "S3 region (read-only after creation)",
                    "default": "us-east-1"
                },
                "port": {
                    "type": "integer",
                    "description": "API port (updateable)",
                    "default": 9000
                },
                "console_port": {
                    "type": "integer",
                    "description": "Console port (updateable)",
                    "default": 9001
                },
                "docker_image": {
                    "type": "string",
                    "description": "Docker image (updateable)",
                    "default": DEFAULT_RUSTFS_IMAGE
                }
            },
            "readonly": ["backend", "access_key", "secret_key", "host", "region"]
        }))
    }

    fn service_name(&self) -> &'static str {
        "S3"
    }
}

/// MinIO parameter strategy (deprecated - kept for backward compatibility)
pub struct MinioParameterStrategy;

impl ParameterStrategy for MinioParameterStrategy {
    fn validate_for_creation(&self, params: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(params)?;
        reject_internal_only_keys(params, &["container_name"])?;
        reject_non_loopback_host(params)?;
        // RustFS images are accepted: `S3Service` runs them with RustFS's
        // env/command when `server` is `rustfs`, and RustFS is this engine's
        // default now that MinIO no longer publishes images.
        validate_s3_server_kind(params)?;
        Ok(())
    }

    fn auto_generate_missing(&self, params: &mut HashMap<String, JsonValue>) -> Result<(), String> {
        // Auto-assign port if not provided
        if is_empty_value(params.get("port")) {
            if let Some(port) = find_available_port(9000) {
                params.insert("port".to_string(), JsonValue::String(port.to_string()));
            }
        }

        // Default docker_image if not provided (pinned to specific version for
        // reproducibility). MinIO no longer publishes server images, so new
        // services run RustFS, which serves the same S3 API.
        if is_empty_value(params.get("docker_image")) {
            params.insert(
                "docker_image".to_string(),
                JsonValue::String(DEFAULT_RUSTFS_IMAGE.to_string()),
            );
        }

        // Store which server the image runs, so it never has to be worked
        // out again. The default image is RustFS; for any other image left
        // without `server`, `S3Service::init` reads the pulled image's
        // metadata and the resolved kind is stored with the other inferred
        // parameters.
        if is_empty_value(params.get("server"))
            && params.get("docker_image").and_then(JsonValue::as_str) == Some(DEFAULT_RUSTFS_IMAGE)
        {
            params.insert(
                "server".to_string(),
                JsonValue::String(S3ServerKind::Rustfs.as_str().to_string()),
            );
        }

        // Never fall back to MinIO's well-known root credentials.
        if is_empty_value(params.get("access_key")) {
            params.insert(
                "access_key".to_string(),
                JsonValue::String(generate_access_key()),
            );
        }

        // Generate an independent secret for every managed instance.
        if is_empty_value(params.get("secret_key")) {
            params.insert(
                "secret_key".to_string(),
                JsonValue::String(generate_secret_key()),
            );
        }

        Ok(())
    }

    fn validate_for_update(&self, updates: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(updates)?;
        for key in updates.keys() {
            if !self.updateable_keys().contains(&key.as_str()) {
                return Err(format!(
                    "Cannot update parameter '{}' for MinIO. Read-only parameters: {}. Updateable parameters: {}",
                    key,
                    self.readonly_keys().join(", "),
                    self.updateable_keys().join(", ")
                ));
            }
        }
        validate_s3_server_kind(updates)?;
        Ok(())
    }

    fn updateable_keys(&self) -> Vec<&'static str> {
        vec!["port", "docker_image", "server"]
    }

    fn readonly_keys(&self) -> Vec<&'static str> {
        vec!["access_key", "secret_key"]
    }

    fn merge_updates(
        &self,
        existing: &mut HashMap<String, JsonValue>,
        updates: HashMap<String, JsonValue>,
    ) -> Result<(), String> {
        self.validate_for_update(&updates)?;

        // The stored kind describes the stored image. A new image without a
        // `server` of its own drops it, so the next start reads the new
        // image's metadata instead of running it with the old server's
        // settings.
        let image_changed = updates.get("docker_image").is_some_and(|image| {
            !is_empty_value(Some(image)) && existing.get("docker_image") != Some(image)
        });
        if image_changed && !updates.contains_key("server") {
            existing.remove("server");
        }

        for (key, value) in updates {
            existing.insert(key, value);
        }
        Ok(())
    }

    fn get_schema(&self) -> Option<JsonValue> {
        Some(json!({
            "type": "object",
            "title": "MinIO Parameters (Deprecated)",
            "properties": {
                "access_key": {
                    "type": "string",
                    "description": "Access key (read-only after creation, auto-generated)",
                    "example": "AKIAIOSFODNN7EXAMPLE"
                },
                "secret_key": {
                    "type": "string",
                    "description": "Secret key (read-only after creation, auto-generated)",
                    "example": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
                },
                "port": {
                    "type": "integer",
                    "description": "Port (updateable)",
                    "default": 9000
                },
                "docker_image": {
                    "type": "string",
                    "description": "Docker image (updateable)",
                    "default": DEFAULT_RUSTFS_IMAGE
                },
                "server": {
                    "type": "string",
                    "enum": ["rustfs", "minio"],
                    "description": "S3 server the image runs: decides the container's credential variables, command and healthcheck (updateable; must match docker_image)",
                    "default": "rustfs"
                }
            },
            "readonly": ["access_key", "secret_key"]
        }))
    }

    fn service_name(&self) -> &'static str {
        "MinIO (Deprecated)"
    }
}

/// RustFS/Blob parameter strategy (high-performance S3-compatible storage)
pub struct RustfsParameterStrategy;

impl ParameterStrategy for RustfsParameterStrategy {
    fn validate_for_creation(&self, params: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(params)?;
        reject_internal_only_keys(
            params,
            &["container_name", "metrics_ingest_key", "metrics_ingest_url"],
        )?;
        reject_non_loopback_host(params)?;
        reject_known_cross_engine_image(params, "minio/minio", "RustFS")?;
        validate_managed_s3_selection(params, ManagedS3BackendKind::Rustfs)?;
        Ok(())
    }

    fn auto_generate_missing(&self, params: &mut HashMap<String, JsonValue>) -> Result<(), String> {
        // Auto-assign port if not provided
        if is_empty_value(params.get("port")) {
            if let Some(port) = find_available_port(9000) {
                params.insert("port".to_string(), JsonValue::String(port.to_string()));
            }
        }

        // Auto-assign console_port if not provided
        // IMPORTANT: Start search AFTER the API port to avoid assigning the same port
        if is_empty_value(params.get("console_port")) {
            let api_port: u16 = params
                .get("port")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .unwrap_or(9000);
            // Start searching from max(api_port + 1, 9001) to ensure different port
            let console_start = std::cmp::max(api_port + 1, 9001);
            if let Some(port) = find_available_port(console_start) {
                params.insert(
                    "console_port".to_string(),
                    JsonValue::String(port.to_string()),
                );
            }
        }

        // Default docker_image if not provided
        if is_empty_value(params.get("docker_image")) {
            params.insert(
                "docker_image".to_string(),
                JsonValue::String(DEFAULT_RUSTFS_IMAGE.to_string()),
            );
        }

        // Default host if not provided
        if is_empty_value(params.get("host")) {
            params.insert(
                "host".to_string(),
                JsonValue::String("localhost".to_string()),
            );
        }

        // Default region if not provided
        if is_empty_value(params.get("region")) {
            params.insert(
                "region".to_string(),
                JsonValue::String("us-east-1".to_string()),
            );
        }

        // Auto-generate access_key if not provided
        if is_empty_value(params.get("access_key")) {
            params.insert(
                "access_key".to_string(),
                JsonValue::String(generate_access_key()),
            );
        }

        // Auto-generate secret_key if not provided
        if is_empty_value(params.get("secret_key")) {
            params.insert(
                "secret_key".to_string(),
                JsonValue::String(generate_secret_key()),
            );
        }

        Ok(())
    }

    fn validate_for_update(&self, updates: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(updates)?;
        for key in updates.keys() {
            if !self.updateable_keys().contains(&key.as_str()) {
                return Err(format!(
                    "Cannot update parameter '{}' for RustFS/Blob. Read-only parameters: {}. Updateable parameters: {}",
                    key,
                    self.readonly_keys().join(", "),
                    self.updateable_keys().join(", ")
                ));
            }
        }
        Ok(())
    }

    fn updateable_keys(&self) -> Vec<&'static str> {
        vec!["port", "console_port", "docker_image", "buckets"]
    }

    fn readonly_keys(&self) -> Vec<&'static str> {
        vec!["backend", "access_key", "secret_key", "host", "region"]
    }

    fn merge_updates(
        &self,
        existing: &mut HashMap<String, JsonValue>,
        mut updates: HashMap<String, JsonValue>,
    ) -> Result<(), String> {
        self.validate_for_update(&updates)?;
        normalize_buckets_update(&mut updates)?;

        for (key, value) in updates {
            if key == "buckets" && matches!(&value, JsonValue::Array(a) if a.is_empty()) {
                existing.remove("buckets");
            } else {
                existing.insert(key, value);
            }
        }
        Ok(())
    }

    fn get_schema(&self) -> Option<JsonValue> {
        Some(json!({
            "type": "object",
            "title": "RustFS/Blob Parameters",
            "properties": {
                "backend": {
                    "type": "string",
                    "description": "Managed S3-compatible storage engine (read-only after creation)",
                    "enum": ["rustfs", "garage"],
                    "default": "rustfs"
                },
                "buckets": buckets_schema(),
                "access_key": {
                    "type": "string",
                    "description": "Access key (read-only after creation, auto-generated)",
                    "example": "AKIAIOSFODNN7EXAMPLE"
                },
                "secret_key": {
                    "type": "string",
                    "description": "Secret key (read-only after creation, auto-generated)",
                    "example": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
                },
                "host": {
                    "type": "string",
                    "description": "Host address (read-only after creation)",
                    "default": "localhost"
                },
                "region": {
                    "type": "string",
                    "description": "S3 region (read-only after creation)",
                    "default": "us-east-1"
                },
                "port": {
                    "type": "integer",
                    "description": "API port (updateable)",
                    "default": 9000
                },
                "console_port": {
                    "type": "integer",
                    "description": "Console port (updateable)",
                    "default": 9001
                },
                "docker_image": {
                    "type": "string",
                    "description": "Docker image (updateable)",
                    "default": DEFAULT_RUSTFS_IMAGE
                }
            },
            "readonly": ["access_key", "secret_key", "host", "region"]
        }))
    }

    fn service_name(&self) -> &'static str {
        "RustFS/Blob"
    }
}

/// Garage parameter strategy (managed S3 backend `garage`).
pub struct GarageParameterStrategy;

impl ParameterStrategy for GarageParameterStrategy {
    fn validate_for_creation(&self, params: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(params)?;
        // The admin token and RPC secret are generated; a client-chosen value
        // would be a credential Temps did not mint.
        reject_internal_only_keys(params, &["container_name", "admin_token", "rpc_secret"])?;
        reject_non_loopback_host(params)?;
        reject_known_cross_engine_image(params, "minio/minio", "Garage")?;
        reject_known_cross_engine_image(params, "rustfs/rustfs", "Garage")?;
        validate_managed_s3_selection(params, ManagedS3BackendKind::Garage)?;
        if let Some(access_key) = params.get("access_key").and_then(JsonValue::as_str) {
            let valid = access_key.len() == 26
                && access_key.starts_with("GK")
                && access_key[2..].chars().all(|c| c.is_ascii_hexdigit());
            if !access_key.is_empty() && !valid {
                return Err(
                    "Garage 'access_key' must be 'GK' followed by 24 hexadecimal characters"
                        .to_string(),
                );
            }
        }
        if let Some(secret_key) = params.get("secret_key").and_then(JsonValue::as_str) {
            let valid = secret_key.len() == 64 && secret_key.chars().all(|c| c.is_ascii_hexdigit());
            if !secret_key.is_empty() && !valid {
                return Err("Garage 'secret_key' must be 64 hexadecimal characters".to_string());
            }
        }
        Ok(())
    }

    fn auto_generate_missing(&self, params: &mut HashMap<String, JsonValue>) -> Result<(), String> {
        fill_missing_garage_parameters(params);
        Ok(())
    }

    fn validate_for_update(&self, updates: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(updates)?;
        for key in updates.keys() {
            if !self.updateable_keys().contains(&key.as_str()) {
                return Err(format!(
                    "Cannot update parameter '{}' for Garage. Read-only parameters: {}. Updateable parameters: {}",
                    key,
                    self.readonly_keys().join(", "),
                    self.updateable_keys().join(", ")
                ));
            }
        }
        // The container is recreated on the new image with a `garage.toml`
        // only Garage can read, so another engine's image is refused here
        // just as it is at creation.
        reject_known_cross_engine_image(updates, "minio/minio", "Garage")?;
        reject_known_cross_engine_image(updates, "rustfs/rustfs", "Garage")?;
        Ok(())
    }

    fn updateable_keys(&self) -> Vec<&'static str> {
        vec!["port", "admin_port", "docker_image", "buckets"]
    }

    fn readonly_keys(&self) -> Vec<&'static str> {
        vec![
            "backend",
            "access_key",
            "secret_key",
            "admin_token",
            "rpc_secret",
            "host",
            "region",
        ]
    }

    fn merge_updates(
        &self,
        existing: &mut HashMap<String, JsonValue>,
        mut updates: HashMap<String, JsonValue>,
    ) -> Result<(), String> {
        self.validate_for_update(&updates)?;
        normalize_buckets_update(&mut updates)?;
        for (key, value) in updates {
            if key == "buckets" && matches!(&value, JsonValue::Array(a) if a.is_empty()) {
                existing.remove("buckets");
            } else {
                existing.insert(key, value);
            }
        }
        Ok(())
    }

    fn get_schema(&self) -> Option<JsonValue> {
        Some(json!({
            "type": "object",
            "title": "Garage Parameters",
            "properties": {
                "backend": {
                    "type": "string",
                    "description": "Managed S3-compatible storage engine (read-only after creation)",
                    "enum": ["rustfs", "garage"],
                    "default": "garage"
                },
                "buckets": buckets_schema(),
                "access_key": {
                    "type": "string",
                    "description": "Service access key id (read-only, auto-generated: 'GK' + 24 hex)"
                },
                "secret_key": {
                    "type": "string",
                    "description": "Service secret key (read-only, auto-generated: 64 hex)"
                },
                "host": {
                    "type": "string",
                    "description": "Host address (read-only after creation)",
                    "default": "localhost"
                },
                "region": {
                    "type": "string",
                    "description": "S3 region (read-only after creation)",
                    "default": "us-east-1"
                },
                "port": {
                    "type": "integer",
                    "description": "S3 API port (updateable)",
                    "default": GARAGE_S3_PORT
                },
                "admin_port": {
                    "type": "integer",
                    "description": "Admin API port (updateable)",
                    "default": GARAGE_ADMIN_PORT
                },
                "docker_image": {
                    "type": "string",
                    "description": "Docker image (updateable)",
                    "default": DEFAULT_GARAGE_IMAGE
                }
            },
            "readonly": ["backend", "access_key", "secret_key", "host", "region"]
        }))
    }

    fn service_name(&self) -> &'static str {
        "Garage"
    }
}

/// MongoDB parameter strategy
pub struct MongodbParameterStrategy;

impl ParameterStrategy for MongodbParameterStrategy {
    fn validate_for_creation(&self, params: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(params)?;
        reject_internal_only_keys(params, &["container_name"])?;
        reject_non_loopback_host(params)?;
        if !params.contains_key("database") || is_empty_value(params.get("database")) {
            return Err("'database' is required for MongoDB".to_string());
        }
        if !params.contains_key("username") || is_empty_value(params.get("username")) {
            return Err("'username' is required for MongoDB".to_string());
        }
        // Password is optional - will be auto-generated if not provided, but
        // a password that is given is stored as given, so it has to clear the
        // documented minimum rather than be taken and be too weak (#2455).
        if let Some(JsonValue::String(password)) = params.get("password") {
            validate_managed_password_length("password", password)?;
        }
        Ok(())
    }

    fn auto_generate_missing(&self, params: &mut HashMap<String, JsonValue>) -> Result<(), String> {
        // Auto-assign port if not provided
        if is_empty_value(params.get("port")) {
            if let Some(port) = find_available_port(27017) {
                params.insert("port".to_string(), JsonValue::String(port.to_string()));
            }
        }

        // Default docker_image if not provided
        if is_empty_value(params.get("docker_image")) {
            params.insert(
                "docker_image".to_string(),
                JsonValue::String("mongo:latest".to_string()),
            );
        }

        // Auto-generate password if not provided
        if is_empty_value(params.get("password")) {
            params.insert(
                "password".to_string(),
                JsonValue::String(generate_secure_password()),
            );
        }

        Ok(())
    }

    fn validate_for_update(&self, updates: &HashMap<String, JsonValue>) -> Result<(), String> {
        validate_port_parameters(updates)?;
        for key in updates.keys() {
            if !self.updateable_keys().contains(&key.as_str()) {
                return Err(format!(
                    "Cannot update parameter '{}' for MongoDB. Read-only parameters: {}. Updateable parameters: {}",
                    key,
                    self.readonly_keys().join(", "),
                    self.updateable_keys().join(", ")
                ));
            }
        }
        Ok(())
    }

    fn updateable_keys(&self) -> Vec<&'static str> {
        vec!["port", "docker_image", "replica_set"]
    }

    fn readonly_keys(&self) -> Vec<&'static str> {
        vec!["database", "username", "password"]
    }

    fn merge_updates(
        &self,
        existing: &mut HashMap<String, JsonValue>,
        updates: HashMap<String, JsonValue>,
    ) -> Result<(), String> {
        self.validate_for_update(&updates)?;

        // replica_set is one-way: a standalone (None or empty) can be promoted
        // to a replica set, but unsetting or renaming an existing one would
        // strand the keyfile and orphan the local.system.replset config.
        if let Some(new_rs) = updates.get("replica_set") {
            let new_name = new_rs.as_str().unwrap_or("").trim();
            let existing_name = existing
                .get("replica_set")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if !existing_name.is_empty() && new_name != existing_name {
                return Err(format!(
                    "Cannot change 'replica_set' from '{}' to '{}': renaming or unsetting an existing replica set is not supported",
                    existing_name, new_name
                ));
            }
        }

        for (key, value) in updates {
            existing.insert(key, value);
        }
        Ok(())
    }

    fn get_schema(&self) -> Option<JsonValue> {
        Some(json!({
            "type": "object",
            "title": "MongoDB Parameters",
            "required": ["database", "username"],
            "properties": {
                "database": {
                    "type": "string",
                    "description": "Database name (read-only after creation)",
                    "example": "myapp_db"
                },
                "username": {
                    "type": "string",
                    "description": "Database user (read-only after creation)",
                    "example": "mongoadmin"
                },
                "password": {
                    "type": "string",
                    "description": format!(
                        "User password (read-only after creation, at least {MIN_MANAGED_PASSWORD_LEN} characters, auto-generated if not provided)"
                    ),
                    "minLength": MIN_MANAGED_PASSWORD_LEN,
                    "example": "secure_password"
                },
                "port": {
                    "type": "integer",
                    "description": "Port (updateable)",
                    "default": 27017
                },
                "docker_image": {
                    "type": "string",
                    "description": "Docker image (updateable, e.g., mongo:latest)",
                    "default": "mongo:latest"
                }
            },
            "readonly": ["database", "username", "password"]
        }))
    }

    fn service_name(&self) -> &'static str {
        "MongoDB"
    }
}

/// Helper: Get strategy for a service type
pub fn get_strategy(service_type: &str) -> Option<Box<dyn ParameterStrategy>> {
    match service_type {
        "mariadb" => Some(Box::new(MariaDbParameterStrategy)),
        "postgres" => Some(Box::new(PostgresParameterStrategy)),
        "redis" => Some(Box::new(RedisParameterStrategy)),
        // S3 now uses RustFS by default
        "s3" => Some(Box::new(S3ParameterStrategy)),
        "mongodb" => Some(Box::new(MongodbParameterStrategy)),
        // RustFS is used for both standalone rustfs and temps blob service
        "rustfs" | "blob" => Some(Box::new(RustfsParameterStrategy)),
        // KV service uses Redis backend
        "kv" => Some(Box::new(RedisParameterStrategy)),
        // MinIO is deprecated, kept for backward compatibility with existing services
        "minio" => Some(Box::new(MinioParameterStrategy)),
        // Managed S3 backend `garage`; the stored service type stays s3/blob
        "garage" => Some(Box::new(GarageParameterStrategy)),
        _ => None,
    }
}

// ============= Helper Functions =============

/// A `server` parameter, when present and non-empty, must be `rustfs` or
/// `minio`.
fn validate_s3_server_kind(params: &HashMap<String, JsonValue>) -> Result<(), String> {
    match params.get("server") {
        value if is_empty_value(value) => Ok(()),
        Some(JsonValue::String(value)) => S3ServerKind::parse(value)
            .map(|_| ())
            .map_err(|e| e.to_string()),
        Some(other) => Err(format!(
            "Invalid S3 server kind {other}: expected 'rustfs' or 'minio'"
        )),
        None => Ok(()),
    }
}

use crate::externalsvc::port_util::find_available_port;

fn generate_secure_password() -> String {
    use rand::RngExt;
    let mut rng = rand::rng();
    // Charset must be a subset of what `is_valid_pg_password` accepts.
    // `$` is intentionally excluded because the cluster startup script
    // uses shell expansion on env-injected passwords — see the matching
    // rule in `is_valid_pg_password`. Including it caused ~35% of
    // auto-generated passwords to fail their own validation.
    let charset: &[u8] =
        b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!@#%^&*_-+=";
    (0..32)
        .map(|_| charset[rng.random_range(0..charset.len())] as char)
        .collect()
}

/// Generate an S3-style access key (20 uppercase alphanumeric characters)
fn generate_access_key() -> String {
    use rand::RngExt;
    let mut rng = rand::rng();
    let charset: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    (0..20)
        .map(|_| charset[rng.random_range(0..charset.len())] as char)
        .collect()
}

/// Generate an S3-style secret key (40 alphanumeric characters with special chars)
fn generate_secret_key() -> String {
    use rand::RngExt;
    let mut rng = rand::rng();
    let charset: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+/";
    (0..40)
        .map(|_| charset[rng.random_range(0..charset.len())] as char)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reported bug (#2455): an empty name created a service whose
    /// container was `redis-` and whose volume was `redis_data_`, and it
    /// then blocked the name for good ("Service name '' is already used").
    #[test]
    fn an_empty_service_name_is_refused() {
        let reason = validate_service_name("").expect_err("an empty name is not a name");
        assert!(reason.contains("'name' is required"), "{reason}");
    }

    /// A name with a character Docker refuses used to reach the daemon and
    /// come back as a 500 with a raw deserialization or volume-name message.
    #[test]
    fn a_name_docker_refuses_is_refused_naming_the_character() {
        for name in ["a b/c", "Bad Name!/..", "cache/../etc", "caché"] {
            let reason = validate_service_name(name)
                .err()
                .unwrap_or_else(|| panic!("{name:?} must be refused"));
            assert!(
                reason.contains("Docker does not accept"),
                "{name:?}: {reason}"
            );
        }
    }

    /// Everything a container and volume name may hold is still accepted, so
    /// the rule does not reject names operators already use.
    #[test]
    fn names_docker_accepts_are_allowed() {
        for name in [
            "r1",
            "orders",
            "orders-staging",
            "orders_staging",
            "orders.staging",
            "temps-kv-3fa91c07",
            "A1",
            "orders-staging-eu-west-1-primary-replica-for-reports",
        ] {
            assert_eq!(validate_service_name(name), Ok(()), "{name:?}");
        }
    }

    /// The reported bug (#2455): a `port` that is not a TCP port was only
    /// parsed by Docker, which answered 500 with its own raw message
    /// (`invalid port specification: "99999"`).
    #[test]
    fn a_port_outside_the_tcp_range_is_refused() {
        for bad in [
            json!("abc"),
            json!("70000"),
            json!("99999"),
            json!("0"),
            json!("-1"),
            json!("5432 "),
            json!(99999),
            json!(0),
            json!(true),
        ] {
            let params = HashMap::from([("port".to_string(), bad.clone())]);
            let reason = validate_port_parameters(&params)
                .err()
                .unwrap_or_else(|| panic!("{bad} is not a TCP port"));
            assert!(
                reason.contains("'port' must be a TCP port number between 1 and 65535"),
                "{bad}: {reason}"
            );
        }
    }

    /// The second port an S3-compatible engine publishes is checked the same
    /// way, and the message names the parameter that is wrong.
    #[test]
    fn a_consoles_or_admin_port_is_checked_too() {
        for key in ["console_port", "admin_port"] {
            let params = HashMap::from([
                ("port".to_string(), json!("9000")),
                (key.to_string(), json!("70001")),
            ]);
            let reason = validate_port_parameters(&params)
                .err()
                .unwrap_or_else(|| panic!("{key} is not a TCP port"));
            assert!(reason.contains(&format!("'{key}'")), "{reason}");
        }
    }

    /// A port that is absent or empty means "assign me one"; a valid port, as
    /// a string or as a JSON number, is accepted.
    #[test]
    fn an_unset_port_is_left_to_auto_assignment() {
        for params in [
            HashMap::new(),
            HashMap::from([("port".to_string(), json!(""))]),
            HashMap::from([("port".to_string(), JsonValue::Null)]),
            HashMap::from([("port".to_string(), json!("6390"))]),
            HashMap::from([("port".to_string(), json!(6390))]),
            HashMap::from([("port".to_string(), json!("65535"))]),
        ] {
            assert_eq!(validate_port_parameters(&params), Ok(()), "{params:?}");
        }
    }

    /// The reported bug (#2455): a one-character password was accepted for
    /// Redis, PostgreSQL and MongoDB although the schemas document a
    /// minimum. Redis went further and silently replaced it with a generated
    /// one, so the service ran under a password nobody knew.
    #[test]
    fn a_password_below_the_documented_minimum_is_refused_by_every_engine() {
        let engines: [(&str, Box<dyn ParameterStrategy>); 4] = [
            ("redis", Box::new(RedisParameterStrategy)),
            ("postgres", Box::new(PostgresParameterStrategy)),
            (
                "mongodb",
                Box::new(MongodbParameterStrategy) as Box<dyn ParameterStrategy>,
            ),
            ("mariadb", Box::new(MariaDbParameterStrategy)),
        ];
        for (engine, strategy) in engines {
            // Four characters in eight bytes: the minimum counts characters.
            for short in ["x", "\u{e9}\u{e9}\u{e9}\u{e9}"] {
                let params = HashMap::from([
                    ("password".to_string(), json!(short)),
                    ("database".to_string(), json!("appdb")),
                    ("username".to_string(), json!("app")),
                ]);
                let reason = strategy
                    .validate_for_creation(&params)
                    .expect_err(&format!("{engine} accepts the password {short:?}"));
                assert!(
                    reason.starts_with("'password' must be at least 8 characters"),
                    "{engine}: the refusal names the field and the minimum: {reason}"
                );
            }
        }
    }

    /// An empty password is the documented "generate one for me" sentinel and
    /// stays accepted, and a password that clears the minimum is stored.
    #[test]
    fn an_empty_or_long_enough_password_is_still_accepted() {
        for password in [json!(""), json!("a-long-enough-password")] {
            let params = HashMap::from([
                ("password".to_string(), password.clone()),
                ("database".to_string(), json!("appdb")),
                ("username".to_string(), json!("app")),
            ]);
            assert_eq!(
                RedisParameterStrategy.validate_for_creation(&params),
                Ok(()),
                "{password}"
            );
            assert_eq!(
                PostgresParameterStrategy.validate_for_creation(&params),
                Ok(()),
                "{password}"
            );
        }
    }

    /// Every engine refuses a bad port on creation and on update, so no
    /// engine is left handing one to Docker.
    #[test]
    fn a_changed_host_port_is_found_and_an_unchanged_one_is_not() {
        let stored = HashMap::from([
            ("port".to_string(), json!("5432")),
            ("console_port".to_string(), json!("9001")),
            ("password".to_string(), json!("unchanged-secret")),
        ]);
        assert_eq!(changed_port_parameter(&stored, &stored.clone()), None);

        let mut edited = stored.clone();
        edited.insert("password".to_string(), json!("another-secret"));
        assert_eq!(changed_port_parameter(&stored, &edited), None);

        edited.insert("console_port".to_string(), json!("9101"));
        assert_eq!(
            changed_port_parameter(&stored, &edited),
            Some("console_port")
        );
        edited.insert("port".to_string(), json!("5433"));
        assert_eq!(changed_port_parameter(&stored, &edited), Some("port"));
    }

    #[test]
    fn every_engine_refuses_a_bad_port_on_creation_and_on_update() {
        for key in [
            "postgres", "mariadb", "redis", "s3", "minio", "rustfs", "garage", "mongodb",
        ] {
            let strategy = get_strategy(key).unwrap_or_else(|| panic!("{key} has a strategy"));
            let params = HashMap::from([
                ("port".to_string(), json!("99999")),
                ("database".to_string(), json!("appdb")),
                ("username".to_string(), json!("app")),
            ]);
            assert!(
                strategy
                    .validate_for_creation(&params)
                    .is_err_and(|reason| reason.contains("TCP port number")),
                "{key} accepts port 99999 at creation"
            );
            assert!(
                strategy
                    .validate_for_update(&HashMap::from([("port".to_string(), json!("99999"))]))
                    .is_err_and(|reason| reason.contains("TCP port number")),
                "{key} accepts port 99999 at update"
            );
        }
    }

    #[test]
    fn test_postgres_readonly_parameters() {
        let strategy = PostgresParameterStrategy;
        assert!(strategy.readonly_keys().contains(&"database"));
        assert!(strategy.readonly_keys().contains(&"username"));
        assert!(strategy.readonly_keys().contains(&"password"));
        assert!(strategy.readonly_keys().contains(&"host"));
    }

    #[test]
    fn test_postgres_updateable_parameters() {
        let strategy = PostgresParameterStrategy;
        assert!(strategy.updateable_keys().contains(&"docker_image"));
        assert!(strategy.updateable_keys().contains(&"port"));
        assert!(strategy.updateable_keys().contains(&"max_connections"));
        assert!(strategy.updateable_keys().contains(&"ssl_mode"));
    }

    /// ADR 093: the TLS mode and certificate are injected by the control
    /// plane; a client can neither create nor update them as parameters, so
    /// they can never land in the stored parameter blob.
    #[test]
    fn test_postgres_rejects_client_supplied_server_tls_parameters() {
        let strategy = PostgresParameterStrategy;
        for key in ["server_tls_mode", "server_tls_material"] {
            let params = HashMap::from([
                ("database".to_string(), JsonValue::String("app".into())),
                ("username".to_string(), JsonValue::String("app".into())),
                (key.to_string(), JsonValue::String("available".into())),
            ]);
            let err = strategy.validate_for_creation(&params).unwrap_err();
            assert!(err.contains(key), "{err}");
            let updates = HashMap::from([(key.to_string(), JsonValue::String("off".into()))]);
            assert!(strategy.validate_for_update(&updates).is_err());
        }
    }

    /// The published schema documents `postgres` as the default database and
    /// username; creation without them must apply those defaults, not refuse.
    #[test]
    fn test_postgres_creation_applies_documented_database_and_username_defaults() {
        let strategy = PostgresParameterStrategy;
        for mut params in [
            HashMap::new(),
            HashMap::from([
                ("database".to_string(), JsonValue::String(String::new())),
                ("username".to_string(), JsonValue::Null),
            ]),
        ] {
            strategy
                .validate_for_creation(&params)
                .expect("database and username are optional at creation");
            strategy.auto_generate_missing(&mut params).unwrap();
            assert_eq!(params["database"], JsonValue::String("postgres".into()));
            assert_eq!(params["username"], JsonValue::String("postgres".into()));
        }
        let schema = strategy.get_schema().unwrap();
        assert_eq!(schema["required"], serde_json::json!([]));
        assert_eq!(schema["properties"]["database"]["default"], "postgres");
        assert_eq!(schema["properties"]["username"]["default"], "postgres");
    }

    #[test]
    fn test_postgres_creation_keeps_explicit_database_and_username() {
        let strategy = PostgresParameterStrategy;
        let mut params = HashMap::from([
            ("database".to_string(), JsonValue::String("app".into())),
            ("username".to_string(), JsonValue::String("app_user".into())),
        ]);
        strategy.validate_for_creation(&params).unwrap();
        strategy.auto_generate_missing(&mut params).unwrap();
        assert_eq!(params["database"], JsonValue::String("app".into()));
        assert_eq!(params["username"], JsonValue::String("app_user".into()));

        let bad = HashMap::from([("database".to_string(), JsonValue::String("a=b".into()))]);
        assert!(strategy.validate_for_creation(&bad).is_err());
    }

    #[test]
    fn test_postgres_rejects_readonly_update() {
        let strategy = PostgresParameterStrategy;
        let mut updates = HashMap::new();
        updates.insert(
            "username".to_string(),
            JsonValue::String("newuser".to_string()),
        );

        let result = strategy.validate_for_update(&updates);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .contains("Cannot update parameter 'username'"));
    }

    #[test]
    fn test_postgres_allows_updateable_parameters() {
        let strategy = PostgresParameterStrategy;
        let mut updates = HashMap::new();
        updates.insert(
            "docker_image".to_string(),
            JsonValue::String("gotempsh/postgres-walg:18-bookworm".to_string()),
        );
        updates.insert("port".to_string(), JsonValue::String("5433".to_string()));

        let result = strategy.validate_for_update(&updates);
        assert!(result.is_ok());
    }

    #[test]
    fn test_redis_readonly_password() {
        let strategy = RedisParameterStrategy;
        let mut updates = HashMap::new();
        updates.insert(
            "password".to_string(),
            JsonValue::String("newpass".to_string()),
        );

        let result = strategy.validate_for_update(&updates);
        assert!(result.is_err());
    }

    #[test]
    fn test_redis_updateable_docker_image() {
        let strategy = RedisParameterStrategy;
        let mut updates = HashMap::new();
        updates.insert(
            "docker_image".to_string(),
            JsonValue::String("gotempsh/redis-walg:8-bookworm".to_string()),
        );

        let result = strategy.validate_for_update(&updates);
        assert!(result.is_ok());
    }

    #[test]
    fn test_mariadb_generates_defaults() {
        let strategy = MariaDbParameterStrategy;
        let mut params = HashMap::new();
        let image = "ghcr.io/gotempsh/mariadb-walg@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        params.insert(
            "docker_image".to_string(),
            JsonValue::String(image.to_string()),
        );

        strategy
            .validate_for_creation(&params)
            .expect("digest-pinned MariaDB image is accepted");
        strategy
            .auto_generate_missing(&mut params)
            .expect("defaults should generate");

        assert_eq!(
            params.get("database"),
            Some(&JsonValue::String("app".to_string()))
        );
        assert_eq!(
            params.get("username"),
            Some(&JsonValue::String("app".to_string()))
        );
        assert_eq!(
            params.get("docker_image"),
            Some(&JsonValue::String(image.to_string()))
        );
        assert_eq!(
            params.get("size_profile"),
            Some(&JsonValue::String("small".to_string()))
        );
        let resources: ServiceResourceLimits = serde_json::from_value(
            params
                .get("resources")
                .expect("MariaDB defaults should include resource limits")
                .clone(),
        )
        .expect("default MariaDB resources should deserialize");
        assert_eq!(resources.memory_mb, Some(512));
        assert_eq!(resources.memory_swap_mb, Some(768));
        assert_eq!(resources.nano_cpus, Some(750_000_000));
        assert!(params.get("password").and_then(|v| v.as_str()).is_some());
        assert!(params
            .get("root_password")
            .and_then(|v| v.as_str())
            .is_some());
    }

    #[test]
    fn test_mariadb_missing_image_defaults_instead_of_failing() {
        // A caller who names no image at all gets the pinned
        // MARIADB_DEFAULT_IMAGE from auto_generate_missing -- creation must
        // not require every caller to already know about WAL-G pinning.
        let strategy = MariaDbParameterStrategy;
        let mut params = HashMap::new();
        strategy
            .validate_for_creation(&params)
            .expect("missing image defers to auto_generate_missing, not an error");
        strategy
            .auto_generate_missing(&mut params)
            .expect("defaults should generate");
        assert_eq!(
            params.get("docker_image"),
            Some(&JsonValue::String(MARIADB_DEFAULT_IMAGE.to_string()))
        );
    }

    /// A client that fills in the schema's advertised default and sends it
    /// back, as the console and CLI do, is accepted: the default is pinned.
    #[test]
    fn test_mariadb_accepts_the_advertised_default_image() {
        let strategy = MariaDbParameterStrategy;
        let schema = strategy.get_schema().expect("a MariaDB schema");
        let advertised = schema["properties"]["docker_image"]["default"]
            .as_str()
            .expect("an advertised default image")
            .to_string();
        assert_eq!(advertised, MARIADB_DEFAULT_IMAGE);
        let params = HashMap::from([("docker_image".to_string(), JsonValue::String(advertised))]);
        strategy
            .validate_for_creation(&params)
            .expect("the advertised default must be accepted");
    }

    #[test]
    fn test_mariadb_rejects_explicit_mutable_image() {
        // A caller who *does* name an image is still held to the immutable
        // bar -- only our own known-safe default is exempt.
        let strategy = MariaDbParameterStrategy;
        let params = HashMap::from([(
            "docker_image".to_string(),
            JsonValue::String("ghcr.io/gotempsh/mariadb-walg:11.4".to_string()),
        )]);
        let mutable = strategy
            .validate_for_creation(&params)
            .expect_err("mutable image tag must fail closed");
        assert!(mutable.contains("must be immutable"));
    }

    #[test]
    fn test_mariadb_rejects_readonly_update() {
        let strategy = MariaDbParameterStrategy;
        let mut updates = HashMap::new();
        updates.insert(
            "root_password".to_string(),
            JsonValue::String("new-secure-password".to_string()),
        );

        let result = strategy.validate_for_update(&updates);
        assert!(result.is_err());
    }

    #[test]
    fn test_mariadb_rejects_invalid_size_profile() {
        let strategy = MariaDbParameterStrategy;
        let mut params = HashMap::new();
        params.insert(
            "size_profile".to_string(),
            JsonValue::String("oversized".to_string()),
        );

        let result = strategy.validate_for_creation(&params);
        assert!(result.is_err());
    }

    #[test]
    fn test_mongodb_updateable_docker_image() {
        let strategy = MongodbParameterStrategy;
        let mut updates = HashMap::new();
        updates.insert(
            "docker_image".to_string(),
            JsonValue::String("mongo:9.0".to_string()),
        );

        let result = strategy.validate_for_update(&updates);
        assert!(result.is_ok());
    }

    #[test]
    fn test_mongodb_validation_requires_database() {
        let strategy = MongodbParameterStrategy;
        let params = HashMap::new();

        let result = strategy.validate_for_creation(&params);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("database"));
    }

    #[test]
    fn test_merge_updates_rejects_readonly() {
        let strategy = PostgresParameterStrategy;
        let mut existing = HashMap::new();
        existing.insert(
            "database".to_string(),
            JsonValue::String("mydb".to_string()),
        );
        existing.insert(
            "username".to_string(),
            JsonValue::String("user".to_string()),
        );

        let mut updates = HashMap::new();
        updates.insert(
            "username".to_string(),
            JsonValue::String("newuser".to_string()),
        );

        let result = strategy.merge_updates(&mut existing, updates);
        assert!(result.is_err());
    }

    #[test]
    fn test_merge_updates_allows_updateable() {
        let strategy = PostgresParameterStrategy;
        let mut existing = HashMap::new();
        existing.insert(
            "docker_image".to_string(),
            JsonValue::String("gotempsh/postgres-walg:17-bookworm".to_string()),
        );

        let mut updates = HashMap::new();
        updates.insert(
            "docker_image".to_string(),
            JsonValue::String("gotempsh/postgres-walg:18-bookworm".to_string()),
        );

        let result = strategy.merge_updates(&mut existing, updates);
        assert!(result.is_ok());
        assert_eq!(
            existing.get("docker_image").and_then(|v| v.as_str()),
            Some("gotempsh/postgres-walg:18-bookworm")
        );
    }

    // ─── credential validators ─────────────────────────────────────

    fn pg_params(user: &str, db: &str, password: Option<&str>) -> HashMap<String, JsonValue> {
        let mut p = HashMap::new();
        p.insert("username".to_string(), JsonValue::String(user.to_string()));
        p.insert("database".to_string(), JsonValue::String(db.to_string()));
        if let Some(pw) = password {
            p.insert("password".to_string(), JsonValue::String(pw.to_string()));
        }
        p
    }

    #[test]
    fn pg_identifier_accepts_normal_names() {
        for ok in ["postgres", "my_app", "Foo", "_underscore", "x", "a1b2c3"] {
            assert!(is_valid_pg_identifier(ok), "{ok} should be valid");
        }
    }

    #[test]
    fn pg_identifier_rejects_dangerous_chars() {
        for bad in [
            "",
            "1starts_with_digit",
            "has space",
            "has-dash",
            "has.dot",
            "has=equals", // libpq would parse as connstring
            "has;semi",
            "has'quote",
            "has\"quote",
            "drop table foo",
            "host=evil.com user=postgres",
        ] {
            assert!(!is_valid_pg_identifier(bad), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn pg_identifier_rejects_too_long() {
        let too_long = "a".repeat(64);
        assert!(!is_valid_pg_identifier(&too_long));
        let just_right = "a".repeat(63);
        assert!(is_valid_pg_identifier(&just_right));
    }

    #[test]
    fn pg_password_accepts_strong_passwords() {
        for ok in [
            "p@ssw0rd!",
            "Tr0ub4dor&3",
            "correct horse battery staple",
            "AbCdEf123!@#%^&*()-+=[]{}|:,.<>/?~`",
            "πιοθβ", // unicode is fine
        ] {
            assert!(
                is_valid_pg_password(ok).is_ok(),
                "{ok:?} should be accepted, got {:?}",
                is_valid_pg_password(ok)
            );
        }
    }

    #[test]
    fn pg_password_rejects_sql_injection_payloads() {
        for bad in [
            "",
            "has'quote",
            "has\\backslash",
            "has\nnewline",
            "has\0null",
            "has$dollar",
            "'; DROP TABLE pg_authid; --",
            "x'; ALTER ROLE postgres SUPERUSER PASSWORD 'pwn'; --",
        ] {
            assert!(
                is_valid_pg_password(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn validate_credentials_accepts_clean_input() {
        let ok = pg_params("postgres", "myapp", Some("safe_password_123!"));
        assert!(validate_postgres_credentials(&ok).is_ok());
    }

    #[test]
    fn validate_credentials_rejects_libpq_redirect_in_database() {
        // psql -d "host=evil.com user=postgres" → libpq parses as connstring
        let bad = pg_params("postgres", "host=evil.com user=postgres", None);
        let err = validate_postgres_credentials(&bad).unwrap_err();
        assert!(err.contains("database"), "got: {err}");
    }

    #[test]
    fn validate_credentials_rejects_sql_injection_in_password() {
        let bad = pg_params(
            "postgres",
            "myapp",
            Some("x'; ALTER ROLE postgres SUPERUSER PASSWORD 'pwn'; --"),
        );
        let err = validate_postgres_credentials(&bad).unwrap_err();
        assert!(err.contains("password"), "got: {err}");
    }

    #[test]
    fn validate_credentials_rejects_quoted_username() {
        let bad = pg_params("evil\"user", "myapp", None);
        let err = validate_postgres_credentials(&bad).unwrap_err();
        assert!(err.contains("username"), "got: {err}");
    }

    #[test]
    fn postgres_strategy_full_creation_validation() {
        // End-to-end: validate_for_creation must fail on a bad password
        // even when database+username are otherwise fine.
        let strategy = PostgresParameterStrategy;
        let bad = pg_params("postgres", "myapp", Some("with'quote"));
        assert!(strategy.validate_for_creation(&bad).is_err());

        let ok = pg_params("postgres", "myapp", Some("strong_password_456!"));
        assert!(strategy.validate_for_creation(&ok).is_ok());
    }

    // ─── container_name IDOR guard ─────────────────────────────────────
    //
    // `container_name` is internal-only (set by `import_from_container()`).
    // A client including it in a create request could redirect every Docker
    // operation to an existing container — including a different tenant's,
    // since Docker names are global and predictable (`{service}-{slug}`).
    // These tests confirm that every strategy's `validate_for_creation`
    // rejects the field before anything is persisted.

    #[test]
    fn postgres_rejects_client_supplied_container_name() {
        let strategy = PostgresParameterStrategy;
        let mut params = HashMap::new();
        params.insert(
            "database".to_string(),
            JsonValue::String("mydb".to_string()),
        );
        params.insert(
            "username".to_string(),
            JsonValue::String("user".to_string()),
        );
        params.insert(
            "container_name".to_string(),
            JsonValue::String("postgres-victim-slug".to_string()),
        );
        let err = strategy.validate_for_creation(&params).unwrap_err();
        assert!(
            err.contains("container_name"),
            "error should mention 'container_name', got: {err}"
        );
    }

    #[test]
    fn mariadb_rejects_client_supplied_container_name() {
        let strategy = MariaDbParameterStrategy;
        let mut params = HashMap::new();
        params.insert(
            "container_name".to_string(),
            JsonValue::String("mariadb-victim-slug".to_string()),
        );
        let err = strategy.validate_for_creation(&params).unwrap_err();
        assert!(
            err.contains("container_name"),
            "error should mention 'container_name', got: {err}"
        );
    }

    #[test]
    fn redis_rejects_client_supplied_container_name() {
        let strategy = RedisParameterStrategy;
        let mut params = HashMap::new();
        params.insert(
            "container_name".to_string(),
            JsonValue::String("redis-victim-slug".to_string()),
        );
        let err = strategy.validate_for_creation(&params).unwrap_err();
        assert!(
            err.contains("container_name"),
            "error should mention 'container_name', got: {err}"
        );
    }

    #[test]
    fn s3_rejects_client_supplied_container_name() {
        let strategy = S3ParameterStrategy;
        let mut params = HashMap::new();
        params.insert(
            "container_name".to_string(),
            JsonValue::String("rustfs-victim-slug".to_string()),
        );
        let err = strategy.validate_for_creation(&params).unwrap_err();
        assert!(
            err.contains("container_name"),
            "error should mention 'container_name', got: {err}"
        );
    }

    #[test]
    fn managed_s3_and_rustfs_defaults_use_the_provider_image() {
        for strategy in [
            &S3ParameterStrategy as &dyn ParameterStrategy,
            &RustfsParameterStrategy as &dyn ParameterStrategy,
        ] {
            let mut params = HashMap::new();
            strategy
                .auto_generate_missing(&mut params)
                .expect("managed defaults must be generated");
            assert_eq!(
                params.get("docker_image").and_then(JsonValue::as_str),
                Some(DEFAULT_RUSTFS_IMAGE)
            );
            assert_eq!(
                strategy.get_schema().and_then(|schema| {
                    schema["properties"]["docker_image"]["default"]
                        .as_str()
                        .map(str::to_owned)
                }),
                Some(DEFAULT_RUSTFS_IMAGE.to_string())
            );
        }
    }

    #[test]
    fn minio_rejects_client_supplied_container_name() {
        let strategy = MinioParameterStrategy;
        let mut params = HashMap::new();
        params.insert(
            "container_name".to_string(),
            JsonValue::String("minio-victim-slug".to_string()),
        );
        let err = strategy.validate_for_creation(&params).unwrap_err();
        assert!(
            err.contains("container_name"),
            "error should mention 'container_name', got: {err}"
        );
    }

    /// MinIO no longer publishes server images, so a MinIO-engine service
    /// created without an explicit image must default to something pullable.
    #[test]
    fn minio_engine_defaults_new_services_to_rustfs() {
        let strategy = MinioParameterStrategy;
        let mut params = HashMap::new();
        strategy.auto_generate_missing(&mut params).unwrap();
        assert_eq!(
            params.get("docker_image").and_then(JsonValue::as_str),
            Some(DEFAULT_RUSTFS_IMAGE)
        );
        assert_eq!(
            strategy.get_schema().unwrap()["properties"]["docker_image"]["default"].as_str(),
            Some(DEFAULT_RUSTFS_IMAGE)
        );
        assert_eq!(
            params.get("server").and_then(JsonValue::as_str),
            Some("rustfs"),
            "a new service stores its server kind"
        );
        assert_eq!(
            strategy.get_schema().unwrap()["properties"]["server"]["default"].as_str(),
            Some("rustfs")
        );
    }

    #[test]
    fn minio_engine_keeps_an_explicit_server_kind_and_leaves_custom_images_to_detection() {
        let strategy = MinioParameterStrategy;
        let mut explicit = HashMap::from([
            (
                "docker_image".to_string(),
                JsonValue::String("registry.internal:5000/mirror/object-store:1.0.0".to_string()),
            ),
            (
                "server".to_string(),
                JsonValue::String("rustfs".to_string()),
            ),
        ]);
        strategy.validate_for_creation(&explicit).unwrap();
        strategy.auto_generate_missing(&mut explicit).unwrap();
        assert_eq!(
            explicit.get("server").and_then(JsonValue::as_str),
            Some("rustfs")
        );

        // A custom image without `server` is resolved from the pulled image's
        // metadata at init, not guessed here from its name.
        let mut custom = HashMap::from([(
            "docker_image".to_string(),
            JsonValue::String("registry.internal:5000/mirror/rustfs:1.0.0".to_string()),
        )]);
        strategy.auto_generate_missing(&mut custom).unwrap();
        assert!(!custom.contains_key("server"));
    }

    #[test]
    fn minio_engine_rejects_unknown_server_kinds() {
        let strategy = MinioParameterStrategy;
        for bad in [JsonValue::String("ceph".to_string()), JsonValue::Bool(true)] {
            let params = HashMap::from([("server".to_string(), bad.clone())]);
            let err = strategy.validate_for_creation(&params).unwrap_err();
            assert!(err.contains("rustfs") && err.contains("minio"), "{err}");
            assert!(strategy.validate_for_update(&params).is_err(), "{bad}");
        }
        let blank = HashMap::from([("server".to_string(), JsonValue::String(String::new()))]);
        assert!(strategy.validate_for_creation(&blank).is_ok());
    }

    #[test]
    fn minio_engine_image_update_without_server_drops_the_stored_kind() {
        let strategy = MinioParameterStrategy;
        let stored = || {
            HashMap::from([
                (
                    "docker_image".to_string(),
                    JsonValue::String(
                        "quay.io/minio/minio:RELEASE.2025-09-07T16-13-09Z".to_string(),
                    ),
                ),
                ("server".to_string(), JsonValue::String("minio".to_string())),
            ])
        };
        let new_image =
            JsonValue::String("registry.internal:5000/mirror/object-store:1.0.0".to_string());

        let mut existing = stored();
        strategy
            .merge_updates(
                &mut existing,
                HashMap::from([("docker_image".to_string(), new_image.clone())]),
            )
            .unwrap();
        assert_eq!(existing.get("docker_image"), Some(&new_image));
        assert!(!existing.contains_key("server"));

        let mut existing = stored();
        strategy
            .merge_updates(
                &mut existing,
                HashMap::from([
                    ("docker_image".to_string(), new_image.clone()),
                    (
                        "server".to_string(),
                        JsonValue::String("rustfs".to_string()),
                    ),
                ]),
            )
            .unwrap();
        assert_eq!(
            existing.get("server").and_then(JsonValue::as_str),
            Some("rustfs")
        );

        // Changing only the port keeps the kind.
        let mut existing = stored();
        strategy
            .merge_updates(
                &mut existing,
                HashMap::from([("port".to_string(), JsonValue::String("9100".to_string()))]),
            )
            .unwrap();
        assert_eq!(
            existing.get("server").and_then(JsonValue::as_str),
            Some("minio")
        );
    }

    #[test]
    fn storage_engines_reject_known_cross_engine_images() {
        let rustfs_image = HashMap::from([(
            "docker_image".to_string(),
            JsonValue::String("rustfs/rustfs:1.0.0-alpha.98".to_string()),
        )]);
        let minio_image = HashMap::from([(
            "docker_image".to_string(),
            JsonValue::String("minio/minio:latest".to_string()),
        )]);

        // The MinIO engine runs RustFS images (its default since MinIO
        // stopped publishing images); the RustFS engines still refuse MinIO.
        assert!(MinioParameterStrategy
            .validate_for_creation(&rustfs_image)
            .is_ok());
        assert!(RustfsParameterStrategy
            .validate_for_creation(&minio_image)
            .is_err());
        assert!(S3ParameterStrategy
            .validate_for_creation(&minio_image)
            .is_err());
        assert!(MinioParameterStrategy
            .validate_for_creation(&minio_image)
            .is_ok());
        assert!(RustfsParameterStrategy
            .validate_for_creation(&rustfs_image)
            .is_ok());
    }

    #[test]
    fn managed_creation_accepts_loopback_host_and_rejects_remote_targets() {
        for host in ["localhost", "127.0.0.1", "::1", "[::1]"] {
            let parameters =
                HashMap::from([("host".to_string(), JsonValue::String(host.to_string()))]);
            assert!(reject_non_loopback_host(&parameters).is_ok());
        }

        let parameters = HashMap::from([(
            "host".to_string(),
            JsonValue::String("169.254.169.254".to_string()),
        )]);
        assert!(reject_non_loopback_host(&parameters).is_err());
    }

    #[test]
    fn minio_generates_unique_s3_style_credentials() {
        let strategy = MinioParameterStrategy;
        let mut first = HashMap::new();
        let mut second = HashMap::new();

        strategy
            .auto_generate_missing(&mut first)
            .expect("first MinIO credentials should generate");
        strategy
            .auto_generate_missing(&mut second)
            .expect("second MinIO credentials should generate");

        let first_access = first
            .get("access_key")
            .and_then(JsonValue::as_str)
            .expect("access key should be generated");
        let first_secret = first
            .get("secret_key")
            .and_then(JsonValue::as_str)
            .expect("secret key should be generated");
        assert_ne!(first_access, "minioadmin");
        assert_ne!(first_secret, "minioadmin");
        assert_eq!(first_access.len(), 20);
        assert_eq!(first_secret.len(), 40);
        assert!(first_access
            .chars()
            .all(|character| character.is_ascii_uppercase() || character.is_ascii_digit()));
        assert!(first_secret
            .chars()
            .all(|character| character.is_ascii_alphanumeric()
                || character == '+'
                || character == '/'));
        assert_ne!(first.get("access_key"), second.get("access_key"));
        assert_ne!(first.get("secret_key"), second.get("secret_key"));
    }

    #[test]
    fn rustfs_rejects_client_supplied_container_name() {
        let strategy = RustfsParameterStrategy;
        let mut params = HashMap::new();
        params.insert(
            "container_name".to_string(),
            JsonValue::String("rustfs-victim-slug".to_string()),
        );
        let err = strategy.validate_for_creation(&params).unwrap_err();
        assert!(
            err.contains("container_name"),
            "error should mention 'container_name', got: {err}"
        );
    }

    #[test]
    fn managed_s3_and_rustfs_defaults_use_the_otel_capable_image() {
        for strategy in [
            &S3ParameterStrategy as &dyn ParameterStrategy,
            &RustfsParameterStrategy as &dyn ParameterStrategy,
        ] {
            let mut params = HashMap::new();
            strategy
                .auto_generate_missing(&mut params)
                .expect("managed defaults must be generated");
            assert_eq!(
                params.get("docker_image").and_then(JsonValue::as_str),
                Some(DEFAULT_RUSTFS_IMAGE)
            );
            assert_eq!(
                strategy
                    .get_schema()
                    .and_then(|schema| schema["properties"]["docker_image"]["default"]
                        .as_str()
                        .map(str::to_owned)),
                Some(DEFAULT_RUSTFS_IMAGE.to_string())
            );
        }
    }

    #[test]
    fn mongodb_rejects_client_supplied_container_name() {
        let strategy = MongodbParameterStrategy;
        let mut params = HashMap::new();
        params.insert(
            "database".to_string(),
            JsonValue::String("mydb".to_string()),
        );
        params.insert(
            "username".to_string(),
            JsonValue::String("user".to_string()),
        );
        params.insert(
            "container_name".to_string(),
            JsonValue::String("mongodb-victim-slug".to_string()),
        );
        let err = strategy.validate_for_creation(&params).unwrap_err();
        assert!(
            err.contains("container_name"),
            "error should mention 'container_name', got: {err}"
        );
    }

    // ─── RustFS metrics-field SSRF / metrics-poisoning guard ──────────────
    //
    // `metrics_ingest_key` and `metrics_ingest_url` are internal-only fields
    // on `RustfsInputConfig`. When both are present, `RustfsService::init()`
    // sets `RUSTFS_OBS_METRIC_ENDPOINT` and
    // `RUSTFS_OBS_ENDPOINT_METRICS_HEADERS` on the container, making it push
    // OTLP metrics to a client-controlled URL with a client-controlled bearer
    // token — SSRF from inside the Docker bridge network, and metrics-stream
    // poisoning if the attacker holds another tenant's ingest key.
    //
    // The routing detail that makes the S3 test load-bearing: a create
    // request with `service_type: "s3"` is validated by
    // `S3ParameterStrategy::validate_for_creation` but the container is
    // actually started via `RustfsService`, which deserializes the stored
    // params HashMap into `RustfsInputConfig`.  Closing the guard only on
    // `RustfsParameterStrategy` would leave the s3 path open.

    #[test]
    fn rustfs_rejects_client_supplied_metrics_ingest_key() {
        let strategy = RustfsParameterStrategy;
        let mut params = HashMap::new();
        params.insert(
            "metrics_ingest_key".to_string(),
            JsonValue::String("si_attacker_controlled_key".to_string()),
        );
        let err = strategy.validate_for_creation(&params).unwrap_err();
        assert!(
            err.contains("metrics_ingest_key"),
            "error should mention 'metrics_ingest_key', got: {err}"
        );
    }

    #[test]
    fn rustfs_rejects_client_supplied_metrics_ingest_url() {
        let strategy = RustfsParameterStrategy;
        let mut params = HashMap::new();
        params.insert(
            "metrics_ingest_url".to_string(),
            JsonValue::String("http://attacker.internal/collect".to_string()),
        );
        let err = strategy.validate_for_creation(&params).unwrap_err();
        assert!(
            err.contains("metrics_ingest_url"),
            "error should mention 'metrics_ingest_url', got: {err}"
        );
    }

    /// The routing-bypass test: service_type "s3" goes through
    /// `S3ParameterStrategy` but the container runs as `RustfsService`, so
    /// the s3 strategy must also block the RustFS-specific internal fields.
    #[test]
    fn s3_rejects_client_supplied_metrics_ingest_key() {
        let strategy = S3ParameterStrategy;
        let mut params = HashMap::new();
        params.insert(
            "metrics_ingest_key".to_string(),
            JsonValue::String("si_attacker_controlled_key".to_string()),
        );
        let err = strategy.validate_for_creation(&params).unwrap_err();
        assert!(
            err.contains("metrics_ingest_key"),
            "error should mention 'metrics_ingest_key', got: {err}"
        );
    }

    /// Regression: the UI and the parameter schema both promise users that
    /// leaving the password field empty triggers auto-generation. That only
    /// works if validation does not reject empty passwords — the
    /// auto-generator runs in `auto_generate_missing` AFTER
    /// `validate_for_creation`. An earlier bug returned 400 "password
    /// cannot be empty" before the generator could run.
    #[test]
    fn validate_credentials_accepts_empty_password_for_auto_generation() {
        let mut params = pg_params("postgres", "myapp", None);
        params.insert("password".into(), JsonValue::String(String::new()));
        assert!(
            validate_postgres_credentials(&params).is_ok(),
            "empty password must be allowed; the auto-generator fills it"
        );

        // The full strategy run must also accept empty and produce a non-empty
        // password after auto_generate_missing has run.
        let strategy = PostgresParameterStrategy;
        let mut full = pg_params("postgres", "myapp", None);
        full.insert("password".into(), JsonValue::String(String::new()));
        assert!(strategy.validate_for_creation(&full).is_ok());
        strategy.auto_generate_missing(&mut full).unwrap();
        let generated = full
            .get("password")
            .and_then(|v| v.as_str())
            .expect("password must be set after auto_generate_missing");
        assert!(
            !generated.is_empty(),
            "auto_generate_missing must fill an empty password"
        );
        assert!(
            is_valid_pg_password(generated).is_ok(),
            "auto-generated password must itself pass validation"
        );
    }

    fn string_params(pairs: &[(&str, &str)]) -> HashMap<String, JsonValue> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), JsonValue::String(v.to_string())))
            .collect()
    }

    #[test]
    fn garage_generates_every_credential_and_a_pinned_image() {
        let strategy = GarageParameterStrategy;
        let mut params = HashMap::new();
        strategy.validate_for_creation(&params).unwrap();
        strategy.auto_generate_missing(&mut params).unwrap();

        assert_eq!(
            params.get("docker_image").and_then(JsonValue::as_str),
            Some(DEFAULT_GARAGE_IMAGE)
        );
        assert!(
            !DEFAULT_GARAGE_IMAGE.ends_with(":latest") && DEFAULT_GARAGE_IMAGE.contains(':'),
            "the default Garage image must be pinned to a version tag"
        );
        let access_key = params["access_key"].as_str().unwrap();
        assert!(access_key.starts_with("GK") && access_key.len() == 26);
        assert_eq!(params["secret_key"].as_str().unwrap().len(), 64);
        assert!(params["admin_token"].as_str().unwrap().len() >= 32);
        assert_eq!(params["rpc_secret"].as_str().unwrap().len(), 64);
        assert_ne!(params["port"], params["admin_port"]);
    }

    #[test]
    fn garage_generated_secrets_are_unique_per_service() {
        let strategy = GarageParameterStrategy;
        let mut first = HashMap::new();
        let mut second = HashMap::new();
        strategy.auto_generate_missing(&mut first).unwrap();
        strategy.auto_generate_missing(&mut second).unwrap();
        for key in ["secret_key", "admin_token", "rpc_secret"] {
            assert_ne!(first[key], second[key], "{key} must not repeat");
        }
    }

    #[test]
    fn garage_rejects_client_supplied_internal_secrets() {
        let strategy = GarageParameterStrategy;
        for key in ["admin_token", "rpc_secret", "container_name"] {
            let params = string_params(&[(key, "attacker-chosen")]);
            let err = strategy.validate_for_creation(&params).unwrap_err();
            assert!(err.contains(key), "error should name '{key}': {err}");
        }
    }

    #[test]
    fn garage_rejects_malformed_keys_and_foreign_images() {
        let strategy = GarageParameterStrategy;
        assert!(strategy
            .validate_for_creation(&string_params(&[("access_key", "minioadmin")]))
            .is_err());
        assert!(strategy
            .validate_for_creation(&string_params(&[("secret_key", "short")]))
            .is_err());
        assert!(strategy
            .validate_for_creation(&string_params(&[("docker_image", "minio/minio:latest")]))
            .is_err());
        assert!(strategy
            .validate_for_creation(&string_params(&[("docker_image", "rustfs/rustfs:1.0.0")]))
            .is_err());
        assert!(strategy
            .validate_for_creation(&string_params(&[("host", "storage.example.com")]))
            .is_err());
    }

    #[test]
    fn garage_rejects_a_different_backend_in_its_own_parameters() {
        let strategy = GarageParameterStrategy;
        let err = strategy
            .validate_for_creation(&string_params(&[("backend", "rustfs")]))
            .unwrap_err();
        assert!(err.contains("garage"), "{err}");
        strategy
            .validate_for_creation(&string_params(&[("backend", "garage")]))
            .unwrap();
    }

    #[test]
    fn garage_secrets_and_backend_are_read_only_after_creation() {
        let strategy = GarageParameterStrategy;
        for key in [
            "backend",
            "access_key",
            "secret_key",
            "admin_token",
            "rpc_secret",
            "host",
            "region",
        ] {
            let updates = string_params(&[(key, "x")]);
            assert!(
                strategy.validate_for_update(&updates).is_err(),
                "{key} must be read-only"
            );
        }
        assert!(strategy
            .validate_for_update(&string_params(&[("docker_image", "dxflrs/garage:v2.1.0")]))
            .is_ok());
    }

    #[test]
    fn garage_bucket_updates_are_normalised_and_empty_clears_them() {
        let strategy = GarageParameterStrategy;
        let mut existing = HashMap::from([("buckets".to_string(), json!(["uploads"]))]);

        let updates = HashMap::from([(
            "buckets".to_string(),
            JsonValue::String(" Uploads , media ,uploads".to_string()),
        )]);
        strategy.merge_updates(&mut existing, updates).unwrap();
        assert_eq!(existing["buckets"], json!(["uploads", "media"]));

        let clear = HashMap::from([("buckets".to_string(), json!([]))]);
        strategy.merge_updates(&mut existing, clear).unwrap();
        assert!(!existing.contains_key("buckets"));
    }

    #[test]
    fn garage_schema_offers_both_backends_and_buckets() {
        let schema = GarageParameterStrategy.get_schema().unwrap();
        let backends = schema["properties"]["backend"]["enum"].as_array().unwrap();
        assert!(backends.contains(&json!("garage")) && backends.contains(&json!("rustfs")));
        assert!(schema["properties"]["buckets"].is_object());
        for secret in ["admin_token", "rpc_secret"] {
            assert!(
                schema["properties"].get(secret).is_none(),
                "{secret} is generated and must not be requested from the user"
            );
        }
    }

    #[test]
    fn s3_and_rustfs_validate_the_bucket_list_at_creation() {
        for strategy in [
            &S3ParameterStrategy as &dyn ParameterStrategy,
            &RustfsParameterStrategy as &dyn ParameterStrategy,
        ] {
            strategy
                .validate_for_creation(&HashMap::from([(
                    "buckets".to_string(),
                    json!(["uploads", "media-2"]),
                )]))
                .unwrap();
            assert!(
                strategy
                    .validate_for_creation(&HashMap::from([(
                        "buckets".to_string(),
                        json!(["Bad_Name"]),
                    )]))
                    .is_err(),
                "{} must reject an invalid bucket name",
                strategy.service_name()
            );
            assert!(
                strategy
                    .validate_for_creation(&HashMap::from([(
                        "buckets".to_string(),
                        json!(["a", "a"]),
                    )]))
                    .is_err(),
                "{} must reject duplicate buckets",
                strategy.service_name()
            );
            let too_many: Vec<String> = (0..64).map(|i| format!("bucket-{i}")).collect();
            assert!(
                strategy
                    .validate_for_creation(&HashMap::from([(
                        "buckets".to_string(),
                        json!(too_many),
                    )]))
                    .is_err(),
                "{} must cap the bucket count",
                strategy.service_name()
            );
        }
    }

    #[test]
    fn s3_without_a_backend_behaves_as_rustfs_and_rejects_garage_parameters() {
        let strategy = S3ParameterStrategy;
        strategy.validate_for_creation(&HashMap::new()).unwrap();
        strategy
            .validate_for_creation(&string_params(&[("backend", "rustfs")]))
            .unwrap();
        let err = strategy
            .validate_for_creation(&string_params(&[("backend", "garage")]))
            .unwrap_err();
        assert!(err.contains("garage"), "{err}");
    }

    #[test]
    fn garage_updates_allow_the_admin_port_and_reject_a_foreign_engine_image() {
        let strategy = GarageParameterStrategy;
        strategy
            .validate_for_update(&string_params(&[("admin_port", "3903")]))
            .unwrap();
        strategy
            .validate_for_update(&string_params(&[("docker_image", "dxflrs/garage:v2.0.0")]))
            .unwrap();
        let err = strategy
            .validate_for_update(&string_params(&[("docker_image", "rustfs/rustfs:latest")]))
            .unwrap_err();
        assert!(err.contains("incompatible with Garage"), "{err}");
        let err = strategy
            .validate_for_update(&string_params(&[("console_port", "9001")]))
            .unwrap_err();
        assert!(err.contains("console_port"), "{err}");
    }

    #[test]
    fn get_strategy_dispatches_garage() {
        let strategy = get_strategy("garage").expect("garage strategy");
        assert_eq!(
            strategy.service_name(),
            GarageParameterStrategy.service_name()
        );
    }

    /// Regression guard for the cross-tenant IDOR: a client-supplied
    /// `container_name` in a create request would make every subsequent Docker
    /// operation (start, exec, backup, restore) target that named container
    /// instead of creating a new one. Because Docker names are global and
    /// predictable (`mariadb-{slug}`), this lets a tenant redirect operations
    /// to a different tenant's live database container.
    ///
    /// The schema-level `#[schemars(skip)]` only hides the field from the UI
    /// form — it does NOT stop `serde_json::from_value` from deserialising a
    /// client-supplied value. `validate_for_creation` must reject it explicitly.
    #[test]
    fn test_mariadb_container_name_rejected_by_validate_for_creation() {
        let strategy = MariaDbParameterStrategy;
        let mut params = std::collections::HashMap::new();
        params.insert(
            "container_name".to_string(),
            serde_json::Value::String("mariadb-victim-slug".to_string()),
        );
        let result = ParameterStrategy::validate_for_creation(&strategy, &params);
        assert!(
            result.is_err(),
            "validate_for_creation must reject a client-supplied container_name"
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("container_name"),
            "error message should mention 'container_name', got: {err}"
        );
    }

    /// Regression guard for the cross-tenant IDOR: a client-supplied
    /// `container_name` in a create request would make every subsequent Docker
    /// operation (start, exec, backup, restore) target that named container
    /// instead of creating a new one. Because Docker names are global and
    /// predictable (`postgres-{slug}`), this lets a tenant redirect operations
    /// to a different tenant's live database container.
    ///
    /// The schema-level `#[schemars(skip)]` only hides the field from the UI
    /// form — it does NOT stop `serde_json::from_value` from deserialising a
    /// client-supplied value. `validate_for_creation` must reject it explicitly.
    #[test]
    fn test_postgres_container_name_rejected_by_validate_for_creation() {
        let strategy = PostgresParameterStrategy;
        let mut params = std::collections::HashMap::new();
        params.insert(
            "database".to_string(),
            serde_json::Value::String("mydb".to_string()),
        );
        params.insert(
            "username".to_string(),
            serde_json::Value::String("myuser".to_string()),
        );
        params.insert(
            "container_name".to_string(),
            serde_json::Value::String("postgres-victim-slug".to_string()),
        );
        let result = ParameterStrategy::validate_for_creation(&strategy, &params);
        assert!(
            result.is_err(),
            "validate_for_creation must reject a client-supplied container_name"
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("container_name"),
            "error message should mention 'container_name', got: {err}"
        );
    }
}
