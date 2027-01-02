// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Writing the compose files and env files Temps generates for a project.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use temps_entities::compose_security::ComposeSecurityCheck as PolicyCheck;

use super::bind_sources::set_volume_source;
use super::inputs::ComposeInputs;
use super::{
    ComposeDeployRequest, ComposeError, ComposeExecutor, CONTAINER_SECRETS_DIR,
    TEMPS_SECRETS_OVERRIDE,
};
use tracing::{debug, warn};
use yaml_serde::Value as YamlValue;
use yaml_serde::Value;

const ENV_OVERRIDE: &str = "docker-compose.temps-env.yml";
const NETWORK_OVERRIDE: &str = "docker-compose.temps-network.yml";
pub(super) const USER_OVERRIDE: &str = "docker-compose.temps-override.yml";
const LABELS_OVERRIDE: &str = "docker-compose.temps-labels.yml";
const PUBLIC_PORTS_OVERRIDE: &str = "docker-compose.temps-ports.yml";
const SECURITY_OVERRIDE: &str = "docker-compose.temps-security.yml";

/// The Compose files Temps generates, in the order `docker compose` gets them.
///
/// [`ComposeInputs`] keeps them outside the project directory and passes only
/// those the current preparation wrote. The names stay reserved in the project
/// directory: earlier versions wrote the files there and loaded whatever was
/// found under these names, so a compose file or an `env_file:` that uses one
/// is rejected, and a file that has one is removed.
pub(crate) const RESERVED_GENERATED_COMPOSE_FILES: &[&str] = &[
    ENV_OVERRIDE,
    NETWORK_OVERRIDE,
    USER_OVERRIDE,
    LABELS_OVERRIDE,
    SECURITY_OVERRIDE,
    PUBLIC_PORTS_OVERRIDE,
    TEMPS_SECRETS_OVERRIDE,
];

/// Whether `path` names one of the Compose files Temps generates.
///
/// Only in the stack root, where Temps generated them:
/// `./docker-compose.temps-override.yml` and
/// `docker-compose.temps-override.yml` resolve to the same file there.
pub(crate) fn is_reserved_generated_compose_file(path: &Path) -> bool {
    if path.parent().is_some_and(|parent| {
        !parent.as_os_str().is_empty() && parent != Path::new(".") && parent != Path::new("")
    }) {
        return false;
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            RESERVED_GENERATED_COMPOSE_FILES
                .iter()
                .any(|reserved| name.eq_ignore_ascii_case(reserved))
        })
}

/// Where the contents of a referenced `env_file` come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvFileSource {
    /// The repository ships the file; it is copied verbatim.
    Repository(PathBuf),
    /// The repository does not ship it, so it is synthesized from the
    /// project's Temps environment variables.
    ProjectEnvironment,
}

/// One `env_file:` reference resolved against the repository checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvFilePlan {
    /// Path exactly as written in the compose file, relative to the project.
    pub path: String,
    pub source: EnvFileSource,
}

