// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The version of the Temps server answering, as `GET /platform/version`
/// reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PlatformVersion {
    /// The release this server runs, e.g. `v0.1.0-beta.67`: the tag the
    /// update check and `temps upgrade` compare. A build between releases
    /// reports the release it was built after.
    #[schema(example = "v0.1.0-beta.67")]
    pub version: String,
    /// The full build string: the tag, the commit, and when it was built,
    /// e.g. `v0.1.0-beta.67 (1a2b3c4) built 2026-01-25 12:34:56 UTC`.
    /// Diagnostic only; compare `version`, not this.
    #[schema(example = "v0.1.0-beta.67 (1a2b3c4) built 2026-01-25 12:34:56 UTC")]
    pub build: String,
}

impl PlatformVersion {
    /// The version a `TEMPS_VERSION` build string describes. An empty build
    /// string (a host that registered no build, such as a test or embedded
    /// context) reports this crate's version for both fields, so the answer
    /// is never empty.
    pub fn from_build(build: &str) -> Self {
        let build = build.trim();
        if build.is_empty() {
            let crate_version = format!("v{}", env!("CARGO_PKG_VERSION"));
            return Self {
                version: crate_version.clone(),
                build: crate_version,
            };
        }
        Self {
            version: temps_core::worker_install::version_tag(build),
            build: build.to_string(),
        }
    }
}

/// Platform compatibility information
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PlatformInfo {
    /// Version of the Temps server answering (e.g., "0.1.0-beta.67"), so a
    /// client can check "is this server new enough" with any key.
    pub version: String,
    /// Operating system type (e.g., "linux", "windows", "darwin")
    pub os_type: String,
    /// System architecture (e.g., "x86_64", "aarch64")
    pub architecture: String,
    /// List of supported platforms in "os/arch" format (e.g., ["linux/amd64"])
    pub platforms: Vec<String>,
}

impl PlatformInfo {
    /// The compatibility answer for a Docker daemon reporting `os_type` and
    /// `architecture`, stamped with this server's version.
    pub fn for_daemon(os_type: String, architecture: String) -> Self {
        // Construct platform string in the format "os/arch"
        let platform = format!("{}/{}", os_type.to_lowercase(), architecture.to_lowercase());
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            os_type,
            architecture,
            platforms: vec![platform],
        }
    }
}

/// Which capabilities this server process actually provides.
///
/// A client cannot tell "this build has no sandboxes" from "this process was
/// started in a profile that does not run them" by probing endpoints — both
/// look like failure. This endpoint answers the question directly so the
/// console can render an honest, actionable state (what is unavailable, and
/// why) instead of a dead button or an empty page.
///
/// **Honesty contract**: every field that is `true` MUST be backed by a
/// registered, reachable subsystem. A `true` that is not true is worse than
/// the endpoint not existing — it causes the console to render controls that
/// silently fail instead of showing an onboarding state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PlatformFeatures {
    /// This installation uses Postgres, injected secrets and S3 for durable
    /// state; its control-plane scratch disk may be discarded.
    #[serde(default)]
    pub stateless: bool,
    /// AI editing workspaces and chat attachments have durable local storage.
    #[serde(default)]
    pub persistent_workspaces: bool,
    /// Serve profile this process was started with: `"full"` or
    /// `"control-plane"`.
    pub profile: String,
    /// Whether a Docker client exists AND a daemon answered a ping at startup.
    /// In the `control-plane` profile a daemon may still be present for
    /// diagnostics, but no workloads are placed here regardless.
    pub docker: bool,
    /// Application containers can run on this host. `false` in the
    /// `control-plane` profile: applications run on worker nodes joined with
    /// `temps join`.
    pub deployments_local: bool,
    /// Container images can be built by this process. Requires a local Docker
    /// daemon; always `false` when `docker` is `false`.
    pub image_builds_local: bool,
    /// Managed services (PostgreSQL, Redis, MariaDB, …) can be provisioned on
    /// this host. Requires a local Docker daemon.
    pub managed_services: bool,
    /// Backups can be produced from services running on this host.
    /// Remote backups of worker-node services are reported separately in
    /// [`backups_remote`][Self::backups_remote].
    pub backups_local: bool,
    /// Backups of services on worker nodes can be orchestrated, scheduled and
    /// retained by this process. `true` when the backup scheduler is
    /// configured and worker credentials are present, regardless of profile.
    pub backups_remote: bool,
    /// The standalone sandbox API is served and sandboxes can run on some
    /// node (ADR 063). `true` in both profiles: on a control plane they run
    /// on worker nodes only, and a create with no usable worker answers the
    /// worker-node-required problem pointing at Settings → Nodes.
    pub sandboxes: bool,
    /// Sandboxes, AI agent runs and application workspaces can run on this
    /// host itself. Requires local workloads (and so a local Docker daemon);
    /// `false` in the `control-plane` profile, where the control plane's own
    /// node takes no sandboxes (ADR 063).
    #[serde(default)]
    pub sandboxes_local: bool,
    /// Managed key-value store is registered and reachable.
    pub kv: bool,
    /// Workload importers (Compose, Coolify, Dokploy, Portainer, Kamal,
    /// CapRover) are available. Requires a local Docker daemon to run importer
    /// containers.
    pub imports: bool,
    /// Structured log aggregation, search and tailing is active.
    pub log_aggregation: bool,
    /// Container image vulnerability scanning is available. Requires a local
    /// Docker daemon to pull and scan images.
    pub vulnerability_scanning: bool,
}

