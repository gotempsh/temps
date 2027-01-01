// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Temps Deployer - Abstract container building and deployment
//!
//! This crate provides a unified interface for:
//! - Building OCI images from Dockerfiles
//! - Deploying containers to various runtimes
//! - Managing container lifecycle (start, stop, pause, etc.)
//! - Extracting files from images
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "tests read fixture configuration (database/service URLs) from the environment"
    )
)]
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use temps_core::UtcDateTime;
use thiserror::Error;

pub use temps_docker_util::image_names::{
    ImageName, NameRemoval, NamedImage, MAX_IMAGE_NAMES_BATCH,
};
pub use temps_docker_util::image_removal::{
    ImageRemovalOutcome, ImageRemovalRequest, ImageRemovalStatus, LabelledImage, LabelledImages,
    ListCursor, OwnerGuard, MAX_IMAGE_REMOVAL_BATCH, MAX_LABELLED_IMAGES,
};

/// The image label naming the Temps install that built an image (see
/// `temps_docker_housekeeping::services::image_ownership`). A node lists
/// images by it and [`IMAGE_PROJECT_LABEL`]:
/// [`ContainerDeployer::list_owned_images`].
pub const IMAGE_OWNER_LABEL: &str = "sh.temps.image.instance";

/// The image label naming the project an image was built for, local to the
/// install named by [`IMAGE_OWNER_LABEL`].
pub const IMAGE_PROJECT_LABEL: &str = "sh.temps.image.project_id";

/// Backpressure-aware byte stream used when importing an OCI image.
///
/// Keeping this at the trait boundary lets remote agents forward an upload
/// directly to Docker instead of first materializing the complete archive in
/// a temporary file (and charging that file's page cache to the agent cgroup).
pub type ImageImportStream =
    Pin<Box<dyn futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send>>;

/// Directory under the Temps data directory for the large files of a running
/// deployment: checkouts, build contexts, images in transfer.
pub const SCRATCH_DIR_NAME: &str = "deployment-scratch";

pub mod build_gate;
pub mod build_log_redaction;
pub mod build_protocol;
pub mod build_timings;
pub mod build_verification;
pub mod compose;
pub mod compose_interpolation;
pub mod compose_protocol;
mod compose_remote;
pub mod compose_translation;
pub mod runner_protocol;

/// Callback function type for processing build logs in real-time
pub type LogCallback =
    std::sync::Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

pub mod docker;
pub mod image_admission;
pub mod image_scan;
pub mod runtime_health;
mod runtime_health_coordination;
/// Host-level Docker socket grant (ADR 045).
///
/// Re-exported from `temps-core`, where the type lives so the agent, the
/// scheduler, the projects API and the CLI can all read it without depending
/// on the deployer's Docker toolchain. The deployer is where it is *applied*,
/// so it is also reachable here.
pub use temps_core::docker_socket_grant;
pub mod control_plane_reach;
pub mod direct_dial;
pub mod metadata_egress;
pub mod platform;
pub mod plugin;
#[cfg(test)]
mod public_port_client;
pub mod readiness;
pub mod remote;
pub mod replica_aware;
pub mod resolver_coverage;
pub mod resolver_reachability;
pub mod s3_static_deployer;
pub mod static_deployer;
pub mod static_ingestion;
pub mod traefik_discovery;
pub mod traefik_labels;

pub use platform::{
    canonicalize_platform, is_buildable_platform, native_platform, normalize_arch,
    normalize_platform, platform_arch, platform_tag_suffix, platforms_match, tag_for_platform,
};

/// How the deployer linked an OOM kill to the failed build step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OomAttribution {
    /// The step's own process was killed (exit status 137).
    StepKilled,
    /// The kernel log named a process in a build step's cgroup as the victim
    /// and no other build was running.
    VictimWasBuildStep,
    /// The kernel log named a process in a build step's cgroup as the victim
    /// while other builds were running; it died within seconds of this
    /// step's failure, which is what a killed child of the step looks like,
    /// but it could belong to one of the other builds.
    VictimWasBuildStepConcurrent {
        other_builds: usize,
        seconds_before_failure: u32,
    },
    /// A process on the host was killed while this was the only build
    /// running; the kernel log was not readable to confirm which one.
    OnlyBuildRunning,
}

/// What the deployer observed about memory pressure around a failed build step.
///
/// Produced by `DockerRuntime` when a step's failure coincides with a kernel
/// OOM kill on the build host or the step reports the SIGKILL exit status.
/// The fields carry numbers so callers can explain the failure without
/// re-deriving them; `Display` renders them as one factual sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildMemoryDiagnosis {
    /// How the kill was linked to this build.
    pub attribution: OomAttribution,
    /// Command name of the killed process when the kernel log named it.
    pub victim: Option<String>,
    /// Processes the kernel's OOM killer terminated on the build host while
    /// the build ran (`/proc/vmstat` `oom_kill` delta). `None` when the
    /// counter is unavailable or the daemon is not on this host.
    pub host_oom_kills: Option<u64>,
    /// The failing step's exit status as reported by the builder.
    pub exit_code: Option<i32>,
    /// Total RAM of the build host in MB, when the daemon is on this host.
    pub host_memory_mb: Option<u64>,
    /// Per-build memory cap requested from the daemon, in MB.
    pub requested_cap_mb: u64,
    /// Whether the daemon applies that cap to build steps. Docker's BuildKit
    /// builder ignores the memory and CPU options of the image build API, so
    /// this is false on BuildKit hosts.
    pub cap_enforced: bool,
}

impl std::fmt::Display for BuildMemoryDiagnosis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.attribution {
            OomAttribution::StepKilled | OomAttribution::VictimWasBuildStep => {
                write!(f, "The build step ran out of memory")?
            }
            OomAttribution::VictimWasBuildStepConcurrent { .. }
            | OomAttribution::OnlyBuildRunning => {
                write!(f, "The build step most likely ran out of memory")?
            }
        }
        match self.host_oom_kills {
            Some(1) => write!(
                f,
                ": the kernel's OOM killer terminated 1 process on this host while the step ran"
            )?,
            Some(n) if n > 1 => write!(
                f,
                ": the kernel's OOM killer terminated {n} processes on this host while the step ran"
            )?,
            _ => {}
        }
        if let Some(victim) = &self.victim {
            write!(f, "; the killed process was `{victim}` in a build step")?;
        }
        match self.attribution {
            OomAttribution::OnlyBuildRunning | OomAttribution::VictimWasBuildStep => {
                write!(f, "; no other build was running")?
            }
            OomAttribution::VictimWasBuildStepConcurrent {
                other_builds,
                seconds_before_failure,
            } => write!(
                f,
                ", killed {seconds_before_failure} s before this step failed while {other_builds} \
                 other build(s) were running, so it may belong to one of them"
            )?,
            OomAttribution::StepKilled => {}
        }
        match self.exit_code {
            Some(137) => write!(f, "; the step's process was killed (exit code 137)")?,
            Some(code) => write!(
                f,
                "; the step exited with code {code} after one of its processes was killed"
            )?,
            None => {}
        }
        if let Some(mb) = self.host_memory_mb {
            write!(f, "; host RAM {mb} MB")?;
        }
        if self.cap_enforced {
            write!(f, "; per-build cap {} MB, enforced", self.requested_cap_mb)?;
        } else {
            write!(
                f,
                "; per-build cap {} MB requested from Docker but not enforced by BuildKit",
                self.requested_cap_mb
            )?;
        }
        Ok(())
    }
}

#[derive(Error, Debug)]
pub enum BuilderError {
    #[error("Build failed: {0}")]
    BuildFailed(String),

    /// A build step failed and the host or builder showed the step ran out
    /// of memory. `message` is the builder's own error text.
    #[error("{message}. {diagnosis}")]
    BuildOutOfMemory {
        message: String,
        diagnosis: BuildMemoryDiagnosis,
    },

    #[error("Build cancelled by user")]
    BuildCancelled,

    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("Failed to write the build context in '{path}': {source}")]
    ScratchUnavailable {
        path: String,
        source: std::io::Error,
    },

    #[error("Invalid context: {0}")]
    InvalidContext(String),

    #[error("Missing dockerfile: {0}")]
    MissingDockerfile(String),

    #[error("Resource limit exceeded: {0}")]
    ResourceLimitExceeded(String),

    #[error("Platform mismatch: image is for {image_platform}, but target platform is {target_platform}")]
    PlatformMismatch {
        image_platform: String,
        target_platform: String,
    },

    #[error("Image not found: {0}")]
    ImageNotFound(String),

    #[error("Failed to import image '{image}': {source}")]
    ImageArchive {
        image: String,
        #[source]
        source: temps_docker_util::image_archive::ImageArchiveError,
    },

    #[error("Other error: {0}")]
    Other(String),

    /// The build node had no free build slot within its queue window and
    /// refused the build before starting it. Nothing was built, so a caller
    /// that can build elsewhere may do so.
    #[error("Build node busy: {0}")]
    Busy(String),

    /// The local Docker daemon is unavailable in this process. Returned when
    /// a build is requested on a control-plane node that runs no workloads;
    /// applications must be deployed on worker nodes joined with `temps join`.
    #[error(transparent)]
    DockerUnavailable(#[from] temps_core::DockerUnavailable),
}

#[derive(Error, Debug)]
pub enum DeployerError {
    /// The worker's own host policy file refused the request (ADR-135).
    #[error("{source}")]
    HostPolicyDenied {
        #[source]
        source: temps_host_policy::HostPolicyDenied,
    },
    /// A container asked for public ports on a host that publishes none.
    #[error("Container {container_name} needs public port {ports}, but {source}")]
    PublicPortsRefused {
        container_name: String,
        ports: String,
        #[source]
        source: temps_core::public_ports::PublicPortsRefused,
    },
    #[error("Exec in container {container_id} failed: {reason}")]
    ExecFailed {
        container_id: String,
        reason: String,
    },
    #[error("Exec in container {container_id} exceeded its {timeout_secs}s timeout")]
    ExecTimeout {
        container_id: String,
        timeout_secs: u64,
    },
    #[error("Deployment failed: {0}")]
    DeploymentFailed(String),

    #[error("Container not found: {0}")]
    ContainerNotFound(String),

    #[error("Image not found: {0}")]
    ImageNotFound(String),

    #[error("Network error: {0}")]
    NetworkError(String),

    #[error("Resource allocation failed: {0}")]
    ResourceAllocationFailed(String),

    #[error("Failed to mount secrets for container '{container_name}': {reason}")]
    SecretMountFailed {
        container_name: String,
        reason: String,
    },

    /// A container with the requested name already exists and is labelled as
    /// belonging to a different deployment. The deployer replaces stale
    /// containers of the *same* deployment (a retried deploy), but never
    /// removes another deployment's container to take its name.
    ///
    /// Boxed so this rarely-built variant does not enlarge every
    /// `Result<_, DeployerError>` (and the error types that wrap it).
    #[error(transparent)]
    ContainerNameOwnedByAnotherDeployment(Box<ContainerNameConflict>),

    #[error("Other error: {0}")]
    Other(String),

    /// Images on `location` could not be checked or removed, as a worker
    /// node's agent reported it (its answer is all there is to keep).
    /// Nothing is removed when this is returned: per-image failures are
    /// reported in the outcomes instead.
    #[error("Cannot remove images on {location}: {reason}")]
    ImageRemoval { location: String, reason: String },

    /// The container's variables name internal `*.temps.local` hosts, and
    /// this host's cluster DNS resolver is not answering, so the container
    /// would start unable to resolve them. Nothing was created.
    #[error(
        "Refusing to create container {container_name}: its environment points at {hosts}, \
         which only this node's cluster DNS resolver can resolve, and that resolver is not \
         answering right now. Check that cluster DNS is enabled and healthy under Settings > \
         Nodes, then deploy again"
    )]
    ClusterDnsUnavailable {
        container_name: String,
        hosts: String,
    },

    /// The Docker daemon at `location` failed to `operation`, with its
    /// error kept whole. Nothing is removed when this is returned.
    #[error("Cannot {operation} on {location}: {source}")]
    ImageInventory {
        location: String,
        operation: &'static str,
        /// Boxed: the Docker error is large and this variant is rare.
        #[source]
        source: Box<temps_docker_util::DockerUtilError>,
    },

    /// The local Docker daemon is unavailable in this process. Returned when
    /// a deployment is requested on a control-plane node that runs no
    /// workloads; applications must be deployed on worker nodes joined with
    /// `temps join`.
    #[error(transparent)]
    DockerUnavailable(#[from] temps_core::DockerUnavailable),

    /// The file capabilities of `path` in container `container_id` could
    /// not be read on `location`. Diagnostic only: the deploy that asked
    /// has already failed for its own reason.
    #[error(transparent)]
    FileCapabilities(Box<FileCapabilitiesError>),
}

/// Why the file capabilities of a path in a container could not be read.
/// Boxed in [`DeployerError::FileCapabilities`] to keep the error small.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "Cannot read the file capabilities of '{path}' in container {container_id} on {location}: {reason}"
)]
pub struct FileCapabilitiesError {
    pub container_id: String,
    pub path: String,
    pub location: String,
    pub reason: String,
}

impl DeployerError {
    /// A [`DeployerError::FileCapabilities`] for `path` in `container_id`.
    pub fn file_capabilities(
        container_id: &str,
        path: &str,
        location: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self::FileCapabilities(Box::new(FileCapabilitiesError {
            container_id: container_id.to_string(),
            path: path.to_string(),
            location: location.into(),
            reason: reason.into(),
        }))
    }
}

