// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The data network against a real Docker daemon: a sandbox reaches its
//! project's storage over plain HTTP, with an HTTP proxy configured, once the
//! storage container is on its data network and listed in `NO_PROXY`.

use super::*;
use bollard::exec::StartExecResults;
use bollard::models::{ContainerCreateBody, ExecConfig, HostConfig};
use bollard::query_parameters::{CreateContainerOptionsBuilder, RemoveContainerOptions};
use bollard::Docker;
use futures::StreamExt;
use temps_sandbox_providers::docker::{DockerSandboxConfig, DockerSandboxProvider};
use temps_sandbox_providers::{SandboxBackend, SandboxHandle, SandboxProvider};

/// Small local images with a Python whose `urllib` honours `http_proxy` and
/// `no_proxy`, as S3 SDKs and `curl` do. The test skips when none is present
/// rather than pulling one.
const CLIENT_IMAGES: [&str; 4] = [
    "python:3.13-alpine",
    "python:3.12-alpine",
    "python:3-alpine",
    "python:3.13-slim",
];

/// Port the stand-in storage serves on, as the S3 engines do.
const STORAGE_PORT: u16 = 9000;

/// Where the sandbox's egress proxy would be: nothing listens there, so a
/// request sent through the proxy fails.
const DEAD_PROXY: &str = "http://127.0.0.1:9";

/// Run a GET for `url` in `container` with `environment`; `Ok(body)` when it
/// answered 200, `Err(output)` otherwise.
async fn fetch_in(
    docker: &Docker,
    container: &str,
    url: &str,
    environment: &HashMap<String, String>,
) -> Result<String, String> {
    let script = format!(
        "import sys, urllib.request\n\
         try:\n    \
             sys.stdout.write(urllib.request.urlopen('{url}', timeout=5).read().decode())\n\
         except Exception as error:\n    \
             sys.stdout.write('FAILED: %r' % (error,)); sys.exit(1)\n"
    );
    let exec = docker
        .create_exec(
            container,
            ExecConfig {
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                env: Some(
                    environment
                        .iter()
                        .map(|(key, value)| format!("{key}={value}"))
                        .collect(),
                ),
                cmd: Some(vec!["python3".into(), "-c".into(), script]),
                ..Default::default()
            },
        )
        .await
        .map_err(|error| format!("create exec: {error}"))?;
    let mut text = String::new();
    if let StartExecResults::Attached { mut output, .. } =
        docker
            .start_exec(&exec.id, None)
            .await
            .map_err(|error| format!("start exec: {error}"))?
    {
        while let Some(Ok(chunk)) = output.next().await {
            text.push_str(&chunk.to_string());
        }
    }
    let exit = docker
        .inspect_exec(&exec.id)
        .await
        .map_err(|error| format!("inspect exec: {error}"))?
        .exit_code;
    if exit == Some(0) {
        Ok(text)
    } else {
        Err(text)
    }
}

/// The reported case end to end: a storage container that starts off the
/// sandbox's data network is unreachable; once the provider puts it on the
/// network, a client that honours `HTTP_PROXY` still cannot reach it through
/// the proxy, and reads the object once the issued `NO_PROXY` lists it.
/// Creates its own containers and network only and removes them whatever
/// happens. Skips without Docker or a small Python image.
#[tokio::test]
async fn a_sandbox_reads_from_its_projects_storage_past_its_http_proxy() {
    let Ok(docker) = Docker::connect_with_local_defaults() else {
        println!("Docker not available, skipping");
        return;
    };
    if docker.ping().await.is_err() {
        println!("Docker not responding, skipping");
        return;
    }
    let mut image = None;
    for candidate in CLIENT_IMAGES {
        if docker.inspect_image(candidate).await.is_ok() {
            image = Some(candidate);
            break;
        }
    }
    let Some(image) = image else {
        println!("No small Python image present locally, skipping");
        return;
    };
    let docker = Arc::new(docker);
    let suffix = format!("{:016x}", rand::random::<u64>());
    let public_id = format!("sbx_{suffix}");
    let network = sandbox_data_network_name(&public_id).expect("network name");
    let sandbox = format!("temps-sandbox-test-{suffix}");
    let storage = format!("rustfs-test-{suffix}");

    let outcome = tokio::spawn({
        let (docker, network, sandbox, storage) = (
            docker.clone(),
            network.clone(),
            sandbox.clone(),
            storage.clone(),
        );
        async move {
            let create = |name: &str, cmd: Vec<String>| {
                docker.create_container(
                    Some(CreateContainerOptionsBuilder::new().name(name).build()),
                    ContainerCreateBody {
                        image: Some(image.to_string()),
                        cmd: Some(cmd),
                        host_config: Some(HostConfig::default()),
                        ..Default::default()
                    },
                )
            };
            create(
                &storage,
                vec![
                    "sh".into(),
                    "-c".into(),
                    format!(
                        "mkdir -p /srv && printf stored-object > /srv/object && cd /srv \
                         && exec python3 -m http.server {STORAGE_PORT}"
                    ),
                ],
            )
            .await
            .expect("create the storage");
            docker
                .start_container(&storage, None)
                .await
                .expect("start the storage");
            let sandbox_id = create(&sandbox, vec!["sleep".into(), "300".into()])
                .await
                .expect("create the sandbox")
                .id;
            docker
                .start_container(&sandbox, None)
                .await
                .expect("start the sandbox");

            let url = format!("http://{storage}:{STORAGE_PORT}/object");
            let mut issued = HashMap::from([
                ("HTTP_PROXY".to_string(), DEAD_PROXY.to_string()),
                ("http_proxy".to_string(), DEAD_PROXY.to_string()),
                ("NO_PROXY".to_string(), SANDBOX_NO_PROXY.to_string()),
                ("no_proxy".to_string(), SANDBOX_NO_PROXY.to_string()),
            ]);
            let through_proxy = issued.clone();
            bypass_proxy_for_data_services(&mut issued, std::slice::from_ref(&storage));

            // Off the data network the storage host does not resolve.
            let before = fetch_in(&docker, &sandbox, &url, &issued).await;
            assert!(before.is_err(), "reached before joining: {before:?}");

            let provider =
                DockerSandboxProvider::new(docker.clone(), DockerSandboxConfig::default());
            let handle = SandboxHandle {
                node_id: None,
                sandbox_id,
                sandbox_name: sandbox.clone(),
                work_dir: PathBuf::from("/workspace"),
                backend: SandboxBackend::Docker,
                image: image.to_string(),
                conditions: Vec::new(),
            };
            provider
                .configure_application_network(&handle, &network, std::slice::from_ref(&storage))
                .await
                .expect("join the storage to the data network");

            // The storage may still be starting: retry for a while.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let read = loop {
                match fetch_in(&docker, &sandbox, &url, &issued).await {
                    Ok(body) => break Ok(body),
                    Err(output) if std::time::Instant::now() >= deadline => break Err(output),
                    Err(_) => tokio::time::sleep(std::time::Duration::from_millis(500)).await,
                }
            };
            assert_eq!(read.as_deref(), Ok("stored-object"));

            // Without the storage in NO_PROXY the request goes to the proxy.
            let proxied = fetch_in(&docker, &sandbox, &url, &through_proxy).await;
            assert!(
                proxied.is_err(),
                "bypassed the proxy without NO_PROXY: {proxied:?}"
            );
        }
    })
    .await;

    // Only what this test created, whatever the assertions said.
    for container in [&sandbox, &storage] {
        let _ = docker
            .remove_container(
                container,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;
    }
    let _ = docker.remove_network(&network).await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic.into_panic());
    }
}
