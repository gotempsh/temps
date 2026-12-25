// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Seeding a sandbox from a git repository or tarball: source validation,
//! credential handling and the root-owned import scripts.

use super::*;

const SOURCE_IMPORT_TIMEOUT: Duration = Duration::from_secs(120);
const SOURCE_IMPORT_PROVIDER_TIMEOUT: Duration = Duration::from_secs(130);
const SOURCE_IMPORT_MAX_FILES: usize = 5_000;
const SOURCE_IMPORT_MAX_BYTES: u64 = 256 * 1024 * 1024;
pub(super) const SOURCE_IMPORT_SYSTEM_PATH: &str =
    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

pub(super) fn source_kind(source: &SandboxSource) -> &'static str {
    match source {
        SandboxSource::Git { .. } => "git",
        SandboxSource::Tarball { .. } => "tarball",
    }
}

/// Validate an optional source destination beneath the sandbox work dir.
///
/// This validation lives in the service layer as well as the HTTP DTO path
/// because project-derived and future internal callers can bypass handlers.
pub(crate) fn validate_source_destination(destination: Option<&str>) -> Result<(), SandboxError> {
    let Some(destination) = destination else {
        return Ok(());
    };
    if destination.is_empty() || destination.len() > 512 {
        return Err(SandboxError::Validation {
            message: "source destination must contain 1 to 512 characters".into(),
        });
    }
    let path = Path::new(destination);
    if path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(SandboxError::Validation {
            message:
                "source destination must be a relative path without '.', '..', or platform prefixes"
                    .into(),
        });
    }
    Ok(())
}

pub(super) fn bounded_command_error(stderr: &str, stdout: &str) -> String {
    const MAX_CHARS: usize = 1_000;
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if detail.is_empty() {
        return "command exited without diagnostic output".to_string();
    }
    detail.chars().take(MAX_CHARS).collect()
}

/// Security validation for a seed source *after* it has been resolved.
///
/// The handler validates the caller-supplied `source` DTO, which covers the
/// request-shape rules it owns (mutually exclusive auth fields, and so on).
/// It cannot cover a source this layer derives from a project row, so the
/// two checks that actually matter for safety are repeated here on whatever
/// we finally decided to clone:
///
/// - **SSRF**, including DNS resolution. `validate_external_url` rejects
///   hosts that resolve to private, loopback, link-local or cloud-metadata
///   addresses — the project-side URL guard only checks IP *literals*, so a
///   name like `metadata.google.internal` would otherwise pass.
/// - **Embedded credentials.** A `user:password@` in the URL would be
///   persisted to `sandboxes.source_repo_url` and echoed back out of the
///   API. Rows predating the project-side guard can still carry one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SourceNetworkPin {
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) address: std::net::IpAddr,
}

impl SourceNetworkPin {
    pub(super) fn curl_resolve_value(&self) -> String {
        match self.address {
            std::net::IpAddr::V4(address) => {
                format!("{}:{}:{}", self.host, self.port, address)
            }
            std::net::IpAddr::V6(address) => {
                format!("{}:{}:[{}]", self.host, self.port, address)
            }
        }
    }
}

pub(super) fn tarball_extract_command(
    url: &str,
    staging_dir: &str,
    network_pin: Option<&SourceNetworkPin>,
) -> String {
    let resolve = network_pin
        .map(|pin| {
            format!(
                " --resolve {}",
                shell_escape_service(&pin.curl_resolve_value())
            )
        })
        .unwrap_or_default();
    let network_environment = format!(
        "env -i PATH={} HOME=/var/empty/temps-source-import CURL_HOME=/var/empty/temps-source-import XDG_CONFIG_HOME=/var/empty/temps-source-import NO_PROXY='*'",
        shell_escape_service(SOURCE_IMPORT_SYSTEM_PATH),
    );
    format!(
        "{network_environment} curl -q --noproxy '*' --proxy '' -fsS --max-redirs 0{resolve} {url} | {network_environment} tar --no-same-owner --no-same-permissions -C {stage} -xzf -",
        url = shell_escape_service(url),
        stage = shell_escape_service(staging_dir),
    )
}

pub(super) fn clean_git_environment(auth_dir: &str) -> String {
    format!(
        "env -i PATH={} HOME={} GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_CONFIG_COUNT=0 GIT_SSL_NO_VERIFY=false GIT_TERMINAL_PROMPT=0",
        shell_escape_service(SOURCE_IMPORT_SYSTEM_PATH),
        shell_escape_service(auth_dir),
    )
}

/// The `-c` options that make Git take a clone's credentials from the
/// root-only files in `auth_dir`, and from nowhere else.
///
/// The empty `credential.helper=` drops any helper configured elsewhere, so
/// nothing can store what Git was given. With credentials, one helper is
/// added after it: `sh` reading `credential.sh`. Git hands the helper to a
/// shell, so its path is quoted for that shell too. Git runs a `!` helper
/// through the shell, so the script needs no execute permission, and the
/// directory may sit on a `noexec` tmpfs, as Docker mounts `/run/secrets`.
/// A `GIT_ASKPASS` program, by contrast, Git executes directly, which a
/// `noexec` mount refuses.
pub(super) fn git_credential_options(auth_dir: &str, with_credentials: bool) -> String {
    let mut options = " -c credential.helper=".to_string();
    if with_credentials {
        options.push_str(&format!(
            " -c {}",
            shell_escape_service(&format!(
                "credential.helper=!sh {}",
                shell_escape_service(&git_credential_helper_path(auth_dir))
            ))
        ));
    }
    options
}

/// Git's credential protocol is one `key=value` per line, so a value with a
/// line break or NUL cannot reach Git intact through the helper. Refuse it
/// before anything is written, without echoing the value.
pub(super) fn validate_git_credential_values(
    username: &str,
    password: &str,
) -> Result<(), SandboxError> {
    let unrepresentable = |value: &str| value.contains(['\n', '\r', '\0']);
    if unrepresentable(username) || unrepresentable(password) {
        return Err(SandboxError::Validation {
            message: "git credentials may not contain a line break or NUL character".into(),
        });
    }
    Ok(())
}

pub(super) fn git_credential_helper_path(auth_dir: &str) -> String {
    format!("{auth_dir}/credential.sh")
}

/// The helper `git_credential_options` names: on `get` it answers the
/// username and password files' contents, and it ignores `store` and
/// `erase`, so Git keeps nothing. The paths must already be shell-escaped.
pub(super) fn git_credential_helper_script(user_file: &str, password_file: &str) -> String {
    format!(
        "test \"$1\" = get || exit 0\n\
         printf 'username=%s\\n' \"$(cat {user_file})\"\n\
         printf 'password=%s\\n' \"$(cat {password_file})\"\n"
    )
}

pub(super) fn git_source_network_options(
    backend: temps_sandbox_providers::SandboxBackend,
    pin: Option<&SourceNetworkPin>,
) -> String {
    if backend == temps_sandbox_providers::SandboxBackend::Docker {
        // Standalone Docker sandboxes have no direct internet route. Their
        // managed proxy enforces the egress policy, validates every DNS answer
        // and dials a validated IP. Do not source its address from the image or
        // the request environment. Git still verifies TLS for the source host.
        return format!(
            " -c http.proxy={}",
            shell_escape_service(&temps_sandbox_providers::docker::sandbox_egress_proxy_url())
        );
    }

    pin.map(|pin| {
        format!(
            " -c http.curloptResolve={}",
            shell_escape_service(&pin.curl_resolve_value())
        )
    })
    .unwrap_or_default()
}

pub(super) async fn validate_resolved_source(
    source: &SandboxSource,
) -> Result<Option<SourceNetworkPin>, SandboxError> {
    let (url, kind) = match source {
        SandboxSource::Git { url, .. } => (url.as_str(), "git"),
        SandboxSource::Tarball { url } => (url.as_str(), "tarball"),
    };

    if let SandboxSource::Git {
        depth,
        destination,
        strip_git_metadata,
        ..
    } = source
    {
        if depth.is_some_and(|value| value == 0 || value > 1_000) {
            return Err(SandboxError::Validation {
                message: "git clone depth must be between 1 and 1000".into(),
            });
        }
        validate_source_destination(destination.as_deref())?;
        if *strip_git_metadata && destination.is_none() {
            return Err(SandboxError::Validation {
                message: "strip_git_metadata requires a destination so the sandbox root repository cannot be removed"
                    .into(),
            });
        }
    }

    if url_has_embedded_credentials(url) {
        return Err(SandboxError::Validation {
            message: format!(
                "{kind} source: url must not contain embedded credentials — \
                 use a stored git connection instead"
            ),
        });
    }

    // Sync pass first: scheme + IP-literal blocklist. Cheap, and it avoids a
    // DNS lookup for URLs that are already disqualified.
    let parsed = temps_core::url_validation::validate_external_url(url).map_err(|_| {
        SandboxError::Validation {
            message: format!(
                "{kind} source: scheme must be http or https, and the host must \
                 not be a private, loopback, or metadata address"
            ),
        }
    })?;

    // Then resolve: an IP literal is already covered above, but a *name*
    // pointing at 169.254.169.254 is only caught here.
    if let Some(url::Host::Domain(domain)) = parsed.host() {
        let port = parsed.port_or_known_default().unwrap_or(443);
        let addresses = temps_core::url_validation::resolve_and_validate_domain(domain, port)
            .await
            .map_err(|_| SandboxError::Validation {
                message: format!(
                    "{kind} source: host resolves to a private, loopback, or \
                     metadata address"
                ),
            })?;
        let address = addresses
            .iter()
            .find(|address| address.is_ipv4())
            .or_else(|| addresses.first())
            .map(std::net::SocketAddr::ip)
            .ok_or_else(|| SandboxError::Validation {
                message: format!("{kind} source: host did not resolve to a usable address"),
            })?;
        return Ok(Some(SourceNetworkPin {
            host: domain.to_string(),
            port,
            address,
        }));
    }
    Ok(None)
}