impl PlatformFeatures {
    pub fn with_stateless_mode(mut self, stateless: bool) -> Self {
        self.stateless = stateless;
        self.persistent_workspaces = !stateless;
        self
    }

    /// A fully-capable single-binary process: every subsystem enabled.
    ///
    /// `docker` is supplied by the caller because only the serve bootstrap
    /// has pinged the daemon at startup and knows whether it answered.
    pub fn full(docker: bool) -> Self {
        Self {
            stateless: false,
            persistent_workspaces: true,
            profile: temps_core::PROFILE_FULL.to_string(),
            docker,
            deployments_local: true,
            image_builds_local: true,
            managed_services: true,
            backups_local: true,
            backups_remote: true,
            sandboxes: true,
            sandboxes_local: true,
            kv: true,
            imports: true,
            log_aggregation: true,
            vulnerability_scanning: true,
        }
    }

    /// A hosted control-plane process: console, API, observability and remote
    /// orchestration only. Local workloads run on worker nodes.
    ///
    /// The caller must supply truthful values for every parameter — do NOT
    /// pass `true` unless the corresponding service is registered, reachable,
    /// and confirmed to be operational:
    ///
    /// - `docker`: a Docker daemon answered a ping at startup (available for
    ///   diagnostics, but no workloads are placed here).
    /// - `backups_remote`: the backup scheduler is configured and worker-node
    ///   credentials are present.
    /// - `kv`: a key-value store is registered and reachable.
    /// - `log_aggregation`: a log-aggregation sink is registered and active.
    pub fn control_plane(
        docker: bool,
        backups_remote: bool,
        kv: bool,
        log_aggregation: bool,
    ) -> Self {
        Self {
            stateless: false,
            persistent_workspaces: true,
            profile: temps_core::PROFILE_CONTROL_PLANE.to_string(),
            docker,
            // Local workloads are definitionally absent in this profile.
            deployments_local: false,
            image_builds_local: false,
            managed_services: false,
            backups_local: false,
            sandboxes_local: false,
            imports: false,
            // Served in every profile; on a control plane sandboxes are
            // placed on worker nodes only (ADR 063).
            sandboxes: true,
            vulnerability_scanning: false,
            // Caller-supplied: genuinely varies across CP deployments.
            backups_remote,
            kv,
            log_aggregation,
        }
    }
}

/// How the request asking reached this server.
///
/// It describes that one request, not the instance: the same server can be
/// opened through Cloudflare on one hostname and serve other domains with
/// its own certificates. It never decides whether a domain can be added;
/// which ways a domain can get HTTPS is judged per domain by
/// `GET /ingress/certificate-methods?domain=`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum ServerMode {
    /// Opened through a loopback or private address
    Local,
    /// Direct public IP access
    Direct,
    /// Behind NAT (Network Address Translation)
    Nat,
    /// The request came through Cloudflare's edge (it carried `cf-ray` or
    /// `cf-connecting-ip`): a Cloudflare Tunnel or Cloudflare's proxy in
    /// front of the console's hostname. Says nothing about other hostnames.
    CloudflareTunnel,
}

