// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-service-type container environment overrides for managed services.
//!
//! Upstream images are often tuned or worked around through environment
//! variables the service type's parameter schema does not expose (RustFS's
//! observability pipeline is configured entirely through `RUSTFS_OBS_*`, a
//! PostgreSQL image may need `TZ` or an extension's own switch). The `env`
//! parameter is an escape hatch: the operator can pass any variable the
//! container needs, **except** the ones that would let a service-level
//! setting undermine Temps:
//!
//! - a **global denylist**, shared by every engine: dynamic-loader injection
//!   (`LD_*`, `GLIBC_TUNABLES`, `PATH`), outbound proxies and TLS trust stores
//!   (they would route or intercept the bearer-token metrics push and backup
//!   uploads Temps makes from inside the container), backup storage
//!   credentials and settings, and Temps' own `TEMPS_*` namespace;
//! - a **per-engine denylist** of names Temps manages itself: credentials
//!   and authentication modes, listen addresses and ports, data and log
//!   paths, and settings Temps' backup and maintenance commands rely on.
//!
//! Denied names are refused with the reason, so the operator knows which
//! parameter to use instead. Names match case-insensitively against both
//! lists, so `http_proxy` is refused like `HTTP_PROXY`.
//!
//! Values of **secret-like** names (headers, tokens, passwords, keys) are
//! write-only: detail responses show `***`, and sending `***` back keeps the
//! stored value. Audit records carry names only.
//!
//! A service with no way to apply overrides (legacy MinIO, PostgreSQL HA
//! clusters, services imported from an existing container) refuses `env`
//! instead of ignoring it.
//!
//! The parameter is stored with the rest of the service configuration, which
//! is encrypted at rest. Overrides are applied when the container is created;
//! a container whose overrides differ from the stored ones (recorded in the
//! [`label_key`] label) is recreated, data kept, on the next update or start.

use serde_json::{Map, Value as JsonValue};
use std::collections::{BTreeMap, HashMap};
use thiserror::Error;

/// Parameter key holding the overrides: a JSON object of `NAME: "value"`.
pub const ENV_OVERRIDES_PARAMETER: &str = "env";

/// Value shown for a secret-like override in responses, and accepted on
/// update as "keep the stored value".
pub const MASKED_ENV_VALUE: &str = "***";

/// Most overrides one service may carry.
pub const MAX_ENV_OVERRIDES: usize = 64;

/// Longest accepted variable name.
pub const MAX_ENV_NAME_LEN: usize = 128;

/// Longest accepted variable value, in bytes.
pub const MAX_ENV_VALUE_LEN: usize = 4096;

/// A variable name, or a name prefix, that Temps manages itself, with why.
#[derive(Debug, Clone, Copy)]
pub struct ManagedEnv {
    /// Exact name, or prefix when `prefix` is set. Upper-case.
    pub name: &'static str,
    pub prefix: bool,
    pub reason: &'static str,
}

const fn exact(name: &'static str, reason: &'static str) -> ManagedEnv {
    ManagedEnv {
        name,
        prefix: false,
        reason,
    }
}

const fn prefix(name: &'static str, reason: &'static str) -> ManagedEnv {
    ManagedEnv {
        name,
        prefix: true,
        reason,
    }
}

impl ManagedEnv {
    fn matches(&self, upper_name: &str) -> bool {
        if self.prefix {
            upper_name.starts_with(self.name)
        } else {
            upper_name == self.name
        }
    }
}

/// The environment overrides one engine accepts: anything well formed that
/// neither [`GLOBAL_MANAGED_ENV`] nor `managed` refuses.
#[derive(Debug)]
pub struct EnvOverridePolicy {
    /// Engine name used in error messages.
    pub engine: &'static str,
    /// Names and prefixes this engine's container gets from Temps.
    pub managed: &'static [ManagedEnv],
}

const LOADER: &str = "it changes how every binary in the container is loaded, which a \
     service setting must not be able to do";
const PROXY: &str = "it would route the connections Temps makes from inside the container \
     (metrics push with its bearer token, backup uploads) through another host";
const TRUST: &str = "it changes which TLS certificates the container trusts, including for \
     backup uploads";
const BACKUP: &str = "backup storage settings and credentials are managed by Temps' backup \
     configuration";
const TEMPS: &str = "the TEMPS_ namespace is reserved for variables Temps sets";

/// Refused on every engine.
pub static GLOBAL_MANAGED_ENV: &[ManagedEnv] = &[
    prefix("LD_", LOADER),
    prefix("DYLD_", LOADER),
    exact("GLIBC_TUNABLES", LOADER),
    exact("PATH", LOADER),
    exact("HTTP_PROXY", PROXY),
    exact("HTTPS_PROXY", PROXY),
    exact("ALL_PROXY", PROXY),
    exact("FTP_PROXY", PROXY),
    exact("NO_PROXY", PROXY),
    exact("SSL_CERT_FILE", TRUST),
    exact("SSL_CERT_DIR", TRUST),
    exact("CURL_CA_BUNDLE", TRUST),
    exact("REQUESTS_CA_BUNDLE", TRUST),
    exact("NODE_EXTRA_CA_CERTS", TRUST),
    prefix("AWS_", BACKUP),
    prefix("WALG_", BACKUP),
    prefix("WALE_", BACKUP),
    prefix("AZURE_", BACKUP),
    prefix("GOOGLE_", BACKUP),
    prefix("GCS_", BACKUP),
    prefix("TEMPS_", TEMPS),
];

const RUSTFS_CREDENTIALS: &str =
    "the service's credentials are managed by Temps (the access_key and secret_key parameters)";
const RUSTFS_LISTEN: &str = "listen addresses and TLS are managed by Temps; change the port or \
     console_port parameter instead";
const RUSTFS_PATHS: &str =
    "data and log paths are the service's Docker volumes and are managed by Temps";