/// Does the URL carry any userinfo before the host?
///
/// Even a bare `user@` may be a token or sensitive account identifier. Clone
/// credentials must travel only through the dedicated ephemeral credential
/// channel, never through argv, process inspection, errors, or `.git/config`.
pub(crate) fn url_has_embedded_credentials(url: &str) -> bool {
    url::Url::parse(url)
        .map(|parsed| !parsed.username().is_empty() || parsed.password().is_some())
        .unwrap_or(false)
}

/// A credential passed to a process inside a custom image is already disclosed
/// to that image: it controls `/bin/sh`, `git`, dynamic-loader configuration,
/// and the network stack. Until credentialed clones move to a host-owned
/// staging helper, allow them only in the versioned images built by Temps.
pub(super) fn sandbox_image_is_trusted_for_credentials(
    handle: &temps_sandbox_providers::SandboxHandle,
) -> bool {
    handle.backend == temps_sandbox_providers::SandboxBackend::Docker
        && handle.image.starts_with("ghcr.io/gotempsh/temps-sandbox-")
}

/// Docker exec inherits the image's configured environment. A custom image
/// could otherwise preload code or ask the shell to source a workspace file
/// before a root-owned import command begins. Explicitly neutralize the
/// interpreter, loader, Git, and language startup hooks relevant to the fixed
/// import toolchain.
pub(super) fn sanitize_privileged_import_environment(environment: &mut HashMap<String, String>) {
    for name in [
        "BASH_ENV",
        "ENV",
        "GIT_EXEC_PATH",
        "GIT_SSH",
        "GIT_SSH_COMMAND",
        "LD_AUDIT",
        "LD_LIBRARY_PATH",
        "LD_PRELOAD",
        "NODE_OPTIONS",
        "PERL5LIB",
        "PYTHONHOME",
        "PYTHONPATH",
        "RUBYLIB",
    ] {
        environment.insert(name.to_string(), String::new());
    }
    for name in [
        "ALL_PROXY",
        "FTP_PROXY",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "all_proxy",
        "ftp_proxy",
        "http_proxy",
        "https_proxy",
        "CURL_CA_BUNDLE",
        "GIT_CONFIG_PARAMETERS",
        "GIT_PROXY_COMMAND",
        "GIT_SSL_CAINFO",
        "GIT_SSL_CAPATH",
        "SSL_CERT_DIR",
        "SSL_CERT_FILE",
    ] {
        environment.insert(name.to_string(), String::new());
    }
    environment.insert("NO_PROXY".to_string(), "*".to_string());
    environment.insert("no_proxy".to_string(), "*".to_string());
    environment.insert("GIT_CONFIG_COUNT".to_string(), "0".to_string());
    environment.insert("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string());
    environment.insert("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string());
    environment.insert("GIT_CONFIG_SYSTEM".to_string(), "/dev/null".to_string());
    environment.insert("GIT_SSL_NO_VERIFY".to_string(), "false".to_string());
    // Root-owned import helpers must not inherit image-provided user config.
    // `curl -q` remains the primary defense because a custom image can ship
    // files at any path, while these values also keep other tooling away from
    // the sandbox user's writable home directory.
    for name in ["HOME", "CURL_HOME", "XDG_CONFIG_HOME"] {
        environment.insert(
            name.to_string(),
            "/var/empty/temps-source-import".to_string(),
        );
    }
}

fn default_git_provider_base_url(provider_type: &str) -> Option<&'static str> {
    match provider_type.to_ascii_lowercase().as_str() {
        "github" => Some("https://github.com"),
        "gitlab" => Some("https://gitlab.com"),
        "bitbucket" => Some("https://bitbucket.org"),
        _ => None,
    }
}

/// `provider`'s base URL, unless it was left blank (the console's default for
/// a generic git server, stored as an empty string).
fn configured_base_url(provider: &temps_entities::git_providers::Model) -> Option<&str> {
    provider
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|base| !base.is_empty())
}

/// The base URL repositories at `provider` are matched against: the
/// configured one, else the provider type's public host.
fn effective_base_url(provider: &temps_entities::git_providers::Model) -> Option<&str> {
    configured_base_url(provider).or_else(|| default_git_provider_base_url(&provider.provider_type))
}

/// The repository root of a generic git connection, derived from the clone
/// URL it was set up with (`metadata.clone_url`): its scheme, host and port,
/// and the path before that repository's `<owner>/<name>`, so a server
/// mounted under a path keeps its prefix.
///
/// Such a server has no base URL to say where its repositories start, so
/// which of the clone URL's segments are a mount path and which a (possibly
/// nested) owner cannot be known: `/group/sub/api.git` may be `/group` +
/// `sub/api` or a root-mounted `group/sub/api`, and a root derived for any
/// other repository would be a guess. With a `repository`, a root is
/// therefore derived only when it is the connection's own -- the clone URL's
/// directory ends with its owner and its last segment is its name (without
/// `.git`) -- so the only address matched beneath it is that clone URL
/// itself, however it is split. Any other repository, a sibling in the same
/// directory included, yields `None`: the project's grant never rests on a
/// guess, and such a repository is cloned under the ordinary rules for a
/// connection. A team that shares more of the server sets the provider's
/// base URL.
///
/// Without a `repository` (an explicit source, whose clone is checked only
/// against the connection's origin) the origin is derived even when the
/// clone URL has no `<owner>/<name>` to split, with the stored URL read as
/// `<prefix>/<owner>/<name>` and a single-segment owner. `None` when the
/// connection stores no usable clone URL.
fn generic_repository_root(
    connection: &temps_entities::git_provider_connections::Model,
    repository: Option<(&str, &str)>,
) -> Option<String> {
    let stored = connection
        .metadata
        .as_ref()?
        .get("clone_url")?
        .as_str()?
        .trim();
    let url = url::Url::parse(stored).ok()?;
    let host = url.host_str()?;
    let segments: Vec<&str> = url
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect();
    let mut root = format!("{}://{host}", url.scheme());
    if let Some(port) = url.port() {
        root.push_str(&format!(":{port}"));
    }
    let joined = |segments: &[&str]| -> String {
        segments
            .iter()
            .map(|segment| format!("/{segment}"))
            .collect()
    };
    // The connection's own repository: its directory (every segment but the
    // last) and its name (the last, without `.git`).
    let (own_name, directory) = segments
        .split_last()
        .map(|(last, directory)| (last.strip_suffix(".git").unwrap_or(last), joined(directory)))
        .unwrap_or_default();
    let owner_root = repository.and_then(|(owner, name)| {
        let owner = owner.trim_matches('/');
        let name = name.trim_matches('/');
        if owner.is_empty() || name.is_empty() || name != own_name {
            return None;
        }
        directory.strip_suffix(&format!("/{owner}"))
    });
    // `<prefix>/<owner>/<name>` with a single-segment owner.
    let single_owner_prefix = segments
        .len()
        .checked_sub(2)
        .map(|prefix_len| joined(&segments[..prefix_len]));
    let prefix = match (owner_root, repository) {
        (Some(prefix), _) => prefix.to_string(),
        // Not the connection's own repository: where the server's
        // repositories start cannot be known, so no root and no grant.
        (None, Some(_)) => return None,
        // Only the origin is compared for an explicit source.
        (None, None) => single_owner_prefix.unwrap_or_default(),
    };
    root.push_str(&prefix);
    Some(root)
}

/// `provider` as `connection` clones through it: a generic provider whose
/// base URL was left blank takes the repository root of the clone URL the
/// connection was set up with ([`generic_repository_root`]), so its
/// repositories are matched at that origin and nowhere else. `repository`
/// is the `(owner, name)` being matched, when there is one, so a nested
/// owner in that clone URL is not mistaken for a path prefix. Every other
/// provider is returned unchanged.
pub(super) fn provider_for_connection(
    mut provider: temps_entities::git_providers::Model,
    connection: &temps_entities::git_provider_connections::Model,
    repository: Option<(&str, &str)>,
) -> temps_entities::git_providers::Model {
    if configured_base_url(&provider).is_none()
        && provider.provider_type.eq_ignore_ascii_case("generic")
    {
        provider.base_url = generic_repository_root(connection, repository);
    }
    provider
}

pub(super) fn validate_connection_clone_origin(
    clone_url: &str,
    provider: &temps_entities::git_providers::Model,
) -> Result<(), SandboxError> {
    let provider_url = effective_base_url(provider).ok_or_else(|| SandboxError::Validation {
        message: format!(
            "Git provider {} has no clone origin configured",
            provider.id
        ),
    })?;
    let clone = url::Url::parse(clone_url).map_err(|error| SandboxError::Validation {
        message: format!("git source: invalid clone URL: {error}"),
    })?;
    let allowed = url::Url::parse(provider_url).map_err(|error| SandboxError::Validation {
        message: format!(
            "Git provider {} has an invalid base URL: {error}",
            provider.id
        ),
    })?;
    let same_origin = clone.scheme() == allowed.scheme()
        && clone
            .host_str()
            .zip(allowed.host_str())
            .is_some_and(|(actual, expected)| actual.eq_ignore_ascii_case(expected))
        && clone.port_or_known_default() == allowed.port_or_known_default();
    if !same_origin {
        return Err(SandboxError::Validation {
            message: format!(
                "Git connection {} can only authenticate clones from {}",
                provider.id,
                allowed.origin().ascii_serialization()
            ),
        });
    }
    Ok(())
}

/// The path every repository `provider` serves begins with: the host's root
/// on GitHub and GitHub Enterprise Server, whatever page a GitHub App
/// provider keeps as its base URL; beneath the base URL's path elsewhere (a
/// GitLab or Gitea served under `/gitlab`).
fn repository_root_path(
    provider: &temps_entities::git_providers::Model,
    base: &url::Url,
) -> String {
    if provider.provider_type.eq_ignore_ascii_case("github") {
        String::new()
    } else {
        base.path().trim_end_matches('/').to_string()
    }
}

