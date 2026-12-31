// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a managed service's container may do.
//!
//! Every managed service runs with `no-new-privileges` and a PID limit. The
//! images Temps starts by default also give up every Linux capability they do
//! not use: each was started, used, restarted and stopped with [`KEPT`] and
//! nothing else. An operator can choose another image for a service, and Temps
//! cannot know what that one needs, so it keeps Docker's default set.

use bollard::models::HostConfig;

/// What the images need: to own their data directory, to become their service
/// user, for Docker's init (still root) to pass the stop signal on to that
/// user's process, and, for Redis, `setpriv`, which gives up the rest.
const KEPT: [&str; 7] = [
    "CHOWN",
    "DAC_OVERRIDE",
    "FOWNER",
    "KILL",
    "SETGID",
    "SETPCAP",
    "SETUID",
];

/// The PID limit of a service whose creator sets none. It stops a runaway
/// process, not a busy server: MongoDB and MariaDB use a thread, and
/// PostgreSQL a process, for each connection.
const PIDS_LIMIT: i64 = 4096;

/// The repositories tested with [`KEPT`], as Docker Hub and their registry
/// name them.
const TESTED: [&str; 15] = [
    "dxflrs/garage",
    "ghcr.io/gotempsh/mariadb-walg",
    "ghcr.io/gotempsh/redis-walg",
    "gotempsh/mongodb-walg",
    "gotempsh/pgvector-walg",
    "gotempsh/postgres-ha",
    "gotempsh/postgres-walg",
    "gotempsh/redis-walg",
    "gotempsh/timescaledb-walg",
    "mariadb",
    "mongo",
    "postgres",
    "redis",
    "rustfs/rustfs",
    "timescale/timescaledb-ha",
];

/// The repository of an image reference, as [`TESTED`] writes it: without
/// tag, digest and the names Docker Hub may be given.
fn repository(image: &str) -> &str {
    let name = image.split('@').next().unwrap_or(image);
    // A `:` before the last `/` is a registry's port.
    let name = match name.rsplit_once(':') {
        Some((name, tag)) if !tag.contains('/') => name,
        _ => name,
    };
    let name = ["docker.io/", "index.docker.io/"]
        .iter()
        .find_map(|hub| name.strip_prefix(hub))
        .unwrap_or(name);
    name.strip_prefix("library/").unwrap_or(name)
}

/// Limit what a managed service's container may do, before it is created.
/// An existing container is not changed: these settings are fixed when it is
/// created, and nothing recreates one to apply them.
pub fn limit_service_privileges(image: &str, host: &mut HostConfig) {
    host.security_opt = Some(vec!["no-new-privileges:true".to_string()]);
    host.pids_limit.get_or_insert(PIDS_LIMIT);
    if TESTED.contains(&repository(image)) {
        host.cap_drop = Some(vec!["ALL".to_string()]);
        host.cap_add = Some(KEPT.map(str::to_string).to_vec());
    }
}

/// Whether the capabilities `host` adds are only those [`limit_service_privileges`]
/// gives `image`, so that building the request again loses none.
pub fn adds_only_service_capabilities(image: &str, host: &HostConfig) -> bool {
    let mut limited = HostConfig::default();
    limit_service_privileges(image, &mut limited);
    host.cap_add.as_ref().is_none_or(Vec::is_empty) || host.cap_add == limited.cap_add
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limited(image: &str) -> HostConfig {
        let mut host = HostConfig::default();
        limit_service_privileges(image, &mut host);
        assert_eq!(
            host.security_opt,
            Some(vec!["no-new-privileges:true".to_string()])
        );
        host
    }

    #[test]
    fn a_tested_image_keeps_only_what_it_uses() {
        for image in [
            "gotempsh/postgres-walg:18-bookworm",
            "docker.io/gotempsh/postgres-walg:18-bookworm",
            "ghcr.io/gotempsh/redis-walg@sha256:0f1e",
            "mongo:7",
            "library/mongo",
            "index.docker.io/library/mongo:7@sha256:0f1e",
        ] {
            let host = limited(image);
            assert_eq!(host.cap_drop, Some(vec!["ALL".to_string()]), "{image}");
            assert_eq!(host.cap_add.unwrap(), KEPT, "{image}");
        }
    }

    #[test]
    fn a_capability_of_its_own_is_told_apart() {
        let mut host = limited("mongo:7");
        assert!(adds_only_service_capabilities("mongo:7", &host));
        assert!(!adds_only_service_capabilities("example/mongo:7", &host));
        host.cap_add.as_mut().unwrap().push("NET_ADMIN".to_string());
        assert!(!adds_only_service_capabilities("mongo:7", &host));
        assert!(adds_only_service_capabilities(
            "example/mongo:7",
            &HostConfig::default()
        ));
    }

    #[test]
    fn a_pid_limit_the_engine_chose_stays() {
        let mut host = HostConfig {
            pids_limit: Some(512),
            ..Default::default()
        };
        limit_service_privileges("mongo:7", &mut host);
        assert_eq!(host.pids_limit, Some(512));
        assert_eq!(limited("mongo:7").pids_limit, Some(PIDS_LIMIT));
    }

    #[test]
    fn an_image_nobody_tested_keeps_the_default_set() {
        for image in [
            "example/postgres-walg:18",
            "registry.example.com/mongo:7",
            "registry.example.com:5000/mongo",
            "localhost/library/mongo",
            "mongo-express:1",
            "sha256:0f1e",
        ] {
            let host = limited(image);
            assert_eq!((host.cap_drop, host.cap_add), (None, None), "{image}");
        }
    }
}
