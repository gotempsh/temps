// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Workload variables (ADR-052 §3).
//!
//! One assembly, two deliveries:
//!
//! 1. [`assemble`] merges the layers in precedence order (later wins):
//!    platform, service access, project, environment, workload override.
//!    Every name records which layer won and which it shadowed, so the
//!    console can explain where a value came from.
//! 2. [`Assembled::to_spec`] turns the result into a
//!    [`temps_workload::EnvSpec`]. Secrets stay **references** there: a
//!    spec, a stored revision or a node snapshot never holds a secret
//!    value.
//! 3. [`materialize`] resolves the references at the last moment, for the
//!    kind's delivery:
//!    - `Baked` (deployments): plain variables become the environment,
//!      secrets become files under `/run/secrets`, never in `docker
//!      inspect`;
//!    - `PerExec` (sandboxes): everything is resolved for one command and
//!      comes with a [`Redactor`] for its output, never stored in the
//!      instance.
//!
//! [`is_secret_variable`] classifies plain variables whose name says they
//! hold a credential (`DATABASE_URL`, `API_TOKEN`), for redaction and
//! masking. It does not move them into files: an application reading
//! `DATABASE_URL` from its environment keeps working.
//!
//! Moving them is a choice the owner of the workload makes
//! ([`CredentialDelivery`], ADR-137): [`deliver_credentials`] takes the
//! final variables of a `Baked` workload and, under
//! [`CredentialDelivery::File`], turns every credential-like one into a
//! file under [`SECRETS_DIR`], so no credential is part of the instance's
//! configured environment.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use async_trait::async_trait;
use temps_workload::driver::SecretFile;
use temps_workload::{Delivery, EnvSpec, SecretRef};

/// Where a variable comes from, in precedence order: a later layer wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Layer {
    /// Set by Temps itself (`PORT`, `TEMPS_*`).
    Platform,
    /// Produced by a linked service's access engine (`POSTGRES_URL`).
    ServiceAccess,
    Project,
    Environment,
    /// Set on this one workload.
    Workload,
}

impl Layer {
    pub fn as_str(&self) -> &'static str {
        match self {
            Layer::Platform => "platform",
            Layer::ServiceAccess => "service_access",
            Layer::Project => "project",
            Layer::Environment => "environment",
            Layer::Workload => "workload",
        }
    }
}

impl fmt::Display for Layer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum Value {
    Plain(String),
    /// Stored elsewhere (an encrypted column); resolved by [`materialize`].
    Secret {
        source: String,
    },
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // A plain value can still be a credential by name; Debug output
            // ends up in logs, so it never prints values at all.
            Value::Plain(_) => f.write_str("Plain(..)"),
            Value::Secret { source } => f.debug_struct("Secret").field("source", source).finish(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Variable {
    pub name: String,
    pub value: Value,
}

impl Variable {
    pub fn plain(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: Value::Plain(value.into()),
        }
    }

    pub fn secret(name: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: Value::Secret {
                source: source.into(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvError {
    #[error(
        "variable name '{name}' from the {layer} layer is invalid: expected [A-Za-z_][A-Za-z0-9_]*"
    )]
    InvalidName { layer: Layer, name: String },
    #[error("variable '{name}' is set twice in the {layer} layer; a layer sets each name once")]
    DuplicateInLayer { layer: Layer, name: String },
    #[error("variable '{name}' from the {layer} layer contains a NUL byte, which no process environment can hold")]
    NulInValue { layer: Layer, name: String },
    #[error("secret '{name}' (source {source_ref}) could not be resolved: {reason}")]
    Unresolved {
        name: String,
        source_ref: String,
        reason: String,
    },
    #[error("secret '{name}' resolved to a value with a NUL byte (source {source_ref})")]
    NulInSecret { name: String, source_ref: String },
    #[error(
        "variable '{name}' holds a credential and this workload delivers credentials as files, \
         but its name cannot be a file name: expected [A-Za-z_][A-Za-z0-9_]*. Rename the variable"
    )]
    NotAFileName { name: String },
}

/// Whether a variable's name says it holds a credential. Moved here from
/// `temps-ai-chat` (ADR-052 §3) so deployments and sandboxes classify the
/// same way.
pub fn is_secret_variable(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    // A key prefix names where a sandbox may write; it is not a credential.
    if name.ends_with("KEY_PREFIX") {
        return false;
    }
    ["PASSWORD", "SECRET", "TOKEN", "KEY", "URL"]
        .iter()
        .any(|marker| name.contains(marker))
}

/// Where a `Baked` workload's secret files are mounted.
pub const SECRETS_DIR: &str = "/run/secrets";

/// How a `Baked` workload receives the variables that hold credentials
/// (ADR-137). Declared secrets are files in every mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CredentialDelivery {
    /// Every variable is part of the instance's configured environment.
    #[default]
    Env,
    /// Credential-like variables are files under [`SECRETS_DIR`] and are
    /// absent from the configured environment.
    File,
}