/// Does `provider` resolve owner and repository names without regard to
/// case? GitHub (github.com and GitHub Enterprise Server), GitLab.com,
/// Bitbucket Cloud and Gitea treat them as case-insensitive; Bitbucket Cloud
/// also lowercases every repository slug, so its clone URL differs in case
/// from a repository name stored as `MyService`, and Gitea answers with the
/// repository's own spelling (`team/API.git` for a project stored as
/// `team/api`). Any other server -- a generic git server, Bitbucket Server
/// -- may serve `acme/api` and `Acme/API` as two repositories, so its names
/// are compared exactly. A self-managed GitLab's stored URL is compared
/// exactly too; the URL its API answers with is compared without case
/// ([`provider_clone_url_names_repository`]). The base path a server is
/// mounted under is always compared exactly.
fn repository_paths_ignore_case(
    provider: &temps_entities::git_providers::Model,
    base: &url::Url,
) -> bool {
    if provider.provider_type.eq_ignore_ascii_case("github")
        || provider.provider_type.eq_ignore_ascii_case("gitea")
    {
        return true;
    }
    let host_is = |expected: &str| {
        base.host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case(expected))
    };
    (provider.provider_type.eq_ignore_ascii_case("gitlab") && host_is("gitlab.com"))
        || (provider.provider_type.eq_ignore_ascii_case("bitbucket") && host_is("bitbucket.org"))
}

/// Does `clone_url` address exactly the repository `owner/name` at
/// `provider`? Same origin as the provider, path `<repository root>/<owner>/
/// <name>` with an optional `.git` ([`repository_root_path`]), no query or
/// fragment. The repository root is matched exactly; the `<owner>/<name>`
/// beneath it is compared without case only on a provider that documents
/// names as case-insensitive ([`repository_paths_ignore_case`]), and
/// elsewhere must match exactly.
///
/// It confirms the URL stored on a project whose connection cannot look
/// repositories up before the project's grant covers it. Nothing a caller
/// sends is matched with it. A URL the provider's API answered with is
/// confirmed by [`provider_clone_url_names_repository`].
pub(super) fn clone_url_names_repository(
    clone_url: &str,
    provider: &temps_entities::git_providers::Model,
    owner: &str,
    name: &str,
) -> bool {
    clone_url_matches_repository(clone_url, provider, owner, name, false)
}

/// [`clone_url_names_repository`] for the clone URL `provider`'s API
/// answered with after confirming the repository is `owner/name`
/// (`repository_clone_url` compares its `full_name` without case). GitLab,
/// self-managed included, resolves namespace and project paths without
/// case and never holds two that differ only in case, and its API answers
/// with the canonical spelling (`Team/API` for a project stored as
/// `team/api`), so its owner and name are compared without case here. The
/// origin and the base path the server is mounted under are still matched
/// exactly, and a different repository is still refused.
pub(super) fn provider_clone_url_names_repository(
    clone_url: &str,
    provider: &temps_entities::git_providers::Model,
    owner: &str,
    name: &str,
) -> bool {
    clone_url_matches_repository(clone_url, provider, owner, name, true)
}

/// Is `clone_url` `<repository root>/<owner>/<name>` (optionally `.git`) at
/// `provider`'s origin, with no query or fragment? The repository root is
/// matched exactly; `<owner>/<name>` by the provider's case rule
/// ([`repository_paths_ignore_case`]), and without case on GitLab when
/// `provider_confirmed` (the URL its API answered with).
fn clone_url_matches_repository(
    clone_url: &str,
    provider: &temps_entities::git_providers::Model,
    owner: &str,
    name: &str,
    provider_confirmed: bool,
) -> bool {
    let Some(base) = effective_base_url(provider).and_then(|base| url::Url::parse(base).ok())
    else {
        return false;
    };
    let Ok(clone) = url::Url::parse(clone_url) else {
        return false;
    };
    if clone.query().is_some()
        || clone.fragment().is_some()
        || validate_connection_clone_origin(clone_url, provider).is_err()
    {
        return false;
    }
    let path = clone.path().trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let Some(repository) = path.strip_prefix(repository_root_path(provider, &base).as_str()) else {
        return false;
    };
    let expected = format!("/{}/{}", owner.trim_matches('/'), name.trim_matches('/'));
    let ignore_case = repository_paths_ignore_case(provider, &base)
        || (provider_confirmed && provider.provider_type.eq_ignore_ascii_case("gitlab"));
    if ignore_case {
        repository.eq_ignore_ascii_case(&expected)
    } else {
        repository == expected
    }
}

/// Where a project's workspace clones from, as a deployment of it would.
///
/// A public repository with a stored `git_url` is cloned from it without
/// credentials, as its deployments do. A project that names its repository
/// (`repo_owner`/`repo_name`) and the connection that reaches it clones what
/// that connection's provider reports for the repository: the repository is
/// identified by owner and name, never by reading an address. Only a project
/// without either falls back to its stored `git_url`.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ProjectCloneUrl<'a> {
    /// A public repository's stored URL, cloned without credentials.
    Public(&'a str),
    /// The project's repository, through the project's connection. `stored`
    /// is the project's `git_url`, cloned instead only when the provider has
    /// no repository API to ask.
    FromConnection {
        connection_id: i32,
        owner: &'a str,
        name: &'a str,
        stored: Option<&'a str>,
    },
    /// No connected repository, but the project stores its clone URL.
    Stored(&'a str),
    /// Nothing to clone from.
    None,
}

pub(super) fn project_clone_url(project: &projects::Model) -> ProjectCloneUrl<'_> {
    let stored = project
        .git_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty());
    // Repository metadata left on a git-less project type (a manual upload,
    // an image) is not a source: its workspace starts empty, as it always has.
    let git_project = project.source_type.requires_git_info();
    if git_project && project.is_public_repo {
        if let Some(url) = stored {
            return ProjectCloneUrl::Public(url);
        }
    }
    let owner = project.repo_owner.trim();
    let name = project.repo_name.trim();
    if let Some(connection_id) = project.git_provider_connection_id {
        if git_project && !owner.is_empty() && !name.is_empty() {
            return ProjectCloneUrl::FromConnection {
                connection_id,
                owner,
                name,
                stored,
            };
        }
    }
    match stored {
        Some(url) => ProjectCloneUrl::Stored(url),
        None => ProjectCloneUrl::None,
    }
}

/// Can a project's repository be looked up through a connection of
/// `provider`? Not on a generic git server, which has no repository API, nor
/// with a username-and-password (`basic`, a Bitbucket app password) or
/// SSH-key credential, which the lookup's token path does not take.
pub(super) fn provider_looks_up_repositories(
    provider: &temps_entities::git_providers::Model,
) -> bool {
    !provider.provider_type.eq_ignore_ascii_case("generic")
        && !matches!(provider.auth_method.as_str(), "basic" | "ssh")
}

/// What a project's connection clones its repository from.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ConnectedClone {
    /// An address confirmed to be the project's repository
    /// ([`clone_url_names_repository`]): the project's grant covers it.
    Repository(String),
    /// The project's stored URL, which the connection cannot confirm: cloned
    /// under the ordinary rules for a connection, without the grant.
    Stored(String),
}

/// A seed source derived from a project, with the grant that lets that
/// project's own connection authenticate it.
#[derive(Debug)]
pub(super) struct ProjectSeed {
    pub(super) source: SandboxSource,
    pub(super) repository: Option<ProjectRepositoryGrant>,
}

/// Authority to clone one project's repository with that project's git
/// connection, whoever owns the connection.
///
/// The handler admits a `project_id` only after `project_scope_guard!`,
/// `project_access_guard!` and `GitRepositoriesRead`, so the caller may
/// already read this repository through the project: its deployments clone
/// it with this connection. Outside tests the grant is minted only by
/// [`SandboxService::source_from_project`], never from request input, and
/// only with the clone URL the connection's provider reported there for the
/// project's `repo_owner/repo_name`. [`Self::authorize`] confines it to that
/// URL: the repository is the one Temps looked up by owner and name, so no
/// address is parsed to decide what it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProjectRepositoryGrant {
    project_id: i32,
    connection_id: i32,
    repo_owner: String,
    repo_name: String,
    clone_url: String,
}

impl ProjectRepositoryGrant {
    /// The grant for `project`'s repository, cloned from `clone_url`: the URL
    /// its connection's provider reports for that repository.
    pub(super) fn for_project(project: &projects::Model, clone_url: &str) -> Option<Self> {
        let repo_owner = project.repo_owner.trim();
        let repo_name = project.repo_name.trim();
        if repo_owner.is_empty() || repo_name.is_empty() {
            return None;
        }
        Some(Self {
            project_id: project.id,
            connection_id: project.git_provider_connection_id?,
            repo_owner: repo_owner.to_string(),
            repo_name: repo_name.to_string(),
            clone_url: clone_url.to_string(),
        })
    }

    /// Does this grant cover cloning `clone_url` with `connection_id`?
    pub(super) fn authorize(
        &self,
        connection_id: i32,
        clone_url: &str,
        provider: &temps_entities::git_providers::Model,
    ) -> Result<(), SandboxError> {
        if connection_id != self.connection_id {
            return Err(SandboxError::Validation {
                message: format!(
                    "Git connection {connection_id} is not the connection of project {} (connection {})",
                    self.project_id, self.connection_id
                ),
            });
        }
        if clone_url != self.clone_url {
            return Err(SandboxError::Validation {
                message: format!(
                    "Git connection {connection_id} may seed project {}'s sandbox only from its repository {}/{}",
                    self.project_id, self.repo_owner, self.repo_name
                ),
            });
        }
        validate_connection_clone_origin(clone_url, provider)
    }
}