impl std::fmt::Display for ServerMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServerMode::Local => write!(f, "local"),
            ServerMode::Direct => write!(f, "direct"),
            ServerMode::Nat => write!(f, "nat"),
            ServerMode::CloudflareTunnel => write!(f, "cloudflare_tunnel"),
        }
    }
}

/// Response containing information about how the service is being accessed
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ServiceAccessInfo {
    /// How this request reached the server: "local", "direct", "nat", or
    /// "cloudflare_tunnel" (it came through Cloudflare's edge). Describes
    /// this request only, never which domains can be added.
    pub access_mode: String,

    /// Server's public IP address (always returned if available)
    pub public_ip: Option<String>,

    /// Server's private/local IP address (always returned if available)
    pub private_ip: Option<String>,

    /// Always `true`: a domain can be added however this request reached
    /// the server, and the server never refused one by access mode. How a
    /// domain gets HTTPS (a tunnel covering it, HTTP-01, DNS-01) is judged
    /// per domain by `GET /ingress/certificate-methods?domain=`. Kept for
    /// older clients.
    pub can_create_domains: bool,

    /// Always `null`; kept for older clients. See `can_create_domains`.
    pub domain_creation_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_constructor_sets_all_fields_true_except_docker_arg() {
        let features = PlatformFeatures::full(true);
        assert_eq!(features.profile, temps_core::PROFILE_FULL);
        assert!(features.docker);
        assert!(features.deployments_local);
        assert!(features.image_builds_local);
        assert!(features.managed_services);
        assert!(features.backups_local);
        assert!(features.backups_remote);
        assert!(features.sandboxes);
        assert!(features.sandboxes_local);
        assert!(features.kv);
        assert!(features.imports);
        assert!(features.log_aggregation);
        assert!(features.vulnerability_scanning);
    }

    #[test]
    fn full_constructor_reflects_docker_false() {
        let features = PlatformFeatures::full(false);
        assert!(!features.docker);
        // other fields are still true (docker-dependent ones could be false but
        // the full() constructor is honest about what the profile *supports*;
        // it is the caller's responsibility to call control_plane() instead if
        // docker is required for a subsystem and is absent)
        assert!(features.deployments_local);
    }

    #[test]
    fn control_plane_constructor_sets_local_workload_fields_false() {
        let features = PlatformFeatures::control_plane(false, false, false, false);
        assert_eq!(features.profile, temps_core::PROFILE_CONTROL_PLANE);
        assert!(!features.docker);
        assert!(!features.deployments_local);
        assert!(!features.image_builds_local);
        assert!(!features.managed_services);
        assert!(!features.backups_local);
        assert!(!features.sandboxes_local);
        assert!(!features.imports);
        assert!(!features.vulnerability_scanning);
    }

    #[test]
    fn control_plane_serves_sandboxes_on_worker_nodes_only() {
        // ADR 063: the API is there (sandboxes run on workers), the control
        // plane's own host runs none.
        let features = PlatformFeatures::control_plane(false, true, false, true);
        assert!(features.sandboxes);
        assert!(!features.sandboxes_local);
    }

    #[test]
    fn control_plane_constructor_threads_caller_supplied_fields() {
        let features = PlatformFeatures::control_plane(true, true, true, true);
        assert!(features.docker);
        assert!(features.backups_remote);
        assert!(features.kv);
        assert!(features.log_aggregation);
        // local-workload fields are still false
        assert!(!features.deployments_local);
        assert!(!features.managed_services);
    }

    #[test]
    fn platform_features_serialises_all_capability_fields() {
        let features = PlatformFeatures::full(true);
        let json = serde_json::to_value(&features).expect("serialisation must not fail");
        let obj = json.as_object().expect("must be a JSON object");

        let expected_fields = [
            "stateless",
            "persistent_workspaces",
            "profile",
            "docker",
            "deployments_local",
            "image_builds_local",
            "managed_services",
            "backups_local",
            "backups_remote",
            "sandboxes",
            "sandboxes_local",
            "kv",
            "imports",
            "log_aggregation",
            "vulnerability_scanning",
        ];
        for field in &expected_fields {
            assert!(obj.contains_key(*field), "missing field: {field}");
        }
        assert_eq!(
            obj.len(),
            expected_fields.len(),
            "unexpected extra or missing fields: {obj:?}"
        );
    }
}