/// Prefixes frameworks compile into the browser bundle: such a value is
/// public by construction, so its name alone does not make it a credential.
const PUBLIC_PREFIXES: &[&str] = &[
    "NEXT_PUBLIC_",
    "NUXT_PUBLIC_",
    "EXPO_PUBLIC_",
    "REACT_APP_",
    "PUBLIC_",
    "VITE_",
];

/// Shortest credential value searched for inside other variables. Shorter
/// values (`1`, `true`) occur in unrelated settings by accident.
const MIN_EMBEDDED_LEN: usize = 8;

/// Whether [`CredentialDelivery::File`] moves a variable for its name alone.
///
/// The masking rule ([`is_secret_variable`]) with the names that are not
/// credentials by construction taken out: a `*_FILE` variable holds a path
/// (the convention this delivery itself follows), and a variable with a
/// browser-bundle prefix is public.
pub fn is_credential_variable(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if upper.ends_with("_FILE") || PUBLIC_PREFIXES.iter().any(|p| upper.starts_with(p)) {
        return false;
    }
    is_secret_variable(name)
}

/// Whether a value is an address that carries no credential: a URL of only a
/// host, a port and a path, without a path segment long enough to be a token
/// (a webhook's address is a credential). Any other character may introduce a
/// part that holds one: user-info (`@`), a query (`?`), or the parameters
/// some drivers read (`;password=`).
fn is_plain_address(value: &str) -> bool {
    const TOKEN_LEN: usize = 16;
    let Some((_, rest)) = value.split_once("://") else {
        return false;
    };
    let only_host_and_path = rest.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '~' | ':' | '/' | '[' | ']')
    });
    only_host_and_path
        && rest
            .split('/')
            .skip(1)
            .all(|segment| segment.len() < TOKEN_LEN)
        && !value_embeds_credential(value)
}

/// Whether a value carries a credential whatever its variable is called: a
/// URL with a password in its authority (`scheme://user:password@host`), or
/// a PEM private key.
pub fn value_embeds_credential(value: &str) -> bool {
    if value.contains("-----BEGIN") && value.contains("PRIVATE KEY-----") {
        return true;
    }
    let Some((_, rest)) = value.split_once("://") else {
        return false;
    };
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    authority
        .rsplit_once('@')
        .and_then(|(userinfo, _)| userinfo.split_once(':'))
        .is_some_and(|(_, password)| !password.is_empty())
}

/// What a driver creates the instance with, after [`deliver_credentials`].
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Delivered {
    /// The configured environment.
    pub env: BTreeMap<String, String>,
    /// Files under [`SECRETS_DIR`], by file name: the declared secrets and,
    /// under [`CredentialDelivery::File`], the moved variables.
    pub secret_files: BTreeMap<String, String>,
    /// Names of the variables that became files, sorted.
    pub moved: Vec<String>,
    /// Names of moved variables whose file is a declared secret of the same
    /// name: the declared secret's value is the one delivered.
    pub shadowed: Vec<String>,
}

// Names only: the values are credentials.
impl fmt::Debug for Delivered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Delivered")
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field(
                "secret_files",
                &self.secret_files.keys().collect::<Vec<_>>(),
            )
            .field("moved", &self.moved)
            .field("shadowed", &self.shadowed)
            .finish()
    }
}