/// The HTTP-Basic pair for cloning with a connection's stored token: the
/// username configured with a username-and-password credential when there
/// is one, otherwise the username the provider type expects with a token
/// (`oauth2` for GitLab, `x-token-auth` for Bitbucket, `x-access-token`
/// otherwise). The token goes in the password slot and reaches Git through a
/// credential helper reading root-only files (never argv, never URL).
pub(super) fn connection_clone_credentials(
    provider_type: &str,
    basic_auth_username: Option<&str>,
    token: String,
) -> (String, String) {
    let username = basic_auth_username
        .map(str::trim)
        .filter(|username| !username.is_empty())
        .unwrap_or_else(|| GitProviderManager::clone_username_for_provider_type(provider_type));
    (username.to_string(), token)
}

/// The username stored with `provider`'s username-and-password credential
/// (`auth_method = "basic"`), if it has one. A server configured for Basic
/// auth may accept only that username with the password.
fn basic_auth_username(auth_config: serde_json::Value) -> Option<String> {
    match serde_json::from_value::<temps_git::services::git_provider::AuthMethod>(auth_config) {
        Ok(temps_git::services::git_provider::AuthMethod::BasicAuth { username, .. }) => {
            Some(username)
        }
        _ => None,
    }
}

/// Which rule let a stored connection authenticate a seed.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum SeedConnectionAuthority {
    /// The caller owns the connection: any repository at its provider.
    CallerOwned,
    /// Someone else connected it and shared it with the team: any repository
    /// it reaches, with the narrowest credential it can give.
    SharedWithTeam,
    /// The project-derived seed of the project's own repository.
    ProjectRepository,
}

/// How many times a seed reads a git connection whose grant or credential
/// keeps changing while it is read, before giving up.
const CONNECTION_GRANT_ATTEMPTS: u32 = 2;

/// The credential selected from one read of a git connection.
pub(super) enum ConnectionCreds {
    /// HTTP-Basic (username, password) for the clone.
    Resolved((String, String)),
    /// The grant was replaced while the token was minted, or the credential
    /// was rotated while it was read: read it again.
    GrantReplaced,
}

/// Refuse a deactivated connection before its provider or credential is read.
fn require_active_connection(
    connection: &temps_entities::git_provider_connections::Model,
) -> Result<(), SandboxError> {
    if connection.is_active {
        Ok(())
    } else {
        Err(SandboxError::GitConnectionInactive {
            connection_id: connection.id,
        })
    }
}

fn connection_not_usable(connection_id: i32) -> SandboxError {
    SandboxError::Validation {
        message: format!(
            "Git connection {connection_id} is someone else's and is not shared with the team"
        ),
    }
}

/// `owner/name` of a GitHub-style clone URL (`https://host/owner/name(.git)`),
/// for minting a token scoped to that one repository. `None` for any other
/// shape; the caller still checks the URL is that repository at the
/// connection's provider ([`clone_url_names_repository`]).
pub(super) fn two_segment_repository(clone_url: &str) -> Option<(String, String)> {
    let parsed = url::Url::parse(clone_url).ok()?;
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return None;
    }
    let mut segments = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty());
    let owner = segments.next()?;
    let name = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    let name = name.strip_suffix(".git").unwrap_or(name);
    (!owner.is_empty() && !name.is_empty()).then(|| (owner.to_string(), name.to_string()))
}

/// Decide whether a caller may clone `clone_url` with a stored connection.
///
/// `caller_grant` is what [`temps_git::GitProviderManager::authorize`]'s rule
/// says about the caller and the connection: `Some` when they connected it or
/// it is shared with the team, `None` otherwise. A caller-supplied
/// `git_connection_id` needs it. A project-derived seed (`project_repository`
/// is `Some`) may also use the project's own connection, including an
/// organization-level one or someone else's personal one, but only for that
/// project's repository. A caller allowed to use the connection keeps that
/// right even when the project binding does not hold.
pub(super) fn authorize_seed_connection(
    connection_id: i32,
    caller_grant: Option<temps_git::services::git_provider_manager::ConnectionGrant>,
    clone_url: &str,
    provider: &temps_entities::git_providers::Model,
    project_repository: Option<&ProjectRepositoryGrant>,
) -> Result<SeedConnectionAuthority, SandboxError> {
    use temps_git::services::git_provider_manager::ConnectionGrant;
    if let Some(grant) = project_repository {
        match grant.authorize(connection_id, clone_url, provider) {
            Ok(()) => return Ok(SeedConnectionAuthority::ProjectRepository),
            Err(error) if caller_grant.is_none() => return Err(error),
            Err(_) => {}
        }
    }
    match caller_grant {
        Some(ConnectionGrant::Owner) => Ok(SeedConnectionAuthority::CallerOwned),
        Some(ConnectionGrant::Shared) => Ok(SeedConnectionAuthority::SharedWithTeam),
        None => Err(connection_not_usable(connection_id)),
    }
}

impl SandboxService {
    /// Derive a git seed source from a project's connected repository.
    ///
    /// The point of `project_id` on create: a user who already deploys a
    /// project should be able to say "give me a workspace on this" without
    /// re-typing the clone URL or re-picking the credential. The project
    /// row already knows both, so we read them here.
    ///
    /// The source is the one a deployment of the project uses (see
    /// [`project_clone_url`]): a public repository's stored `git_url` without
    /// credentials; otherwise, for a project that names its repository
    /// (`repo_owner`/`repo_name`) and its connection, the URL that
    /// connection's provider reports for it. Only that looked-up URL carries
    /// a [`ProjectRepositoryGrant`]. Any other stored `git_url` is cloned
    /// under the ordinary rules for a connection (see
    /// [`authorize_seed_connection`]).
    ///
    /// Checks out the project's `main_branch` and reuses its
    /// `git_provider_connection_id`, so private repos clone without the
    /// caller ever handling a token. Full history (no shallow depth) —
    /// this is a workspace someone will branch and rebase in, not a
    /// one-shot build.
    ///
    /// Authorization is the caller's responsibility: handlers gate this
    /// with `project_scope_guard!` + `project_access_guard!` before the
    /// request reaches the service. The returned [`ProjectRepositoryGrant`]
    /// records that check for the credential step.
    pub(super) async fn source_from_project(
        &self,
        project_id: i32,
    ) -> Result<Option<ProjectSeed>, SandboxError> {
        let project = projects::Entity::find_by_id(project_id)
            .filter(projects::Column::IsDeleted.eq(false))
            .one(self.db.as_ref())
            .await?
            .ok_or(SandboxError::ProjectNotFound { project_id })?;

        let (url, git_connection_id, repository) = match project_clone_url(&project) {
            ProjectCloneUrl::Public(url) => (url.to_string(), None, None),
            ProjectCloneUrl::Stored(url) => {
                (url.to_string(), project.git_provider_connection_id, None)
            }
            ProjectCloneUrl::FromConnection {
                connection_id,
                owner,
                name,
                stored,
            } => match self
                .project_repository_clone(&project, connection_id, owner, name, stored)
                .await?
            {
                ConnectedClone::Repository(url) => {
                    let repository = ProjectRepositoryGrant::for_project(&project, &url);
                    (url, Some(connection_id), repository)
                }
                ConnectedClone::Stored(url) => (url, Some(connection_id), None),
            },
            ProjectCloneUrl::None => {
                // A Git project with no repository is inconsistent state and
                // must still fail closed. Git-less project types, however,
                // are intentionally valid deployment targets: their
                // persistent workspace begins empty and is populated by the
                // agent or a file upload instead of a clone.
                if project.source_type.requires_git_info() {
                    return Err(SandboxError::ProjectHasNoRepo {
                        project_id,
                        name: project.name.clone(),
                    });
                }
                return Ok(None);
            }
        };

        Ok(Some(ProjectSeed {
            source: SandboxSource::Git {
                url,
                revision: Some(project.main_branch.clone()),
                depth: None,
                username: None,
                password: None,
                git_connection_id,
                destination: None,
                strip_git_metadata: false,
            },
            repository,
        }))
    }

    /// Where `project`'s connection clones its repository `owner/name` from.
    ///
    /// The connection and its provider are checked before the connection's
    /// token is used: a deactivated connection or an inactive provider is
    /// refused without being contacted. When the repository
    /// cannot be looked up through the connection
    /// ([`provider_looks_up_repositories`]), the project's stored URL is
    /// cloned, with the project's grant only when it is exactly the
    /// project's repository at the provider. Otherwise the provider is asked
    /// for the repository, and its answer is used only when it names that
    /// repository and its clone URL is that repository's.
    async fn project_repository_clone(
        &self,
        project: &projects::Model,
        connection_id: i32,
        owner: &str,
        name: &str,
        stored: Option<&str>,
    ) -> Result<ConnectedClone, SandboxError> {
        let unresolved = |reason: String| {
            // The provider's own error describes a connection the caller may
            // not own (an organization's), so it is logged here, once for
            // every create path, and kept out of what the caller reads
            // (`SandboxError::caller_detail`).
            tracing::warn!(
                project_id = project.id,
                connection_id,
                repository = %format!("{owner}/{name}"),
                reason = %reason,
                "project repository could not be resolved for a sandbox seed"
            );
            SandboxError::ProjectRepositoryUnresolved {
                project_id: project.id,
                name: project.name.clone(),
                connection_id,
                repository: format!("{owner}/{name}"),
                reason,
            }
        };
        let connection = self
            .git_provider_manager
            .get_connection(connection_id)
            .await
            .map_err(|error| unresolved(error.to_string()))?;
        // A deactivated connection authorizes no repository, whoever owns it.
        require_active_connection(&connection)?;
        let provider = self
            .git_provider_manager
            .get_provider(connection.provider_id)
            .await
            .map_err(|error| unresolved(error.to_string()))?;
        if !provider.is_active {
            return Err(SandboxError::Validation {
                message: format!(
                    "Git provider {} for connection {} is inactive",
                    provider.id, connection_id
                ),
            });
        }
        let provider = provider_for_connection(provider, &connection, Some((owner, name)));
        if !provider_looks_up_repositories(&provider) {
            return match stored {
                Some(url) if clone_url_names_repository(url, &provider, owner, name) => {
                    Ok(ConnectedClone::Repository(url.to_string()))
                }
                Some(url) => Ok(ConnectedClone::Stored(url.to_string())),
                None => Err(unresolved(
                    "the connection cannot look repositories up (a generic git server, or a \
                     username-and-password or SSH-key credential), and the project stores no \
                     clone URL"
                        .to_string(),
                )),
            };
        }
        let url = self
            .git_provider_manager
            .repository_clone_url(connection_id, owner, name)
            .await
            .map_err(|error| unresolved(error.to_string()))?;
        if !provider_clone_url_names_repository(&url, &provider, owner, name) {
            return Err(unresolved(format!(
                "the clone URL the provider answered with is not repository {owner}/{name}'s \
                 at the provider's base URL"
            )));
        }
        Ok(ConnectedClone::Repository(url))
    }