/// Why a deploy refused to replace an existing container of the same name:
/// it is labelled as another deployment's. See
/// [`DeployerError::ContainerNameOwnedByAnotherDeployment`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "Container name '{container_name}' is already used by container {existing_container_id} \
     of deployment {existing_deployment_id}; refusing to replace it with a container for \
     deployment {requested_deployment}"
)]
pub struct ContainerNameConflict {
    pub container_name: String,
    pub existing_container_id: String,
    pub existing_deployment_id: String,
    /// The requesting deployment's ID, or `<none>` for a request that
    /// carries no deployment label.
    pub requested_deployment: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildRequest {
    /// Images whose layers may be reused by the local Docker builder.
    #[serde(default)]
    pub cache_from: Vec<String>,
    pub image_name: String,
    pub context_path: PathBuf,
    pub dockerfile_path: Option<PathBuf>,
    pub build_args: HashMap<String, String>,
    pub build_args_buildkit: HashMap<String, String>,
    pub platform: Option<String>,
    pub log_path: PathBuf,
    /// Labels to stamp on the built image, on top of `built-by=temps`. Temps
    /// records which install, project and deployment built it here
    /// (`sh.temps.image.*`), so housekeeping can tell its own images from anyone
    /// else's after the database rows that named them are gone.
    #[serde(default)]
    pub labels: HashMap<String, String>,
    /// Values served to the Dockerfile's `RUN --mount=type=secret` steps. Never
    /// serialized, so they cannot travel over the worker build protocol.
    ///
    /// When this is not empty the whole build runs on BuildKit's default network,
    /// including through [`ImageBuilder::build_image`], which otherwise uses the
    /// host network: secrets are only available on a solve that cannot be granted
    /// host networking.
    #[serde(skip)]
    pub build_secrets: BuildSecrets,
    /// Credentials the daemon uses to pull the Dockerfile's `FROM` images from
    /// a private registry. Never serialized, so they cannot travel over the
    /// worker build protocol.
    #[serde(skip)]
    pub registry_credentials: BuildRegistryCredentials,
    /// Ask the registry for every image the Dockerfile names, even when Docker
    /// has one of that name. The build fails when the registry does not answer.
    #[serde(default)]
    pub pull_base_images: bool,
}

/// The key Docker stores Docker Hub's credentials under, and the one the
/// daemon's legacy builder looks Docker Hub up by in `X-Registry-Config`.
const DOCKER_HUB_AUTH_KEY: &str = "https://index.docker.io/v1/";

/// The key bollard's BuildKit session looks Docker Hub's credentials up by:
/// its auth provider maps [`DOCKER_HUB_AUTH_KEY`] to this host before the
/// lookup, so credentials held only under [`DOCKER_HUB_AUTH_KEY`] are never
/// found by a BuildKit build.
const DOCKER_HUB_BUILDKIT_AUTH_KEY: &str = "registry-1.docker.io";

/// Most spellings of one registry's host a build's credentials are sent
/// under. A Dockerfile uses one or two; each costs a copy of the login.
const MAX_REGISTRY_HOST_SPELLINGS: usize = 16;

/// Registry credentials for a build's base-image pulls, by registry host.
///
/// `Debug` prints registry hosts only, so a logged [`BuildRequest`] cannot
/// expose a password or token.
#[derive(Clone, Default)]
pub struct BuildRegistryCredentials(std::collections::BTreeMap<String, RegistryLogin>);

/// One registry's credentials.
#[derive(Clone)]
struct RegistryLogin {
    credentials: remote::RemotePullCredentials,
    /// How the Dockerfile's images spell the registry's host when that has
    /// uppercase letters (`Registry.example.com`). Both builders look the
    /// credentials up by the host exactly as the image reference has it.
    spellings: std::collections::BTreeSet<String>,
}

impl BuildRegistryCredentials {
    /// Credentials for the registry at `registry_url` (`registry.example.com`,
    /// `https://registry.example.com:5000/v2`, `localhost:5000`). Returns
    /// `None` when the URL names no host.
    pub fn for_registry(
        registry_url: &str,
        credentials: remote::RemotePullCredentials,
    ) -> Option<Self> {
        let key = registry_auth_key(registry_url)?;
        let login = RegistryLogin {
            credentials,
            spellings: Default::default(),
        };
        Some(Self(std::collections::BTreeMap::from([(key, login)])))
    }

    /// Add the credentials for `other`'s registries. A registry both hold
    /// keeps the credentials it has here.
    pub fn merge(&mut self, other: Self) {
        for (registry, login) in other.0 {
            self.0.entry(registry).or_insert(login);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The registries credentials are held for, as Docker names them.
    pub fn registries(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    /// Only the credentials for registries one of `pulled`'s images comes
    /// from. A build is handed a registry's credentials only when its own
    /// Dockerfile pulls from that registry; an image whose registry is not
    /// known before the build (see [`build_protocol::PulledImages`]) earns
    /// none. The images' own spellings of the host are kept, for
    /// [`Self::docker_credentials`].
    pub fn scoped_to(&self, pulled: &build_protocol::PulledImages) -> Self {
        let mut pulled_from: std::collections::BTreeMap<
            String,
            std::collections::BTreeSet<String>,
        > = Default::default();
        for image in &pulled.images {
            let spellings = pulled_from
                .entry(image_registry_auth_key(image))
                .or_default();
            if let Some(host) = image_registry_host(image) {
                if has_uppercase(host) && spellings.len() < MAX_REGISTRY_HOST_SPELLINGS {
                    spellings.insert(host.to_string());
                }
            }
        }
        Self(
            self.0
                .iter()
                .filter_map(|(registry, login)| {
                    let login = RegistryLogin {
                        spellings: pulled_from.remove(registry)?,
                        credentials: login.credentials.clone(),
                    };
                    Some((registry.clone(), login))
                })
                .collect(),
        )
    }

    /// Which account pulls from which registry, without any secret: each
    /// registry with the username used there, or `token` for an identity
    /// token. Builds whose identities differ may resolve the same `FROM` to
    /// different images, so an identical-build fingerprint includes it.
    /// `None` when there are no credentials.
    pub fn identity(&self) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        let mut identity = String::new();
        for (registry, RegistryLogin { credentials, .. }) in &self.0 {
            let account = match (&credentials.username, &credentials.identity_token) {
                (Some(username), _) => format!("user:{username}"),
                (None, Some(_)) => "token".to_string(),
                (None, None) => "anonymous".to_string(),
            };
            // Length-prefixed, so no two different sets read the same.
            identity.push_str(&format!(
                "{}:{registry}{}:{account}\n",
                registry.len(),
                account.len()
            ));
        }
        Some(identity)
    }

    /// The credentials in the shape bollard sends with a build: the
    /// `X-Registry-Config` header for the legacy builder, the session's auth
    /// provider for BuildKit. A registry whose host the build's images spell
    /// with uppercase letters is sent under those spellings too. `None` when
    /// there are none.
    pub fn docker_credentials(&self) -> Option<HashMap<String, bollard::auth::DockerCredentials>> {
        if self.0.is_empty() {
            return None;
        }
        let mut sent = HashMap::with_capacity(self.0.len() + 1);
        for (registry, login) in &self.0 {
            let credentials = &login.credentials;
            let docker_credentials = bollard::auth::DockerCredentials {
                username: credentials.username.clone(),
                password: credentials.password.clone(),
                identitytoken: credentials.identity_token.clone(),
                serveraddress: Some(registry.clone()),
                ..Default::default()
            };
            // Docker Hub goes under both the legacy builder's key and the
            // one BuildKit looks it up by.
            if registry == DOCKER_HUB_AUTH_KEY {
                sent.insert(
                    DOCKER_HUB_BUILDKIT_AUTH_KEY.to_string(),
                    docker_credentials.clone(),
                );
            }
            for spelling in &login.spellings {
                sent.insert(spelling.clone(), docker_credentials.clone());
            }
            sent.insert(registry.clone(), docker_credentials);
        }
        Some(sent)
    }
}

impl std::fmt::Debug for BuildRegistryCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_set().entries(self.0.keys()).finish()
    }
}

/// `url` without a leading `scheme://`. Only a scheme at the very start is
/// one: a `://` later on (inside a query, say) is left in place, so it is
/// never mistaken for where the host begins.
pub fn strip_url_scheme(url: &str) -> &str {
    match url.split_once("://") {
        Some((scheme, rest))
            if scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) =>
        {
            rest
        }
        _ => url,
    }
}

/// The host (with its port) a registry URL names, lowercased so that every
/// spelling of it is one registry; Docker Hub under its own fixed key.
fn registry_auth_key(registry_url: &str) -> Option<String> {
    let without_scheme = strip_url_scheme(registry_url.trim());
    // The authority ends at the path, the query or the fragment.
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    // `user:password@` userinfo is refused, never used as the key.
    if authority.contains('@') || !is_registry_host(authority) {
        return None;
    }
    // A password may hold the `/`, `?` or `#` the authority is cut at
    // (`user:pa/ss@host`), leaving `user:pa`, which `is_registry_host`
    // refuses unless the password's start is all digits and reads as a
    // port. An `@` after an authority with a port is therefore refused
    // rather than guessed at; one after a bare host (`host?contact=a@b`) is
    // a query or path, not userinfo.
    // The colons inside a bracketed IPv6 address are not a port's.
    let after_address = authority.rsplit(']').next().unwrap_or_default();
    if after_address.contains(':') && without_scheme[authority.len()..].contains('@') {
        return None;
    }
    let host = authority.to_ascii_lowercase();
    match host.as_str() {
        "docker.io" | "index.docker.io" | "registry-1.docker.io" => {
            Some(DOCKER_HUB_AUTH_KEY.to_string())
        }
        _ => Some(host),
    }
}

fn has_uppercase(host: &str) -> bool {
    host.chars().any(char::is_uppercase)
}

/// The registry host (with its port) `image` names, as it is written; `None`
/// for a Docker Hub image without one (`node:22`, `library/node`). A first part
/// with an uppercase letter is a host even without a dot or a port, as Docker
/// reads it: a repository name cannot have one.
fn image_registry_host(image: &str) -> Option<&str> {
    let (host, _) = image.split_once('/')?;
    (has_uppercase(host) || !temps_core::registry_prefix::is_docker_hub_image(image))
        .then_some(host)
}

/// The key an image's registry credentials are held under: its registry host,
/// lowercased, or Docker Hub's key for an image with no registry host or one on
/// Docker Hub. Agrees with [`registry_auth_key`] for the same registry.
fn image_registry_auth_key(image: &str) -> String {
    let Some(host) = image_registry_host(image) else {
        return DOCKER_HUB_AUTH_KEY.to_string();
    };
    let host = host.to_ascii_lowercase();
    match host.as_str() {
        "docker.io" | "index.docker.io" | "registry-1.docker.io" => DOCKER_HUB_AUTH_KEY.to_string(),
        _ => host,
    }
}

/// Whether `authority` is a registry host with an optional numeric port: a
/// DNS name or IPv4 address (`registry.example.com:5000`) or a bracketed
/// IPv6 address (`[::1]:5000`).
fn is_registry_host(authority: &str) -> bool {
    fn is_port(port: &str) -> bool {
        !port.is_empty() && port.chars().all(|c| c.is_ascii_digit())
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((address, after)) = rest.split_once(']') else {
            return false;
        };
        let address_ok = !address.is_empty()
            && address
                .chars()
                .all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.'));
        return address_ok && (after.is_empty() || after.strip_prefix(':').is_some_and(is_port));
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && port.is_none_or(is_port)
}

/// Values for BuildKit secret mounts, by secret id.
///
/// `Debug` prints names only, so a logged [`BuildRequest`] cannot expose them.
#[derive(Clone, Default)]
pub struct BuildSecrets(std::collections::BTreeMap<String, String>);

impl BuildSecrets {
    pub fn new(secrets: std::collections::BTreeMap<String, String>) -> Self {
        Self(secrets)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &String)> {
        self.0.iter()
    }
}

impl std::fmt::Debug for BuildSecrets {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_set().entries(self.0.keys()).finish()
    }
}

/// Build request with optional log callback for real-time log streaming
pub struct BuildRequestWithCallback {
    pub request: BuildRequest,
    pub log_callback: Option<LogCallback>,
    /// Secret values this build must keep out of its output. Never serialized.
    pub output_secrets: BuildOutputSecrets,
}

/// What a build must keep out of everything it records.
#[derive(Clone, Debug, Default)]
pub struct BuildOutputSecrets {
    /// Masks secret values in the deployment log, the build's log file and
    /// the server log.
    pub redactor: build_log_redaction::BuildLogRedactor,
    /// Build arguments passed with a secret value, sorted. BuildKit records
    /// every build argument with its value in its build history, so a builder
    /// that can removes this build's history record when any is set.
    pub history_secret_args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildResult {
    pub image_id: String,
    pub image_name: String,
    pub size_bytes: u64,
    pub build_duration_ms: u64,
}

/// Information about a Docker image, including architecture and platform details
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ImageInfo {
    /// Image ID (sha256:...)
    pub id: String,
    /// Image architecture (e.g., "amd64", "arm64")
    pub architecture: String,
    /// Operating system (e.g., "linux")
    pub os: String,
    /// Full platform string (e.g., "linux/amd64")
    pub platform: String,
    /// Image size in bytes
    pub size_bytes: u64,
    /// Image tags
    pub tags: Vec<String>,
    /// Creation timestamp
    pub created: Option<String>,
    /// Working directory (WORKDIR from Dockerfile)
    pub working_dir: Option<String>,
    /// The rest of the image's runtime configuration. `None` when the daemon
    /// (or an agent that predates this field) did not report it, which is
    /// different from an image that declares none of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<ImageConfig>,
    /// Registry digests of this image (`repository@sha256:...`). Empty for an
    /// image that never touched a registry, and when the agent that answered
    /// predates this field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repo_digests: Vec<String>,
}

/// Bounds on [`ImageConfig`], so an image's configuration cannot inflate the
/// agent's inspection response past what the control plane will read.
pub const MAX_IMAGE_CONFIG_PORTS: usize = 256;
pub const MAX_IMAGE_CONFIG_ENV_ENTRIES: usize = 256;
pub const MAX_IMAGE_CONFIG_ENV_BYTES: usize = 16 * 1024;
pub const MAX_IMAGE_CONFIG_ENTRYPOINT_ENTRIES: usize = 64;
pub const MAX_IMAGE_CONFIG_ENTRYPOINT_BYTES: usize = 4 * 1024;
pub const MAX_IMAGE_CONFIG_USER_BYTES: usize = 256;

/// Runtime configuration baked into an image, read on the node that owns it.
///
/// A worker build returns this so the control plane never needs a local copy
/// of the image to learn which port it listens on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ImageConfig {
    /// TCP ports from `EXPOSE`, sorted ascending.
    #[serde(default)]
    pub exposed_ports: Vec<u16>,
    /// UDP ports from `EXPOSE`, sorted ascending. An app's HTTP port is never
    /// one of these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exposed_udp_ports: Vec<u16>,
    /// `USER`, when the image sets one.
    #[serde(default)]
    pub user: Option<String>,
    /// The image sets a `USER` longer than `MAX_IMAGE_CONFIG_USER_BYTES`,
    /// which `user` leaves out: the user it runs as is unknown, not root.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub user_omitted: bool,
    /// `ENV` entries as `NAME=value`. Values are whatever the Dockerfile
    /// baked in; callers must not persist or log them.
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub entrypoint: Vec<String>,
}