/// Decide what reaches the configured environment and what becomes a file.
///
/// Under [`CredentialDelivery::Env`] nothing changes: `vars` is the
/// environment and `declared_secrets` are the files.
///
/// Under [`CredentialDelivery::File`] a variable becomes the file
/// `SECRETS_DIR/<NAME>` when any of these holds:
///
/// 0. it is in `marked_secret`: whoever set it said it is a secret, whatever
///    it is called;
/// 1. its name is credential-like ([`is_credential_variable`]) and
///    `is_public` does not vouch for it (the caller's list of variables it
///    set itself and knows to be public, such as the platform's API URL);
/// 2. its value embeds a credential ([`value_embeds_credential`]);
/// 3. its value contains the value of a variable moved by 0, 1 or 2, or of a
///    declared secret (a header built from a token, a connection string
///    built from a password). A plain address that moved for its `*_URL`
///    name is no credential, and takes nothing with it.
///
/// Rules 0, 2 and 3 apply whatever `is_public` says. For every moved variable
/// `<NAME>_FILE` is set to the file's path unless the workload sets that
/// name itself, so an application or an image entrypoint that follows the
/// `*_FILE` convention finds it. Nothing of a moved value stays in the
/// environment.
pub fn deliver_credentials(
    mode: CredentialDelivery,
    vars: impl IntoIterator<Item = (String, String)>,
    declared_secrets: impl IntoIterator<Item = (String, String)>,
    is_public: &dyn Fn(&str) -> bool,
    marked_secret: &BTreeSet<String>,
) -> Result<Delivered, EnvError> {
    let mut env: BTreeMap<String, String> = vars.into_iter().collect();
    let mut secret_files: BTreeMap<String, String> = declared_secrets.into_iter().collect();
    if mode == CredentialDelivery::Env {
        return Ok(Delivered {
            env,
            secret_files,
            ..Default::default()
        });
    }

    let mut moved: BTreeSet<String> = env
        .iter()
        .filter(|(name, value)| {
            marked_secret.contains(*name)
                || (is_credential_variable(name) && !is_public(name))
                || value_embeds_credential(value)
        })
        .map(|(name, _)| name.clone())
        .collect();
    // Rule 3, to a fixed point: a variable moved for what it contains can
    // itself be contained in another. A plain address, moved only because
    // its name contains `URL`, is no credential: nothing leaves for
    // containing it.
    let mut needles: Vec<String> = secret_files
        .values()
        .chain(moved.iter().filter_map(|name| {
            env.get(name)
                .filter(|value| marked_secret.contains(name) || !is_plain_address(value))
        }))
        .filter(|value| value.len() >= MIN_EMBEDDED_LEN)
        .cloned()
        .collect();
    let mut checked = 0;
    while checked < needles.len() {
        let newly: Vec<String> = env
            .iter()
            .filter(|(name, value)| {
                !moved.contains(*name)
                    && needles[checked..]
                        .iter()
                        .any(|needle| value.contains(needle.as_str()))
            })
            .map(|(name, _)| name.clone())
            .collect();
        checked = needles.len();
        for name in newly {
            if let Some(value) = env.get(&name) {
                if value.len() >= MIN_EMBEDDED_LEN {
                    needles.push(value.clone());
                }
            }
            moved.insert(name);
        }
    }

    let mut shadowed = Vec::new();
    for name in &moved {
        // The name is the file name; a variable is not validated the way a
        // declared secret's key is, so check it here rather than leave it
        // in the environment or let it name a path.
        if !valid_name(name) {
            return Err(EnvError::NotAFileName { name: name.clone() });
        }
        let Some(value) = env.remove(name) else {
            continue;
        };
        if secret_files.contains_key(name) {
            shadowed.push(name.clone());
        } else {
            secret_files.insert(name.clone(), value);
        }
    }
    for name in &moved {
        env.entry(format!("{name}_FILE"))
            .or_insert_with(|| format!("{SECRETS_DIR}/{name}"));
    }
    Ok(Delivered {
        env,
        secret_files,
        moved: moved.into_iter().collect(),
        shadowed,
    })
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The layers to merge. Order of insertion does not matter; [`Layer`]'s
/// order does.
#[derive(Debug, Clone, Default)]
pub struct Layers {
    layers: BTreeMap<Layer, Vec<Variable>>,
}

impl Layers {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, layer: Layer, vars: impl IntoIterator<Item = Variable>) -> Self {
        self.layers.entry(layer).or_default().extend(vars);
        self
    }
}

/// One assembled variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub value: Value,
    /// The layer whose value won.
    pub layer: Layer,
    /// Lower layers that also set it, lowest first.
    pub shadows: Vec<Layer>,
}