    /// Seed a fresh sandbox's `/workspace` with the requested content.
    /// Uses the provider's exec to keep the source-specific commands
    /// (`git`, `curl`, `tar`) out of the service crate.
    ///
    /// For git sources, credentials reach Git through a per-clone credential
    /// helper reading root-only files, rather than embedded in the URL or
    /// argv. This keeps the token out of `.git/config`, `ps`, and the
    /// provider's exec logs. The files are shredded immediately after clone.
    ///
    /// `project_repository` is `Some` only for a source derived from
    /// `project_id`; it lets that project's connection authenticate the
    /// clone of the project's own repository ([`authorize_seed_connection`]).
    pub(crate) async fn seed_source(
        &self,
        internal_id: i32,
        public_id: &str,
        user_id: i32,
        source: &SandboxSource,
        project_repository: Option<&ProjectRepositoryGrant>,
    ) -> Result<(), SandboxError> {
        // Revalidate the source immediately before seeding. A direct client
        // pins this IP. The managed egress proxy validates and pins its own
        // resolution immediately before it connects.
        let network_pin = validate_resolved_source(source).await?;
        let handle = self
            .registry
            .get(internal_id, public_id)
            .await
            .map_err(|e| SandboxError::ExecFailed {
                sandbox_id: handle_id_fallback(internal_id),
                reason: format!("resolve handle for seed: {}", e),
            })?;

        let work_dir = handle.work_dir.to_string_lossy().to_string();

        match source {
            SandboxSource::Git {
                url,
                revision,
                depth,
                username,
                password,
                git_connection_id,
                destination,
                strip_git_metadata,
            } => {
                let credentialed = git_connection_id.is_some()
                    || (username.as_deref().is_some() && password.as_deref().is_some());
                if credentialed && !sandbox_image_is_trusted_for_credentials(&handle) {
                    return Err(SandboxError::Validation {
                        message: format!(
                            "credentialed Git imports require a Temps-managed sandbox image; sandbox '{}' uses an untrusted custom or local runtime",
                            public_id
                        ),
                    });
                }
                // Resolve credentials. Priority: explicit (username,password)
                // pair > git_connection_id > anonymous. The validator rejects
                // the "both set" combination before we get here.
                let creds = if let Some(conn_id) = git_connection_id {
                    Some(
                        self.resolve_connection_creds(user_id, *conn_id, url, project_repository)
                            .await?,
                    )
                } else if let (Some(u), Some(p)) = (username.as_deref(), password.as_deref()) {
                    Some((u.to_string(), p.to_string()))
                } else {
                    None
                };

                validate_source_destination(destination.as_deref())?;
                if *strip_git_metadata && destination.is_none() {
                    return Err(SandboxError::Validation {
                        message: "strip_git_metadata requires a destination so the sandbox root repository cannot be removed"
                            .into(),
                    });
                }
                let target_dir = destination
                    .as_deref()
                    .map(|relative| Path::new(&work_dir).join(relative))
                    .unwrap_or_else(|| PathBuf::from(&work_dir));
                let target_dir = target_dir.to_string_lossy().to_string();

                self.run_git_clone(
                    &handle,
                    internal_id,
                    &work_dir,
                    &target_dir,
                    url,
                    revision.as_deref(),
                    *depth,
                    creds,
                    *strip_git_metadata,
                    network_pin.as_ref(),
                )
                .await
            }
            SandboxSource::Tarball { url } => {
                // Stream into a bounded staging directory. The monitor kills
                // both curl and tar if extraction exceeds the deadline/quota,
                // and only a complete import is copied into the workspace.
                let staging_dir = source_import_staging_dir(handle.backend, internal_id);
                let target_guard = source_target_guard_script(&work_dir, &work_dir);
                let staging_prepare = source_import_staging_prepare_script(&staging_dir);
                let extract = tarball_extract_command(url, &staging_dir, network_pin.as_ref());
                let bounded_extract = source_import_command_script(&staging_dir, &extract);
                let bounds = source_import_bounds_script(&staging_dir);
                let aggregate_bounds =
                    source_import_aggregate_bounds_script(&work_dir, &staging_dir);
                let finalize = source_import_staging_finalize_script(&staging_dir);
                let restore_target = source_target_restore_script();
                let script = format!(
                    "set -eu; {target_guard} trap '{restore_target}' EXIT; {staging_prepare} \
                     {bounded_extract}{bounds}{aggregate_bounds}; {finalize}",
                );
                self.exec_seed_script_as_root(&handle, internal_id, script)
                    .await
            }
        }
    }

    /// Resolve a stored git provider connection to an HTTP-Basic
    /// (username, password) pair. [`authorize_seed_connection`] decides
    /// whether the caller may use the connection: their own, one shared with
    /// the team, or a project's own repository through that project's
    /// connection.
    ///
    /// If the connection's grant is replaced while the read-only token is
    /// minted (a PAT replacing the GitHub App installation, a
    /// reauthorization), the token is dropped and the connection is read,
    /// authorized and resolved once more from its current row.
    pub(super) async fn resolve_connection_creds(
        &self,
        user_id: i32,
        connection_id: i32,
        clone_url: &str,
        project_repository: Option<&ProjectRepositoryGrant>,
    ) -> Result<(String, String), SandboxError> {
        for attempt in 1..=CONNECTION_GRANT_ATTEMPTS {
            match self
                .resolve_connection_creds_once(
                    user_id,
                    connection_id,
                    clone_url,
                    project_repository,
                )
                .await?
            {
                ConnectionCreds::Resolved(creds) => return Ok(creds),
                ConnectionCreds::GrantReplaced => tracing::warn!(
                    connection_id,
                    attempt,
                    "git connection grant or credential changed while a seed read it; \
                     resolving its current credentials"
                ),
            }
        }
        Err(SandboxError::ExecFailed {
            sandbox_id: format!("connection#{}", connection_id),
            reason: format!(
                "git connection {} changed its credentials {} times while a seed read them; \
                 retry once the connection settles",
                connection_id, CONNECTION_GRANT_ATTEMPTS
            ),
        })
    }