/// Whether `key` can be written to a dotenv file: a shell identifier.
pub(super) fn is_env_file_key(key: &str) -> bool {
    let mut key_chars = key.chars();
    key_chars
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && key_chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Whether `key` is a name a container accepts that a dotenv file does not
/// (it has a `.` or a `-`), so it reaches services through the env
/// override's `environment:` map rather than an env file.
pub(super) fn is_override_only_key(key: &str) -> bool {
    !is_env_file_key(key) && temps_core::names::check_env_var_key("key", key).is_ok()
}

/// Render environment variables as `KEY=value` lines for an env file.
///
/// Keys are emitted in sorted order so redeploying with an unchanged set
/// produces an identical file (`HashMap` iteration order is not stable).
///
/// A dotenv file only takes shell identifiers. A name a container still
/// accepts but a dotenv file does not (`discovery.type`, `APP-MODE`) is left
/// out here: [`is_override_only_key`] names those, and the generated env
/// override passes them to every service through its `environment:` map
/// instead. Any other name fails the deployment.
pub(super) fn render_env_file(vars: &HashMap<String, String>) -> Result<String, ComposeError> {
    let mut entries: Vec<(&String, &String)> = vars.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let mut rendered = String::new();
    for (key, value) in entries {
        if !is_env_file_key(key) {
            if is_override_only_key(key) {
                continue;
            }
            return Err(ComposeError::InvalidEnvironmentVariable {
                key: key.clone(),
                reason: "keys must match [A-Za-z_][A-Za-z0-9_]*".to_string(),
            });
        }

        // Compose applies interpolation to unquoted and double-quoted dotenv
        // values. Encode a literal value in double quotes, escaping `$` as
        // `$$` so tenant data cannot introduce a second interpolation step or
        // inject another dotenv assignment through a newline.
        let mut encoded = String::with_capacity(value.len() + 2);
        encoded.push('"');
        for ch in value.chars() {
            match ch {
                '\\' => encoded.push_str("\\\\"),
                '"' => encoded.push_str("\\\""),
                '\n' => encoded.push_str("\\n"),
                '\r' => encoded.push_str("\\r"),
                '\t' => encoded.push_str("\\t"),
                '$' => encoded.push_str("$$"),
                ch if ch.is_control() => {
                    return Err(ComposeError::InvalidEnvironmentVariable {
                        key: key.clone(),
                        reason: format!(
                            "value contains unsupported control character U+{:04X}",
                            ch as u32
                        ),
                    });
                }
                _ => encoded.push(ch),
            }
        }
        encoded.push('"');
        rendered.push_str(key);
        rendered.push('=');
        rendered.push_str(&encoded);
        rendered.push('\n');
    }
    Ok(rendered)
}

impl ComposeExecutor {
    /// Reject a `compose_path` that names one of Temps' own generated
    /// overrides ([`RESERVED_GENERATED_COMPOSE_FILES`]).
    pub(super) fn validate_compose_path_not_generated(
        compose_path: &str,
    ) -> Result<(), ComposeError> {
        let name = Path::new(compose_path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(compose_path);
        if RESERVED_GENERATED_COMPOSE_FILES.contains(&name) {
            return Err(ComposeError::InvalidComposePath {
                field: "compose_path".to_string(),
                path: compose_path.to_string(),
                reason: format!(
                    "'{name}' is reserved for a Temps-generated override; \
                     rename the compose file in your repository"
                ),
            });
        }
        Ok(())
    }

    /// Write what this deployment runs from. The project directory gets the
    /// files a stack that mounts it can read (its Compose file and env files);
    /// `docker compose` only gets the returned copies.
    pub(crate) async fn write_compose_files(
        &self,
        project_dir: &Path,
        request: &ComposeDeployRequest,
        secret_generation: &str,
    ) -> Result<ComposeInputs, ComposeError> {
        tokio::fs::create_dir_all(project_dir).await.map_err(|e| {
            ComposeError::FileWriteFailed {
                path: project_dir.display().to_string(),
                reason: e.to_string(),
            }
        })?;

        let compose_file = request
            .compose_path
            .as_deref()
            .unwrap_or("docker-compose.yml");
        Self::validate_relative_path(compose_file, "compose_path")?;
        // Files with these names are removed below.
        if is_reserved_generated_compose_file(Path::new(compose_file)) {
            return Err(ComposeError::SecurityPolicyViolation {
                check: None,
                service: "<compose-files>".to_string(),
                field: "compose_path".to_string(),
                reason: format!(
                    "'{compose_file}' is a Compose file name Temps generates; \
                     choose a different compose file path."
                ),
            });
        }
        let compose_path =
            Self::confined_write_path(project_dir, Path::new(compose_file), "compose_path")?;
        let mut inputs = ComposeInputs::new(project_dir, compose_file)?;
        Self::remove_reserved_files(project_dir, request).await;

        // If the user override defines ports for specific services, strip those
        // ports from the base compose file. Docker Compose merges (appends) port
        // arrays from override files, so without stripping, the original ports
        // remain alongside the override ports, causing conflicts.
        let compose_to_write = if let Some(ref user_override) = request.compose_override {
            let services_with_port_overrides = self.services_with_ports_in_override(user_override);
            if services_with_port_overrides.is_empty() {
                request.compose_content.clone()
            } else {
                self.strip_ports_for_services(
                    &request.compose_content,
                    &services_with_port_overrides,
                )
            }
        } else {
            request.compose_content.clone()
        };
        // A checkout is deleted when the deployment ends; a stack written to
        // the data directory runs from a directory that stays.
        let compose_to_write = if request.repo_dir.is_some() {
            let (content, warnings) = self
                .move_bind_sources_out_of_checkout(
                    project_dir,
                    compose_file,
                    request,
                    &compose_to_write,
                    secret_generation,
                )
                .await?;
            Self::report_bind_warnings(request, &warnings).await;
            content
        } else {
            let warnings = self
                .refuse_old_places_of_inline_stack(request, &compose_to_write, secret_generation)
                .await?;
            Self::report_bind_warnings(request, &warnings).await;
            Self::rewrite_missing_relative_bind_mounts(
                &compose_to_write,
                compose_path.parent().unwrap_or(project_dir),
                &self.project_dir(&request.project_name).join("binds"),
            )?
        };
        let compose_to_write = Self::rebind_loopback_published_ports(
            &compose_to_write,
            self.published_host_ip,
            "compose file",
        )?;

        tokio::fs::write(&compose_path, &compose_to_write)
            .await
            .map_err(|e| ComposeError::FileWriteFailed {
                path: compose_path.display().to_string(),
                reason: e.to_string(),
            })?;

        // Write .env file (repo's original .env content if any)
        let env_content = request.env_content.as_deref().unwrap_or_default().trim();
        inputs.set_repository_env(env_content).await?;
        if !env_content.is_empty() {
            let env_path = Self::confined_write_path(project_dir, Path::new(".env"), ".env")?;
            tokio::fs::write(&env_path, env_content)
                .await
                .map_err(|e| ComposeError::FileWriteFailed {
                    path: env_path.display().to_string(),
                    reason: e.to_string(),
                })?;
        }

        // Satisfy every `env_file:` the compose file declares. The stack
        // directory is not a repo checkout — only the files Temps writes here
        // exist — so a referenced env file must either be copied out of the
        // repository or synthesized, otherwise `docker compose` aborts with
        // "env file ... not found" before a single container starts. Operators
        // deploying somebody else's repository cannot fix that by editing it.
        let mut env_file_copies: HashMap<String, PathBuf> = HashMap::new();
        for plan in Self::plan_env_files_for_compose_file(
            &request.compose_content,
            compose_file,
            request.repo_dir.as_deref(),
        ) {
            if !env_content.is_empty() && plan.path == ".env" {
                let copy = inputs.add_env_file(env_content).await?;
                env_file_copies.insert(plan.path, copy);
                continue;
            }
            // Fail closed rather than skipping: a stack that only works because
            // Temps quietly declined to satisfy one of its `env_file:` entries
            // is worse to debug than an explicit "rename this file" error.
            if is_reserved_generated_compose_file(Path::new(&plan.path)) {
                return Err(ComposeError::SecurityPolicyViolation {
                    check: None,
                    service: "<compose-files>".to_string(),
                    field: "env_file".to_string(),
                    reason: format!(
                        "'{}' is a Compose file name Temps generates; an env_file may not \
                         target it. Rename the env file in your compose configuration.",
                        plan.path
                    ),
                });
            }
            if !self.enforced(PolicyCheck::EnvFiles) && Self::is_dangerous_host_path(&plan.path) {
                // Docker reads this existing administrator-authorized file. Never synthesize or overwrite it.
                continue;
            }
            let destination =
                Self::confined_write_path(project_dir, Path::new(&plan.path), "env_file")?;
            let contents = match &plan.source {
                EnvFileSource::Repository(repo_path) => tokio::fs::read_to_string(repo_path)
                    .await
                    .map_err(|e| ComposeError::FileWriteFailed {
                        path: repo_path.display().to_string(),
                        reason: format!("failed to read referenced env file from repository: {e}"),
                    })?,
                EnvFileSource::ProjectEnvironment => render_env_file(&request.environment_vars)?,
            };
            if let Some(parent) = destination.parent() {
                tokio::fs::create_dir_all(parent).await.map_err(|e| {
                    ComposeError::FileWriteFailed {
                        path: parent.display().to_string(),
                        reason: e.to_string(),
                    }
                })?;
            }
            tokio::fs::write(&destination, &contents)
                .await
                .map_err(|e| ComposeError::FileWriteFailed {
                    path: destination.display().to_string(),
                    reason: e.to_string(),
                })?;
            let copy = inputs.add_env_file(&contents).await?;
            env_file_copies.insert(plan.path, copy);
        }
        inputs
            .set_compose_file(&Self::with_env_files_from(
                &compose_to_write,
                compose_file,
                &env_file_copies,
            )?)
            .await?;

        // Write Temps system env vars to .env.temps
        // These include SENTRY_DSN, TEMPS_API_URL, TEMPS_API_TOKEN, OTEL vars, etc.
        if !request.environment_vars.is_empty() {
            let temps_env = render_env_file(&request.environment_vars)?;
            let temps_env_path =
                Self::confined_write_path(project_dir, Path::new(".env.temps"), ".env.temps")?;
            tokio::fs::write(&temps_env_path, &temps_env)
                .await
                .map_err(|e| ComposeError::FileWriteFailed {
                    path: temps_env_path.display().to_string(),
                    reason: e.to_string(),
                })?;

            // Write Temps env override (auto-generated, injects .env.temps into every service)
            let env_file = inputs.set_temps_env(&temps_env).await?;
            let override_content = self.generate_env_override(
                &request.compose_content,
                &env_file.to_string_lossy(),
                &request.environment_vars,
            );
            inputs.set_override(ENV_OVERRIDE, &override_content).await?;
        }

        // Write Temps network override (attaches every service to the shared
        // temps-app-network, in addition to the project's own default
        // network, so compose services can reach Temps-managed external
        // services). Unconditional — unlike the env override above, this
        // doesn't depend on the project having any configured env vars.
        let node_hosts = match &self.node_hosts {
            Some(hosts) => hosts.hosts().await,
            None => Vec::new(),
        };
        let network_content = self.generate_network_override(&request.compose_content, &node_hosts);
        inputs
            .set_override(NETWORK_OVERRIDE, &network_content)
            .await?;

        // Write Temps' runtime policy/compatibility override. Sandboxing applies
        // only to opted-in services; safe health/PID-1 corrections also apply
        // to unsandboxed services without adding any isolation controls.
        self.write_security_override(&mut inputs, request, &HashSet::new())
            .await?;

        // Materialize project secrets and mount them at /run/secrets in every
        // service. Values never enter the compose documents, the env files or
        // the build args — only the host path of the directory does.
        let documents = [
            request.compose_content.as_str(),
            request.compose_override.as_deref().unwrap_or_default(),
        ];
        let services = self.all_service_names(&documents);
        let secret_mounts = self
            .materialize_secrets(
                &request.project_name,
                secret_generation,
                &request.secrets,
                &request.secret_compose_services,
                &services,
            )
            .await?;
        let secrets_content = if secret_mounts.is_empty() {
            String::new()
        } else {
            let skip = Self::services_managing_own_secrets(&documents);
            for service in &skip {
                warn!(
                    project = %request.project_name,
                    service = %service,
                    "Service already mounts {CONTAINER_SECRETS_DIR}; \
                     skipping Temps secret injection for it"
                );
            }
            let (content, mounted) = self.generate_secrets_override(&secret_mounts, &skip);
            debug!(
                project = %request.project_name,
                services = %mounted.join(", "),
                "Mounted project secrets into compose services"
            );
            content
        };
        inputs
            .set_override(TEMPS_SECRETS_OVERRIDE, &secrets_content)
            .await?;

        // Write Temps labels override (injects sh.temps.* labels into every service for log collection)
        if !request.labels.is_empty() {
            self.write_labels_override(&mut inputs, request, &HashMap::new())
                .await?;
        }

        // Write user-provided override if present. Inline overrides come from project
        // settings, so validate them (structural allow-list) before handing them to the
        // host Docker daemon — defense-in-depth alongside the value-level policy above.
        if let Some(ref user_override) = request.compose_override {
            if !user_override.trim().is_empty() {
                Self::validate_compose_override_with_policy(
                    &request.project_name,
                    &request.compose_content,
                    user_override,
                    &self.policy,
                )?;

                // Validated above as written; only the bind address changes.
                let user_override = Self::rebind_loopback_published_ports(
                    user_override,
                    self.published_host_ip,
                    "compose override",
                )?;
                inputs.set_override(USER_OVERRIDE, &user_override).await?;
            }
        }

        debug!(
            path = %compose_path.display(),
            "Wrote compose files"
        );

        Ok(inputs)
    }

    /// Remove what is in the project directory under a reserved name: files
    /// from versions that generated them there, or somebody else's. Compose
    /// does not get them, so this only keeps an older version from loading
    /// them after a downgrade. A symlink is removed, not followed.
    async fn remove_reserved_files(project_dir: &Path, request: &ComposeDeployRequest) {
        let mut ignored = Vec::new();
        for name in RESERVED_GENERATED_COMPOSE_FILES {
            match tokio::fs::remove_file(project_dir.join(name)).await {
                Ok(()) => ignored.push(format!(
                    "'{name}' in the repository is not used: Temps reserves that name for a file \
                     it generates. To change the stack, edit its Compose file or the project's \
                     Compose override"
                )),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    warn!(project = %request.project_name, file = %name, %error, "Could not remove a file with a reserved Compose name");
                }
            }
        }
        // Without a repository they are left from an earlier deployment.
        if request.repo_dir.is_some() {
            Self::report_bind_warnings(request, &ignored).await;
        }
    }

    /// `compose_content` with every `env_file:` in `copies`, which is keyed by
    /// path relative to the stack root, read from its copy instead.
    fn with_env_files_from(
        compose_content: &str,
        compose_file: &str,
        copies: &HashMap<String, PathBuf>,
    ) -> Result<String, ComposeError> {
        if copies.is_empty() {
            return Ok(compose_content.to_string());
        }
        let invalid = |reason: String| ComposeError::InvalidComposeYaml {
            compose_source: "compose file".to_string(),
            reason,
        };
        let mut root: YamlValue =
            yaml_serde::from_str(compose_content).map_err(|error| invalid(error.to_string()))?;
        root.apply_merge()
            .map_err(|error| invalid(format!("failed to expand YAML merge keys: {error}")))?;
        let redirect = |value: &mut YamlValue| {
            let copy = value
                .as_str()
                .and_then(|path| Self::env_file_in_stack(path, compose_file))
                .and_then(|path| copies.get(&path));
            if let Some(copy) = copy {
                // Compose interpolates it.
                *value = YamlValue::String(copy.to_string_lossy().replace('$', "$$"));
            }
        };
        let services = root.get_mut("services").and_then(YamlValue::as_mapping_mut);
        for service in services.into_iter().flat_map(|all| all.values_mut()) {
            match service.get_mut("env_file") {
                Some(YamlValue::Sequence(entries)) => {
                    for entry in entries {
                        match entry.get_mut("path") {
                            Some(path) => redirect(path),
                            None => redirect(entry),
                        }
                    }
                }
                Some(single) => redirect(single),
                None => {}
            }
        }
        yaml_serde::to_string(&root)
            .map_err(|error| invalid(format!("failed to render env file paths: {error}")))
    }

    /// `on_stop` is what [`super::stop_hooks::on_stop_labels`] returns.
    pub(super) async fn write_labels_override(
        &self,
        inputs: &mut ComposeInputs,
        request: &ComposeDeployRequest,
        on_stop: &HashMap<String, String>,
    ) -> Result<(), ComposeError> {
        let content =
            self.generate_labels_override(&request.compose_content, &request.labels, on_stop);
        inputs.set_override(LABELS_OVERRIDE, &content).await
    }

    pub(super) async fn write_public_ports_override(
        &self,
        inputs: &mut ComposeInputs,
        request: &ComposeDeployRequest,
        resolved_model: &YamlValue,
    ) -> Result<(), ComposeError> {
        let content = if request.public_ports.ports.is_empty() {
            String::new()
        } else {
            let model = serde_json::to_value(resolved_model).map_err(|error| {
                ComposeError::InvalidComposeYaml {
                    compose_source: "resolved configuration".to_string(),
                    reason: error.to_string(),
                }
            })?;
            request
                .public_ports
                .compose_override(&request.project_name, &model)?
        };
        inputs.set_override(PUBLIC_PORTS_OVERRIDE, &content).await
    }

    pub(super) async fn write_security_override(
        &self,
        inputs: &mut ComposeInputs,
        request: &ComposeDeployRequest,
        detected_image_owned_init_services: &HashSet<String>,
    ) -> Result<(), ComposeError> {
        let healthcheck_loopback_overrides = Self::healthcheck_loopback_overrides(
            &request.compose_content,
            request.compose_override.as_deref(),
        );
        let restart_defaults = Self::restart_defaults(
            &request.compose_content,
            request.compose_override.as_deref(),
            &request.long_running_services(),
        );
        let security_content = self.generate_security_override_with_image_init(
            &request.compose_content,
            &request.unsandboxed_services,
            detected_image_owned_init_services,
            &healthcheck_loopback_overrides,
            &restart_defaults,
        );
        inputs
            .set_override(SECURITY_OVERRIDE, &security_content)
            .await
    }

    /// Rebind every loopback-published port to `host_ip`.
    ///
    /// Runs after the security policy has checked the bindings, so on the
    /// control plane (`host_ip` is loopback) this returns the content
    /// unchanged. On a worker it keeps every entry the author wrote, with the
    /// same host and container ports and protocol, and changes only the
    /// interface from `127.0.0.1` to the node's private address, which is
    /// where the control-plane proxy reaches the node. Entries that are not
    /// loopback bindings (an administrator relaxed the published-ports check)
    /// are left exactly as written.
    fn rebind_loopback_published_ports(
        compose_content: &str,
        host_ip: std::net::IpAddr,
        compose_source: &str,
    ) -> Result<String, ComposeError> {
        if host_ip.is_loopback() {
            return Ok(compose_content.to_string());
        }
        let mut root: YamlValue = yaml_serde::from_str(compose_content).map_err(|error| {
            ComposeError::InvalidComposeYaml {
                compose_source: compose_source.to_string(),
                reason: error.to_string(),
            }
        })?;
        root.apply_merge()
            .map_err(|error| ComposeError::InvalidComposeYaml {
                compose_source: compose_source.to_string(),
                reason: format!("failed to expand YAML merge keys: {error}"),
            })?;
        let Some(services) = root.get_mut("services").and_then(YamlValue::as_mapping_mut) else {
            return Ok(compose_content.to_string());
        };
        let short_host = match host_ip {
            std::net::IpAddr::V4(address) => address.to_string(),
            std::net::IpAddr::V6(address) => format!("[{address}]"),
        };
        let mut changed = false;
        for definition in services.values_mut() {
            let Some(entries) = definition
                .as_mapping_mut()
                .and_then(|service| service.get_mut(YamlValue::String("ports".to_string())))
                .and_then(YamlValue::as_sequence_mut)
            else {
                continue;
            };
            for entry in entries {
                match entry {
                    YamlValue::String(binding) => {
                        if let Some(rest) = binding.strip_prefix("127.0.0.1:") {
                            *binding = format!("{short_host}:{rest}");
                            changed = true;
                        }
                    }
                    YamlValue::Mapping(binding) => {
                        let key = YamlValue::String("host_ip".to_string());
                        if binding.get(&key).and_then(YamlValue::as_str) == Some("127.0.0.1") {
                            binding.insert(key, YamlValue::String(host_ip.to_string()));
                            changed = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        if !changed {
            return Ok(compose_content.to_string());
        }
        yaml_serde::to_string(&root).map_err(|error| ComposeError::InvalidComposeYaml {
            compose_source: compose_source.to_string(),
            reason: format!("failed to render ports rebound to {host_ip}: {error}"),
        })
    }

    /// Rewrite absent relative bind sources to stable project-scoped host
    /// directories. Git checkouts are deployment-temporary, so allowing Docker
    /// to create `./data` there would silently move the mount to a fresh empty
    /// directory on every redeploy. Existing repository paths are left alone
    /// because they may intentionally provide checked-in files or build data.
    fn rewrite_missing_relative_bind_mounts(
        compose_content: &str,
        compose_base: &Path,
        persistent_bind_root: &Path,
    ) -> Result<String, ComposeError> {
        let mut root: YamlValue = yaml_serde::from_str(compose_content).map_err(|error| {
            ComposeError::InvalidComposeYaml {
                compose_source: "compose file".to_string(),
                reason: error.to_string(),
            }
        })?;
        root.apply_merge()
            .map_err(|error| ComposeError::InvalidComposeYaml {
                compose_source: "compose file".to_string(),
                reason: format!("failed to expand YAML merge keys: {error}"),
            })?;

        let Some(services) = root.get_mut("services").and_then(YamlValue::as_mapping_mut) else {
            return Ok(compose_content.to_string());
        };
        let mut changed = false;

        for definition in services.values_mut() {
            let Some(entries) = definition
                .as_mapping_mut()
                .and_then(|service| service.get_mut(YamlValue::String("volumes".to_string())))
                .and_then(YamlValue::as_sequence_mut)
            else {
                continue;
            };

            for entry in entries {
                let Some(source) = Self::volume_source(entry) else {
                    continue;
                };
                if super::bind_sources::is_image_mount(entry)
                    || (Self::is_named_volume_ref(&source) && !Self::is_explicit_bind_mount(entry))
                    || Self::is_dangerous_host_path(&source)
                {
                    continue;
                }

                let normalized = Self::lexically_normalize(&source);
                let repository_source = compose_base.join(&normalized);
                let stable_name = Self::stable_bind_name(&normalized);
                let stable_source = persistent_bind_root.join(stable_name);

                // Once a source has been assigned stable storage, keep using it
                // even if a later repository revision happens to add an empty
                // directory at the same relative path.
                if repository_source.exists() && !stable_source.exists() {
                    continue;
                }
                // It may be a file that was in the repository.
                if stable_source.symlink_metadata().is_err() {
                    std::fs::create_dir_all(&stable_source).map_err(|error| {
                        ComposeError::FileWriteFailed {
                            path: stable_source.display().to_string(),
                            reason: format!(
                                "failed to create persistent directory for relative bind '{source}': {error}"
                            ),
                        }
                    })?;
                }
                set_volume_source(entry, stable_source.to_string_lossy().to_string());
                changed = true;
            }
        }

        if changed {
            yaml_serde::to_string(&root).map_err(|error| ComposeError::InvalidComposeYaml {
                compose_source: "compose file".to_string(),
                reason: format!("failed to render persistent relative bind mounts: {error}"),
            })
        } else {
            Ok(compose_content.to_string())
        }
    }

    /// Directory name of one relative source under the project's `binds`.
    pub(super) fn stable_bind_name(relative_source: &str) -> String {
        // FNV-1a is used only for a compact deterministic directory suffix,
        // not for a security boundary. The readable prefix helps operators
        // identify storage on self-hosted installations.
        let mut hash = 0xcbf29ce484222325_u64;
        for byte in relative_source.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        let readable = relative_source
            .rsplit('/')
            .next()
            .unwrap_or("bind")
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                    character
                } else {
                    '_'
                }
            })
            .collect::<String>();
        format!("{readable}-{hash:016x}")
    }

    /// Removes excluded services — and references to them in other services'
    /// `depends_on` — from a compose file's `services:` map. Compose's own
    /// `-f` override-file merging can only add/replace fields on a service,
    /// never unset a whole service (the same constraint the port-stripping
    /// logic above hits at a narrower scope), so exclusion has to rewrite the
    /// base document before it's written to disk or validated.
    ///
    /// Re-serializes the whole file, which normalizes formatting (comments,
    /// quoting, anchor definitions) rather than preserving it byte-for-byte —
    /// an accepted tradeoff, since `depends_on` can be either a list or a map
    /// of `{condition: ...}` entries, and correctly stripping a name out of
    /// either shape needs structural understanding, not line-oriented text
    /// editing.
    pub fn strip_excluded_services(
        &self,
        compose_content: &str,
        excluded: &[String],
    ) -> Result<String, ComposeError> {
        if excluded.is_empty() || compose_content.trim().is_empty() {
            return Ok(compose_content.to_string());
        }

        let mut root: YamlValue = yaml_serde::from_str(compose_content).map_err(|e| {
            ComposeError::InvalidComposeYaml {
                compose_source: "compose file".to_string(),
                reason: e.to_string(),
            }
        })?;
        root.apply_merge()
            .map_err(|e| ComposeError::InvalidComposeYaml {
                compose_source: "compose file".to_string(),
                reason: format!("failed to expand YAML merge keys: {e}"),
            })?;

        let Some(services) = root
            .as_mapping_mut()
            .and_then(|m| m.get_mut("services"))
            .and_then(Value::as_mapping_mut)
        else {
            return Ok(compose_content.to_string());
        };

        for name in excluded {
            services.remove(name.as_str());
        }

        for (_, service_value) in services.iter_mut() {
            let Some(depends_on) = service_value
                .as_mapping_mut()
                .and_then(|m| m.get_mut("depends_on"))
            else {
                continue;
            };
            if let Some(seq) = depends_on.as_sequence_mut() {
                seq.retain(|entry| {
                    entry
                        .as_str()
                        .is_none_or(|name| !excluded.iter().any(|e| e == name))
                });
            } else if let Some(map) = depends_on.as_mapping_mut() {
                for name in excluded {
                    map.remove(name.as_str());
                }
            }
        }

        yaml_serde::to_string(&root).map_err(|e| ComposeError::InvalidComposeYaml {
            compose_source: "compose file".to_string(),
            reason: format!("failed to re-serialize compose file after excluding services: {e}"),
        })
    }

    /// Enumerate service names from parsed compose YAML (with merge keys
    /// expanded). Falls back to the line-based parser if the content is not
    /// valid YAML or has no `services:` mapping.
    /// Collect every path referenced by an `env_file:` key across all services.
    ///
    /// Handles all three shapes the Compose spec allows:
    /// `env_file: .env`, `env_file: [a.env, b.env]`, and the long form
    /// `env_file: [{path: .env, required: false}]`. Paths are returned exactly
    /// as written, de-duplicated, in first-seen order.
    ///
    /// Paths that cannot be confined to the project (absolute, `..`) are
    /// dropped here rather than propagated: the compose file may come from a
    /// repository the operator does not control, so an `env_file` entry must
    /// never be able to name a location outside the stack directory.
    pub fn collect_env_file_refs(compose_content: &str) -> Vec<String> {
        Self::raw_env_file_refs(compose_content)
            .into_iter()
            .filter(|path| Self::validate_relative_path(path, "env_file").is_ok())
            .collect()
    }

    /// Every `env_file` path exactly as written, de-duplicated, unvalidated.
    fn raw_env_file_refs(compose_content: &str) -> Vec<String> {
        let mut root: YamlValue = match yaml_serde::from_str(compose_content) {
            Ok(value) => value,
            Err(_) => return Vec::new(),
        };
        let _ = root.apply_merge();
        let Some(services) = root.get("services").and_then(YamlValue::as_mapping) else {
            return Vec::new();
        };

        let mut refs: Vec<String> = Vec::new();
        let push = |candidate: Option<&str>, refs: &mut Vec<String>| {
            let Some(path) = candidate else { return };
            if !refs.iter().any(|existing| existing == path) {
                refs.push(path.to_string());
            }
        };

        for service in services.values() {
            match service.get("env_file") {
                Some(YamlValue::String(single)) => push(Some(single.as_str()), &mut refs),
                Some(YamlValue::Sequence(entries)) => {
                    for entry in entries {
                        match entry {
                            YamlValue::String(path) => push(Some(path.as_str()), &mut refs),
                            // Long form: {path: .env, required: false}. `required`
                            // is Compose's own concern — Temps satisfies the
                            // reference either way, so the file exists whichever
                            // the author chose.
                            YamlValue::Mapping(_) => {
                                push(entry.get("path").and_then(YamlValue::as_str), &mut refs)
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        refs
    }

    /// Resolve each referenced env file against the repository checkout,
    /// deciding whether it is copied from the repo or synthesized.
    ///
    /// Pure and side-effect free so the deployment job can log the same plan it
    /// is about to execute — an operator must be able to see that Temps created
    /// a file the repository never contained.
    pub fn plan_env_files(compose_content: &str, repo_dir: Option<&Path>) -> Vec<EnvFilePlan> {
        Self::plan_env_files_for_compose_file(compose_content, "docker-compose.yml", repo_dir)
    }

    /// `env_file` paths resolved the way Docker Compose resolves them:
    /// relative to the directory of the compose file, then expressed relative
    /// to the stack root. A compose file at `deploy/compose.yml` that names
    /// `env_file: .env.app` therefore reads `deploy/.env.app`, and
    /// `../.env` reads the root `.env`. A reference that leaves the stack
    /// root after resolution is dropped, as before.
    pub fn env_file_refs_for_compose_file(
        compose_content: &str,
        compose_file: &str,
    ) -> Vec<String> {
        let mut resolved_refs: Vec<String> = Vec::new();
        for path in Self::raw_env_file_refs(compose_content) {
            let Some(resolved) = Self::env_file_in_stack(&path, compose_file) else {
                continue;
            };
            if !resolved_refs.contains(&resolved) {
                resolved_refs.push(resolved);
            }
        }
        resolved_refs
    }

    /// The file one `env_file` value names, relative to the stack root, if it
    /// stays inside it. Compose reads `$$` in the value as `$`.
    fn env_file_in_stack(path: &str, compose_file: &str) -> Option<String> {
        let path = path.replace("$$", "$");
        if path.starts_with('/') || path.starts_with('~') {
            return None;
        }
        let compose_dir = Path::new(compose_file)
            .parent()
            .map(|parent| parent.to_string_lossy().into_owned())
            .unwrap_or_default();
        let joined = if compose_dir.is_empty() {
            path
        } else {
            format!("{compose_dir}/{path}")
        };
        let resolved = Self::lexically_normalize(&joined);
        (resolved != "." && Self::validate_relative_path(&resolved, "env_file").is_ok())
            .then_some(resolved)
    }

    /// [`Self::plan_env_files`] for a compose file that may live in a
    /// subdirectory of the stack root. Plan paths are stack-root relative.
    pub fn plan_env_files_for_compose_file(
        compose_content: &str,
        compose_file: &str,
        repo_dir: Option<&Path>,
    ) -> Vec<EnvFilePlan> {
        Self::env_file_refs_for_compose_file(compose_content, compose_file)
            .into_iter()
            .map(|path| {
                let from_repo = repo_dir.and_then(|dir| {
                    // Confine the read for the same reason as the write: the
                    // path comes from the compose file, not from Temps.
                    let candidate = dir.join(&path);
                    let canonical_dir = std::fs::canonicalize(dir).ok()?;
                    let canonical = std::fs::canonicalize(&candidate).ok()?;
                    (canonical.starts_with(&canonical_dir) && canonical.is_file())
                        .then_some(canonical)
                });
                let source = match from_repo {
                    Some(repo_path) => EnvFileSource::Repository(repo_path),
                    None => EnvFileSource::ProjectEnvironment,
                };
                EnvFilePlan { path, source }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
