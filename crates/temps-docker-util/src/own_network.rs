// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The network a helper container needs to reach what this process reaches.
//!
//! A helper that dumps or restores the control plane's database is given the
//! address this process connects to. On a native install the host's network
//! serves that address, loopback included. When this process itself runs in a
//! container the host's network does not: the address is usually a container
//! name only that container's networks resolve, and its loopback is not the
//! host's. A helper that joins this container's network namespace sees exactly
//! what this process sees, whichever networks that is.

use bollard::errors::Error as DockerError;
use bollard::query_parameters::InspectContainerOptions;
use bollard::Docker;

use crate::error::DockerUtilError;

/// The host's own network, which is this process's network on a native install.
const HOST_NETWORK_MODE: &str = "host";

/// The `network_mode` that gives a helper container this process's view of the
/// network.
///
/// `host`, unless this process runs in a container of the daemon behind
/// `docker`; then the helper joins that container's network namespace.
pub async fn helper_network_mode(docker: &Docker) -> Result<String, DockerUtilError> {
    // Only Linux has this file, and only Linux processes run in a container
    // that a Linux daemon can share the network of.
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    match container_id_from_mountinfo(&mountinfo) {
        Some(container) => network_mode_sharing(docker, &container).await,
        None => Ok(HOST_NETWORK_MODE.to_string()),
    }
}

/// The `network_mode` that shares the network of `container`.
async fn network_mode_sharing(docker: &Docker, container: &str) -> Result<String, DockerUtilError> {
    let inspected = match docker
        .inspect_container(container, None::<InspectContainerOptions>)
        .await
    {
        Ok(inspected) => inspected,
        // This process's container belongs to another daemon (a remote
        // `DOCKER_HOST`, Docker in Docker), so there is no network to join.
        Err(DockerError::DockerResponseServerError {
            status_code: 404, ..
        }) => return Ok(HOST_NETWORK_MODE.to_string()),
        Err(source) => {
            return Err(DockerUtilError::OwnContainerInspect {
                container: container.to_string(),
                source,
            })
        }
    };
    let own_mode = inspected.host_config.and_then(|host| host.network_mode);
    Ok(match own_mode {
        // Already somebody else's network: join that one directly.
        Some(mode) if mode == HOST_NETWORK_MODE || mode.starts_with("container:") => mode,
        _ => format!("container:{container}"),
    })
}