const RUSTFS_METRICS: &str = "Temps' metrics pipeline sets this when service metrics are enabled; \
     enable or disable metrics for the service instead";

/// RustFS (the default engine of the `s3`, `rustfs` and `blob` types).
///
/// Names checked against the `rustfs/rustfs:1.0.0` server binary
/// (`crates/obs/src/config.rs` and `crates/config/src/observability` of that
/// release), not only the standalone `rustfs-obs` crate.
pub static RUSTFS_ENV_POLICY: EnvOverridePolicy = EnvOverridePolicy {
    engine: "RustFS",
    managed: &[
        exact("RUSTFS_ACCESS_KEY", RUSTFS_CREDENTIALS),
        exact("RUSTFS_ACCESS_KEY_FILE", RUSTFS_CREDENTIALS),
        exact("RUSTFS_SECRET_KEY", RUSTFS_CREDENTIALS),
        exact("RUSTFS_SECRET_KEY_FILE", RUSTFS_CREDENTIALS),
        exact("RUSTFS_ROOT_USER", RUSTFS_CREDENTIALS),
        exact("RUSTFS_ROOT_PASSWORD", RUSTFS_CREDENTIALS),
        exact("RUSTFS_ADDRESS", RUSTFS_LISTEN),
        exact("RUSTFS_CONSOLE_ADDRESS", RUSTFS_LISTEN),
        exact("RUSTFS_TLS_PATH", RUSTFS_LISTEN),
        exact("RUSTFS_VOLUMES", RUSTFS_PATHS),
        exact("RUSTFS_OBS_LOG_DIRECTORY", RUSTFS_PATHS),
        exact("RUSTFS_OBS_METRIC_ENDPOINT", RUSTFS_METRICS),
        exact("RUSTFS_OBS_ENDPOINT_METRICS_HEADERS", RUSTFS_METRICS),
        exact("RUSTFS_OBS_METRICS_EXPORT_ENABLED", RUSTFS_METRICS),
    ],
};

/// PostgreSQL (standalone). `POSTGRES_*` carries the credentials and the
/// authentication method (`POSTGRES_HOST_AUTH_METHOD=trust` would disable
/// passwords); libpq's `PG*` variables would also change the backup and
/// maintenance commands Temps runs inside the container (`PGHOST`, `PGUSER`,
/// `PGOPTIONS`), and `PGDATA` moves the data directory off the volume.
pub static POSTGRES_ENV_POLICY: EnvOverridePolicy = EnvOverridePolicy {
    engine: "PostgreSQL",
    managed: &[
        prefix(
            "POSTGRES_",
            "credentials, the database name and the authentication method are managed by Temps \
             (the username, password and database parameters)",
        ),
        prefix(
            "PG",
            "libpq settings also apply to the backup and maintenance commands Temps runs inside \
             the container, and PGDATA is the service's data volume",
        ),
    ],
};

/// MariaDB. `MARIADB_*`/`MYSQL_*` carry the root and application
/// credentials (and switches such as `MARIADB_ALLOW_EMPTY_ROOT_PASSWORD`);
/// `MYSQL_PWD`/`MYSQL_HOST` would also change Temps' in-container clients.
/// `TZ` is pinned to UTC so binlog timestamps, and therefore point-in-time
/// recovery targets, are unambiguous.
pub static MARIADB_ENV_POLICY: EnvOverridePolicy = EnvOverridePolicy {
    engine: "MariaDB",
    managed: &[
        prefix(
            "MARIADB_",
            "credentials and initialization are managed by Temps (the username, password, \
             root_password and database parameters)",
        ),
        prefix(
            "MYSQL_",
            "credentials and client settings are managed by Temps; MYSQL_* would also change \
             the backup commands Temps runs inside the container",
        ),
        exact(
            "TZ",
            "the server timezone is pinned to UTC so binlog timestamps and point-in-time \
             recovery targets are unambiguous",
        ),
    ],
};

/// MongoDB. `MONGO_INITDB_*` carries the root credentials.
pub static MONGODB_ENV_POLICY: EnvOverridePolicy = EnvOverridePolicy {
    engine: "MongoDB",
    managed: &[prefix(
        "MONGO_",
        "credentials and initialization are managed by Temps (the username, password and \
         database parameters)",
    )],
};

/// Redis (also the engine of the `kv` type). The password is Temps'; a
/// `REDISCLI_AUTH` would change the CLI Temps' backups run inside the
/// container.
pub static REDIS_ENV_POLICY: EnvOverridePolicy = EnvOverridePolicy {
    engine: "Redis",
    managed: &[prefix(
        "REDIS",
        "the password and the redis-cli settings Temps' backups use are managed by Temps \
         (the password parameter)",
    )],
};

const GARAGE_SECRETS: &str = "Garage's RPC secret, admin and metrics tokens and its config file \
     are generated and managed by Temps";

/// Garage (managed S3 backend `garage`).
pub static GARAGE_ENV_POLICY: EnvOverridePolicy = EnvOverridePolicy {
    engine: "Garage",
    managed: &[
        prefix("GARAGE_RPC_SECRET", GARAGE_SECRETS),
        prefix("GARAGE_ADMIN_TOKEN", GARAGE_SECRETS),
        prefix("GARAGE_METRICS_TOKEN", GARAGE_SECRETS),
        exact("GARAGE_CONFIG_FILE", GARAGE_SECRETS),
        exact("GARAGE_ALLOW_WORLD_READABLE_SECRETS", GARAGE_SECRETS),
    ],
};