impl Resolved {
    /// A secret reference, or a plain value whose name marks a credential.
    pub fn is_sensitive(&self, name: &str) -> bool {
        matches!(self.value, Value::Secret { .. }) || is_secret_variable(name)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Assembled {
    pub vars: BTreeMap<String, Resolved>,
}

pub fn assemble(layers: &Layers) -> Result<Assembled, EnvError> {
    let mut vars: BTreeMap<String, Resolved> = BTreeMap::new();
    for (layer, list) in &layers.layers {
        let mut seen = BTreeSet::new();
        for var in list {
            if !valid_name(&var.name) {
                return Err(EnvError::InvalidName {
                    layer: *layer,
                    name: var.name.clone(),
                });
            }
            if !seen.insert(var.name.as_str()) {
                return Err(EnvError::DuplicateInLayer {
                    layer: *layer,
                    name: var.name.clone(),
                });
            }
            if let Value::Plain(value) = &var.value {
                if value.contains('\0') {
                    return Err(EnvError::NulInValue {
                        layer: *layer,
                        name: var.name.clone(),
                    });
                }
            }
            match vars.get_mut(&var.name) {
                Some(existing) => {
                    existing.shadows.push(existing.layer);
                    existing.layer = *layer;
                    existing.value = var.value.clone();
                }
                None => {
                    vars.insert(
                        var.name.clone(),
                        Resolved {
                            value: var.value.clone(),
                            layer: *layer,
                            shadows: Vec::new(),
                        },
                    );
                }
            }
        }
    }
    Ok(Assembled { vars })
}

impl Assembled {
    /// The spec form: plain values inline, secrets as references.
    pub fn to_spec(&self, delivery: Delivery) -> EnvSpec {
        let mut spec = EnvSpec {
            delivery,
            ..Default::default()
        };
        for (name, resolved) in &self.vars {
            match &resolved.value {
                Value::Plain(value) => {
                    spec.vars.insert(name.clone(), value.clone());
                }
                Value::Secret { source } => spec.secrets.push(SecretRef {
                    name: name.clone(),
                    source: source.clone(),
                }),
            }
        }
        spec
    }

    /// For display: every sensitive value replaced by `***`.
    pub fn masked(&self) -> BTreeMap<String, String> {
        self.vars
            .iter()
            .map(|(name, resolved)| {
                let shown = match (&resolved.value, resolved.is_sensitive(name)) {
                    (Value::Plain(value), false) => value.clone(),
                    _ => "***".to_string(),
                };
                (name.clone(), shown)
            })
            .collect()
    }
}

/// Reads a secret's value from where it is stored.
#[async_trait]
pub trait SecretResolver: Send + Sync {
    async fn resolve(&self, secret: &SecretRef) -> Result<String, String>;
}

/// What a driver receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Materialized {
    Baked {
        /// `NAME=value`, sorted by name.
        env: Vec<String>,
        /// Delivered at `/run/secrets/<name>`, mode 0400.
        secret_files: Vec<SecretFile>,
    },
    PerExec {
        env: BTreeMap<String, String>,
        redactor: Redactor,
    },
}

pub async fn materialize(
    spec: &EnvSpec,
    resolver: &dyn SecretResolver,
) -> Result<Materialized, EnvError> {
    let mut secrets = Vec::with_capacity(spec.secrets.len());
    for secret in &spec.secrets {
        let value = resolver
            .resolve(secret)
            .await
            .map_err(|reason| EnvError::Unresolved {
                name: secret.name.clone(),
                source_ref: secret.source.clone(),
                reason,
            })?;
        if value.contains('\0') {
            return Err(EnvError::NulInSecret {
                name: secret.name.clone(),
                source_ref: secret.source.clone(),
            });
        }
        secrets.push((secret.name.clone(), value));
    }
    Ok(match spec.delivery {
        Delivery::Baked => Materialized::Baked {
            env: spec.vars.iter().map(|(k, v)| format!("{k}={v}")).collect(),
            secret_files: secrets
                .into_iter()
                .map(|(name, value)| SecretFile { name, value })
                .collect(),
        },
        Delivery::PerExec => {
            let mut sensitive: Vec<String> = spec
                .vars
                .iter()
                .filter(|(name, _)| is_secret_variable(name))
                .map(|(_, value)| value.clone())
                .collect();
            sensitive.extend(secrets.iter().map(|(_, value)| value.clone()));
            let mut env = spec.vars.clone();
            env.extend(secrets);
            Materialized::PerExec {
                env,
                redactor: Redactor::new(sensitive),
            }
        }
    })
}

/// Replaces known secret values in command output.
///
/// Hygiene, not the boundary: it keeps a password out of a transcript when
/// a command prints its environment. Values shorter than
/// [`Redactor::MIN_LEN`] are skipped, since replacing `on` or `1` would
/// mangle every line.
#[derive(Clone, PartialEq, Eq)]
pub struct Redactor {
    /// Longest first, so a URL holding a password is replaced whole.
    values: Vec<String>,
}

impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Redactor")
            .field("values", &self.values.len())
            .finish()
    }
}

impl Redactor {
    pub const MIN_LEN: usize = 6;
    pub const MARKER: &'static str = "[redacted]";