/// The ID of the container this process runs in, or `None` outside one.
///
/// Docker mounts three files of a container's own directory at fixed `/etc`
/// paths. Only those identify it: any other mount (a bind of another
/// container's log directory, say) can have a root under some
/// `/containers/<id>/` too. All that are present must agree.
fn container_id_from_mountinfo(mountinfo: &str) -> Option<String> {
    const IDENTITY_FILES: [&str; 3] = ["hostname", "hosts", "resolv.conf"];
    let mut found: Option<&str> = None;
    for line in mountinfo.lines() {
        // Field 4 is the root of the mount within its filesystem, field 5
        // where it is mounted.
        let mut fields = line.split_whitespace().skip(3);
        let (Some(root), Some(mount_point)) = (fields.next(), fields.next()) else {
            continue;
        };
        let Some(file) = mount_point.strip_prefix("/etc/") else {
            continue;
        };
        if !IDENTITY_FILES.contains(&file) {
            continue;
        }
        let Some((_, in_containers)) = root.rsplit_once("/containers/") else {
            continue;
        };
        let Some((id, root_file)) = in_containers.split_once('/') else {
            continue;
        };
        let is_container_id = id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !is_container_id || root_file != file {
            continue;
        }
        match found {
            Some(previous) if previous != id => return None,
            _ => found = Some(id),
        }
    }
    found.map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pull::{pull_image, PullSpec};
    use crate::test_support::{docker_or_skip, remove_container, unique_name, TEST_IMAGE};
    use bollard::models::{ContainerCreateBody, HostConfig, NetworkCreateRequest};
    use bollard::query_parameters::{CreateContainerOptionsBuilder, StartContainerOptions};

    fn id(digit: char) -> String {
        digit.to_string().repeat(64)
    }

    fn mount(root: &str, mount_point: &str) -> String {
        format!("100 90 254:1 {root} {mount_point} rw,relatime - ext4 /dev/vda1 rw\n")
    }

    fn identity_mount(id: &str, file: &str) -> String {
        mount(
            &format!("/var/lib/docker/containers/{id}/{file}"),
            &format!("/etc/{file}"),
        )
    }

    #[test]
    fn a_container_is_identified_by_its_own_etc_files() {
        let mine = id('a');
        for prefix in ["/docker/containers", "/var/lib/docker/containers"] {
            let mountinfo: String = ["hostname", "hosts", "resolv.conf"]
                .iter()
                .map(|file| mount(&format!("{prefix}/{mine}/{file}"), &format!("/etc/{file}")))
                .collect();
            assert_eq!(
                container_id_from_mountinfo(&mountinfo).as_deref(),
                Some(mine.as_str())
            );
        }
    }

    #[test]
    fn a_host_is_not_a_container() {
        assert_eq!(container_id_from_mountinfo(""), None);
        assert_eq!(container_id_from_mountinfo("not mountinfo\n\n1 2\n"), None);
        assert_eq!(container_id_from_mountinfo(&mount("/", "/")), None);
        // Bind-mounted over, but not from a container's directory.
        assert_eq!(
            container_id_from_mountinfo(&mount("/srv/hosts", "/etc/hosts")),
            None
        );
    }

    /// A host that mounts another container's directory is not that container,
    /// and neither is a container that mounts one of another's files.
    #[test]
    fn another_containers_directory_does_not_identify_this_one() {
        let other = id('b');
        assert_eq!(
            container_id_from_mountinfo(&mount(
                &format!("/var/lib/docker/containers/{other}"),
                "/logs"
            )),
            None
        );
        assert_eq!(
            container_id_from_mountinfo(&mount(
                &format!("/var/lib/docker/containers/{other}/hostname"),
                "/etc/hosts"
            )),
            None
        );
        let disagreeing = identity_mount(&id('a'), "hostname") + &identity_mount(&other, "hosts");
        assert_eq!(container_id_from_mountinfo(&disagreeing), None);
    }

    #[test]
    fn only_a_full_container_id_counts() {
        assert_eq!(
            container_id_from_mountinfo(&identity_mount("abc123", "hosts")),
            None
        );
        assert_eq!(
            container_id_from_mountinfo(&identity_mount(&id('z'), "hosts")),
            None
        );
    }

    #[tokio::test]
    async fn a_daemon_failure_names_the_container() {
        let docker =
            Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
                .expect("building the client does not connect");
        let error = network_mode_sharing(&docker, "temps-self")
            .await
            .expect_err("no daemon answers on that port");
        assert!(error.to_string().contains("temps-self"), "{error}");
        assert!(
            matches!(error, DockerUtilError::OwnContainerInspect { .. }),
            "{error:?}"
        );
    }

    /// A container created with `network_mode`, running `cmd`, kept after it
    /// exits so its exit code can be read.
    async fn start(docker: &Docker, name: &str, network_mode: &str, cmd: &[&str]) {
        docker
            .create_container(
                Some(CreateContainerOptionsBuilder::new().name(name).build()),
                ContainerCreateBody {
                    image: Some(TEST_IMAGE.to_string()),
                    cmd: Some(cmd.iter().map(ToString::to_string).collect()),
                    host_config: Some(HostConfig {
                        network_mode: Some(network_mode.to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("create the test container");
        docker
            .start_container(name, None::<StartContainerOptions>)
            .await
            .expect("start the test container");
    }

    async fn exit_code(docker: &Docker, name: &str) -> i64 {
        for _ in 0..120 {
            let state = docker
                .inspect_container(name, None::<InspectContainerOptions>)
                .await
                .expect("inspect the test container")
                .state
                .expect("a container has a state");
            if state.running == Some(false) {
                return state.exit_code.expect("an exited container has a code");
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        panic!("{name} never exited");
    }

    /// The bug this module exists for: with Temps in a container on a
    /// user-defined network, a host-network helper cannot reach a database by
    /// the name Temps reaches it by. One sharing Temps' network can.
    #[tokio::test]
    async fn a_helper_reaches_what_the_container_it_shares_reaches() {
        let Some(docker) = docker_or_skip("a_helper_reaches_what_the_container_it_shares").await
        else {
            return;
        };
        pull_image(&docker, PullSpec::new(TEST_IMAGE))
            .await
            .expect("pull the test image");
        let network = unique_name("own-net");
        let (database, temps) = (unique_name("db"), unique_name("self"));
        let (on_host, sharing) = (unique_name("host-helper"), unique_name("own-helper"));

        // In a task, so a failed step still reaches the cleanup below.
        let steps = tokio::spawn({
            let docker = docker.clone();
            let (network, database, temps) = (network.clone(), database.clone(), temps.clone());
            let (on_host, sharing) = (on_host.clone(), sharing.clone());
            async move {
                docker
                    .create_network(NetworkCreateRequest {
                        name: network.clone(),
                        ..Default::default()
                    })
                    .await
                    .expect("create the test network");
                let serve = "echo ok > /tmp/index.html && exec httpd -f -p 5432 -h /tmp";
                start(&docker, &database, &network, &["sh", "-c", serve]).await;
                start(&docker, &temps, &network, &["sleep", "300"]).await;

                let mode = network_mode_sharing(&docker, &temps).await.expect("mode");
                let url = format!("http://{database}:5432/");
                let fetch = format!(
                    "for i in 1 2 3 4 5 6 7 8 9 10; do wget -q -T 2 -O - {url} && exit 0; sleep 0.5; done; exit 1"
                );
                start(&docker, &on_host, "host", &["sh", "-c", &fetch]).await;
                start(&docker, &sharing, &mode, &["sh", "-c", &fetch]).await;
                (
                    mode,
                    exit_code(&docker, &on_host).await,
                    exit_code(&docker, &sharing).await,
                    // What a container that shares a network already resolves to.
                    network_mode_sharing(&docker, &sharing).await.expect("mode"),
                    network_mode_sharing(&docker, &on_host).await.expect("mode"),
                )
            }
        })
        .await;
        for name in [&sharing, &on_host, &temps, &database] {
            remove_container(&docker, name).await;
        }
        let _ = docker.remove_network(&network).await;

        let (mode, host_code, sharing_code, of_sharing, of_host) = steps.expect("test steps");
        assert_eq!(mode, format!("container:{temps}"));
        assert_ne!(
            host_code, 0,
            "the host's network should not know the database's name"
        );
        assert_eq!(sharing_code, 0, "the helper should reach the database");
        assert!(of_sharing.starts_with("container:"), "{of_sharing}");
        assert!(!of_sharing.ends_with(&sharing), "{of_sharing}");
        assert_eq!(of_host, "host");
    }

    #[tokio::test]
    async fn a_container_of_another_daemon_leaves_the_host_network() {
        let Some(docker) = docker_or_skip("a_container_of_another_daemon").await else {
            return;
        };
        let mode = network_mode_sharing(&docker, &unique_name("absent"))
            .await
            .expect("an unknown container is not an error");
        assert_eq!(mode, "host");
    }
}