/// The override policy for a parameter strategy key (`s3`, `rustfs`, `blob`,
/// `garage`, `postgres`, ...), or `None` when that type takes no overrides.
///
/// The key is the one `parameter_strategies::get_strategy` takes: a Garage
/// S3 service resolves to `garage`, not `s3`, and gets Garage's policy.
pub fn policy_for_strategy(strategy_key: &str) -> Option<&'static EnvOverridePolicy> {
    match strategy_key {
        "s3" | "rustfs" | "blob" => Some(&RUSTFS_ENV_POLICY),
        "postgres" => Some(&POSTGRES_ENV_POLICY),
        "mariadb" => Some(&MARIADB_ENV_POLICY),
        "mongodb" => Some(&MONGODB_ENV_POLICY),
        "redis" | "kv" => Some(&REDIS_ENV_POLICY),
        "garage" => Some(&GARAGE_ENV_POLICY),
        // Legacy MinIO is deprecated and kept only for existing services.
        _ => None,
    }
}

/// Why an `env` parameter was refused. Every message names the variable and
/// the engine, so the operator can fix the request without guessing.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum EnvOverrideError {
    #[error("'env' is not supported for {service_type} services: {reason}")]
    NotSupported {
        service_type: String,
        reason: &'static str,
    },

    #[error("'env' must be an object of NAME: \"value\" pairs (or null to clear it), got {got}")]
    NotAnObject { got: String },

    #[error(
        "environment variable name '{name}' is invalid: use letters, digits and '_', start \
         with a letter or '_', at most {max} characters"
    )]
    InvalidName { name: String, max: usize },

    #[error("environment variable '{name}' cannot be set on {engine}: {reason}")]
    Managed {
        name: String,
        engine: &'static str,
        reason: &'static str,
    },

    #[error("value of environment variable '{name}' is invalid: {reason}")]
    InvalidValue { name: String, reason: String },

    #[error(
        "environment variable '{name}' was sent as '***' but has no stored value to keep; \
         send the real value"
    )]
    MaskWithoutValue { name: String },

    #[error("{count} environment overrides requested; at most {max} are allowed")]
    TooMany { count: usize, max: usize },
}

/// Reason given for a service type with no policy.
pub const NO_POLICY_REASON: &str =
    "this service type does not accept container environment overrides";

/// Reason given for PostgreSQL HA clusters.
pub const CLUSTER_REASON: &str = "environment overrides are not available for PostgreSQL \
     clusters yet: their members are created by the cluster reconciler, which does not apply them";

/// Reason given for services imported from an existing container.
pub const IMPORTED_REASON: &str = "the service runs an existing container Temps imported and does \
     not recreate, so overrides would never be applied; set the variable on that container instead";

/// Whether a variable's value must be treated as a secret: write-only and
/// masked in responses. Matched on `_`-separated name segments so that, e.g.,
/// `RUSTFS_OBS_LOG_KEEP_FILES` or `..._KEYSPACE_...` is not mistaken for a
/// key. A segment is secret when it is one of the markers, or when it ends in
/// a secret noun glued to a qualifier (`APIKEY`, `ACCESSTOKEN`,
/// `CLIENTSECRET`, `DBPASSWORD`), or when the name holds a connection
/// string (`..._CONNECTION_STRING`, `CONNSTR`), which embeds credentials.
/// Masking a harmless value is the cheaper mistake, so the rules err that
/// way.
pub fn is_secret_env_name(name: &str) -> bool {
    if name.to_ascii_uppercase().contains("CONNECTION_STRING") {
        return true;
    }
    const MARKERS: &[&str] = &[
        "HEADERS",
        "HEADER",
        "PASS",
        "PWD",
        "AUTH",
        "AUTHORIZATION",
        "BEARER",
        "DSN",
        "URL",
        "URI",
        "CONNSTR",
        "CONNECTIONSTRING",
    ];
    const SUFFIXES: &[&str] = &[
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "PASSPHRASE",
        "KEY",
        "CREDENTIAL",
        "CREDENTIALS",
    ];
    name.split('_').any(|segment| {
        let upper = segment.to_ascii_uppercase();
        MARKERS.iter().any(|marker| upper == *marker)
            || SUFFIXES.iter().any(|suffix| upper.ends_with(suffix))
    })
}

/// Why Temps keeps `name` for itself on `policy`'s engine, if it does.
pub fn managed_reason(policy: &EnvOverridePolicy, name: &str) -> Option<&'static str> {
    let upper = name.to_ascii_uppercase();
    GLOBAL_MANAGED_ENV
        .iter()
        .chain(policy.managed)
        .find(|managed| managed.matches(&upper))
        .map(|managed| managed.reason)
}

fn validate_name(policy: &EnvOverridePolicy, name: &str) -> Result<(), EnvOverrideError> {
    let well_formed = !name.is_empty()
        && name.len() <= MAX_ENV_NAME_LEN
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !well_formed {
        return Err(EnvOverrideError::InvalidName {
            name: name.to_string(),
            max: MAX_ENV_NAME_LEN,
        });
    }
    if let Some(reason) = managed_reason(policy, name) {
        return Err(EnvOverrideError::Managed {
            name: name.to_string(),
            engine: policy.engine,
            reason,
        });
    }
    Ok(())
}

/// Canonical string form of a value: strings as is, numbers and booleans
/// stringified (the CLI's `--set` coerces `false` and `5` to JSON scalars).
fn value_as_string(name: &str, value: &JsonValue) -> Result<String, EnvOverrideError> {
    let value = match value {
        JsonValue::String(s) => s.clone(),
        JsonValue::Bool(b) => b.to_string(),
        JsonValue::Number(n) => n.to_string(),
        other => {
            return Err(EnvOverrideError::InvalidValue {
                name: name.to_string(),
                reason: format!("expected a string, got {}", json_kind(other)),
            })
        }
    };
    if value.len() > MAX_ENV_VALUE_LEN {
        return Err(EnvOverrideError::InvalidValue {
            name: name.to_string(),
            reason: format!(
                "{} bytes is longer than the {MAX_ENV_VALUE_LEN}-byte limit",
                value.len()
            ),
        });
    }
    if value.contains('\0') {
        return Err(EnvOverrideError::InvalidValue {
            name: name.to_string(),
            reason: "it contains a NUL byte".to_string(),
        });
    }
    Ok(value)
}