    pub fn new(values: impl IntoIterator<Item = String>) -> Self {
        let mut values: Vec<String> = values
            .into_iter()
            .filter(|v| v.len() >= Self::MIN_LEN)
            .collect();
        values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        values.dedup();
        Self { values }
    }

    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_string();
        for value in &self.values {
            if out.contains(value.as_str()) {
                out = out.replace(value.as_str(), Self::MARKER);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Store;

    #[async_trait]
    impl SecretResolver for Store {
        async fn resolve(&self, secret: &SecretRef) -> Result<String, String> {
            match secret.source.as_str() {
                "env_var:1" => Ok("s3cr3t-value".to_string()),
                "env_var:2" => Ok("bad\0value".to_string()),
                other => Err(format!("no row for {other}")),
            }
        }
    }

    fn layers() -> Layers {
        Layers::new()
            .with(
                Layer::Environment,
                [
                    Variable::plain("LOG_LEVEL", "debug"),
                    Variable::secret("API_TOKEN", "env_var:1"),
                ],
            )
            .with(
                Layer::Platform,
                [
                    Variable::plain("PORT", "3000"),
                    Variable::plain("LOG_LEVEL", "info"),
                ],
            )
            .with(
                Layer::ServiceAccess,
                [Variable::plain(
                    "POSTGRES_URL",
                    "postgres://app:pw-123456@db:5432/app",
                )],
            )
            .with(Layer::Project, [Variable::plain("LOG_LEVEL", "warn")])
    }

    #[test]
    fn later_layers_win_and_record_what_they_shadow() {
        let assembled = assemble(&layers()).unwrap();
        let level = &assembled.vars["LOG_LEVEL"];
        assert_eq!(level.value, Value::Plain("debug".into()));
        assert_eq!(level.layer, Layer::Environment);
        assert_eq!(level.shadows, [Layer::Platform, Layer::Project]);
        assert_eq!(assembled.vars["PORT"].layer, Layer::Platform);
        assert!(assembled.vars["PORT"].shadows.is_empty());
    }

    #[test]
    fn a_workload_override_beats_every_layer() {
        let assembled =
            assemble(&layers().with(Layer::Workload, [Variable::plain("PORT", "8080")])).unwrap();
        assert_eq!(assembled.vars["PORT"].value, Value::Plain("8080".into()));
        assert_eq!(assembled.vars["PORT"].shadows, [Layer::Platform]);
    }

    #[test]
    fn the_spec_holds_secret_references_never_values() {
        let spec = assemble(&layers()).unwrap().to_spec(Delivery::Baked);
        assert_eq!(
            spec.secrets,
            [SecretRef {
                name: "API_TOKEN".into(),
                source: "env_var:1".into()
            }]
        );
        assert!(!spec.vars.contains_key("API_TOKEN"));
        let printed = format!("{spec:?}");
        assert!(!printed.contains("s3cr3t"), "{printed}");
    }

    #[test]
    fn masking_hides_secrets_and_credential_names() {
        let masked = assemble(&layers()).unwrap().masked();
        assert_eq!(masked["API_TOKEN"], "***");
        assert_eq!(masked["POSTGRES_URL"], "***");
        assert_eq!(masked["PORT"], "3000");
    }

    #[tokio::test]
    async fn baked_delivery_puts_secrets_in_files_and_the_rest_in_env() {
        let spec = assemble(&layers()).unwrap().to_spec(Delivery::Baked);
        let Materialized::Baked { env, secret_files } = materialize(&spec, &Store).await.unwrap()
        else {
            panic!("expected baked");
        };
        assert_eq!(
            env,
            [
                "LOG_LEVEL=debug",
                "PORT=3000",
                "POSTGRES_URL=postgres://app:pw-123456@db:5432/app"
            ]
        );
        assert_eq!(
            secret_files,
            [SecretFile {
                name: "API_TOKEN".into(),
                value: "s3cr3t-value".into()
            }]
        );
        assert!(!env.iter().any(|e| e.contains("s3cr3t")));
    }

    #[tokio::test]
    async fn per_exec_delivery_redacts_secrets_and_credential_values() {
        let spec = assemble(&layers()).unwrap().to_spec(Delivery::PerExec);
        let Materialized::PerExec { env, redactor } = materialize(&spec, &Store).await.unwrap()
        else {
            panic!("expected per-exec");
        };
        assert_eq!(env["API_TOKEN"], "s3cr3t-value");
        let output = "token=s3cr3t-value url=postgres://app:pw-123456@db:5432/app port=3000";
        assert_eq!(
            redactor.redact(output),
            "token=[redacted] url=[redacted] port=3000"
        );
        assert!(!format!("{redactor:?}").contains("s3cr3t"));
    }

    #[tokio::test]
    async fn unresolvable_secrets_name_the_variable_and_source() {
        let spec = assemble(&Layers::new().with(
            Layer::Workload,
            [Variable::secret("DB_PASSWORD", "env_var:99")],
        ))
        .unwrap()
        .to_spec(Delivery::Baked);
        let error = materialize(&spec, &Store).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "secret 'DB_PASSWORD' (source env_var:99) could not be resolved: no row for env_var:99"
        );
        let spec = assemble(
            &Layers::new().with(Layer::Workload, [Variable::secret("X_KEY", "env_var:2")]),
        )
        .unwrap()
        .to_spec(Delivery::Baked);
        assert!(matches!(
            materialize(&spec, &Store).await,
            Err(EnvError::NulInSecret { .. })
        ));
    }

    #[test]
    fn invalid_input_is_refused_with_its_layer() {
        let bad =
            |vars: Vec<Variable>| assemble(&Layers::new().with(Layer::Project, vars)).unwrap_err();
        assert_eq!(
            bad(vec![Variable::plain("1ST", "x")]),
            EnvError::InvalidName {
                layer: Layer::Project,
                name: "1ST".into()
            }
        );
        assert!(matches!(
            bad(vec![Variable::plain("A-B", "x")]),
            EnvError::InvalidName { .. }
        ));
        assert!(matches!(
            bad(vec![Variable::plain("", "x")]),
            EnvError::InvalidName { .. }
        ));
        assert_eq!(
            bad(vec![Variable::plain("A", "1"), Variable::plain("A", "2")]),
            EnvError::DuplicateInLayer {
                layer: Layer::Project,
                name: "A".into()
            }
        );
        assert!(matches!(
            bad(vec![Variable::plain("A", "x\0y")]),
            EnvError::NulInValue { .. }
        ));
    }

    #[test]
    fn classification_matches_the_sandbox_rule() {
        for name in [
            "DATABASE_URL",
            "api_token",
            "AWS_SECRET_ACCESS_KEY",
            "DB_PASSWORD",
            "STRIPE_KEY",
        ] {
            assert!(is_secret_variable(name), "{name}");
        }
        for name in ["PORT", "S3_KEY_PREFIX", "LOG_LEVEL", "NODE_ENV"] {
            assert!(!is_secret_variable(name), "{name}");
        }
    }

    fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn nothing_public(_: &str) -> bool {
        false
    }

    #[test]
    fn env_delivery_changes_nothing() {
        let input = vars(&[
            ("DATABASE_URL", "postgres://app:pw-123456@db:5432/app"),
            ("API_TOKEN", "tok-abcdef123"),
            ("PORT", "3000"),
        ]);
        let delivered = deliver_credentials(
            CredentialDelivery::Env,
            input.clone(),
            vars(&[("TLS_CERT", "declared-secret-1")]),
            &nothing_public,
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(delivered.env, input.into_iter().collect());
        assert_eq!(
            delivered.secret_files,
            vars(&[("TLS_CERT", "declared-secret-1")])
                .into_iter()
                .collect()
        );
        assert!(delivered.moved.is_empty());
        assert!(delivered.shadowed.is_empty());
    }

    /// A name no rule recognises is a credential when it was marked secret.
    #[test]
    fn a_variable_marked_secret_is_a_file_whatever_it_is_called() {
        let source = vars(&[
            ("SMTP_PASS", "hunter2-smtp"),
            ("SMTP_URL_LINE", "user hunter2-smtp at mail"),
            ("PIN", "42"),
            ("SMTP_HOST", "mail.example.test"),
        ]);
        let marked = BTreeSet::from(["SMTP_PASS".to_string(), "PIN".to_string()]);
        // Vouching for a name does not outweigh its owner marking it.
        let all_public = |_: &str| true;
        let delivered = deliver_credentials(
            CredentialDelivery::File,
            source.clone(),
            [],
            &all_public,
            &marked,
        )
        .unwrap();
        assert_eq!(delivered.moved, ["PIN", "SMTP_PASS", "SMTP_URL_LINE"]);
        assert_eq!(delivered.secret_files["SMTP_PASS"], "hunter2-smtp");
        assert_eq!(delivered.env["SMTP_PASS_FILE"], "/run/secrets/SMTP_PASS");
        assert_eq!(delivered.env["SMTP_HOST"], "mail.example.test");
        assert!(!delivered.env.contains_key("SMTP_PASS"));

        // Marked but not set: nothing to move, and no pointer to nothing.
        let absent = deliver_credentials(
            CredentialDelivery::File,
            vars(&[("PORT", "3000")]),
            [],
            &nothing_public,
            &marked,
        )
        .unwrap();
        assert!(absent.moved.is_empty() && absent.env.len() == 1);

        let as_variables = deliver_credentials(
            CredentialDelivery::Env,
            source,
            [],
            &nothing_public,
            &marked,
        )
        .unwrap();
        assert_eq!(as_variables.env["SMTP_PASS"], "hunter2-smtp");
    }

    /// A `*_URL` variable moves for its name. When it is a plain address,
    /// what else contains that address stays: it holds no credential.
    #[test]
    fn a_plain_address_takes_no_other_variable_with_it() {
        let platform = |name: &str| name == "TEMPS_API_URL";
        let delivered = |vars: Vec<(String, String)>| {
            deliver_credentials(
                CredentialDelivery::File,
                vars,
                [],
                &platform,
                &BTreeSet::new(),
            )
            .unwrap()
        };
        let shared = delivered(vars(&[
            ("API_URL", "https://api.example.com/v1"),
            ("SENTRY_URL", "https://temps.example.com"),
            ("TEMPS_API_URL", "https://temps.example.com/api"),
            (
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                "https://temps.example.com/api/otel",
            ),
            ("NEXT_PUBLIC_API_BASE", "https://api.example.com/v1"),
            ("CORS_ORIGIN", "https://temps.example.com"),
        ]));
        assert_eq!(shared.moved, ["API_URL", "SENTRY_URL"]);

        // An address that is itself a credential still does, whichever part
        // of it holds the secret.
        for address in [
            "https://hooks.example.com/services/T01/B02/XyZ0123456789abcdef",
            "https://api.example.com/v1?key=1234",
            "https://token-0123456789@git.example.com",
            "https://app:hunter2-pw@api.example.com",
            "jdbc:sqlserver://db.example.com:1433;databaseName=app;user=sa;password=pw-123456",
        ] {
            let copied = delivered(vars(&[
                ("NOTIFY_URL", address),
                ("NOTIFY_COPY", address),
                ("NEXT_PUBLIC_NOTIFY", address),
            ]));
            assert_eq!(
                copied.moved,
                ["NEXT_PUBLIC_NOTIFY", "NOTIFY_COPY", "NOTIFY_URL"],
                "{address}"
            );
        }
    }

    #[test]
    fn file_delivery_leaves_no_credential_value_in_the_environment() {
        let delivered = deliver_credentials(
            CredentialDelivery::File,
            vars(&[
                ("DATABASE_URL", "postgres://app:pw-123456@db:5432/app"),
                ("API_TOKEN", "tok-abcdef123"),
                ("PORT", "3000"),
                ("LOG_LEVEL", "info"),
            ]),
            vars(&[("TLS_CERT", "declared-secret-1")]),
            &nothing_public,
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(
            delivered.env,
            vars(&[
                ("API_TOKEN_FILE", "/run/secrets/API_TOKEN"),
                ("DATABASE_URL_FILE", "/run/secrets/DATABASE_URL"),
                ("LOG_LEVEL", "info"),
                ("PORT", "3000"),
            ])
            .into_iter()
            .collect()
        );
        assert_eq!(
            delivered.secret_files,
            vars(&[
                ("API_TOKEN", "tok-abcdef123"),
                ("DATABASE_URL", "postgres://app:pw-123456@db:5432/app"),
                ("TLS_CERT", "declared-secret-1"),
            ])
            .into_iter()
            .collect()
        );
        assert_eq!(delivered.moved, ["API_TOKEN", "DATABASE_URL"]);
        for value in delivered.env.values() {
            assert!(!value.contains("pw-123456") && !value.contains("tok-abcdef123"));
        }
    }

    #[test]
    fn a_value_built_from_a_credential_moves_whatever_its_name() {
        let delivered = deliver_credentials(
            CredentialDelivery::File,
            vars(&[
                ("API_TOKEN", "tok-abcdef123"),
                // Neither name is credential-like.
                ("EXPORTER_HEADERS", "authorization=Bearer tok-abcdef123"),
                ("FORWARDED", "x=authorization=Bearer tok-abcdef123;y=1"),
                ("CONNECTION", "amqp://app:broker-pw-77@queue:5672"),
                (
                    "SIGNING_PEM",
                    "-----BEGIN PRIVATE KEY-----\nMIIE\n-----END PRIVATE KEY-----",
                ),
                // Contains a declared secret's value.
                ("DSN", "host=db password=declared-secret-1"),
                ("MODE", "web"),
            ]),
            vars(&[("DB_PASSWORD", "declared-secret-1")]),
            &nothing_public,
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(
            delivered.moved,
            [
                "API_TOKEN",
                "CONNECTION",
                "DSN",
                "EXPORTER_HEADERS",
                "FORWARDED",
                "SIGNING_PEM"
            ]
        );
        assert_eq!(delivered.env["MODE"], "web");
        for name in &delivered.moved {
            assert!(!delivered.env.contains_key(name), "{name}");
            assert_eq!(
                delivered.env[&format!("{name}_FILE")],
                format!("/run/secrets/{name}")
            );
        }
    }

    #[test]
    fn public_and_path_variables_stay_unless_their_value_is_a_credential() {
        let platform = |name: &str| name == "TEMPS_API_URL";
        let delivered = deliver_credentials(
            CredentialDelivery::File,
            vars(&[
                ("TEMPS_API_URL", "https://temps.internal/api"),
                ("NEXT_PUBLIC_SITE_URL", "https://app.example.com"),
                ("VITE_MAPS_KEY", "public-browser-key"),
                ("DB_PASSWORD_FILE", "/etc/app/db-password"),
                // Public by name, a credential by value.
                (
                    "NEXT_PUBLIC_API_URL",
                    "https://app:hunter2-long@api.example.com",
                ),
            ]),
            Vec::new(),
            &platform,
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(delivered.moved, ["NEXT_PUBLIC_API_URL"]);
        assert_eq!(delivered.env["TEMPS_API_URL"], "https://temps.internal/api");
        assert_eq!(delivered.env["VITE_MAPS_KEY"], "public-browser-key");
        assert_eq!(delivered.env["DB_PASSWORD_FILE"], "/etc/app/db-password");
        // Without the caller vouching for it the same name moves.
        let delivered = deliver_credentials(
            CredentialDelivery::File,
            vars(&[("TEMPS_API_URL", "https://temps.internal/api")]),
            Vec::new(),
            &nothing_public,
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(delivered.moved, ["TEMPS_API_URL"]);
    }

    #[test]
    fn a_declared_secret_keeps_its_file_and_the_workload_keeps_its_own_pointer() {
        let delivered = deliver_credentials(
            CredentialDelivery::File,
            vars(&[
                ("API_TOKEN", "variable-value-1"),
                ("API_TOKEN_FILE", "/custom/token"),
            ]),
            vars(&[("API_TOKEN", "declared-value-1")]),
            &nothing_public,
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(delivered.secret_files["API_TOKEN"], "declared-value-1");
        assert_eq!(delivered.shadowed, ["API_TOKEN"]);
        assert_eq!(delivered.env["API_TOKEN_FILE"], "/custom/token");
        assert!(!delivered.env.contains_key("API_TOKEN"));
    }

    #[test]
    fn a_credential_whose_name_cannot_be_a_file_is_refused_not_left_in_the_environment() {
        let error = deliver_credentials(
            CredentialDelivery::File,
            vars(&[("../API_TOKEN", "tok-abcdef123")]),
            Vec::new(),
            &nothing_public,
            &BTreeSet::new(),
        )
        .unwrap_err();
        assert_eq!(
            error,
            EnvError::NotAFileName {
                name: "../API_TOKEN".into()
            }
        );
        // The same name is delivered as before under `env`.
        assert!(deliver_credentials(
            CredentialDelivery::Env,
            vars(&[("../API_TOKEN", "tok-abcdef123")]),
            Vec::new(),
            &nothing_public,
            &BTreeSet::new()
        )
        .is_ok());
    }

    #[test]
    fn delivered_debug_prints_names_only() {
        let delivered = deliver_credentials(
            CredentialDelivery::File,
            vars(&[("API_TOKEN", "tok-abcdef123")]),
            Vec::new(),
            &nothing_public,
            &BTreeSet::new(),
        )
        .unwrap();
        let printed = format!("{delivered:?}");
        assert!(printed.contains("API_TOKEN"), "{printed}");
        assert!(!printed.contains("tok-abcdef123"), "{printed}");
    }

    #[test]
    fn embedded_credentials_are_recognised_by_value() {
        for value in [
            "postgres://app:hunter2@db.internal:5432/app",
            "redis://:s3cret@cache:6379/0",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEow\n-----END RSA PRIVATE KEY-----",
        ] {
            assert!(value_embeds_credential(value), "{value}");
        }
        for value in [
            "postgres://localhost/app",
            "postgres://app@db/app",
            "https://api.example.com/v1?redirect=https://user:pw@elsewhere",
            "plain value",
            "",
        ] {
            assert!(!value_embeds_credential(value), "{value}");
        }
    }

    #[test]
    fn the_redactor_skips_short_values_and_prefers_the_longest() {
        let redactor = Redactor::new([
            "on".to_string(),
            "pw-123456".to_string(),
            "postgres://u:pw-123456@h".to_string(),
        ]);
        assert_eq!(
            redactor.redact("x=on postgres://u:pw-123456@h pw-123456"),
            "x=on [redacted] [redacted]"
        );
    }

    #[test]
    fn debug_never_prints_values() {
        let printed = format!("{:?}", Variable::plain("DB_PASSWORD", "hunter2-long"));
        assert!(!printed.contains("hunter2"), "{printed}");
    }
}