    /// One read of the connection: authorize it and select its credential.
    async fn resolve_connection_creds_once(
        &self,
        user_id: i32,
        connection_id: i32,
        clone_url: &str,
        project_repository: Option<&ProjectRepositoryGrant>,
    ) -> Result<ConnectionCreds, SandboxError> {
        let connection = self
            .git_provider_manager
            .get_connection(connection_id)
            .await
            .map_err(|e| SandboxError::Validation {
                message: format!("Git connection {} not available: {}", connection_id, e),
            })?;

        // The one rule for using a connection. The HTTP handlers required
        // `git_repositories:read` before a stored connection reaches here.
        let caller = temps_git::ConnectionCaller::with_checked_permission(
            user_id,
            temps_git::ConnectionAccess::Read,
        );
        let caller_grant = temps_git::services::git_provider_manager::decide_connection_access(
            &connection,
            &caller,
            temps_git::ConnectionAccess::Read,
        )
        .ok();
        // A caller-supplied connection is refused before anything else about
        // it is read when the caller may not use it. The manager's refusal
        // names whose it is and who can share it.
        if project_repository.is_none() && caller_grant.is_none() && connection.is_active {
            return match self
                .git_provider_manager
                .authorize(&caller, connection_id, temps_git::ConnectionAccess::Read)
                .await
            {
                // Shared or reassigned since it was read: read it again.
                Ok(_) => Ok(ConnectionCreds::GrantReplaced),
                Err(error) => Err(SandboxError::Validation {
                    message: error.to_string(),
                }),
            };
        }
        // Checked again here, not only when the project's repository was
        // resolved: the connection may have been deactivated since, and its
        // credential must not be read.
        require_active_connection(&connection)?;

        let provider = self
            .git_provider_manager
            .get_provider(connection.provider_id)
            .await
            .map_err(|error| SandboxError::Validation {
                message: format!(
                    "Git provider {} for connection {} is not available: {}",
                    connection.provider_id, connection_id, error
                ),
            })?;
        if !provider.is_active {
            return Err(SandboxError::Validation {
                message: format!(
                    "Git provider {} for connection {} is inactive",
                    provider.id, connection_id
                ),
            });
        }
        // Only the origin is checked here, which does not depend on the
        // repository's owner path.
        let provider = provider_for_connection(provider, &connection, None);
        validate_connection_clone_origin(clone_url, &provider)?;

        let authority = authorize_seed_connection(
            connection_id,
            caller_grant,
            clone_url,
            &provider,
            project_repository,
        )?;

        // A GitHub App shared with the team gives a teammate a token for the
        // one repository being cloned, never the installation's. A shared
        // personal token or OAuth grant cannot be narrowed; its owner chose to
        // share it.
        if authority == SeedConnectionAuthority::SharedWithTeam
            && connection.installation_id.is_some()
        {
            let Some((owner, name)) = two_segment_repository(clone_url).filter(|(owner, name)| {
                clone_url_names_repository(clone_url, &provider, owner, name)
            }) else {
                return Err(SandboxError::Validation {
                    message: format!(
                        "Git connection {connection_id} is a GitHub App shared with the team, which \
                         clones only an https://<host>/<owner>/<repository> address at its provider"
                    ),
                });
            };
            let minted = self
                .git_provider_manager
                .mint_scoped_repo_token_for_grant(
                    &connection,
                    &owner,
                    &name,
                    temps_git::ScopedTokenOp::Fetch,
                )
                .await;
            if let Err(
                temps_git::services::git_provider_manager::GitProviderManagerError::ConnectionGrantReplaced { .. },
            ) = minted
            {
                return Ok(ConnectionCreds::GrantReplaced);
            }
            let scoped = minted.map_err(|error| {
                tracing::warn!(
                    connection_id,
                    repository = %format!("{owner}/{name}"),
                    reason = %error,
                    "could not mint a read-only token through a shared GitHub App connection"
                );
                SandboxError::ExecFailed {
                    sandbox_id: format!("connection#{}", connection_id),
                    reason: format!(
                        "could not mint a read-only token for {owner}/{name} through git \
                         connection {connection_id}; check that its GitHub App installation \
                         has access to the repository"
                    ),
                }
            })?;
            tracing::info!(
                connection_id,
                "seeding a sandbox with a repository-scoped read-only token from a shared GitHub App"
            );
            return Ok(ConnectionCreds::Resolved((
                scoped.username,
                scoped.password,
            )));
        }

        // A GitHub App installation can mint a token for this one repository
        // with `contents: read`; use it whenever the project's repository is
        // what is being cloned. Other connections have no narrower credential
        // than the one deployments of the project already use.
        if let (SeedConnectionAuthority::ProjectRepository, Some(grant)) =
            (&authority, project_repository)
        {
            if connection.installation_id.is_some() {
                // Minted for the grant just authorized: if the row changed
                // meanwhile the token is dropped, never used.
                let minted = self
                    .git_provider_manager
                    .mint_scoped_repo_token_for_grant(
                        &connection,
                        &grant.repo_owner,
                        &grant.repo_name,
                        temps_git::ScopedTokenOp::Fetch,
                    )
                    .await;
                if let Err(
                    temps_git::services::git_provider_manager::GitProviderManagerError::ConnectionGrantReplaced { .. },
                ) = minted
                {
                    return Ok(ConnectionCreds::GrantReplaced);
                }
                let scoped = minted.map_err(|error| {
                    // The connection may be an organization's, which the
                    // caller does not own: the provider's error stays in
                    // the server log, the caller is told which repository.
                    tracing::warn!(
                        project_id = grant.project_id,
                        connection_id,
                        repository = %format!("{}/{}", grant.repo_owner, grant.repo_name),
                        reason = %error,
                        "could not mint a read-only token for a project sandbox seed"
                    );
                    SandboxError::ExecFailed {
                        sandbox_id: format!("connection#{}", connection_id),
                        reason: format!(
                            "could not mint a read-only token for {}/{} through git \
                                 connection {}; check that the connection's GitHub App \
                                 installation still has access to the repository",
                            grant.repo_owner, grant.repo_name, connection_id
                        ),
                    }
                })?;
                tracing::info!(
                    project_id = grant.project_id,
                    connection_id,
                    "seeding a project sandbox with a repository-scoped read-only token"
                );
                return Ok(ConnectionCreds::Resolved((
                    scoped.username,
                    scoped.password,
                )));
            }
            tracing::info!(
                project_id = grant.project_id,
                connection_id,
                "seeding a project sandbox with the project's git connection"
            );
        }

        let token = self
            .git_provider_manager
            .get_connection_token(connection_id)
            .await
            .map_err(|e| SandboxError::ExecFailed {
                sandbox_id: format!("connection#{}", connection_id),
                reason: format!("resolve git token: {}", e),
            })?;

        let basic_username = if provider.auth_method.eq_ignore_ascii_case("basic") {
            let auth_config = self
                .git_provider_manager
                .decrypt_sensitive_data(&provider.auth_config)
                .await
                .map_err(|error| SandboxError::Validation {
                    message: format!(
                        "Git provider {} for connection {} has an unreadable credential: {}",
                        provider.id, connection_id, error
                    ),
                })?;
            let username = basic_auth_username(auth_config);
            if username.is_none() {
                tracing::warn!(
                    provider_id = provider.id,
                    connection_id,
                    "git provider uses basic auth but stores no username; cloning with the \
                     provider type's default username"
                );
            }
            // The username comes from the provider row read above, the
            // password from the connection read after it. A rotation that
            // commits both between those reads would pair the old username
            // with the new password: read the provider again and start over
            // if its credential changed meanwhile.
            let current = self
                .git_provider_manager
                .get_provider(provider.id)
                .await
                .map_err(|error| SandboxError::Validation {
                    message: format!(
                        "Git provider {} for connection {} is not available: {}",
                        provider.id, connection_id, error
                    ),
                })?;
            // Deactivated meanwhile: nothing more is cloned through it.
            if !current.is_active {
                return Err(SandboxError::Validation {
                    message: format!(
                        "Git provider {} for connection {} is inactive",
                        current.id, connection_id
                    ),
                });
            }
            if current.auth_config != provider.auth_config
                || !current.auth_method.eq_ignore_ascii_case("basic")
            {
                return Ok(ConnectionCreds::GrantReplaced);
            }
            username
        } else {
            None
        };
        // The token was read by connection id, after the caller was authorized
        // on the row read first. Its owner may have replaced it with another
        // one and stopped sharing it in between, and the caller was never
        // allowed that one: the generation, which every replacement advances
        // in the same transaction, must be the one they were authorized on,
        // and they must still be allowed. A project keeps its own repository
        // whoever the connection is shared with.
        //
        // The generation also settles what the comparison of the provider's
        // credential above cannot: a rotation and a restore, both between the
        // reads, leave the username as it was while the password read is the
        // other credential's.
        let reread = self
            .git_provider_manager
            .get_connection(connection_id)
            .await
            .map_err(|e| SandboxError::Validation {
                message: format!("Git connection {} not available: {}", connection_id, e),
            })?;
        require_active_connection(&reread)?;
        let still_allowed = project_repository.is_some()
            || temps_git::services::git_provider_manager::decide_connection_access(
                &reread,
                &caller,
                temps_git::ConnectionAccess::Read,
            )
            .is_ok();
        if !still_allowed || reread.credential_generation != connection.credential_generation {
            return Ok(ConnectionCreds::GrantReplaced);
        }
        Ok(ConnectionCreds::Resolved(connection_clone_credentials(
            &provider.provider_type,
            basic_username.as_deref(),
            token,
        )))
    }