fn json_kind(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "a boolean",
        JsonValue::Number(_) => "a number",
        JsonValue::String(_) => "a string",
        JsonValue::Array(_) => "an array",
        JsonValue::Object(_) => "an object",
    }
}

fn as_object(value: &JsonValue) -> Result<&Map<String, JsonValue>, EnvOverrideError> {
    value
        .as_object()
        .ok_or_else(|| EnvOverrideError::NotAnObject {
            got: json_kind(value).to_string(),
        })
}

fn to_parameter(overrides: BTreeMap<String, String>) -> Option<JsonValue> {
    if overrides.is_empty() {
        None
    } else {
        Some(JsonValue::Object(
            overrides
                .into_iter()
                .map(|(k, v)| (k, JsonValue::String(v)))
                .collect(),
        ))
    }
}

/// Validate the `env` of a create request and return its canonical stored
/// form (`None` when absent, null or empty).
///
/// Every entry must carry a real value: a `***` here has nothing to keep.
pub fn validate_for_creation(
    policy: &EnvOverridePolicy,
    value: &JsonValue,
) -> Result<Option<JsonValue>, EnvOverrideError> {
    if value.is_null() {
        return Ok(None);
    }
    let object = as_object(value)?;
    if object.len() > MAX_ENV_OVERRIDES {
        return Err(EnvOverrideError::TooMany {
            count: object.len(),
            max: MAX_ENV_OVERRIDES,
        });
    }
    let mut overrides = BTreeMap::new();
    for (name, value) in object {
        validate_name(policy, name)?;
        if value.is_null() {
            continue;
        }
        let value = value_as_string(name, value)?;
        if value == MASKED_ENV_VALUE && is_secret_env_name(name) {
            return Err(EnvOverrideError::MaskWithoutValue { name: name.clone() });
        }
        overrides.insert(name.clone(), value);
    }
    Ok(to_parameter(overrides))
}

/// Apply an `env` update to the stored overrides, as a merge patch:
///
/// - `env: null` clears every override;
/// - a `NAME: null` entry removes that variable;
/// - `NAME: "***"` on a secret-like name keeps its stored value (what a form
///   sends back after reading a masked detail response);
/// - any other `NAME: "value"` sets it.
///
/// Variables not named in the update keep their values. Returns the new
/// canonical stored form (`None` when no override is left).
pub fn merge_update(
    policy: &EnvOverridePolicy,
    existing: Option<&JsonValue>,
    update: &JsonValue,
) -> Result<Option<JsonValue>, EnvOverrideError> {
    if update.is_null() {
        return Ok(None);
    }
    let patch = as_object(update)?;
    let mut merged = stored_overrides(existing);
    for (name, value) in patch {
        // A stored name refused by today's policy can still be removed.
        if value.is_null() {
            merged.remove(name);
            continue;
        }
        validate_name(policy, name)?;
        let value = value_as_string(name, value)?;
        if value == MASKED_ENV_VALUE && is_secret_env_name(name) {
            if !merged.contains_key(name) {
                return Err(EnvOverrideError::MaskWithoutValue { name: name.clone() });
            }
            continue;
        }
        merged.insert(name.clone(), value);
    }
    if merged.len() > MAX_ENV_OVERRIDES {
        return Err(EnvOverrideError::TooMany {
            count: merged.len(),
            max: MAX_ENV_OVERRIDES,
        });
    }
    Ok(to_parameter(merged))
}