impl ImageConfig {
    /// Build a bounded config from a daemon's raw image configuration.
    ///
    /// `exposed` entries look like `8080/tcp`; anything that does not parse
    /// is skipped. Every list is cut at its limit rather than failing, since
    /// a truncated description of an unusual image is more useful than none.
    pub fn from_raw(
        exposed: &[String],
        user: Option<&str>,
        env: &[String],
        entrypoint: &[String],
    ) -> Self {
        // `8080` alone is TCP, as Docker reads it.
        let ports_of = |wanted: &str| {
            let mut ports: Vec<u16> = exposed
                .iter()
                .filter_map(|spec| {
                    let (port, protocol) = spec.split_once('/').unwrap_or((spec, "tcp"));
                    protocol
                        .eq_ignore_ascii_case(wanted)
                        .then(|| port.parse::<u16>().ok())?
                })
                .collect();
            ports.sort_unstable();
            ports.dedup();
            ports.truncate(MAX_IMAGE_CONFIG_PORTS);
            ports
        };

        let user = user.map(str::trim).filter(|user| !user.is_empty());
        let user_omitted = user.is_some_and(|user| user.len() > MAX_IMAGE_CONFIG_USER_BYTES);
        let user = user.filter(|_| !user_omitted).map(str::to_string);

        Self {
            exposed_ports: ports_of("tcp"),
            exposed_udp_ports: ports_of("udp"),
            user,
            user_omitted,
            env: bounded_strings(
                env,
                MAX_IMAGE_CONFIG_ENV_ENTRIES,
                MAX_IMAGE_CONFIG_ENV_BYTES,
            ),
            entrypoint: bounded_strings(
                entrypoint,
                MAX_IMAGE_CONFIG_ENTRYPOINT_ENTRIES,
                MAX_IMAGE_CONFIG_ENTRYPOINT_BYTES,
            ),
        }
    }
}

/// The longest prefix of `items` within `max_entries` entries and
/// `max_bytes` total bytes. An entry that would cross the byte limit ends
/// the list; it is never cut in half.
fn bounded_strings(items: &[String], max_entries: usize, max_bytes: usize) -> Vec<String> {
    let mut total = 0_usize;
    let mut kept = Vec::new();
    for item in items.iter().take(max_entries) {
        total = total.saturating_add(item.len());
        if total > max_bytes {
            break;
        }
        kept.push(item.clone());
    }
    kept
}

/// Body of a worker agent's `POST /agent/containers/{id}/stop`. Every field is
/// optional so an empty body (older control planes) keeps the default stop.
#[derive(Debug, Clone, Default, Serialize, Deserialize, utoipa::ToSchema)]
pub struct StopContainerRequest {
    /// Seconds between SIGTERM and SIGKILL; the agent's default (10) when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_seconds: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DeployRequest {
    pub image_name: String,
    pub container_name: String,
    pub environment_vars: HashMap<String, String>,
    /// Secret values (plaintext, already decrypted by the caller) to mount as
    /// files under `/run/secrets/<KEY>` inside the container, and never
    /// injected as environment variables — so they do not appear in
    /// `docker inspect`. Per-secret plaintext must be <= 1 MiB (enforced
    /// upstream in `SecretService`).
    ///
    /// Delivery is a read-only bind mount of a per-container directory under
    /// `$TEMPS_DATA_DIR/secrets`, each file mode 0400 and chowned to the uid
    /// resolved from the image's `USER`. **Not** a tmpfs: `/tmp` is tmpfs on
    /// most distributions, so a tmpfs-backed mount would point at an empty
    /// directory after a host reboot and every container would come back with
    /// no secrets until someone redeployed. The tradeoff is that plaintext
    /// lives on host disk for the container's lifetime; the threat this
    /// addresses is read access to the Docker API, not host root.
    #[serde(default)]
    pub secrets: HashMap<String, String>,
    pub port_mappings: Vec<PortMapping>,
    pub network_name: Option<String>,
    /// Additional Docker networks that this container must join before it
    /// starts. Use this for host-local dependency networks, such as a
    /// self-hosted database Compose network, where a successful deploy is not
    /// useful unless service DNS is available at application boot.
    #[serde(default)]
    pub extra_networks: Vec<String>,
    pub resource_limits: ResourceLimits,
    pub restart_policy: RestartPolicy,
    #[schema(value_type = String)]
    pub log_path: PathBuf,
    pub command: Option<Vec<String>>,
    /// Exec-form ENTRYPOINT override. None inherits; an empty vector clears it.
    #[serde(default)]
    pub entrypoint: Option<Vec<String>>,
    /// Docker log rotation config (max-size, max-file). If None, uses Docker daemon defaults.
    pub log_config: Option<ContainerLogConfig>,
    /// Docker labels to apply to the container.
    /// The log aggregator expects `sh.temps.project_id`, `sh.temps.environment`,
    /// `sh.temps.service`, and optionally `sh.temps.deploy_id`.
    #[serde(default)]
    pub labels: HashMap<String, String>,
    /// Slug of the project this container belongs to.
    ///
    /// Carried so the process that actually creates the container can compare
    /// it against *its own* host-level Docker socket grant (ADR 045). The
    /// control plane never tells a worker "mount the socket"; it says "this is
    /// project X" and the worker answers from its own environment.
    ///
    /// `Option` + `#[serde(default)]` keeps the wire format compatible with
    /// agents and control planes built before ADR 045: an absent slug can
    /// never match a grant, so it means "no grant possible".
    #[serde(default)]
    pub project_slug: Option<String>,
    /// Whether the **control plane** declares that this project requires the
    /// host Docker socket (ADR 045).
    ///
    /// The second half of the mount decision, and the reason it is on the
    /// wire at all: the slug alone is attacker-influenceable. A project writer
    /// can name a project anything not reserved *by the control plane*, so a
    /// worker whose operator set `TEMPS_DOCKER_SOCKET_PROJECTS` for a slug the
    /// control plane never declared would otherwise mount the socket purely
    /// from its own local environment, with the slug-claim guard and the
    /// placement gate both inert. Requiring the control plane's own
    /// declaration to travel with the request means both ends must agree.
    ///
    /// This is authorization, never instruction: a `true` here cannot make a
    /// host mount anything its own environment does not also grant. The
    /// executing process still answers from its own grant first.
    ///
    /// `#[serde(default)]` is `false`, so a request from a control plane built
    /// before this field — or any request that loses it — fails closed and no
    /// socket is mounted.
    #[serde(default)]
    pub control_plane_grants_socket: bool,
    /// Linux capabilities the project allowed back on top of the hardened
    /// host config (`projects.allowed_capabilities`), read when the deploy
    /// job was built. Only allow-listed values are representable, so a
    /// request cannot carry `SYS_ADMIN` or `privileged`.
    ///
    /// `#[serde(default)]`: a request from a control plane built before
    /// this field is fully hardened. An agent built before it ignores the
    /// field and starts the container without the capability, so the
    /// image fails exactly as it did before the opt-in (and is diagnosed
    /// the same way) rather than running with anything extra.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_capabilities: Vec<temps_workload::ContainerCapability>,
    /// The project's read-only root filesystem opt-in
    /// (`projects.read_only_root_paths`). A worker from before this field
    /// would ignore it, so a request that has it goes to a route such a
    /// worker does not serve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Vec<String>>)]
    pub read_only_root: Option<temps_workload::ReadOnlyRoot>,
    /// Internal `*.temps.local` names the control plane wrote into this
    /// container's variables in place of a linked service's container name.
    ///
    /// They resolve only through the host's cluster DNS resolver, which is
    /// applied to a container only while it answers. When this list is not
    /// empty and the resolver is not answering at creation, the host refuses
    /// the container with [`DeployerError::ClusterDnsUnavailable`] instead
    /// of starting an app that can never resolve them (its DNS settings are
    /// fixed at creation).
    ///
    /// `#[serde(default)]`: a request from a control plane built before this
    /// field carries none and is created as before; an agent built before it
    /// ignores the field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cluster_dns_hosts: Vec<String>,
}

/// Docker container log rotation configuration
/// Applied via Docker's `--log-opt` to prevent unbounded log growth
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ContainerLogConfig {
    /// Maximum size of each log file (e.g., "50m", "100m", "1g")
    pub max_size: String,
    /// Maximum number of rotated log files to keep
    pub max_file: u32,
}

impl ContainerLogConfig {
    /// Default log config for application containers (50MB x 3 = 150MB max)
    pub fn app_default() -> Self {
        Self {
            max_size: "50m".to_string(),
            max_file: 3,
        }
    }

    /// Default log config for external service containers (20MB x 3 = 60MB max)
    pub fn service_default() -> Self {
        Self {
            max_size: "20m".to_string(),
            max_file: 3,
        }
    }

    /// Create from settings values
    pub fn new(max_size: String, max_file: u32) -> Self {
        Self { max_size, max_file }
    }