    /// Run the actual `git clone` inside the sandbox. Credentials (if any)
    /// arrive as exported env vars, are written to root-only files and are
    /// read by an ephemeral credential helper (see `git_credential_options`). We never log `env_map` values and never embed the token in
    /// argv or the URL.
    #[allow(
        clippy::too_many_arguments,
        reason = "one call site passes the resolved clone parameters through"
    )]
    pub(super) async fn run_git_clone(
        &self,
        handle: &temps_sandbox_providers::SandboxHandle,
        internal_id: i32,
        work_dir: &str,
        target_dir: &str,
        url: &str,
        revision: Option<&str>,
        depth: Option<u32>,
        creds: Option<(String, String)>,
        strip_git_metadata: bool,
        network_pin: Option<&SourceNetworkPin>,
    ) -> Result<(), SandboxError> {
        if let Some((username, password)) = &creds {
            validate_git_credential_values(username, password)?;
        }
        // Destination creation is deliberately performed as the sandbox user.
        // The privileged phase only opens and validates an already-existing
        // directory, so a malicious symlink cannot make root create paths
        // outside the workspace before validation.
        self.ensure_source_target_as_sandbox_user(handle, internal_id, target_dir)
            .await?;
        let private_root = match handle.backend {
            temps_sandbox_providers::SandboxBackend::Local => "/tmp",
            // Docker mounts /run/secrets as tmpfs. Credential material must
            // never enter the writable layer where a concurrent `commit`
            // snapshot could retain it.
            _ => "/run/secrets",
        };
        let auth_dir = format!("{private_root}/.temps-source-auth-{internal_id}");
        let credential_helper_path = git_credential_helper_path(&auth_dir);
        let credential_user_path = format!("{auth_dir}/username");
        let credential_password_path = format!("{auth_dir}/password");
        let staging_dir = source_import_staging_dir(handle.backend, internal_id);

        // Build the clone command. `git_credential_options` disables any
        // host-level credential helper and, with credentials, adds the one
        // that reads the root-only files, so the password is never persisted
        // to `.git/config`.
        // Redirects are disabled for anonymous and authenticated clones. The
        // source host was DNS-validated before this point; following a new
        // location would otherwise bypass that decision.
        let git_network_config = git_source_network_options(handle.backend, network_pin);
        let git_environment = clean_git_environment(&auth_dir);
        let git_credentials = git_credential_options(&auth_dir, creds.is_some());
        let mut clone_cmd = format!(
            "{git_environment} git{git_credentials} -c http.followRedirects=false{git_network_config}"
        );
        clone_cmd.push_str(&format!(
            " clone --depth {} --filter=blob:limit=33554432",
            depth.unwrap_or(1)
        ));
        if let Some(r) = revision {
            if !r.is_empty() {
                // `--branch` accepts branches and tags. For raw commit
                // SHAs this fails, and we fall back to a post-clone
                // `checkout` below.
                clone_cmd.push_str(&format!(" --branch {}", shell_escape_service(r)));
            }
        }
        clone_cmd.push_str(&format!(
            " {} {}",
            shell_escape_service(url),
            shell_escape_service(&staging_dir)
        ));

        // If revision didn't resolve to a branch/tag (e.g. raw SHA),
        // fall back to a post-clone checkout. Harmless when --branch
        // already did the right thing. The checkout gets the same
        // credentials and network options as the fetch: in a partial clone
        // it fetches the blobs the filter left out.
        let checkout_cmd = match revision {
            Some(r) if !r.is_empty() => format!(
                " || ({git_environment} git -C {wd}{git_credentials} -c http.followRedirects=false{git_network_config} fetch origin {rev} && {git_environment} git -C {wd}{git_credentials} -c http.followRedirects=false{git_network_config} checkout {rev})",
                wd = shell_escape_service(&staging_dir),
                rev = shell_escape_service(r),
            ),
            _ => String::new(),
        };
        let target_guard = source_target_guard_script(work_dir, target_dir);
        let staging_prepare = source_import_staging_prepare_script(&staging_dir);
        let auth_prepare = source_import_staging_prepare_script(&auth_dir);
        let bounded_clone =
            source_import_command_script(&staging_dir, &format!("{clone_cmd}{checkout_cmd}"));
        let cleanup = git_metadata_cleanup_script(&staging_dir, strip_git_metadata);
        let bounds = source_import_bounds_script(&staging_dir);
        let aggregate_bounds = source_import_aggregate_bounds_script(work_dir, &staging_dir);
        let finalize = source_import_staging_finalize_script(&staging_dir);
        let restore_target = source_target_restore_script();

        // Compose the shell script. When creds are present we write the
        // root-only credential files plus a credential helper script. Git
        // itself runs under `env -i`; the helper reads those files, so secrets
        // enter neither
        // Git's argv nor its inherited environment. The script unsets the
        // variables once the files exist, so no later step of the import
        // (the quota monitor, `cp`) inherits them. We always shred/remove the
        // whole auth directory before returning so a subsequent user
        // shell in the sandbox can't read stale state.
        let script = if creds.is_some() {
            format!(
                "set +x; set -eu; \
                 {target_guard} {staging_prepare} {auth_prepare} \
                 trap 'find {auth_dir} -type f -exec shred -u {{}} \\; 2>/dev/null || true; find {auth_dir} -depth -delete 2>/dev/null || true; {restore_target}' EXIT; \
                 umask 077; printf '%s' \"$GIT_USER\" > {user_file}; printf '%s' \"$GIT_PASS\" > {password_file}; unset GIT_USER GIT_PASS; \
                 cat > {helper} <<'TEMPS_CREDENTIAL_EOF'\n\
{helper_script}\
TEMPS_CREDENTIAL_EOF\n\
                 chmod 600 {helper}; \
                 {bounded_clone}{cleanup}{bounds}{aggregate_bounds}; {finalize}",
                target_guard = target_guard,
                staging_prepare = staging_prepare,
                auth_prepare = auth_prepare,
                helper = shell_escape_service(&credential_helper_path),
                helper_script = git_credential_helper_script(
                    &shell_escape_service(&credential_user_path),
                    &shell_escape_service(&credential_password_path),
                ),
                user_file = shell_escape_service(&credential_user_path),
                password_file = shell_escape_service(&credential_password_path),
                auth_dir = shell_escape_service(&auth_dir),
                restore_target = restore_target,
                bounded_clone = bounded_clone,
                cleanup = cleanup,
                bounds = bounds,
                aggregate_bounds = aggregate_bounds,
                finalize = finalize,
            )
        } else {
            format!(
                "set -eu; {target_guard} {staging_prepare} {auth_prepare} \
                 trap 'find {auth_dir} -depth -delete 2>/dev/null || true; {restore_target}' EXIT; \
                 GIT_TERMINAL_PROMPT=0 {bounded_clone}{cleanup}{bounds}{aggregate_bounds}; {finalize}",
                target_guard = target_guard,
                staging_prepare = staging_prepare,
                auth_prepare = auth_prepare,
                auth_dir = shell_escape_service(&auth_dir),
                restore_target = restore_target,
                bounded_clone = bounded_clone,
                cleanup = cleanup,
                bounds = bounds,
                aggregate_bounds = aggregate_bounds,
                finalize = finalize,
            )
        };

        let mut env_map: HashMap<String, String> = HashMap::new();
        if let Some((u, p)) = creds {
            env_map.insert("GIT_USER".into(), u);
            env_map.insert("GIT_PASS".into(), p);
        }
        env_map.insert("HOME".into(), auth_dir);
        env_map.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
        env_map.insert("GIT_CONFIG_GLOBAL".into(), "/dev/null".into());
        env_map.insert("GIT_CONFIG_SYSTEM".into(), "/dev/null".into());

        self.exec_seed_script_with_env_as_root(handle, internal_id, script, env_map)
            .await
    }

    async fn ensure_source_target_as_sandbox_user(
        &self,
        handle: &temps_sandbox_providers::SandboxHandle,
        internal_id: i32,
        target_dir: &str,
    ) -> Result<(), SandboxError> {
        let cmd = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            format!("mkdir -p -- {}", shell_escape_service(target_dir)),
        ];
        let result = self
            .registry
            .provider()
            .exec(
                handle,
                cmd,
                HashMap::from([("PATH".to_string(), SOURCE_IMPORT_SYSTEM_PATH.to_string())]),
                None,
            )
            .await
            .map_err(|error| SandboxError::ExecFailed {
                sandbox_id: handle_id_fallback(internal_id),
                reason: format!("prepare source destination: {error}"),
            })?;
        if result.exit_code != 0 {
            return Err(SandboxError::ExecFailed {
                sandbox_id: handle_id_fallback(internal_id),
                reason: format!(
                    "prepare source destination exited with code {}: {}",
                    result.exit_code,
                    bounded_command_error(&result.stderr, &result.stdout)
                ),
            });
        }
        Ok(())
    }

    async fn exec_seed_script_as_root(
        &self,
        handle: &temps_sandbox_providers::SandboxHandle,
        internal_id: i32,
        script: String,
    ) -> Result<(), SandboxError> {
        self.exec_seed_script_with_env_as_root(handle, internal_id, script, HashMap::new())
            .await
    }

    /// Execute a seed script with an env map. Never logs env values — the
    /// map may contain tokens. On non-zero exit we surface stdout/stderr
    /// but the sandbox layer scrubs them before they reach the user (the
    /// provider's exec impl is expected to honor this).
    async fn exec_seed_script_with_env_as_root(
        &self,
        handle: &temps_sandbox_providers::SandboxHandle,
        internal_id: i32,
        script: String,
        mut env_map: HashMap<String, String>,
    ) -> Result<(), SandboxError> {
        sanitize_privileged_import_environment(&mut env_map);
        env_map.insert("PATH".into(), SOURCE_IMPORT_SYSTEM_PATH.into());
        let cmd = vec!["/bin/sh".to_string(), "-c".to_string(), script];
        let execution = self
            .registry
            .provider()
            .exec_as_root(handle, cmd, env_map, None);
        let result = tokio::time::timeout(SOURCE_IMPORT_PROVIDER_TIMEOUT, execution)
            .await
            .map_err(|_| SandboxError::ExecFailed {
                sandbox_id: handle_id_fallback(internal_id),
                reason: format!(
                    "source import exceeded the {} second safety limit",
                    SOURCE_IMPORT_PROVIDER_TIMEOUT.as_secs()
                ),
            })?
            .map_err(|e| SandboxError::ExecFailed {
                sandbox_id: handle_id_fallback(internal_id),
                reason: format!("seed source exec: {}", e),
            })?;

        if result.exit_code != 0 {
            return Err(SandboxError::ExecFailed {
                sandbox_id: handle_id_fallback(internal_id),
                reason: format!(
                    "seed source exited with code {}: {}",
                    result.exit_code,
                    bounded_command_error(&result.stderr, &result.stdout)
                ),
            });
        }
        Ok(())
    }

    /// Seed an already-running sandbox with additional content. Mirrors
    /// the SDK's ability to attach a source *after* create; useful when
    /// the caller wants to clone a repo using a token that wasn't
    /// available at create time, or to layer a second repo on top.
    ///
    /// Rejects non-running sandboxes with `InvalidState`. The underlying
    /// `seed_source` applies the same credential-safe flow used on create.
    pub async fn clone_source(
        &self,
        public_id_value: &str,
        user_id: i32,
        source: &SandboxSource,
    ) -> Result<sandboxes::Model, SandboxError> {
        let _source_import = self.source_import_lock.lock().await;
        validate_resolved_source(source).await?;
        let row = self.find_by_public_id(public_id_value, user_id).await?;
        if row.status != "running" {
            return Err(SandboxError::InvalidState {
                sandbox_id: public_id_value.to_string(),
                state: row.status.clone(),
                operation: "clone source".into(),
            });
        }
        self.seed_source(row.id, &row.public_id, user_id, source, None)
            .await?;
        let changes = sandboxes::ActiveModel {
            id: Set(row.id),
            last_activity_at: Set(Utc::now()),
            ..Default::default()
        };
        self.update_row_if(&row, changes, Expect::Live, None, "clone source")
            .await
    }
}

/// Placeholder "public id" used in error messages when the source-seed
/// step fails before we propagate it upward. We already mapped the
/// real public ID into the top-level Create error; this just gives the
/// inner ExecFailed a non-empty identifier.
fn handle_id_fallback(internal_id: i32) -> String {
    format!("sandbox#{}", internal_id)
}

/// POSIX-style single-quoted escape for embedding into `sh -c` scripts
/// from the service layer. Duplicated from `services::exec::shell_escape`
/// so we don't introduce a module cycle for a 10-line helper.
pub(super) fn shell_escape_service(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@".contains(c))
    {
        s.to_string()
    } else {
        let escaped = s.replace('\'', "'\\''");
        format!("'{}'", escaped)
    }
}

