// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use once_cell::sync::Lazy;

pub const DOCKER_LABEL_PREFIX: &str = "temps.";

/// The control plane's node id. It has no `nodes` row; every node-keyed
/// table and API uses `0` for it (ADR-107 D1).
pub const CONTROL_PLANE_NODE_ID: i32 = 0;

/// How long the proxy keeps a visitor's or request session's database id
/// cached after resolving it from its cookie. For up to this long after a
/// visitor is deleted, the proxy can still write request logs carrying its
/// id; a person deletion purges the replica once more after it (ADR-126 D3).
pub const PROXY_ID_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(3600);

/// What [`NETWORK_NAME`] is when `TEMPS_NETWORK_NAME` is not set.
pub const DEFAULT_APP_NETWORK_NAME: &str = "temps-app-network";

/// Docker network name - configurable via TEMPS_NETWORK_NAME environment variable
/// Defaults to [`DEFAULT_APP_NETWORK_NAME`] if not set
#[allow(
    clippy::disallowed_methods,
    reason = "legacy runtime env config; follow-up: move to a DB-backed setting (P0.7 follow-up). TEMPS_NETWORK_NAME"
)]
pub static NETWORK_NAME: Lazy<String> = Lazy::new(|| {
    std::env::var("TEMPS_NETWORK_NAME").unwrap_or_else(|_| DEFAULT_APP_NETWORK_NAME.to_string())
});

/// Deprecated compatibility view of [`crate::ExecutionEnvironment`].
///
/// New code must receive an immutable [`crate::RuntimeContext`] or
/// [`crate::ExecutionEnvironment`] from the composition root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeploymentMode {
    /// Baremetal mode: Use localhost and exposed host ports for service communication
    Baremetal,
    /// Docker mode: Use container names and internal ports for service communication
    Docker,
}

impl DeploymentMode {
    /// Return the execution environment cached during process startup.
    pub fn current() -> Self {
        match crate::runtime::execution_environment_compatibility() {
            crate::ExecutionEnvironment::Host => DeploymentMode::Baremetal,
            crate::ExecutionEnvironment::Docker => DeploymentMode::Docker,
        }
    }

    /// Check if running in Docker mode
    pub fn is_docker() -> bool {
        Self::current() == DeploymentMode::Docker
    }

    /// Check if running in Baremetal mode
    pub fn is_baremetal() -> bool {
        Self::current() == DeploymentMode::Baremetal
    }

    /// Get the effective host and port for accessing a container
    ///
    /// In Docker mode: Returns (container_name, container_port) for container-to-container communication
    /// In Baremetal mode: Returns ("127.0.0.1", host_port) for host-based access (IPv4 to avoid IPv6 issues)
    ///
    /// # Arguments
    /// * `container_name` - The Docker container name
    /// * `container_port` - The internal container port (e.g., 3000, 8080)
    /// * `host_port` - The exposed host port for baremetal access
    ///
    /// # Returns
    /// A tuple of (host, port) appropriate for the current deployment mode
    pub fn get_effective_host_port(
        container_name: &str,
        container_port: u16,
        host_port: u16,
    ) -> (String, u16) {
        let endpoint = crate::RuntimeContext::for_environment(
            crate::runtime::execution_environment_compatibility(),
        )
        .resolve_service_endpoint(
            container_name,
            crate::ServiceEndpointScheme::Http,
            container_port,
            host_port,
        );
        (endpoint.host, endpoint.port)
    }

    /// Build a URL for accessing a container based on deployment mode
    ///
    /// In Docker mode: Returns http://{container_name}:{container_port}{path}
    /// In Baremetal mode: Returns http://localhost:{host_port}{path}
    ///
    /// # Arguments
    /// * `container_name` - The Docker container name
    /// * `container_port` - The internal container port
    /// * `host_port` - The exposed host port for baremetal access
    /// * `path` - Optional path to append (should start with '/')
    pub fn build_container_url(
        container_name: &str,
        container_port: u16,
        host_port: u16,
        path: Option<&str>,
    ) -> String {
        let (host, port) = Self::get_effective_host_port(container_name, container_port, host_port);
        format!("http://{}:{}{}", host, port, path.unwrap_or(""))
    }
}

impl std::fmt::Display for DeploymentMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeploymentMode::Baremetal => write!(f, "baremetal"),
            DeploymentMode::Docker => write!(f, "docker"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_uninitialized_compatibility_mode_is_baremetal() {
        let mode = DeploymentMode::current();
        assert_eq!(mode, DeploymentMode::Baremetal);
        assert!(DeploymentMode::is_baremetal());
        assert!(!DeploymentMode::is_docker());
    }

    #[test]
    fn test_deployment_mode_display() {
        assert_eq!(format!("{}", DeploymentMode::Baremetal), "baremetal");
        assert_eq!(format!("{}", DeploymentMode::Docker), "docker");
    }

    #[test]
    fn test_deployment_mode_equality() {
        assert_eq!(DeploymentMode::Baremetal, DeploymentMode::Baremetal);
        assert_eq!(DeploymentMode::Docker, DeploymentMode::Docker);
        assert_ne!(DeploymentMode::Baremetal, DeploymentMode::Docker);
    }

    #[test]
    fn test_deployment_mode_clone() {
        let mode = DeploymentMode::Docker;
        let cloned = mode;
        assert_eq!(mode, cloned);
    }

    #[test]
    fn test_deployment_mode_debug() {
        assert_eq!(format!("{:?}", DeploymentMode::Baremetal), "Baremetal");
        assert_eq!(format!("{:?}", DeploymentMode::Docker), "Docker");
    }

    #[test]
    fn test_get_effective_host_port_baremetal() {
        let (host, port) = DeploymentMode::get_effective_host_port("my-container", 3000, 49152);
        assert_eq!(host, "127.0.0.1"); // IPv4 to avoid IPv6 resolution issues
        assert_eq!(port, 49152);
    }

    #[test]
    fn test_build_container_url_baremetal() {
        let url = DeploymentMode::build_container_url("my-container", 3000, 49152, Some("/health"));
        assert_eq!(url, "http://127.0.0.1:49152/health");

        let url_no_path = DeploymentMode::build_container_url("my-container", 3000, 49152, None);
        assert_eq!(url_no_path, "http://127.0.0.1:49152");
    }
}