    /// Convert to Bollard's HostConfigLogConfig
    pub fn to_bollard_log_config(&self) -> bollard::models::HostConfigLogConfig {
        let mut config = HashMap::new();
        config.insert("max-size".to_string(), self.max_size.clone());
        config.insert("max-file".to_string(), self.max_file.to_string());

        bollard::models::HostConfigLogConfig {
            typ: Some("json-file".to_string()),
            config: Some(config),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PortMapping {
    pub host_port: u16,
    pub container_port: u16,
    pub protocol: Protocol,
    /// Optional host interface for this published port. When omitted, the
    /// runtime's configured bind address is used. Remote app deployments set
    /// this to the node's private address so candidate ports never bind the
    /// public interface directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_ip: Option<String>,
}

impl PortMapping {
    /// Whether this is a claimed public port (ADR-142): a fixed port on an
    /// address other machines reach. An app's own port never is: it is on
    /// loopback, or on a worker's private address with a port Docker picks.
    pub fn is_public(&self) -> bool {
        self.host_port != 0
            && self.host_ip.as_deref().is_some_and(|ip| {
                ip.parse::<std::net::IpAddr>()
                    .map_or(true, |ip| !ip.is_loopback())
            })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub enum Protocol {
    Tcp,
    Udp,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ResourceLimits {
    pub cpu_limit: Option<f64>, // CPU cores
    pub memory_limit_mb: Option<u64>,
    pub disk_limit_mb: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, utoipa::ToSchema)]
pub enum RestartPolicy {
    Never,
    Always,
    #[default]
    OnFailure,
    UnlessStopped,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DeployResult {
    pub container_id: String,
    pub container_name: String,
    pub container_port: u16,
    pub host_port: u16,
    pub status: ContainerStatus,
    /// Whether the executing host mounted `/var/run/docker.sock` into this
    /// container because its own grant named the project (ADR 045).
    ///
    /// Reported back rather than inferred by the caller: only the process that
    /// built the `HostConfig` knows its own environment, and this is what the
    /// control plane audits. `#[serde(default)]` so a pre-ADR-045 agent's
    /// response still deserialises as `false`.
    #[serde(default)]
    pub docker_socket_mounted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub enum ContainerStatus {
    Created,
    Running,
    Paused,
    Stopped,
    Exited,
    Dead,
}

/// Label naming the runtime a replica runs on when it is not a Docker
/// container (`firecracker` for a microVM). Set only on the container info
/// the workload plane builds for its replicas; a container without it is a
/// Docker container.
pub const RUNTIME_LABEL: &str = "sh.temps.runtime";

/// The runtime a container runs on: [`RUNTIME_LABEL`] when present, `docker`
/// otherwise.
pub fn container_runtime(labels: &HashMap<String, String>) -> &str {
    labels
        .get(RUNTIME_LABEL)
        .map(String::as_str)
        .filter(|runtime| !runtime.is_empty())
        .unwrap_or("docker")
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ContainerInfo {
    pub container_id: String,
    pub container_name: String,
    pub image_name: String,
    pub status: ContainerStatus,
    #[schema(value_type = String, example = "2025-10-12T12:15:47.609192Z")]
    pub created_at: UtcDateTime,
    pub ports: Vec<PortMapping>,
    pub environment_vars: HashMap<String, String>,
    pub restart_count: Option<i64>,
    /// Docker labels set on the container (e.g., `sh.temps.managed`, `sh.temps.project_id`).
    #[serde(default)]
    pub labels: HashMap<String, String>,
    /// Process exit code reported by Docker. None while the container is still running.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub exit_code: Option<i32>,
    /// Human-readable reason the container exited (e.g. "OOMKilled",
    /// "Signal SIGKILL (9)", "Exit code 137"). None while still running.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub exit_reason: Option<String>,
    /// True when Docker's OOM killer terminated the container.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub oom_killed: Option<bool>,
    /// Error string captured from Docker's container state on exit.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error_message: Option<String>,
    /// When the container exited (Docker's FinishedAt). None while still running.
    #[schema(value_type = Option<String>, example = "2025-10-12T12:16:47.609192Z")]
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub finished_at: Option<UtcDateTime>,
    /// When the container's main process most recently started (Docker's
    /// StartedAt). On a restarted container this is *after* `created_at`, so
    /// uptime should be derived from this rather than `created_at`. None for
    /// containers that have never started.
    #[schema(value_type = Option<String>, example = "2025-10-12T12:15:50.000000Z")]
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub started_at: Option<UtcDateTime>,
    /// CPU limit applied to the container, in whole cores (e.g. `1.0` =
    /// 1 vCPU, `0.5` = half a vCPU). None if no limit is set.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub cpu_limit_cores: Option<f64>,
}

impl Default for ContainerInfo {
    fn default() -> Self {
        Self {
            container_id: String::new(),
            container_name: String::new(),
            image_name: String::new(),
            status: ContainerStatus::Created,
            created_at: chrono::Utc::now(),
            ports: Vec::new(),
            environment_vars: HashMap::new(),
            restart_count: None,
            labels: HashMap::new(),
            exit_code: None,
            exit_reason: None,
            oom_killed: None,
            error_message: None,
            finished_at: None,
            started_at: None,
            cpu_limit_cores: None,
        }
    }
}

/// Container performance statistics (CPU, memory, network)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerStats {
    pub container_id: String,
    pub container_name: String,
    /// Raw Docker CPU usage percentage, where **100% == one full core**.
    /// A container saturating 2 cores reads `200.0`, 4 cores `400.0`, etc.
    /// This is NOT bounded to 0-100 — to compare against a threshold you must
    /// normalise against the CPU the container is allowed to use; use
    /// [`ContainerStats::cpu_utilization_percent`].
    pub cpu_percent: f64,
    /// CPU limit applied to the container, in whole cores (e.g. `1.0`).
    /// None if no limit is set. Lets the UI render "0.5 / 1.0 cores".
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub cpu_limit_cores: Option<f64>,
    /// Number of CPU cores Docker reported as online on the host at sample
    /// time. This is the real ceiling for an *uncapped* container — without it
    /// there is no way to tell "using 1 of 1 core" (saturated) from "using 1 of
    /// 8 cores" (idle host). None when the counter is absent (e.g. stats from a
    /// worker agent predating this field).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub online_cpus: Option<u32>,
    /// Memory usage in bytes
    pub memory_bytes: u64,
    /// Memory limit in bytes (if set)
    pub memory_limit_bytes: Option<u64>,
    /// Memory usage percentage (0-100) if limit is set
    pub memory_percent: Option<f64>,
    /// Network bytes received
    pub network_rx_bytes: u64,
    /// Network bytes transmitted
    pub network_tx_bytes: u64,
    /// Cumulative bytes read from block devices. `None` when the runtime
    /// does not report it, so a chart shows "unknown" rather than zero.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub block_read_bytes: Option<u64>,
    /// Cumulative bytes written to block devices.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub block_write_bytes: Option<u64>,
    /// Container restart count from Docker. Lets the UI render
    /// "Restarted 3×" so a restart loop is visible at a glance.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub restart_count: Option<i64>,
    /// When the container's main process most recently started. Drives the
    /// uptime label in the header — distinct from `created_at` because the
    /// container may have been restarted in place after a crash.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub started_at: Option<UtcDateTime>,
    /// Timestamp of metrics collection
    pub timestamp: UtcDateTime,
}

impl Default for ContainerStats {
    fn default() -> Self {
        Self {
            container_id: String::new(),
            container_name: String::new(),
            cpu_percent: 0.0,
            cpu_limit_cores: None,
            online_cpus: None,
            memory_bytes: 0,
            memory_limit_bytes: None,
            memory_percent: None,
            network_rx_bytes: 0,
            network_tx_bytes: 0,
            block_read_bytes: None,
            block_write_bytes: None,
            restart_count: None,
            started_at: None,
            timestamp: chrono::Utc::now(),
        }
    }
}

impl ContainerStats {
    /// CPU usage as a percentage of the container's *allowed* CPU, suitable for
    /// threshold comparison (a value of `100.0` means the container is using its
    /// entire CPU allocation).
    ///
    /// `cpu_percent` is the raw Docker number where 100% == one core, so a
    /// container allowed 2 cores can legitimately reach 200% while still being
    /// only 100% utilised. Alarms must compare against *this* value, not the raw
    /// `cpu_percent`, otherwise a 2-core container fires at ~95% raw (≈47% of its
    /// limit) — well below saturation.
    ///
    /// When the container has an explicit limit (`cpu_limit_cores`), the ceiling
    /// is `limit * 100` raw percent. When it has **no** limit the container may
    /// legitimately use every core on the box, so the ceiling is the host's core
    /// count (`online_cpus`) — using one core as the ceiling would report a
    /// container quietly using 1 of 8 cores as "100% utilised" and fire a
    /// high-CPU alarm on an idle host.
    ///
    /// Only when neither is known (no limit *and* no core count, e.g. stats from
    /// an older worker agent) do we fall back to a one-core ceiling.
    pub fn cpu_utilization_percent(&self) -> f64 {
        self.cpu_percent / self.cpu_ceiling_cores()
    }

    /// Cores the container is allowed to use: its explicit limit, else every
    /// core on the host, else one core when neither is known.
    pub fn cpu_ceiling_cores(&self) -> f64 {
        match self.cpu_limit_cores {
            Some(cores) if cores > 0.0 => cores,
            // Uncapped: the whole host is fair game.
            _ => match self.online_cpus {
                Some(cpus) if cpus > 0 => f64::from(cpus),
                _ => 1.0,
            },
        }
    }
}

/// Configuration for stopping containers
#[derive(Debug, Clone)]
pub struct ContainerStopSpec {
    /// Container identifier (ID or name)
    pub identifier: String,
    /// Whether to remove the container after stopping
    pub remove_after_stop: bool,
    /// Whether to fail the entire operation if this container fails to stop
    pub fail_on_error: bool,
}

impl ContainerStopSpec {
    pub fn new(identifier: String) -> Self {
        Self {
            identifier,
            remove_after_stop: false,
            fail_on_error: true,
        }
    }

    pub fn with_removal(mut self) -> Self {
        self.remove_after_stop = true;
        self
    }

    pub fn allow_failure(mut self) -> Self {
        self.fail_on_error = false;
        self
    }
}

/// Configuration for launching containers
#[derive(Debug, Clone)]
pub struct ContainerLaunchSpec {
    /// Docker image name to deploy
    pub image_name: String,
    /// Container name (optional)
    pub container_name: Option<String>,
    /// Environment variables
    pub environment_variables: Vec<(String, String)>,
    /// Number of replicas
    pub replicas: Option<i32>,
    /// CPU request in millicores
    pub cpu_request: Option<i64>,
    /// CPU limit in millicores
    pub cpu_limit: Option<i64>,
    /// Memory request in MB
    pub memory_request: Option<i64>,
    /// Memory limit in MB
    pub memory_limit: Option<i64>,
    /// Port mappings (host_port, container_port)
    pub port_mappings: Option<Vec<(u16, u16)>>,
    /// Whether to fail the entire operation if this container fails to launch
    pub fail_on_error: bool,
}

impl ContainerLaunchSpec {
    pub fn new(image_name: String) -> Self {
        Self {
            image_name,
            container_name: None,
            environment_variables: Vec::new(),
            replicas: Some(1),
            cpu_request: None,
            cpu_limit: None,
            memory_request: None,
            memory_limit: None,
            port_mappings: None,
            fail_on_error: true,
        }
    }

    pub fn with_name(mut self, name: String) -> Self {
        self.container_name = Some(name);
        self
    }

    pub fn with_env(mut self, env: Vec<(String, String)>) -> Self {
        self.environment_variables = env;
        self
    }

    pub fn with_replicas(mut self, replicas: i32) -> Self {
        self.replicas = Some(replicas);
        self
    }

    pub fn with_resources(
        mut self,
        cpu_request: Option<i64>,
        cpu_limit: Option<i64>,
        memory_request: Option<i64>,
        memory_limit: Option<i64>,
    ) -> Self {
        self.cpu_request = cpu_request;
        self.cpu_limit = cpu_limit;
        self.memory_request = memory_request;
        self.memory_limit = memory_limit;
        self
    }

    pub fn with_ports(mut self, ports: Vec<(u16, u16)>) -> Self {
        self.port_mappings = Some(ports);
        self
    }

    pub fn allow_failure(mut self) -> Self {
        self.fail_on_error = false;
        self
    }
}

/// Content identity of an image in a local Docker daemon: what a tag
/// currently points at, as opposed to the (mutable) tag itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalImageIdentity {
    /// Image ID (`sha256:...`).
    pub id: String,
    /// Registry digests the image was pulled or pushed with
    /// (`repository@sha256:...`). Empty for images that never touched a
    /// registry, or when the builder cannot report them.
    pub repo_digests: Vec<String>,
}

/// Trait for building OCI images from source code and Dockerfiles
#[async_trait]
pub trait ImageBuilder: Send + Sync {
    /// Build an OCI image from a Dockerfile and context
    async fn build_image(&self, request: BuildRequest) -> Result<BuildResult, BuilderError>;

    /// Build an OCI image with real-time log callback
    async fn build_image_with_callback(
        &self,
        request: BuildRequestWithCallback,
    ) -> Result<BuildResult, BuilderError>;

    /// Materialize an immutable registry image under the deployment's local tag.
    async fn fetch_registry_image(
        &self,
        reference: &str,
        tag: &str,
        credentials: Option<remote::RemotePullCredentials>,
    ) -> Result<(), BuilderError> {
        let _ = credentials;
        Err(BuilderError::Other(format!(
            "Cannot pull registry image '{reference}' as '{tag}' on this builder"
        )))
    }

    /// Import an image from a tar archive
    async fn import_image(&self, image_path: PathBuf, tag: &str) -> Result<String, BuilderError>;

    /// Import an image from a backpressure-aware byte stream.
    ///
    /// Implementations that accept remote uploads should override this. The
    /// default preserves compatibility for builders that only support files.
    async fn import_image_stream(
        &self,
        mut stream: ImageImportStream,
        tag: &str,
    ) -> Result<String, BuilderError> {
        use futures::StreamExt;
        use tokio::io::AsyncWriteExt;

        // File-only builders keep their previous behavior. DockerRuntime
        // overrides this method and forwards chunks directly to dockerd, so
        // worker image transfers do not take this compatibility path.
        let archive = tempfile::NamedTempFile::new().map_err(|source| {
            BuilderError::IoError(std::io::Error::new(
                source.kind(),
                format!("Failed to create temporary image archive for '{tag}': {source}"),
            ))
        })?;
        let archive_file = archive.reopen().map_err(|source| {
            BuilderError::IoError(std::io::Error::new(
                source.kind(),
                format!("Failed to open temporary image archive for '{tag}': {source}"),
            ))
        })?;
        let mut archive_file = tokio::fs::File::from_std(archive_file);

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|source| {
                BuilderError::IoError(std::io::Error::new(
                    source.kind(),
                    format!("Failed while receiving image archive for '{tag}': {source}"),
                ))
            })?;
            archive_file.write_all(&chunk).await.map_err(|source| {
                BuilderError::IoError(std::io::Error::new(
                    source.kind(),
                    format!("Failed to write temporary image archive for '{tag}': {source}"),
                ))
            })?;
        }
        archive_file.flush().await.map_err(|source| {
            BuilderError::IoError(std::io::Error::new(
                source.kind(),
                format!("Failed to flush temporary image archive for '{tag}': {source}"),
            ))
        })?;
        drop(archive_file);

        self.import_image(archive.path().to_path_buf(), tag).await
    }

    /// Give the image `source` names here the additional name `tag`.
    async fn tag_image(&self, source: &str, tag: &str) -> Result<(), BuilderError> {
        Err(BuilderError::Other(format!(
            "Cannot tag image '{source}' as '{tag}' on this builder"
        )))
    }

    /// Export (save) an image to a tar archive file.
    /// Equivalent to `docker save <image_name> -o <output_path>`.
    async fn save_image(&self, image_name: &str, output_path: &Path) -> Result<(), BuilderError>;

    /// Stream an image out as a `docker save` tar without staging it on disk.
    ///
    /// Builders that cannot stream keep the default, which refuses with a
    /// message naming the image so the caller can report the gap.
    async fn export_image_stream(
        &self,
        image_name: &str,
    ) -> Result<ImageImportStream, BuilderError> {
        Err(BuilderError::Other(format!(
            "This image builder cannot stream an export of '{image_name}'"
        )))
    }

    /// Stream `source_path` inside `image_name` out as the raw tar Docker's
    /// container-archive API produces, without unpacking it.
    ///
    /// This is how a worker hands the files of an image it built (a static
    /// site's output directory, immutable assets) to the control plane, which
    /// validates and unpacks them itself. Builders that cannot serve it keep
    /// the default, which refuses with a message naming the image and path.
    async fn export_path_stream(
        &self,
        image_name: &str,
        source_path: &str,
    ) -> Result<ImageImportStream, BuilderError> {
        Err(BuilderError::Other(format!(
            "This image builder cannot export path '{source_path}' from image '{image_name}'"
        )))
    }

    /// Scan `image_name` for vulnerabilities on the daemon that holds it.
    ///
    /// `Ok(None)` means this builder cannot scan remotely -- the local
    /// runtime, or an agent that predates the endpoint -- and the caller
    /// scans with its own scanner. `Err` means the scan was attempted and did
    /// not produce a report. `expected_image_id`, when given, must match the
    /// image the tag currently names, so findings are never attributed to an
    /// image other than the one that was built.
    async fn scan_image_vulnerabilities(
        &self,
        _image_name: &str,
        _expected_image_id: Option<&str>,
    ) -> Result<Option<image_scan::ImageScanReport>, BuilderError> {
        Ok(None)
    }

    /// Extract files from an image to a destination path
    async fn extract_from_image(
        &self,
        image_name: &str,
        source_path: &str,
        destination_path: &Path,
    ) -> Result<(), BuilderError>;

    /// List available images
    async fn list_images(&self) -> Result<Vec<String>, BuilderError>;

    /// Remove an image
    async fn remove_image(&self, image_name: &str) -> Result<(), BuilderError>;

    /// Inspect an image and return its metadata including architecture
    async fn inspect_image(&self, image_name: &str) -> Result<ImageInfo, BuilderError>;

    /// Every platform `image_name` can run on from this builder's local store.
    ///
    /// A multi-platform image (a manifest list or OCI index) pulled for
    /// several architectures holds a runnable image for each, while
    /// [`Self::inspect_image`] only reports the one the daemon picks for its
    /// own architecture. The default answers with that one platform; a
    /// builder whose store can list an image's manifests overrides it.
    async fn image_platforms(&self, image_name: &str) -> Result<Vec<String>, BuilderError> {
        Ok(vec![self.inspect_image(image_name).await?.platform])
    }

    /// Every platform the registry index behind `image_name` offers.
    ///
    /// For an image a worker pulls from its registry itself, this — not
    /// [`Self::image_platforms`] — is what it can run: pulling a
    /// multi-platform tag here downloads only this daemon's architecture, so
    /// the local store holds one runnable platform of an index that may offer
    /// many (#1892). `credentials` authenticate a private registry. An empty
    /// result means "unknown"; the default, for builders that cannot reach a
    /// registry, always answers that.
    async fn registry_image_platforms(
        &self,
        _image_name: &str,
        _credentials: Option<remote::RemotePullCredentials>,
    ) -> Result<Vec<String>, BuilderError> {
        Ok(Vec::new())
    }

    /// The identity of the image `image_name` currently resolves to.
    ///
    /// `id` is whatever the daemon reports as the image ID: the config digest
    /// on Docker's classic image store, the manifest/index digest on the
    /// containerd image store. Compare it only with IDs from the same daemon.
    ///
    /// Callers that must not trust a tag alone (a tag can be re-pointed at any
    /// time) compare this with an identity recorded earlier. The default
    /// reports only the image ID; implementations backed by a daemon that
    /// knows the registry digests should include them.
    async fn image_identity(&self, image_name: &str) -> Result<LocalImageIdentity, BuilderError> {
        let info = self.inspect_image(image_name).await?;
        Ok(LocalImageIdentity {
            id: info.id,
            repo_digests: Vec::new(),
        })
    }

    /// Get the native platform string for this runtime (e.g., "linux/amd64" or "linux/arm64")
    ///
    /// May be a *fallback* — the architecture this binary was compiled for —
    /// when the daemon's platform hasn't been discovered. Callers that must
    /// not act on a guess should use [`Self::discovered_platform`] instead.
    fn get_native_platform(&self) -> String;

    /// The platform this runtime **confirmed** with its Docker daemon, or
    /// `None` when discovery hasn't succeeded.
    ///
    /// The distinction matters wherever a wrong answer is worse than no
    /// answer: with a cross-architecture `DOCKER_HOST`, `get_native_platform`
    /// reports this process's architecture until discovery lands, and treating
    /// that as authoritative would pick the wrong image for the control plane.
    ///
    /// Defaults to `None` so an implementation that can't tell the difference
    /// is treated as "unknown" rather than as a confirmation.
    fn discovered_platform(&self) -> Option<String> {
        None
    }

    /// Confirm the daemon's platform, querying it if that hasn't happened yet.
    ///
    /// [`Self::discovered_platform`] only reports what is already known, which
    /// leaves callers on paths that never build — image uploads, external
    /// images — permanently unable to tell a matching image from a mismatched
    /// one. This lets them ask, at the cost of one `docker info`.
    ///
    /// Still `None` when the daemon can't be reached: unknown, never a guess.
    async fn ensure_platform_discovered(&self) -> Option<String> {
        self.discovered_platform()
    }

    /// Validate that an image's architecture matches the target platform
    /// Returns Ok(()) if compatible, or Err(BuilderError::PlatformMismatch) if not
    async fn validate_image_platform(&self, image_name: &str) -> Result<(), BuilderError> {
        let image_info = self.inspect_image(image_name).await?;
        let native_platform = self.get_native_platform();

        if image_info.platform != native_platform {
            return Err(BuilderError::PlatformMismatch {
                image_platform: image_info.platform,
                target_platform: native_platform,
            });
        }

        Ok(())
    }
}

/// Trait for deploying and managing containers
/// Maximum combined health-command output retained in memory or health_detail.
pub const MAX_EXEC_OUTPUT_BYTES: usize = 4096;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit_code: i64,
    pub output: String,
    pub truncated: bool,
}

/// Append bytes without retaining workload-controlled, unbounded output.
pub(crate) fn append_exec_output(output: &mut Vec<u8>, bytes: &[u8]) -> bool {
    let remaining = MAX_EXEC_OUTPUT_BYTES.saturating_sub(output.len());
    output.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
    bytes.len() > remaining
}

pub(crate) fn exec_output_string(output: &[u8]) -> String {
    let mut result = String::from_utf8_lossy(output).into_owned();
    while result.len() > MAX_EXEC_OUTPUT_BYTES {
        result.pop();
    }
    result
}

#[async_trait]
pub trait ContainerDeployer: Send + Sync {
    /// Deploy a container from an image
    async fn deploy_container(&self, request: DeployRequest)
        -> Result<DeployResult, DeployerError>;

    /// Execute an argument vector in this container, with bounded time and output.
    async fn exec_in_container(
        &self,
        container_id: &str,
        command: Vec<String>,
        timeout: std::time::Duration,
    ) -> Result<ExecResult, DeployerError>;

    /// Start a stopped container
    async fn start_container(&self, container_id: &str) -> Result<(), DeployerError>;

    /// Stop a running container
    async fn stop_container(&self, container_id: &str) -> Result<(), DeployerError>;

    /// Stop a running container, giving it `grace` between SIGTERM and
    /// SIGKILL to finish in-flight work. Used when a superseded deployment is
    /// torn down, where the project's stop timeout applies.
    ///
    /// Every deployer that stops real containers overrides this. The default
    /// is for test doubles and deployers without a grace period to honour; it
    /// stops the container the way [`Self::stop_container`] does.
    async fn stop_container_with_grace(
        &self,
        container_id: &str,
        grace: std::time::Duration,
    ) -> Result<(), DeployerError> {
        let _ = grace;
        self.stop_container(container_id).await
    }

    /// Pause a running container
    async fn pause_container(&self, container_id: &str) -> Result<(), DeployerError>;

    /// Resume a paused container
    async fn resume_container(&self, container_id: &str) -> Result<(), DeployerError>;

    /// Remove a container
    async fn remove_container(&self, container_id: &str) -> Result<(), DeployerError>;

    /// Get container information
    async fn get_container_info(&self, container_id: &str) -> Result<ContainerInfo, DeployerError>;

    /// Get container performance metrics (CPU, memory, network)
    async fn get_container_stats(
        &self,
        container_id: &str,
    ) -> Result<ContainerStats, DeployerError>;

    /// List running containers
    async fn list_containers(&self) -> Result<Vec<ContainerInfo>, DeployerError>;

    /// Get container logs
    async fn get_container_logs(&self, container_id: &str) -> Result<String, DeployerError>;

    /// The Linux file capabilities (`security.capability`) set on `path` in
    /// container `container_id`'s filesystem, following symlinks. Works on a
    /// stopped or crash-looping container and never downloads the file.
    ///
    /// `Ok(None)`: the file has none. `Err`: they could not be read, which
    /// is what this default says for a runtime that cannot look; callers
    /// treat that as "unknown", never as "none".
    async fn file_capabilities(
        &self,
        container_id: &str,
        path: &str,
    ) -> Result<Option<temps_workload::FileCapabilities>, DeployerError> {
        Err(DeployerError::file_capabilities(
            container_id,
            path,
            "this runtime",
            "it cannot read files from containers",
        ))
    }

    /// Stream container logs
    async fn stream_container_logs(
        &self,
        container_id: &str,
    ) -> Result<Box<dyn futures::Stream<Item = String> + Unpin + Send>, DeployerError>;

    /// Check if a Docker image exists locally.
    /// Returns Ok(true) if the image exists, Ok(false) if it does not.
    /// Default implementation returns true (assumes image exists) for backward compatibility.
    async fn image_exists(&self, _image_name: &str) -> Result<bool, DeployerError> {
        Ok(true)
    }

    /// Remove each requested image that no container on this runtime uses,
    /// running or stopped, judged by image ID (see
    /// [`temps_docker_util::image_removal`]). One outcome per request, in
    /// order; at most [`MAX_IMAGE_REMOVAL_BATCH`] requests per call.
    ///
    /// A request whose image or containers cannot be read is reported
    /// `Failed` in its outcome and nothing is removed for it. The call fails
    /// as a whole, removing nothing, only when the runtime cannot be reached,
    /// the batch is too large, or the runtime cannot remove images at all,
    /// which is what this default says.
    async fn remove_unused_images(
        &self,
        _requests: &[ImageRemovalRequest],
    ) -> Result<Vec<ImageRemovalOutcome>, DeployerError> {
        Err(DeployerError::ImageRemoval {
            location: "this container runtime".to_string(),
            reason: "it does not support removing images".to_string(),
        })
    }

    /// The images on this runtime that the Temps install `owner` built for
    /// its project `project_id` (labelled [`IMAGE_OWNER_LABEL`]`=owner` and
    /// [`IMAGE_PROJECT_LABEL`]`=project_id`) after `after`, oldest first and
    /// bounded by [`MAX_LABELLED_IMAGES`], with where the next page starts,
    /// each with a container created from it if there is one. Only labels
    /// under the image ownership prefix are kept. Asking for one project's
    /// images keeps the daemon's answer, which Docker cannot limit, to that
    /// project. This default says the runtime cannot list images.
    async fn list_owned_images(
        &self,
        _owner: &str,
        _project_id: i32,
        _after: Option<&ListCursor>,
    ) -> Result<LabelledImages, DeployerError> {
        Err(DeployerError::ImageRemoval {
            location: "this container runtime".to_string(),
            reason: "it does not support listing images".to_string(),
        })
    }

    /// The images on this runtime that were uploaded to Temps, with every
    /// name they have (see [`temps_docker_util::image_names`]): those with one
    /// of `image_ids`, and those with a name Temps gives only to an uploaded
    /// image. This default is for a runtime that imports no images.
    async fn names_of_uploads(
        &self,
        _image_ids: &[String],
    ) -> Result<Vec<NamedImage>, DeployerError> {
        Ok(Vec::new())
    }

    /// Remove single names from images, never an image, and answer for each
    /// in order. This default is for a runtime that imports no images.
    async fn remove_image_names(
        &self,
        names: &[ImageName],
    ) -> Result<Vec<NameRemoval>, DeployerError> {
        Ok(vec![NameRemoval::Absent; names.len()])
    }
}

/// Combined trait for both building and deploying
#[async_trait]
pub trait ContainerRuntime: ImageBuilder + ContainerDeployer + Send + Sync {
    /// Get runtime information (Docker version, available resources, etc.)
    async fn get_runtime_info(&self) -> Result<RuntimeInfo, DeployerError>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeInfo {
    pub runtime_type: String,
    pub version: String,
    pub available_cpu_cores: usize,
    pub available_memory_mb: u64,
    pub available_disk_mb: u64,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            cpu_limit: Some(1.0),       // 1 CPU core
            memory_limit_mb: Some(512), // 512 MB
            disk_limit_mb: Some(1024),  // 1 GB
        }
    }
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Protocol::Tcp => write!(f, "tcp"),
            Protocol::Udp => write!(f, "udp"),
        }
    }
}