/// The stored overrides, read leniently: they were validated when written,
/// and a malformed entry is skipped rather than failing a container start.
///
/// Accepts the JSON object a local service stores and the JSON *string* it
/// becomes when parameters are flattened to strings (remote nodes).
pub fn stored_overrides(value: Option<&JsonValue>) -> BTreeMap<String, String> {
    if let Some(JsonValue::String(encoded)) = value {
        return serde_json::from_str::<JsonValue>(encoded)
            .ok()
            .filter(JsonValue::is_object)
            .map(|decoded| stored_overrides(Some(&decoded)))
            .unwrap_or_default();
    }
    value
        .and_then(JsonValue::as_object)
        .map(|object| {
            object
                .iter()
                .filter_map(|(name, value)| {
                    value_as_string(name, value)
                        .ok()
                        .map(|value| (name.clone(), value))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Replace the value of every secret-like override with [`MASKED_ENV_VALUE`],
/// for a detail response.
pub fn mask_secret_values(value: &mut JsonValue) {
    // Parameters persisted as strings (a service created by a restore) hold
    // the overrides as a JSON-encoded object. Decode it first, so its secret
    // values are masked like any other; the response then shows the object.
    if value.is_string() {
        *value = JsonValue::Object(
            stored_overrides(Some(value))
                .into_iter()
                .map(|(name, value)| (name, JsonValue::String(value)))
                .collect(),
        );
    }
    if let Some(object) = value.as_object_mut() {
        for (name, value) in object.iter_mut() {
            if is_secret_env_name(name) && !value.is_null() {
                *value = JsonValue::String(MASKED_ENV_VALUE.to_string());
            }
        }
    }
}

/// Apply `overrides` on top of a container's `NAME=value` environment: an
/// override replaces any entry Temps set for the same name, and new names
/// are appended. Order is otherwise preserved.
pub fn apply_to_container_env(env: &mut Vec<String>, overrides: &BTreeMap<String, String>) {
    if overrides.is_empty() {
        return;
    }
    env.retain(|entry| {
        let name = entry
            .split_once('=')
            .map_or(entry.as_str(), |(name, _)| name);
        !overrides.contains_key(name)
    });
    env.extend(
        overrides
            .iter()
            .map(|(name, value)| format!("{name}={value}")),
    );
}

/// Value of the container label recording which override names were
/// applied, so removing an override is detected as drift (an absent
/// variable cannot be told apart from one the image itself sets).
pub fn applied_names_label_value(overrides: &BTreeMap<String, String>) -> String {
    overrides.keys().cloned().collect::<Vec<_>>().join(",")
}

/// Names recorded by [`applied_names_label_value`]; an absent label (a
/// container created before overrides existed) means none.
pub fn parse_applied_names_label(label: Option<&str>) -> Vec<String> {
    label
        .unwrap_or_default()
        .split(',')
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

/// Example `env` value for parameter schemas.
pub fn schema_example() -> BTreeMap<&'static str, &'static str> {
    BTreeMap::from([("TZ", "Europe/Madrid"), ("MALLOC_ARENA_MAX", "2")])
}

/// Container label recording which override names were applied. Every
/// engine uses the same key, so a container's overrides can be read without
/// knowing its type.
pub fn label_key() -> String {
    format!("{}env_overrides", temps_core::DOCKER_LABEL_PREFIX)
}

/// The `(key, value)` label to put on a container created with `overrides`.
pub fn container_label(overrides: &BTreeMap<String, String>) -> (String, String) {
    (label_key(), applied_names_label_value(overrides))
}

/// Record `overrides` in string-valued parameters (what a service created
/// by a restore persists) as the JSON-encoded `env` parameter, which
/// [`stored_overrides`] reads back. Nothing is added when there are none.
pub fn insert_string_parameter(
    parameters: &mut std::collections::HashMap<String, String>,
    overrides: &BTreeMap<String, String>,
) {
    if overrides.is_empty() {
        return;
    }
    // A map of strings always serialises; nothing to lose if it ever did not.
    if let Ok(encoded) = serde_json::to_string(overrides) {
        parameters.insert(ENV_OVERRIDES_PARAMETER.to_string(), encoded);
    }
}

/// Read the stored overrides out of a service's raw parameters (the `env`
/// entry), leniently. Accepts both the JSON object a local service stores
/// and the JSON string a remote node receives after parameters are
/// flattened to strings.
pub fn from_parameters(parameters: &JsonValue) -> BTreeMap<String, String> {
    stored_overrides(parameters.get(ENV_OVERRIDES_PARAMETER))
}

/// Why a container's environment no longer matches `desired`, or `None`:
///
/// - an override is missing from the container or has another value;
/// - a name recorded in the container's [`label_key`] label is no longer
///   desired (a *removed* override leaves nothing to compare against).
///
/// Only variable *names* appear in the reason: values may be secrets.
pub fn drift_reason(
    actual_env: &[String],
    labels: Option<&HashMap<String, String>>,
    desired: &BTreeMap<String, String>,
) -> Option<String> {
    let applied = parse_applied_names_label(
        labels
            .and_then(|labels| labels.get(&label_key()))
            .map(String::as_str),
    );
    let mut reasons = Vec::new();
    let removed: Vec<&str> = applied
        .iter()
        .filter(|name| !desired.contains_key(name.as_str()))
        .map(String::as_str)
        .collect();
    if !removed.is_empty() {
        reasons.push(format!(
            "environment overrides removed: {}",
            removed.join(", ")
        ));
    }
    let changed: Vec<&str> = desired
        .iter()
        .filter(|(name, value)| !actual_env.contains(&format!("{name}={value}")))
        .map(|(name, _)| name.as_str())
        .collect();
    if !changed.is_empty() {
        reasons.push(format!(
            "environment overrides changed: {}",
            changed.join(", ")
        ));
    }
    if reasons.is_empty() {
        None
    } else {
        Some(reasons.join("; "))
    }
}

/// Inspect `container_name` and report its [`drift_reason`] against
/// `desired`. `None` when the container cannot be inspected: an unknown
/// state must not trigger a recreate.
pub async fn container_drift(
    docker: &bollard::Docker,
    container_name: &str,
    desired: &BTreeMap<String, String>,
) -> Option<String> {
    let info = match docker
        .inspect_container(
            container_name,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
    {
        Ok(info) => info,
        Err(error) => {
            tracing::warn!(
                "Could not inspect container {} for environment override drift, keeping it as is: {}",
                container_name,
                error
            );
            return None;
        }
    };
    let config = info.config.as_ref();
    let actual_env = config.and_then(|c| c.env.clone()).unwrap_or_default();
    drift_reason(&actual_env, config.and_then(|c| c.labels.as_ref()), desired)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rustfs() -> &'static EnvOverridePolicy {
        policy_for_strategy("rustfs").expect("rustfs has a policy")
    }

    #[test]
    fn every_managed_engine_has_a_policy_except_legacy_minio() {
        for (key, engine) in [
            ("s3", "RustFS"),
            ("rustfs", "RustFS"),
            ("blob", "RustFS"),
            ("garage", "Garage"),
            ("postgres", "PostgreSQL"),
            ("redis", "Redis"),
            ("kv", "Redis"),
            ("mariadb", "MariaDB"),
            ("mongodb", "MongoDB"),
        ] {
            assert_eq!(
                policy_for_strategy(key).map(|p| p.engine),
                Some(engine),
                "{key}"
            );
        }
        assert!(policy_for_strategy("minio").is_none());
        assert!(policy_for_strategy("unknown").is_none());
    }

    /// The acceptance case of the issue: the two documented knobs that stop
    /// RustFS's stdout metric dump are accepted and stored as given.
    #[test]
    fn accepts_the_documented_rustfs_observability_settings() {
        let stored = validate_for_creation(
            rustfs(),
            &json!({
                "RUSTFS_OBS_USE_STDOUT": "false",
                "RUSTFS_OBS_ENDPOINT": "http://otel-collector:4318",
            }),
        )
        .expect("valid overrides");

        assert_eq!(
            stored,
            Some(json!({
                "RUSTFS_OBS_ENDPOINT": "http://otel-collector:4318",
                "RUSTFS_OBS_USE_STDOUT": "false",
            }))
        );
    }

    #[test]
    fn scalars_are_stored_as_strings() {
        let stored = validate_for_creation(
            rustfs(),
            &json!({ "RUSTFS_OBS_USE_STDOUT": false, "RUSTFS_OBS_METER_INTERVAL": 30 }),
        )
        .expect("valid");
        assert_eq!(
            stored,
            Some(json!({ "RUSTFS_OBS_METER_INTERVAL": "30", "RUSTFS_OBS_USE_STDOUT": "false" }))
        );
    }

    #[test]
    fn managed_names_are_refused_with_the_reason() {
        for name in [
            "RUSTFS_ACCESS_KEY",
            "RUSTFS_SECRET_KEY",
            "RUSTFS_ADDRESS",
            "RUSTFS_CONSOLE_ADDRESS",
            "RUSTFS_VOLUMES",
            // Under RUSTFS_OBS_, which is otherwise open, still Temps' own.
            "RUSTFS_OBS_LOG_DIRECTORY",
            "RUSTFS_OBS_METRIC_ENDPOINT",
            "RUSTFS_OBS_ENDPOINT_METRICS_HEADERS",
        ] {
            let error = validate_for_creation(rustfs(), &json!({ name: "x" }))
                .expect_err("managed name must be refused");
            assert!(
                matches!(&error, EnvOverrideError::Managed { name: n, .. } if n == name),
                "{name}: {error}"
            );
            let message = error.to_string();
            assert!(
                message.contains(name) && message.contains("cannot be set on RustFS"),
                "{message}"
            );
        }
    }

    /// The point of the parameter: a variable Temps knows nothing about is
    /// passed through, on every engine.
    #[test]
    fn unknown_variables_are_accepted_on_every_engine() {
        for key in [
            "rustfs", "garage", "postgres", "redis", "mariadb", "mongodb",
        ] {
            let policy = policy_for_strategy(key).expect("policy");
            let stored = validate_for_creation(
                policy,
                &json!({ "MALLOC_ARENA_MAX": "2", "lower_case_ok": "1" }),
            )
            .unwrap_or_else(|e| panic!("{key}: {e}"));
            assert_eq!(
                stored,
                Some(json!({ "MALLOC_ARENA_MAX": "2", "lower_case_ok": "1" })),
                "{key}"
            );
        }
        // TZ is only pinned on MariaDB.
        assert!(
            validate_for_creation(&POSTGRES_ENV_POLICY, &json!({ "TZ": "Europe/Madrid" })).is_ok()
        );
    }

    #[test]
    fn globally_dangerous_variables_are_refused_on_every_engine_in_any_case() {
        for key in [
            "rustfs", "garage", "postgres", "redis", "mariadb", "mongodb",
        ] {
            let policy = policy_for_strategy(key).expect("policy");
            for name in [
                "LD_PRELOAD",
                "ld_library_path",
                "GLIBC_TUNABLES",
                "PATH",
                "HTTPS_PROXY",
                "http_proxy",
                "NO_PROXY",
                "SSL_CERT_FILE",
                "AWS_SECRET_ACCESS_KEY",
                "WALG_S3_PREFIX",
                "TEMPS_ANYTHING",
            ] {
                let error = validate_for_creation(policy, &json!({ name: "x" }))
                    .expect_err("denylisted name must be refused");
                assert!(
                    matches!(&error, EnvOverrideError::Managed { name: n, .. } if n == name),
                    "{key}/{name}: {error}"
                );
                assert!(
                    error
                        .to_string()
                        .starts_with(&format!("environment variable '{name}' cannot be set on ")),
                    "{error}"
                );
            }
        }
        assert_eq!(
            validate_for_creation(&REDIS_ENV_POLICY, &json!({ "LD_PRELOAD": "/tmp/x.so" }))
                .expect_err("refused")
                .to_string(),
            format!("environment variable 'LD_PRELOAD' cannot be set on Redis: {LOADER}")
        );
    }

    /// Per-engine names that would undermine credentials, authentication,
    /// data paths or Temps' own in-container commands.
    #[test]
    fn engine_managed_names_are_refused() {
        let cases: &[(&EnvOverridePolicy, &[&str])] = &[
            (
                &POSTGRES_ENV_POLICY,
                &[
                    "POSTGRES_PASSWORD",
                    "POSTGRES_HOST_AUTH_METHOD",
                    "postgres_user",
                    "PGDATA",
                    "PGPASSWORD",
                    "PGOPTIONS",
                ],
            ),
            (
                &MARIADB_ENV_POLICY,
                &[
                    "MARIADB_ROOT_PASSWORD",
                    "MARIADB_ALLOW_EMPTY_ROOT_PASSWORD",
                    "MYSQL_PWD",
                    "MYSQL_ROOT_HOST",
                    "TZ",
                ],
            ),
            (
                &MONGODB_ENV_POLICY,
                &["MONGO_INITDB_ROOT_PASSWORD", "MONGO_INITDB_ROOT_USERNAME"],
            ),
            (&REDIS_ENV_POLICY, &["REDIS_PASSWORD", "REDISCLI_AUTH"]),
            (
                &GARAGE_ENV_POLICY,
                &[
                    "GARAGE_RPC_SECRET",
                    "GARAGE_RPC_SECRET_FILE",
                    "GARAGE_ADMIN_TOKEN",
                    "GARAGE_METRICS_TOKEN_FILE",
                    "GARAGE_CONFIG_FILE",
                    "GARAGE_ALLOW_WORLD_READABLE_SECRETS",
                ],
            ),
            (
                &RUSTFS_ENV_POLICY,
                &[
                    "RUSTFS_ACCESS_KEY_FILE",
                    "RUSTFS_SECRET_KEY_FILE",
                    "RUSTFS_TLS_PATH",
                ],
            ),
        ];
        for (policy, names) in cases {
            for name in *names {
                let error = validate_for_creation(policy, &json!({ *name: "x" }))
                    .expect_err("managed name must be refused");
                assert!(
                    error
                        .to_string()
                        .contains(&format!("'{name}' cannot be set on {}", policy.engine)),
                    "{error}"
                );
            }
        }
        // Engine lists do not leak into each other.
        assert!(validate_for_creation(&REDIS_ENV_POLICY, &json!({ "PGDATA": "/x" })).is_ok());
        assert!(validate_for_creation(&POSTGRES_ENV_POLICY, &json!({ "REDIS_X": "1" })).is_ok());
    }

    #[test]
    fn malformed_names_and_values_are_refused() {
        for name in [
            "RUSTFS OBS",
            "RUSTFS_OBS=X",
            "1RUSTFS_OBS",
            "A-B",
            "",
            &"A".repeat(MAX_ENV_NAME_LEN + 1),
        ] {
            assert!(
                matches!(
                    validate_for_creation(rustfs(), &json!({ name: "x" })),
                    Err(EnvOverrideError::InvalidName { .. })
                ),
                "{name:?}"
            );
        }
        assert!(matches!(
            validate_for_creation(rustfs(), &json!({ "RUSTFS_OBS_ENDPOINT": ["a"] })),
            Err(EnvOverrideError::InvalidValue { .. })
        ));
        assert!(matches!(
            validate_for_creation(rustfs(), &json!({ "RUSTFS_OBS_ENDPOINT": "a\u{0}b" })),
            Err(EnvOverrideError::InvalidValue { .. })
        ));
        assert!(matches!(
            validate_for_creation(
                rustfs(),
                &json!({ "RUSTFS_OBS_ENDPOINT": "x".repeat(MAX_ENV_VALUE_LEN + 1) })
            ),
            Err(EnvOverrideError::InvalidValue { .. })
        ));
        assert!(matches!(
            validate_for_creation(rustfs(), &json!("RUSTFS_OBS_USE_STDOUT=false")),
            Err(EnvOverrideError::NotAnObject { .. })
        ));
    }

    #[test]
    fn too_many_overrides_are_refused() {
        let many: Map<String, JsonValue> = (0..=MAX_ENV_OVERRIDES)
            .map(|i| (format!("RUSTFS_OBS_X{i}"), json!("1")))
            .collect();
        assert!(matches!(
            validate_for_creation(rustfs(), &JsonValue::Object(many)),
            Err(EnvOverrideError::TooMany { .. })
        ));
    }

    #[test]
    fn secret_names_are_matched_on_whole_segments() {
        for name in [
            "RUSTFS_OBS_ENDPOINT_HEADERS",
            "RUSTFS_OBS_ENDPOINT_TRACES_HEADERS",
            "SOME_API_TOKEN",
            "DB_PASSWORD",
            "X_API_KEY",
            "SENTRY_DSN",
            "WEBHOOK_URL",
            "redis_pass",
            "SERVICE_APIKEY",
            "OAUTH_ACCESSTOKEN",
            "OIDC_CLIENTSECRET",
            "TLS_PRIVATEKEY",
            "BACKUP_PASSPHRASE",
            "DB_PASSPHRASE",
            "DATABASE_CONNECTION_STRING",
            "connection_string",
            "APP_CONNSTR",
            "apikey",
        ] {
            assert!(is_secret_env_name(name), "{name}");
        }
        for name in [
            "RUSTFS_OBS_LOG_KEEP_FILES",
            "RUSTFS_OBS_USE_STDOUT",
            "RUSTFS_OBS_ENDPOINT",
            "RUSTFS_OBS_KEYSPACE_THING",
            "TOKENS_PER_SECOND",
            "MAX_CONNECTIONS",
            "CONNECTION_TIMEOUT",
            "PASSIVE_MODE",
            "MALLOC_ARENA_MAX",
        ] {
            assert!(!is_secret_env_name(name), "{name}");
        }
    }

    /// A restored service persists string parameters: its overrides are
    /// stored JSON-encoded, read back, and still masked in responses.
    #[test]
    fn string_parameter_round_trips_and_is_masked() {
        let overrides = BTreeMap::from([
            ("TZ".to_string(), "UTC".to_string()),
            ("DB_PASSWORD".to_string(), "hunter2".to_string()),
        ]);
        let mut parameters = std::collections::HashMap::new();
        insert_string_parameter(&mut parameters, &BTreeMap::new());
        assert!(parameters.is_empty(), "no overrides, no parameter");
        insert_string_parameter(&mut parameters, &overrides);

        let mut stored = JsonValue::String(parameters[ENV_OVERRIDES_PARAMETER].clone());
        assert_eq!(stored_overrides(Some(&stored)), overrides);

        mask_secret_values(&mut stored);
        assert_eq!(
            stored,
            serde_json::json!({ "TZ": "UTC", "DB_PASSWORD": MASKED_ENV_VALUE })
        );
        assert!(!stored.to_string().contains("hunter2"));
    }

    #[test]
    fn secret_values_are_masked_and_others_shown() {
        let mut value = json!({
            "RUSTFS_OBS_ENDPOINT": "http://otel:4318",
            "RUSTFS_OBS_ENDPOINT_HEADERS": "Authorization=Bearer%20abc",
        });
        mask_secret_values(&mut value);
        assert_eq!(
            value,
            json!({
                "RUSTFS_OBS_ENDPOINT": "http://otel:4318",
                "RUSTFS_OBS_ENDPOINT_HEADERS": "***",
            })
        );
    }

    #[test]
    fn update_merges_removes_and_keeps_masked_secrets() {
        let existing = json!({
            "RUSTFS_OBS_ENDPOINT": "http://old:4318",
            "RUSTFS_OBS_ENDPOINT_HEADERS": "Authorization=Bearer%20real",
            "RUSTFS_OBS_SAMPLE_RATIO": "0.5",
        });
        let merged = merge_update(
            rustfs(),
            Some(&existing),
            &json!({
                "RUSTFS_OBS_ENDPOINT": "http://new:4318",
                // Masked value sent back by an edit form: keep the real one.
                "RUSTFS_OBS_ENDPOINT_HEADERS": "***",
                "RUSTFS_OBS_SAMPLE_RATIO": null,
                "RUSTFS_OBS_USE_STDOUT": "false",
            }),
        )
        .expect("valid update");

        assert_eq!(
            merged,
            Some(json!({
                "RUSTFS_OBS_ENDPOINT": "http://new:4318",
                "RUSTFS_OBS_ENDPOINT_HEADERS": "Authorization=Bearer%20real",
                "RUSTFS_OBS_USE_STDOUT": "false",
            }))
        );
    }

    #[test]
    fn update_with_null_clears_everything() {
        let existing = json!({ "RUSTFS_OBS_USE_STDOUT": "false" });
        assert_eq!(
            merge_update(rustfs(), Some(&existing), &JsonValue::Null),
            Ok(None)
        );
        assert_eq!(
            merge_update(
                rustfs(),
                Some(&existing),
                &json!({ "RUSTFS_OBS_USE_STDOUT": null })
            ),
            Ok(None)
        );
    }

    #[test]
    fn update_refuses_a_mask_with_nothing_to_keep_and_managed_names() {
        assert!(matches!(
            merge_update(
                rustfs(),
                None,
                &json!({ "RUSTFS_OBS_ENDPOINT_HEADERS": "***" })
            ),
            Err(EnvOverrideError::MaskWithoutValue { .. })
        ));
        assert!(matches!(
            merge_update(rustfs(), None, &json!({ "RUSTFS_SECRET_KEY": "x" })),
            Err(EnvOverrideError::Managed { .. })
        ));
    }

    #[test]
    fn overrides_replace_temps_entries_and_append_new_ones() {
        let mut env = vec![
            "RUSTFS_ACCESS_KEY=a".to_string(),
            "RUSTFS_OBS_USE_STDOUT=false".to_string(),
        ];
        let overrides = BTreeMap::from([
            ("RUSTFS_OBS_USE_STDOUT".to_string(), "true".to_string()),
            ("RUSTFS_OBS_SAMPLE_RATIO".to_string(), "0.1".to_string()),
        ]);
        apply_to_container_env(&mut env, &overrides);
        assert_eq!(
            env,
            vec![
                "RUSTFS_ACCESS_KEY=a",
                "RUSTFS_OBS_SAMPLE_RATIO=0.1",
                "RUSTFS_OBS_USE_STDOUT=true",
            ]
        );
    }

    #[test]
    fn applied_names_label_round_trips() {
        let overrides = BTreeMap::from([
            ("RUSTFS_OBS_USE_STDOUT".to_string(), "false".to_string()),
            ("RUSTFS_OBS_ENDPOINT".to_string(), "http://x".to_string()),
        ]);
        let label = applied_names_label_value(&overrides);
        assert_eq!(label, "RUSTFS_OBS_ENDPOINT,RUSTFS_OBS_USE_STDOUT");
        assert_eq!(
            parse_applied_names_label(Some(&label)),
            vec!["RUSTFS_OBS_ENDPOINT", "RUSTFS_OBS_USE_STDOUT"]
        );
        assert!(parse_applied_names_label(None).is_empty());
        assert!(parse_applied_names_label(Some("")).is_empty());
    }

    fn labels(names: &str) -> HashMap<String, String> {
        HashMap::from([(label_key(), names.to_string())])
    }

    #[test]
    fn matching_container_is_not_drift() {
        let desired = BTreeMap::from([("TZ".to_string(), "UTC".to_string())]);
        let env = vec!["POSTGRES_USER=u".to_string(), "TZ=UTC".to_string()];
        assert_eq!(drift_reason(&env, Some(&labels("TZ")), &desired), None);
        // Container from before overrides existed, none desired.
        assert_eq!(drift_reason(&env, None, &BTreeMap::new()), None);
    }

    #[test]
    fn added_changed_and_removed_overrides_are_drift_named_without_values() {
        let env = vec!["TZ=UTC".to_string(), "OLD=1".to_string()];
        let desired = BTreeMap::from([
            ("TZ".to_string(), "Europe/Madrid".to_string()),
            ("NEW".to_string(), "secret-value".to_string()),
        ]);
        let reason = drift_reason(&env, Some(&labels("OLD,TZ")), &desired).expect("drift");
        assert_eq!(
            reason,
            "environment overrides removed: OLD; environment overrides changed: NEW, TZ"
        );
        assert!(!reason.contains("secret-value"));
    }

    #[test]
    fn overrides_are_read_from_object_and_flattened_string_parameters() {
        let expected = BTreeMap::from([("TZ".to_string(), "UTC".to_string())]);
        assert_eq!(
            from_parameters(&json!({ "env": { "TZ": "UTC" } })),
            expected
        );
        assert_eq!(
            from_parameters(&json!({ "env": "{\"TZ\":\"UTC\"}" })),
            expected
        );
        assert!(from_parameters(&json!({ "env": "not json" })).is_empty());
        assert!(from_parameters(&json!({})).is_empty());
    }

    #[test]
    fn container_label_lists_applied_names() {
        let overrides = BTreeMap::from([
            ("B".to_string(), "2".to_string()),
            ("A".to_string(), "1".to_string()),
        ]);
        assert_eq!(
            container_label(&overrides),
            (label_key(), "A,B".to_string())
        );
    }
}