/// Open and lock the destination directory for a source import.
///
/// Publication later uses the retained descriptor at `/dev/fd/9`, not
/// the mutable pathname. The descriptor is validated after it is opened and
/// the directory is made root-only for the duration of the import. A sandbox
/// process can therefore rename or replace the pathname while Git is running,
/// but it cannot redirect the privileged copy or add symlinks beneath the
/// directory being published into.
pub(super) fn source_target_guard_script(work_dir: &str, target_dir: &str) -> String {
    let work_dir = shell_escape_service(work_dir);
    let target_dir = shell_escape_service(target_dir);
    if work_dir == target_dir {
        return format!(
            "test -d {work_dir} && test ! -L {work_dir} || {{ echo 'sandbox work directory must be a real directory' >&2; exit 64; }}; \
             work_real=$(readlink -f -- {work_dir}); exec 9< {work_dir}; target_fd=/dev/fd/9; \
             target_real=$(readlink -f -- \"$target_fd\"); [ \"$target_real\" = \"$work_real\" ] || {{ echo 'source destination changed while opening it' >&2; exit 64; }}; \
             test -z \"$(find \"$target_fd\" -mindepth 1 -print -quit)\" || {{ echo 'source destination must be empty' >&2; exit 66; }}; \
             if [ \"$(id -u)\" -eq 0 ]; then chown root:root \"$target_fd\"; chmod 700 \"$target_fd\"; fi;"
        );
    }
    format!(
        "test -d {work_dir} && test ! -L {work_dir} || {{ echo 'sandbox work directory must be a real directory' >&2; exit 64; }}; \
         test -d {target_dir} || {{ echo 'source destination must already be a directory' >&2; exit 64; }}; \
         work_real=$(readlink -f -- {work_dir}); exec 9< {target_dir}; target_fd=/dev/fd/9; \
         target_real=$(readlink -f -- \"$target_fd\"); \
         case \"$target_real/\" in \"$work_real/\"*) ;; *) echo 'source destination escapes the sandbox work directory' >&2; exit 64 ;; esac; \
         test -z \"$(find \"$target_fd\" -mindepth 1 -print -quit)\" || {{ echo 'source destination must be an empty directory' >&2; exit 66; }}; \
         if [ \"$(id -u)\" -eq 0 ]; then chown root:root \"$target_fd\"; chmod 700 \"$target_fd\"; fi;"
    )
}

fn source_target_restore_script() -> &'static str {
    "if [ \"$(id -u)\" -eq 0 ] && [ -d /dev/fd/9 ] && id -u temps >/dev/null 2>&1; then chown \"$(id -u temps):$(id -g temps)\" /dev/fd/9; chmod 755 /dev/fd/9; fi"
}

pub(super) fn source_import_staging_dir(
    backend: temps_sandbox_providers::SandboxBackend,
    internal_id: i32,
) -> String {
    let private_root = match backend {
        temps_sandbox_providers::SandboxBackend::Local => "/tmp",
        temps_sandbox_providers::SandboxBackend::Docker => "/run/temps-source-import",
        temps_sandbox_providers::SandboxBackend::Firecracker
        | temps_sandbox_providers::SandboxBackend::Microsandbox => "/root",
    };
    format!("{private_root}/.temps-source-import-{internal_id}")
}

pub(super) fn source_import_staging_prepare_script(staging_dir: &str) -> String {
    let staging_dir = shell_escape_service(staging_dir);
    let require_hard_limit = if staging_dir.starts_with("/run/temps-source-import/") {
        "grep -q ' /run/temps-source-import ' /proc/self/mountinfo || { echo 'secure source-import staging is unavailable; rebuild this sandbox before importing' >&2; exit 69; }; "
    } else if staging_dir.starts_with("/run/secrets/") {
        "grep -q ' /run/secrets ' /proc/self/mountinfo || { echo 'secure source-import credential storage is unavailable; rebuild this sandbox before importing' >&2; exit 69; }; "
    } else {
        // Local and Firecracker do not currently expose a provider-enforced,
        // size-bounded staging filesystem. Sampling `du` after extraction is
        // not a quota and can exhaust the host/VM disk between samples, so
        // reject the import instead of pretending the soft monitor is safe.
        "echo 'secure source-import staging is unavailable for this sandbox backend' >&2; exit 69; "
    };
    format!(
        "{require_hard_limit}find {staging_dir} -depth -delete 2>/dev/null || true; mkdir -m 700 -p {staging_dir}; \
         test ! -L {staging_dir} || {{ echo 'source staging directory must not be a symbolic link' >&2; exit 64; }};"
    )
}

pub(super) fn source_import_staging_finalize_script(staging_dir: &str) -> String {
    let staging_dir = shell_escape_service(staging_dir);
    format!(
        "target_fd=/dev/fd/9; test -d \"$target_fd\" || exit 67; \
         cd -P -- \"$target_fd\"; \
         test -z \"$(find . -mindepth 1 -print -quit)\" || {{ echo 'source destination changed during import' >&2; exit 66; }}; \
         cp -a {staging_dir}/. . || {{ find . -mindepth 1 -depth -delete 2>/dev/null || true; exit 67; }}; \
         find {staging_dir} -depth -delete; \
         if id -u temps >/dev/null 2>&1; then \
           chown -R \"$(id -u temps):$(id -g temps)\" . || {{ find . -mindepth 1 -depth -delete 2>/dev/null || true; exit 67; }}; \
           chmod 755 .; \
         fi"
    )
}

/// Execute Git under an in-container deadline while continuously enforcing
/// the import quota. The outer Tokio timeout only drops a future; this inner
/// process is what actually terminates Git and removes a partial checkout.
pub(super) fn source_import_command_script(target_dir: &str, command: &str) -> String {
    let target_dir = shell_escape_service(target_dir);
    let command = shell_escape_service(command);
    format!(
        "set +e; timeout -k 5 {timeout_secs} sh -c {command} & import_pid=$!; limit_exceeded=0; \
         while kill -0 \"$import_pid\" 2>/dev/null; do \
           entry_count=$(find {target_dir} -mindepth 1 -print 2>/dev/null | head -n {entry_probe} | wc -l | tr -d ' '); \
           byte_count=$(du -sk {target_dir} 2>/dev/null | awk '{{print $1 * 1024}}'); byte_count=${{byte_count:-0}}; \
           if [ \"$entry_count\" -gt {max_entries} ] || [ \"$byte_count\" -gt {max_bytes} ]; then \
             limit_exceeded=1; kill -TERM \"$import_pid\" 2>/dev/null || true; break; \
           fi; sleep 1; \
         done; \
         wait \"$import_pid\"; import_status=$?; set -e; \
         if [ \"$limit_exceeded\" -eq 1 ]; then \
           find {target_dir} -depth -delete 2>/dev/null || true; \
           echo 'source import exceeds the 5000 entry or 256 MiB workspace limit' >&2; exit 65; \
         fi; \
         if [ \"$import_status\" -ne 0 ]; then \
           find {target_dir} -depth -delete 2>/dev/null || true; exit \"$import_status\"; \
         fi",
        timeout_secs = SOURCE_IMPORT_TIMEOUT.as_secs(),
        entry_probe = SOURCE_IMPORT_MAX_FILES + 1,
        max_entries = SOURCE_IMPORT_MAX_FILES,
        max_bytes = SOURCE_IMPORT_MAX_BYTES,
    )
}

pub(super) fn git_metadata_cleanup_script(target_dir: &str, strip_git_metadata: bool) -> String {
    if strip_git_metadata {
        format!(
            "; find {git_dir} -depth -delete",
            git_dir = shell_escape_service(&Path::new(target_dir).join(".git").to_string_lossy())
        )
    } else {
        String::new()
    }
}

pub(super) fn source_import_bounds_script(target_dir: &str) -> String {
    let target_dir = shell_escape_service(target_dir);
    format!(
        "; file_count=$(find {target_dir} -mindepth 1 -print | head -n {file_probe} | wc -l | tr -d ' '); \
         byte_count=$(du -sk {target_dir} | awk '{{print $1 * 1024}}'); \
         if [ \"$file_count\" -gt {max_files} ] || [ \"$byte_count\" -gt {max_bytes} ]; then \
           find {target_dir} -depth -delete 2>/dev/null || true; \
           echo 'source import exceeds the 5000 entry or 256 MiB workspace limit' >&2; exit 65; \
         fi",
        file_probe = SOURCE_IMPORT_MAX_FILES + 1,
        max_files = SOURCE_IMPORT_MAX_FILES,
        max_bytes = SOURCE_IMPORT_MAX_BYTES,
    )
}

/// Enforce the quota across the durable workspace plus the staged import.
/// Checking before finalization lets us reject only the new staging tree and
/// preserve files that already belong to the workspace.
pub(super) fn source_import_aggregate_bounds_script(work_dir: &str, staging_dir: &str) -> String {
    let work_dir = shell_escape_service(work_dir);
    let staging_dir = shell_escape_service(staging_dir);
    format!(
        "; existing_count=$(find {work_dir} -mindepth 1 -print | head -n {entry_probe} | wc -l | tr -d ' '); \
         staged_count=$(find {staging_dir} -mindepth 1 -print | head -n {entry_probe} | wc -l | tr -d ' '); \
         existing_bytes=$(du -sk {work_dir} | awk '{{print $1 * 1024}}'); \
         staged_bytes=$(du -sk {staging_dir} | awk '{{print $1 * 1024}}'); \
         if [ $((existing_count + staged_count)) -gt {max_entries} ] || \
            [ $((existing_bytes + staged_bytes)) -gt {max_bytes} ]; then \
           find {staging_dir} -depth -delete 2>/dev/null || true; \
           echo 'source import would exceed the aggregate 5000 entry or 256 MiB workspace limit' >&2; exit 65; \
         fi",
        entry_probe = SOURCE_IMPORT_MAX_FILES + 1,
        max_entries = SOURCE_IMPORT_MAX_FILES,
        max_bytes = SOURCE_IMPORT_MAX_BYTES,
    )
}