impl std::fmt::Display for ContainerStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ContainerStatus::Created => write!(f, "created"),
            ContainerStatus::Running => write!(f, "running"),
            ContainerStatus::Paused => write!(f, "paused"),
            ContainerStatus::Stopped => write!(f, "stopped"),
            ContainerStatus::Exited => write!(f, "exited"),
            ContainerStatus::Dead => write!(f, "dead"),
        }
    }
}

impl std::fmt::Display for RestartPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RestartPolicy::Never => write!(f, "no"),
            RestartPolicy::Always => write!(f, "always"),
            RestartPolicy::OnFailure => write!(f, "on-failure"),
            RestartPolicy::UnlessStopped => write!(f, "unless-stopped"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry_login(password: &str) -> remote::RemotePullCredentials {
        remote::RemotePullCredentials {
            username: Some("builder".to_string()),
            password: Some(password.to_string()),
            identity_token: None,
            server_address: None,
        }
    }

    /// Docker looks a registry's credentials up by its host and port, and
    /// Docker Hub's under its own key, whatever form the settings hold the
    /// URL in.
    #[test]
    fn build_registry_credentials_are_keyed_as_docker_looks_them_up() {
        for (url, key) in [
            ("registry.example.com", "registry.example.com"),
            ("https://Registry.Example.com/v2/", "registry.example.com"),
            ("http://localhost:5000", "localhost:5000"),
            ("localhost:5000/base", "localhost:5000"),
            (
                "https://registry.example.com:5000?x=1",
                "registry.example.com:5000",
            ),
            (
                "https://registry.example.com:5000#v2",
                "registry.example.com:5000",
            ),
            ("registry.example.com?x=1#frag", "registry.example.com"),
            // A `://` in the query is not the scheme.
            (
                "registry.example.com?redirect=https://other.example.com",
                "registry.example.com",
            ),
            (
                "https://registry.example.com/v2?next=https://other.example.com",
                "registry.example.com",
            ),
            // An `@` in the query or path is not userinfo.
            (
                "registry.example.com?contact=ops@example.com",
                "registry.example.com",
            ),
            (
                "https://registry.example.com/v2?contact=ops@example.com",
                "registry.example.com",
            ),
            ("https://[::1]:5000/v2", "[::1]:5000"),
            // Nor is it after an IPv6 address, whose colons are not a port.
            ("https://[::1]?contact=ops@example.com", "[::1]"),
            ("[2001:db8::5]/v2?contact=ops@example.com", "[2001:db8::5]"),
            ("docker.io", DOCKER_HUB_AUTH_KEY),
            ("https://index.docker.io/v1/", DOCKER_HUB_AUTH_KEY),
            ("registry-1.docker.io", DOCKER_HUB_AUTH_KEY),
        ] {
            let credentials = BuildRegistryCredentials::for_registry(url, registry_login("pw"))
                .unwrap_or_else(|| panic!("{url} names a registry"));
            assert_eq!(credentials.registries().collect::<Vec<_>>(), [key], "{url}");
            let sent = credentials
                .docker_credentials()
                .expect("credentials are sent");
            assert_eq!(sent[key].username.as_deref(), Some("builder"), "{url}");
            assert_eq!(sent[key].password.as_deref(), Some("pw"), "{url}");
            assert_eq!(sent[key].serveraddress.as_deref(), Some(key), "{url}");
        }
        for url in [
            "",
            "   ",
            "https://",
            "user@registry.example.com",
            "https://user:secret@registry.example.com/v2",
            // The password holds the `/`, `?` or `#` the host is otherwise
            // cut at.
            "user:pass/word@registry.example.com",
            "https://user:pa?ss@registry.example.com",
            "https://user:pa#ss@registry.example.com/v2",
            // ... and its digits would read as a port.
            "user:1234/word@registry.example.com",
            "[::1]:1234/word@registry.example.com",
            "registry example.com",
            "registry.example.com:port",
        ] {
            assert!(
                BuildRegistryCredentials::for_registry(url, registry_login("pw")).is_none(),
                "{url:?} names no registry"
            );
        }
        assert!(BuildRegistryCredentials::default()
            .docker_credentials()
            .is_none());
    }

    /// A BuildKit build looks Docker Hub's credentials up under
    /// `registry-1.docker.io` (bollard's auth provider rewrites the
    /// `https://index.docker.io/v1/` key to it before the lookup), and the
    /// legacy builder under `https://index.docker.io/v1/`: a private Docker Hub
    /// `FROM` image is pulled with credentials by either builder.
    #[test]
    fn docker_hub_credentials_are_sent_under_the_keys_both_builders_look_up() {
        for url in [
            "docker.io",
            "https://index.docker.io/v1/",
            "registry-1.docker.io",
        ] {
            let sent = BuildRegistryCredentials::for_registry(url, registry_login("hub-pw"))
                .and_then(|credentials| credentials.docker_credentials())
                .unwrap_or_else(|| panic!("{url} sends credentials"));
            let mut keys = sent.keys().map(String::as_str).collect::<Vec<_>>();
            keys.sort_unstable();
            assert_eq!(
                keys,
                ["https://index.docker.io/v1/", "registry-1.docker.io"],
                "{url}"
            );
            for key in keys {
                assert_eq!(
                    sent[key].username.as_deref(),
                    Some("builder"),
                    "{url} {key}"
                );
                assert_eq!(sent[key].password.as_deref(), Some("hub-pw"), "{url} {key}");
            }
        }
        // Another registry is sent under its own host only.
        let sent =
            BuildRegistryCredentials::for_registry("registry.example.com", registry_login("pw"))
                .and_then(|credentials| credentials.docker_credentials())
                .expect("credentials are sent");
        assert_eq!(
            sent.keys().map(String::as_str).collect::<Vec<_>>(),
            ["registry.example.com"]
        );
    }

    fn configured(url: &str, password: &str) -> BuildRegistryCredentials {
        BuildRegistryCredentials::for_registry(url, registry_login(password))
            .unwrap_or_else(|| panic!("{url} names a registry"))
    }

    fn scoped(credentials: &BuildRegistryCredentials, dockerfile: &str) -> Vec<String> {
        credentials
            .scoped_to(&build_protocol::dockerfile_pulled_images(
                dockerfile,
                &HashMap::new(),
            ))
            .registries()
            .map(str::to_string)
            .collect()
    }

    /// A build gets the configured registry's credentials only when its own
    /// Dockerfile pulls from that registry: a Dockerfile that only pulls
    /// public images, or names the registry where it is not pulled, gets
    /// none.
    #[test]
    fn a_build_gets_registry_credentials_only_for_registries_its_dockerfile_pulls_from() {
        let credentials = configured("https://Registry.Example.com:5000/v2", "pw");
        for dockerfile in [
            "FROM registry.example.com:5000/team/base:1\n",
            "FROM REGISTRY.example.com:5000/team/base:1 AS build\nFROM build\n",
            "FROM node:22\nCOPY --from=registry.example.com:5000/tools /a /b\n",
            "ARG BASE=registry.example.com:5000/team/base\nFROM $BASE\n",
            // A platform-dependent tag does not hide the registry.
            "ARG BASE=registry.example.com:5000/team/base:${TARGETARCH}\nFROM ${BASE}\n",
            "# syntax=registry.example.com:5000/frontend:1\nFROM node:22\n",
        ] {
            assert_eq!(
                scoped(&credentials, dockerfile),
                ["registry.example.com:5000"],
                "{dockerfile}"
            );
        }
        for dockerfile in [
            "FROM node:22\n",
            "FROM other.example.com/base\n",
            // Another port is another registry.
            "FROM registry.example.com/base\n",
            // A mention that pulls nothing.
            "FROM node:22\nRUN echo registry.example.com:5000/base\n",
            "FROM node:22\nCOPY <<EOF /x\nFROM registry.example.com:5000/base\nEOF\n",
            // Its registry is not known before the build.
            "FROM ${TARGETARCH}registry.example.com:5000/base\n",
        ] {
            assert!(
                scoped(&credentials, dockerfile).is_empty(),
                "{dockerfile} gets no credentials"
            );
        }

        // Docker Hub's credentials go with a Docker Hub image in any form.
        let hub = configured("docker.io", "hub-pw");
        for dockerfile in [
            "FROM node:22\n",
            "FROM library/node\n",
            "FROM docker.io/team/private:1\n",
            "FROM index.docker.io/team/private\n",
        ] {
            assert_eq!(
                scoped(&hub, dockerfile),
                [DOCKER_HUB_AUTH_KEY],
                "{dockerfile}"
            );
        }
        assert!(scoped(&hub, "FROM registry.example.com/base\n").is_empty());
    }

    /// Both builders look credentials up by the host exactly as the image
    /// reference spells it, so a host written with uppercase letters is sent
    /// under that spelling as well, and no other registry's ever is.
    #[test]
    fn credentials_are_sent_under_the_host_spelling_the_dockerfile_uses() {
        let sent_keys = |credentials: &BuildRegistryCredentials, dockerfile: &str| {
            let sent = credentials
                .scoped_to(&build_protocol::dockerfile_pulled_images(
                    dockerfile,
                    &HashMap::new(),
                ))
                .docker_credentials()
                .unwrap_or_default();
            assert!(
                sent.values()
                    .all(|auth| auth.password.as_deref() == Some("pw")),
                "{dockerfile}"
            );
            let mut keys = sent.into_keys().collect::<Vec<_>>();
            keys.sort_unstable();
            keys
        };
        let registry = configured("https://registry.example.com:5000", "pw");
        assert_eq!(
            sent_keys(
                &registry,
                "ARG HOST=Registry.Example.com:5000\n\
                 FROM ${HOST}/base AS build\n\
                 FROM Other.example.com/base\n\
                 COPY --from=REGISTRY.example.com:5000/tools /a /b\n",
            ),
            [
                "REGISTRY.example.com:5000",
                "Registry.Example.com:5000",
                "registry.example.com:5000",
            ]
        );
        assert_eq!(
            sent_keys(&registry, "FROM registry.example.com:5000/base\n"),
            ["registry.example.com:5000"]
        );
        assert!(sent_keys(&registry, "FROM Registry.example.com/base\n").is_empty());

        // An uppercase first part is a host even without a dot, so the image
        // is not Docker Hub's.
        assert_eq!(
            sent_keys(&configured("builds", "pw"), "FROM Builds/base\n"),
            ["Builds", "builds"]
        );
        let hub = configured("docker.io", "pw");
        assert!(sent_keys(&hub, "FROM Builds/base\n").is_empty());
        assert_eq!(
            sent_keys(&hub, "FROM node:22\n"),
            [DOCKER_HUB_AUTH_KEY, DOCKER_HUB_BUILDKIT_AUTH_KEY]
        );

        // However many spellings a Dockerfile uses, the login is copied a
        // bounded number of times.
        let many = (0..64_u32)
            .map(|bits| {
                let host: String = "abcdef"
                    .chars()
                    .enumerate()
                    .map(|(at, ch)| match (bits >> at) & 1 {
                        1 => ch.to_ascii_uppercase(),
                        _ => ch,
                    })
                    .collect();
                format!("FROM {host}.example.com/base\n")
            })
            .collect::<String>();
        assert_eq!(
            sent_keys(&configured("abcdef.example.com", "pw"), &many).len(),
            MAX_REGISTRY_HOST_SPELLINGS + 1
        );
    }

    /// The identity names each registry and the account used there, never a
    /// password, and differs when either changes.
    #[test]
    fn registry_credentials_identity_names_the_account_without_its_secret() {
        assert_eq!(BuildRegistryCredentials::default().identity(), None);
        let identity = configured("registry.example.com", "secret-pw-41d2")
            .identity()
            .expect("credentials are configured");
        assert!(identity.contains("registry.example.com"), "{identity}");
        assert!(identity.contains("builder"), "{identity}");
        assert!(!identity.contains("secret-pw-41d2"), "{identity}");

        // A new password for the same account pulls as the same account.
        assert_eq!(
            configured("registry.example.com", "rotated-pw").identity(),
            Some(identity.clone())
        );
        let other_account = BuildRegistryCredentials::for_registry(
            "registry.example.com",
            remote::RemotePullCredentials {
                username: Some("deployer".to_string()),
                ..registry_login("pw")
            },
        )
        .and_then(|credentials| credentials.identity());
        assert_ne!(other_account, Some(identity.clone()));
        assert_ne!(
            configured("other.example.com", "pw").identity(),
            Some(identity)
        );
    }

    /// A logged build request names the registry, never its password.
    #[test]
    fn a_logged_build_request_never_shows_registry_credentials() {
        let password = "registry-password-7f3a";
        let credentials = BuildRegistryCredentials::for_registry(
            "registry.example.com",
            registry_login(password),
        )
        .expect("a registry");
        let request = BuildRequest {
            pull_base_images: false,
            cache_from: Vec::new(),
            image_name: "app:latest".to_string(),
            context_path: PathBuf::from("/context"),
            dockerfile_path: None,
            build_args: HashMap::new(),
            build_args_buildkit: HashMap::new(),
            platform: None,
            log_path: PathBuf::from("/build.log"),
            labels: HashMap::new(),
            build_secrets: BuildSecrets::default(),
            registry_credentials: credentials,
        };
        let logged = format!("{request:?}");
        assert!(logged.contains("registry.example.com"), "{logged}");
        assert!(!logged.contains(password), "{logged}");
        let serialized = serde_json::to_string(&request).expect("serialize");
        assert!(!serialized.contains(password), "{serialized}");
        assert!(!serialized.contains("registry_credentials"), "{serialized}");
    }

    #[test]
    fn image_config_keeps_sorted_unique_ports_and_skips_unparsable_ones() {
        let config = ImageConfig::from_raw(
            &[
                "8080/tcp".to_string(),
                "80/tcp".to_string(),
                "8080/tcp".to_string(),
                "9000".to_string(),
                "7777/udp".to_string(),
                "not-a-port/tcp".to_string(),
                "70000/tcp".to_string(),
            ],
            Some("  app  "),
            &["A=1".to_string()],
            &["/app/server".to_string()],
        );
        assert_eq!(config.exposed_ports, vec![80, 8080, 9000]);
        assert_eq!(
            config.exposed_udp_ports,
            vec![7777],
            "a UDP port is never taken for the app's HTTP port"
        );
        assert_eq!(config.user.as_deref(), Some("app"));
        assert_eq!(config.env, vec!["A=1".to_string()]);
        assert_eq!(config.entrypoint, vec!["/app/server".to_string()]);
    }

    #[test]
    fn image_config_is_bounded() {
        let ports: Vec<String> = (1..=MAX_IMAGE_CONFIG_PORTS as u32 + 50)
            .map(|port| format!("{port}/tcp"))
            .collect();
        let env: Vec<String> = (0..MAX_IMAGE_CONFIG_ENV_ENTRIES + 10)
            .map(|index| format!("K{index}=v"))
            .collect();
        let config = ImageConfig::from_raw(&ports, None, &env, &[]);
        assert_eq!(config.exposed_ports.len(), MAX_IMAGE_CONFIG_PORTS);
        assert_eq!(config.env.len(), MAX_IMAGE_CONFIG_ENV_ENTRIES);

        let big = vec!["X".repeat(MAX_IMAGE_CONFIG_ENV_BYTES / 2 + 1); 3];
        let config = ImageConfig::from_raw(&[], None, &big, &[]);
        assert_eq!(
            config.env.len(),
            1,
            "the entry that crosses the byte limit ends the list"
        );
        let config = ImageConfig::from_raw(
            &[],
            Some(&"u".repeat(MAX_IMAGE_CONFIG_USER_BYTES + 1)),
            &[],
            &[],
        );
        assert_eq!(config.user, None);
        assert!(config.user_omitted, "a dropped USER is not an unset USER");
        let unset = ImageConfig::from_raw(&[], Some("  "), &[], &[]);
        assert_eq!((unset.user, unset.user_omitted), (None, false));
        let kept = ImageConfig::from_raw(&[], Some(" app "), &[], &[]);
        assert_eq!(
            (kept.user.as_deref(), kept.user_omitted),
            (Some("app"), false)
        );
    }

    /// The image configuration is added to a wire type older agents already
    /// speak: their JSON has no `config`, and must read as "not reported".
    #[test]
    fn image_info_from_an_older_agent_has_no_config() {
        let info: ImageInfo = serde_json::from_str(
            r#"{"id":"sha256:a","architecture":"amd64","os":"linux","platform":"linux/amd64","size_bytes":1,"tags":[],"created":null,"working_dir":null}"#,
        )
        .unwrap();
        assert!(info.config.is_none());
        let encoded = serde_json::to_string(&info).unwrap();
        assert!(
            !encoded.contains("config"),
            "an unreported config must not be sent as an empty one: {encoded}"
        );
    }

    use std::fs;
    use tempfile::TempDir;

    /// A control plane built before ADR 045 sends no `project_slug`, and an
    /// agent built before it sends no `docker_socket_mounted`. Both directions
    /// of the agent wire protocol must keep deserialising.
    #[test]
    fn deploy_request_without_project_slug_deserialises() {
        let wire = serde_json::json!({
            "image_name": "registry.example/app:1",
            "container_name": "app-1",
            "environment_vars": {},
            "port_mappings": [],
            "network_name": null,
            "resource_limits": {},
            "restart_policy": "OnFailure",
            "log_path": "/var/log/temps/app-1.log",
            "command": null,
            "log_config": null,
        });

        let request: DeployRequest =
            serde_json::from_value(wire).expect("legacy DeployRequest must still deserialise");
        assert_eq!(request.project_slug, None);
        // Fails closed: a control plane that predates the authorization field
        // must not be read as having authorized the mount.
        assert!(!request.control_plane_grants_socket);
    }

    #[test]
    fn deploy_request_round_trips_the_project_slug() {
        let wire = serde_json::json!({
            "image_name": "registry.example/app:1",
            "container_name": "app-1",
            "environment_vars": {},
            "port_mappings": [],
            "network_name": null,
            "resource_limits": {},
            "restart_policy": "OnFailure",
            "log_path": "/var/log/temps/app-1.log",
            "command": null,
            "log_config": null,
            "project_slug": "node-daemon",
        });

        let request: DeployRequest = serde_json::from_value(wire).expect("deserialises");
        assert_eq!(request.project_slug.as_deref(), Some("node-daemon"));

        let encoded = serde_json::to_value(&request).expect("serialises");
        assert_eq!(encoded["project_slug"], serde_json::json!("node-daemon"));
        // The slug alone carries no authorization; the control plane's
        // declaration is a separate field and defaults to false.
        assert!(!request.control_plane_grants_socket);
    }

    /// The control plane's declaration must survive the agent wire hop, or a
    /// legitimately declared project would silently deploy without its socket
    /// on every worker.
    #[test]
    fn deploy_request_round_trips_the_control_plane_authorization() {
        let wire = serde_json::json!({
            "image_name": "registry.example/app:1",
            "container_name": "app-1",
            "environment_vars": {},
            "port_mappings": [],
            "network_name": null,
            "resource_limits": {},
            "restart_policy": "OnFailure",
            "log_path": "/var/log/temps/app-1.log",
            "command": null,
            "log_config": null,
            "project_slug": "node-daemon",
            "control_plane_grants_socket": true,
        });

        let request: DeployRequest = serde_json::from_value(wire).expect("deserialises");
        assert!(request.control_plane_grants_socket);

        let encoded = serde_json::to_value(&request).expect("serialises");
        assert_eq!(
            encoded["control_plane_grants_socket"],
            serde_json::json!(true)
        );
    }

    #[test]
    fn deploy_result_without_socket_flag_deserialises_as_not_mounted() {
        let wire = serde_json::json!({
            "container_id": "abc",
            "container_name": "app-1",
            "container_port": 3000,
            "host_port": 32768,
            "status": "Running",
        });

        let result: DeployResult =
            serde_json::from_value(wire).expect("legacy DeployResult must still deserialise");
        assert!(!result.docker_socket_mounted);
    }

    fn stats_with_cpu(cpu_percent: f64, cpu_limit_cores: Option<f64>) -> ContainerStats {
        ContainerStats {
            cpu_percent,
            cpu_limit_cores,
            ..Default::default()
        }
    }

    fn stats_with_cpu_on_host(
        cpu_percent: f64,
        cpu_limit_cores: Option<f64>,
        online_cpus: u32,
    ) -> ContainerStats {
        ContainerStats {
            cpu_percent,
            cpu_limit_cores,
            online_cpus: Some(online_cpus),
            ..Default::default()
        }
    }

    #[test]
    fn test_cpu_utilization_with_limit() {
        // 2-core limit, container using 1.8 cores (180% raw) -> 90% of its limit.
        let stats = stats_with_cpu(180.0, Some(2.0));
        assert!((stats.cpu_utilization_percent() - 90.0).abs() < 1e-9);

        // The whole point of the bugfix: 95% raw on a 2-core limit is only ~47%
        // utilised and must NOT cross a 90% threshold.
        let stats = stats_with_cpu(95.0, Some(2.0));
        assert!(stats.cpu_utilization_percent() < 90.0);
        assert!((stats.cpu_utilization_percent() - 47.5).abs() < 1e-9);

        // Fully saturating a 2-core limit (200% raw) reads exactly 100%.
        let stats = stats_with_cpu(200.0, Some(2.0));
        assert!((stats.cpu_utilization_percent() - 100.0).abs() < 1e-9);
    }

    #[test]
    fn test_cpu_utilization_fractional_limit() {
        // 0.5-core limit, container using half a core (50% raw) -> 100% utilised.
        let stats = stats_with_cpu(50.0, Some(0.5));
        assert!((stats.cpu_utilization_percent() - 100.0).abs() < 1e-9);
    }

    #[test]
    fn test_cpu_utilization_no_limit_is_relative_to_host_cores() {
        // The bug this guards: an uncapped container saturating one core on an
        // 8-core host is at 12.5% of what it's allowed, NOT 100%. Normalising
        // per-core fired a high-CPU alarm on an essentially idle host.
        let stats = stats_with_cpu_on_host(100.0, None, 8);
        assert!((stats.cpu_utilization_percent() - 12.5).abs() < 1e-9);

        // Only when it saturates every core does it read 100%.
        let stats = stats_with_cpu_on_host(800.0, None, 8);
        assert!((stats.cpu_utilization_percent() - 100.0).abs() < 1e-9);

        // Single-core host: uncapped and pinned really is 100%.
        let stats = stats_with_cpu_on_host(100.0, None, 1);
        assert!((stats.cpu_utilization_percent() - 100.0).abs() < 1e-9);
    }

    #[test]
    fn test_cpu_utilization_explicit_limit_wins_over_host_cores() {
        // A 0.5-core cap on an 8-core host: the cap is the ceiling, so half a
        // core in use is full saturation.
        let stats = stats_with_cpu_on_host(50.0, Some(0.5), 8);
        assert!((stats.cpu_utilization_percent() - 100.0).abs() < 1e-9);
    }

    #[test]
    fn test_cpu_utilization_unknown_host_cores_falls_back_to_one_core() {
        // No limit and no core count (older worker agent) -> one-core ceiling,
        // so raw% == utilisation%.
        let stats = stats_with_cpu(95.0, None);
        assert!((stats.cpu_utilization_percent() - 95.0).abs() < 1e-9);

        let stats = stats_with_cpu(250.0, None);
        assert!((stats.cpu_utilization_percent() - 250.0).abs() < 1e-9);
    }

    #[test]
    fn test_cpu_utilization_zero_or_invalid_limit_falls_back_to_host_cores() {
        // A zero/negative limit is treated as "no limit" (host-core ceiling)
        // rather than dividing by zero.
        let stats = stats_with_cpu_on_host(120.0, Some(0.0), 4);
        assert!((stats.cpu_utilization_percent() - 30.0).abs() < 1e-9);

        let stats = stats_with_cpu_on_host(120.0, Some(-1.0), 4);
        assert!((stats.cpu_utilization_percent() - 30.0).abs() < 1e-9);

        // ...and to one core when the host core count is unknown too.
        let stats = stats_with_cpu(120.0, Some(0.0));
        assert!((stats.cpu_utilization_percent() - 120.0).abs() < 1e-9);
    }

    #[test]
    fn test_cpu_utilization_zero_online_cpus_is_not_a_divide_by_zero() {
        let stats = ContainerStats {
            cpu_percent: 50.0,
            cpu_limit_cores: None,
            online_cpus: Some(0),
            ..Default::default()
        };
        assert!((stats.cpu_utilization_percent() - 50.0).abs() < 1e-9);
    }

    #[test]
    fn test_build_request_creation() {
        let temp_dir = TempDir::new().unwrap();
        let context_path = temp_dir.path().to_path_buf();
        let log_path = temp_dir.path().join("build.log");

        let mut build_args = HashMap::new();
        build_args.insert("ENV".to_string(), "production".to_string());

        let request = BuildRequest {
            pull_base_images: false,
            labels: Default::default(),
            registry_credentials: Default::default(),
            build_secrets: Default::default(),
            cache_from: Vec::new(),
            image_name: "test-image:latest".to_string(),
            context_path: context_path.clone(),
            dockerfile_path: Some(context_path.join("Dockerfile")),
            build_args: build_args.clone(),
            build_args_buildkit: build_args.clone(),
            platform: Some("linux/amd64".to_string()),
            log_path,
        };

        assert_eq!(request.image_name, "test-image:latest");
        assert_eq!(request.context_path, context_path);
        assert!(request.dockerfile_path.is_some());
        assert_eq!(request.build_args.get("ENV").unwrap(), "production");
        assert_eq!(request.platform.as_ref().unwrap(), "linux/amd64");
    }

    #[test]
    fn test_deploy_request_creation() {
        let temp_dir = TempDir::new().unwrap();
        let log_path = temp_dir.path().join("deploy.log");

        let mut env_vars = HashMap::new();
        env_vars.insert("PORT".to_string(), "3000".to_string());

        let port_mappings = vec![PortMapping {
            host_port: 8080,
            container_port: 3000,
            protocol: Protocol::Tcp,
            host_ip: None,
        }];

        let request = DeployRequest {
            image_name: "test-image:latest".to_string(),
            container_name: "test-container".to_string(),
            environment_vars: env_vars,
            secrets: HashMap::new(),
            port_mappings,
            network_name: Some("test-network".to_string()),
            extra_networks: vec!["dependency-network".to_string()],
            resource_limits: ResourceLimits::default(),
            restart_policy: RestartPolicy::Always,
            log_path,
            command: Some(vec!["node".to_string(), "server.js".to_string()]),
            entrypoint: None,
            log_config: Some(ContainerLogConfig::app_default()),
            labels: HashMap::new(),
            project_slug: None,
            control_plane_grants_socket: false,
            allowed_capabilities: Vec::new(),
            read_only_root: None,
            cluster_dns_hosts: Vec::new(),
        };

        assert_eq!(request.image_name, "test-image:latest");
        assert_eq!(request.container_name, "test-container");
        assert_eq!(request.environment_vars.get("PORT").unwrap(), "3000");
        assert_eq!(request.port_mappings.len(), 1);
        assert_eq!(request.port_mappings[0].host_port, 8080);
        assert_eq!(request.port_mappings[0].container_port, 3000);
        assert!(matches!(request.port_mappings[0].protocol, Protocol::Tcp));
        assert_eq!(request.network_name.as_ref().unwrap(), "test-network");
        assert_eq!(request.extra_networks, vec!["dependency-network"]);
        assert_eq!(request.command.as_ref().unwrap().len(), 2);
        assert_eq!(request.command.as_ref().unwrap()[0], "node");
        assert_eq!(request.command.as_ref().unwrap()[1], "server.js");
    }

    #[test]
    fn test_resource_limits_default() {
        let limits = ResourceLimits::default();
        assert_eq!(limits.cpu_limit, Some(1.0));
        assert_eq!(limits.memory_limit_mb, Some(512));
        assert_eq!(limits.disk_limit_mb, Some(1024));
    }

    #[test]
    fn test_restart_policy_display() {
        assert_eq!(RestartPolicy::Never.to_string(), "no");
        assert_eq!(RestartPolicy::Always.to_string(), "always");
        assert_eq!(RestartPolicy::OnFailure.to_string(), "on-failure");
        assert_eq!(RestartPolicy::UnlessStopped.to_string(), "unless-stopped");
    }

    #[test]
    fn test_protocol_display() {
        assert_eq!(Protocol::Tcp.to_string(), "tcp");
        assert_eq!(Protocol::Udp.to_string(), "udp");
    }

    #[test]
    fn test_container_status_display() {
        assert_eq!(ContainerStatus::Created.to_string(), "created");
        assert_eq!(ContainerStatus::Running.to_string(), "running");
        assert_eq!(ContainerStatus::Paused.to_string(), "paused");
        assert_eq!(ContainerStatus::Stopped.to_string(), "stopped");
        assert_eq!(ContainerStatus::Exited.to_string(), "exited");
        assert_eq!(ContainerStatus::Dead.to_string(), "dead");
    }

    #[test]
    fn test_port_mapping() {
        let mapping = PortMapping {
            host_port: 8080,
            container_port: 80,
            protocol: Protocol::Tcp,
            host_ip: None,
        };

        assert_eq!(mapping.host_port, 8080);
        assert_eq!(mapping.container_port, 80);
        assert!(matches!(mapping.protocol, Protocol::Tcp));

        let private_mapping = PortMapping {
            host_ip: Some("10.20.0.8".to_string()),
            ..mapping
        };
        let encoded = serde_json::to_string(&private_mapping).expect("serialize port mapping");
        let decoded: PortMapping =
            serde_json::from_str(&encoded).expect("deserialize port mapping");
        assert_eq!(decoded.host_ip.as_deref(), Some("10.20.0.8"));
    }

    #[test]
    fn test_container_info_creation() {
        let now = chrono::Utc::now();
        let mut env_vars = HashMap::new();
        env_vars.insert("APP_ENV".to_string(), "test".to_string());

        let info = ContainerInfo {
            container_id: "abc123".to_string(),
            container_name: "test-container".to_string(),
            image_name: "test-image:latest".to_string(),
            status: ContainerStatus::Running,
            created_at: now,
            ports: vec![PortMapping {
                host_port: 8080,
                container_port: 3000,
                protocol: Protocol::Tcp,
                host_ip: None,
            }],
            environment_vars: env_vars,
            restart_count: Some(0),
            labels: HashMap::new(),
            ..Default::default()
        };

        assert_eq!(info.container_id, "abc123");
        assert_eq!(info.container_name, "test-container");
        assert_eq!(info.image_name, "test-image:latest");
        assert!(matches!(info.status, ContainerStatus::Running));
        assert_eq!(info.created_at, now);
        assert_eq!(info.ports.len(), 1);
        assert_eq!(info.environment_vars.get("APP_ENV").unwrap(), "test");
    }

    #[test]
    fn test_build_result() {
        let result = BuildResult {
            image_id: "sha256:abc123".to_string(),
            image_name: "test-image:latest".to_string(),
            size_bytes: 1024 * 1024 * 100, // 100MB
            build_duration_ms: 5000,
        };

        assert_eq!(result.image_id, "sha256:abc123");
        assert_eq!(result.image_name, "test-image:latest");
        assert_eq!(result.size_bytes, 104_857_600);
        assert_eq!(result.build_duration_ms, 5000);
    }

    #[test]
    fn test_deploy_result() {
        let result = DeployResult {
            container_id: "xyz789".to_string(),
            container_name: "test-container".to_string(),
            container_port: 3000,
            host_port: 8080,
            status: ContainerStatus::Running,
            docker_socket_mounted: false,
        };

        assert_eq!(result.container_id, "xyz789");
        assert_eq!(result.container_name, "test-container");
        assert_eq!(result.container_port, 3000);
        assert_eq!(result.host_port, 8080);
        assert!(matches!(result.status, ContainerStatus::Running));
    }

    #[test]
    fn test_runtime_info() {
        let info = RuntimeInfo {
            runtime_type: "Docker".to_string(),
            version: "20.10.7".to_string(),
            available_cpu_cores: 8,
            available_memory_mb: 16384,
            available_disk_mb: 102400,
        };

        assert_eq!(info.runtime_type, "Docker");
        assert_eq!(info.version, "20.10.7");
        assert_eq!(info.available_cpu_cores, 8);
        assert_eq!(info.available_memory_mb, 16384);
        assert_eq!(info.available_disk_mb, 102400);
    }

    #[test]
    fn test_builder_error_types() {
        let build_failed = BuilderError::BuildFailed("Build error".to_string());
        let io_error = BuilderError::IoError(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "File not found",
        ));
        let invalid_context = BuilderError::InvalidContext("Invalid context".to_string());

        assert!(matches!(build_failed, BuilderError::BuildFailed(_)));
        assert!(matches!(io_error, BuilderError::IoError(_)));
        assert!(matches!(invalid_context, BuilderError::InvalidContext(_)));
    }

    #[test]
    fn test_deployer_error_types() {
        let deploy_failed = DeployerError::DeploymentFailed("Deploy error".to_string());
        let container_not_found = DeployerError::ContainerNotFound("Container missing".to_string());
        let network_error = DeployerError::NetworkError("Network issue".to_string());

        assert!(matches!(deploy_failed, DeployerError::DeploymentFailed(_)));
        assert!(matches!(
            container_not_found,
            DeployerError::ContainerNotFound(_)
        ));
        assert!(matches!(network_error, DeployerError::NetworkError(_)));
    }

    #[test]
    fn test_serde_serialization() {
        let request = BuildRequest {
            pull_base_images: false,
            labels: Default::default(),
            registry_credentials: Default::default(),
            build_secrets: Default::default(),
            cache_from: Vec::new(),
            image_name: "test:latest".to_string(),
            context_path: PathBuf::from("/tmp/build"),
            dockerfile_path: None,
            build_args: HashMap::new(),
            build_args_buildkit: HashMap::new(),
            platform: None,
            log_path: PathBuf::from("/tmp/build.log"),
        };

        // Test serialization
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("test:latest"));

        // Test deserialization
        let deserialized: BuildRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.image_name, "test:latest");
        assert_eq!(deserialized.context_path, PathBuf::from("/tmp/build"));
    }

    #[test]
    fn test_resource_limits_custom() {
        let limits = ResourceLimits {
            cpu_limit: Some(2.5),
            memory_limit_mb: Some(1024),
            disk_limit_mb: Some(2048),
        };

        assert_eq!(limits.cpu_limit, Some(2.5));
        assert_eq!(limits.memory_limit_mb, Some(1024));
        assert_eq!(limits.disk_limit_mb, Some(2048));

        // Test with None values
        let no_limits = ResourceLimits {
            cpu_limit: None,
            memory_limit_mb: None,
            disk_limit_mb: None,
        };

        assert!(no_limits.cpu_limit.is_none());
        assert!(no_limits.memory_limit_mb.is_none());
        assert!(no_limits.disk_limit_mb.is_none());
    }

    #[test]
    fn test_build_request_with_real_files() {
        let temp_dir = TempDir::new().unwrap();
        let dockerfile_content = r#"
FROM alpine:latest
RUN echo "Hello World"
COPY . /app
WORKDIR /app
CMD ["echo", "Hello from container"]
"#;

        // Create a real Dockerfile
        let dockerfile_path = temp_dir.path().join("Dockerfile");
        fs::write(&dockerfile_path, dockerfile_content).unwrap();

        // Create some source files
        let src_dir = temp_dir.path().join("src");
        fs::create_dir(&src_dir).unwrap();
        fs::write(
            src_dir.join("main.rs"),
            "fn main() { println!(\"Hello\"); }",
        )
        .unwrap();

        let mut build_args = HashMap::new();
        build_args.insert("RUST_VERSION".to_string(), "1.70".to_string());

        let request = BuildRequest {
            pull_base_images: false,
            labels: Default::default(),
            registry_credentials: Default::default(),
            build_secrets: Default::default(),
            cache_from: Vec::new(),
            image_name: "test-app:v1.0".to_string(),
            context_path: temp_dir.path().to_path_buf(),
            dockerfile_path: Some(dockerfile_path.clone()),
            build_args: build_args.clone(),
            build_args_buildkit: build_args.clone(),
            platform: Some("linux/amd64".to_string()),
            log_path: temp_dir.path().join("build.log"),
        };

        assert!(request.dockerfile_path.as_ref().unwrap().exists());
        assert!(request.context_path.join("src/main.rs").exists());
        assert_eq!(request.build_args.get("RUST_VERSION").unwrap(), "1.70");
    }

    #[test]
    fn test_multiple_port_mappings() {
        let port_mappings = [
            PortMapping {
                host_port: 8080,
                container_port: 80,
                protocol: Protocol::Tcp,
                host_ip: None,
            },
            PortMapping {
                host_port: 8443,
                container_port: 443,
                protocol: Protocol::Tcp,
                host_ip: None,
            },
            PortMapping {
                host_port: 9090,
                container_port: 9090,
                protocol: Protocol::Udp,
                host_ip: None,
            },
        ];

        assert_eq!(port_mappings.len(), 3);
        assert_eq!(port_mappings[0].host_port, 8080);
        assert_eq!(port_mappings[1].container_port, 443);
        assert!(matches!(port_mappings[2].protocol, Protocol::Udp));
    }

    #[test]
    fn test_environment_variables() {
        let mut env_vars = HashMap::new();
        env_vars.insert("NODE_ENV".to_string(), "production".to_string());
        env_vars.insert("PORT".to_string(), "3000".to_string());
        env_vars.insert(
            "DATABASE_URL".to_string(),
            "postgres://localhost/mydb".to_string(),
        );

        let temp_dir = TempDir::new().unwrap();
        let request = DeployRequest {
            image_name: "node-app:latest".to_string(),
            container_name: "web-server".to_string(),
            environment_vars: env_vars.clone(),
            secrets: HashMap::new(),
            port_mappings: vec![],
            network_name: None,
            extra_networks: Vec::new(),
            resource_limits: ResourceLimits::default(),
            restart_policy: RestartPolicy::Always,
            log_path: temp_dir.path().join("deploy.log"),
            command: None, // No custom command, use default from image
            entrypoint: None,
            log_config: Some(ContainerLogConfig::app_default()),
            labels: HashMap::new(),
            project_slug: None,
            control_plane_grants_socket: false,
            allowed_capabilities: Vec::new(),
            read_only_root: None,
            cluster_dns_hosts: Vec::new(),
        };

        assert_eq!(request.environment_vars.len(), 3);
        assert_eq!(
            request.environment_vars.get("NODE_ENV").unwrap(),
            "production"
        );
        assert_eq!(request.environment_vars.get("PORT").unwrap(), "3000");
        assert!(request.environment_vars.contains_key("DATABASE_URL"));
    }

    #[test]
    fn test_error_display_messages() {
        let build_error = BuilderError::BuildFailed("Docker build failed".to_string());
        let deploy_error = DeployerError::DeploymentFailed("Container start failed".to_string());

        assert_eq!(build_error.to_string(), "Build failed: Docker build failed");
        assert_eq!(
            deploy_error.to_string(),
            "Deployment failed: Container start failed"
        );
    }

    #[test]
    fn test_type_validation() {
        // Test all our public types can be created and used

        // Test ResourceLimits
        let limits = ResourceLimits {
            cpu_limit: Some(2.0),
            memory_limit_mb: Some(1024),
            disk_limit_mb: Some(2048),
        };
        assert!(limits.cpu_limit.unwrap() > 0.0);

        // Test PortMapping
        let port_mapping = PortMapping {
            host_port: 8080,
            container_port: 3000,
            protocol: Protocol::Tcp,
            host_ip: None,
        };
        assert_eq!(port_mapping.host_port, 8080);

        // Test RestartPolicy variants
        let policies = [
            RestartPolicy::Never,
            RestartPolicy::Always,
            RestartPolicy::OnFailure,
            RestartPolicy::UnlessStopped,
        ];
        assert_eq!(policies.len(), 4);

        // Test ContainerStatus variants
        let statuses = [
            ContainerStatus::Created,
            ContainerStatus::Running,
            ContainerStatus::Paused,
            ContainerStatus::Exited,
            ContainerStatus::Dead,
            ContainerStatus::Stopped,
        ];
        assert_eq!(statuses.len(), 6);

        println!("✅ All type validation tests passed");
    }

    #[test]
    fn test_serde_compatibility() {
        // Test that our types can be serialized/deserialized if needed
        use serde_json;

        let limits = ResourceLimits {
            cpu_limit: Some(1.5),
            memory_limit_mb: Some(512),
            disk_limit_mb: Some(1024),
        };

        // Test serialization
        let serialized = serde_json::to_string(&limits).unwrap();
        assert!(!serialized.is_empty());

        // Test deserialization
        let deserialized: ResourceLimits = serde_json::from_str(&serialized).unwrap();
        assert_eq!(deserialized.cpu_limit, limits.cpu_limit);
        assert_eq!(deserialized.memory_limit_mb, limits.memory_limit_mb);

        println!("✅ Serde compatibility test passed");
    }

    #[test]
    fn build_memory_diagnosis_reads_as_one_factual_sentence() {
        let buildkit = BuildMemoryDiagnosis {
            attribution: OomAttribution::VictimWasBuildStep,
            victim: Some("node".into()),
            host_oom_kills: Some(1),
            exit_code: Some(1),
            host_memory_mb: Some(3902),
            requested_cap_mb: 2047,
            cap_enforced: false,
        };
        let text = buildkit.to_string();
        assert!(
            text.starts_with("The build step ran out of memory"),
            "{text}"
        );
        assert!(text.contains("terminated 1 process on this host"), "{text}");
        assert!(
            text.contains("the killed process was `node` in a build step"),
            "{text}"
        );
        assert!(text.contains("; no other build was running"), "{text}");
        assert!(
            text.contains("exited with code 1 after one of its processes was killed"),
            "{text}"
        );
        assert!(text.contains("host RAM 3902 MB"), "{text}");
        assert!(
            text.contains("2047 MB requested from Docker but not enforced by BuildKit"),
            "{text}"
        );

        let legacy = BuildMemoryDiagnosis {
            attribution: OomAttribution::StepKilled,
            victim: None,
            host_oom_kills: Some(2),
            exit_code: Some(137),
            host_memory_mb: None,
            requested_cap_mb: 512,
            cap_enforced: true,
        };
        let text = legacy.to_string();
        assert!(
            text.starts_with("The build step ran out of memory"),
            "{text}"
        );
        assert!(text.contains("terminated 2 processes"), "{text}");
        assert!(text.contains("killed (exit code 137)"), "{text}");
        assert!(!text.contains("host RAM"), "{text}");
        assert!(text.contains("per-build cap 512 MB, enforced"), "{text}");

        let error = BuilderError::BuildOutOfMemory {
            message: "process did not complete successfully: exit code: 137".into(),
            diagnosis: legacy,
        };
        let text = error.to_string();
        assert!(
            text.starts_with("process did not complete successfully: exit code: 137. The build"),
            "{text}"
        );
        assert!(text.contains("ran out of memory"), "{text}");

        let hedged = BuildMemoryDiagnosis {
            attribution: OomAttribution::OnlyBuildRunning,
            victim: None,
            host_oom_kills: Some(1),
            exit_code: Some(1),
            host_memory_mb: Some(3902),
            requested_cap_mb: 2047,
            cap_enforced: false,
        };
        let text = hedged.to_string();
        assert!(
            text.starts_with("The build step most likely ran out of memory"),
            "{text}"
        );
        assert!(text.contains("; no other build was running"), "{text}");

        let concurrent = BuildMemoryDiagnosis {
            attribution: OomAttribution::VictimWasBuildStepConcurrent {
                other_builds: 1,
                seconds_before_failure: 0,
            },
            victim: Some("node".into()),
            host_oom_kills: Some(1),
            exit_code: Some(1),
            host_memory_mb: Some(3902),
            requested_cap_mb: 2047,
            cap_enforced: false,
        };
        let text = concurrent.to_string();
        assert!(
            text.starts_with("The build step most likely ran out of memory"),
            "{text}"
        );
        assert!(
            text.contains(
                "`node` in a build step, killed 0 s before this step failed while 1 other \
                 build(s) were running, so it may belong to one of them"
            ),
            "{text}"
        );
    }

    #[test]
    fn build_secrets_never_reach_debug_output_or_the_wire() {
        let request = BuildRequest {
            pull_base_images: false,
            labels: Default::default(),
            registry_credentials: Default::default(),
            build_secrets: BuildSecrets::new(
                [("API_KEY".to_string(), "secret-value-1725".to_string())].into(),
            ),
            cache_from: Vec::new(),
            image_name: "test".to_string(),
            context_path: PathBuf::new(),
            dockerfile_path: None,
            build_args: HashMap::new(),
            build_args_buildkit: HashMap::new(),
            platform: None,
            log_path: PathBuf::new(),
        };
        let debug = format!("{request:?}");
        assert!(debug.contains("API_KEY"), "{debug}");
        assert!(!debug.contains("secret-value-1725"), "{debug}");
        let serialized = serde_json::to_string(&request).unwrap();
        assert!(!serialized.contains("secret-value-1725"), "{serialized}");
        assert!(!serialized.contains("API_KEY"), "{serialized}");
        let restored: BuildRequest = serde_json::from_str(&serialized).unwrap();
        assert!(restored.build_secrets.is_empty());
    }
}

#[cfg(test)]
mod health_probe_output_tests {
    use super::*;

    #[test]
    fn health_probe_output_is_bounded_across_frames_and_utf8_boundaries() {
        let mut bytes = Vec::new();
        assert!(!append_exec_output(&mut bytes, b"ready"));
        assert!(append_exec_output(
            &mut bytes,
            &vec![b'x'; MAX_EXEC_OUTPUT_BYTES]
        ));
        assert_eq!(bytes.len(), MAX_EXEC_OUTPUT_BYTES);
        assert!(append_exec_output(&mut bytes, b"discarded"));
        assert_eq!(exec_output_string(&bytes).len(), MAX_EXEC_OUTPUT_BYTES);
        let invalid_utf8 = vec![0xff; MAX_EXEC_OUTPUT_BYTES];
        let text = exec_output_string(&invalid_utf8);
        assert!(text.len() <= MAX_EXEC_OUTPUT_BYTES);
        assert!(text.is_char_boundary(text.len()));
    }
}
