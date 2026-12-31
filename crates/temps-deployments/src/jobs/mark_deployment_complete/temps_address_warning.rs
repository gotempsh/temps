// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Say in the deploy log when the app was given an address for Temps it
//! cannot reach from inside its container.

use crate::workflow::WorkflowContext;
use temps_deployment_logs::LogLevel;
use tracing::{info, warn};

use super::MarkDeploymentCompleteJob;

/// Whether this deployment started a container on this machine: the only
/// kind that is handed the instance's external URL as it is. A static
/// deployment runs no container, and one on a worker node may be given the
/// control plane's private address in its place.
pub(super) fn runs_a_container_here(context: &WorkflowContext) -> bool {
    let containers = context
        .get_output::<Vec<String>>("deploy_container", "container_ids")
        .ok()
        .flatten()
        .map(|ids| ids.len())
        .or_else(|| {
            context
                .get_output::<String>("deploy_container", "container_id")
                .ok()
                .flatten()
                .map(|_| 1)
        })
        .unwrap_or(0);
    let node_ids = context
        .get_output::<Vec<Option<i32>>>("deploy_container", "node_ids")
        .ok()
        .flatten()
        .unwrap_or_default();
    (0..containers).any(|index| node_ids.get(index).copied().flatten().is_none())
}

impl MarkDeploymentCompleteJob {
    /// When the address this deployment was given to call Temps
    /// (`TEMPS_API_URL`, also where its telemetry and error reports go)
    /// cannot work from inside a container, end the log with why and how to
    /// fix it. Never fails the deploy.
    pub(super) async fn warn_when_temps_is_unreachable_from_the_app(&self) {
        let Some(config_service) = &self.config_service else {
            return;
        };
        let address = match config_service.workload_api_address().await {
            Ok(address) => address,
            Err(error) => {
                warn!(
                    deployment_id = self.deployment_id,
                    %error,
                    "could not tell whether the deployed app can reach Temps"
                );
                return;
            }
        };
        let lines = address.deploy_log_lines();
        if lines.is_empty() {
            return;
        }
        info!(
            deployment_id = self.deployment_id,
            api_url = %address.api_url,
            "deployed app was given an address for Temps it cannot reach"
        );
        if let (Some(log_id), Some(log_service)) = (&self.log_id, &self.log_service) {
            for line in lines {
                if let Err(error) = log_service
                    .append_structured_log(log_id, LogLevel::Warning, line)
                    .await
                {
                    warn!(
                        deployment_id = self.deployment_id,
                        %error,
                        "could not write the Temps address warning to the deploy log"
                    );
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::runs_a_container_here;
    use crate::test_utils::create_test_context;

    #[test]
    fn only_a_container_started_on_this_machine_is_warned_about() {
        // A static deployment starts no container.
        let context = create_test_context("run".to_string(), 1, 1, 1);
        assert!(!runs_a_container_here(&context));

        // One container, no placement recorded: it runs here.
        let mut context = create_test_context("run".to_string(), 1, 1, 1);
        context
            .set_output("deploy_container", "container_id", "c1")
            .unwrap();
        assert!(runs_a_container_here(&context));

        // Every replica on a worker node: those may be given the control
        // plane's private address, so nothing is claimed about them.
        let mut context = create_test_context("run".to_string(), 1, 1, 1);
        context
            .set_output("deploy_container", "container_ids", vec!["c1", "c2"])
            .unwrap();
        context
            .set_output("deploy_container", "node_ids", vec![Some(4), Some(5)])
            .unwrap();
        assert!(!runs_a_container_here(&context));

        // One replica here, one on a worker.
        context
            .set_output("deploy_container", "node_ids", vec![Some(4), None])
            .unwrap();
        assert!(runs_a_container_here(&context));
    }

    /// The bug: with no external URL a deployment was given
    /// `http://localho.st/api`, which inside its container is the container
    /// itself. It is now given the internal URL, and a container created
    /// with a deployment's spec calls it and gets an answer from the host.
    /// A listener on every interface stands in for the Temps proxy, on the
    /// port the server is configured with.
    #[tokio::test]
    async fn without_an_external_url_a_deployment_reaches_temps_from_its_container() {
        use futures::StreamExt;
        use sea_orm::{DatabaseBackend, MockDatabase};
        use std::io::{Read, Write};
        use std::sync::Arc;

        let docker = match bollard::Docker::connect_with_defaults() {
            Ok(docker) if docker.ping().await.is_ok() => docker,
            _ => {
                println!("Docker not available, skipping");
                return;
            }
        };

        // Stand-in for the Temps proxy, on every interface like the proxy.
        let listener = std::net::TcpListener::bind("0.0.0.0:0").expect("bind stand-in API");
        let port = listener.local_addr().expect("address").port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten().take(4) {
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\ntemps-answers",
                );
            }
        });

        // An instance with no external URL, serving on that port.
        let settings = temps_entities::settings::Model {
            id: 1,
            data: temps_config::AppSettings::default().to_json(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![settings]])
            .into_connection();
        let config = temps_config::ConfigService::new(
            Arc::new(
                temps_config::ServerConfig::new(
                    format!("0.0.0.0:{port}"),
                    "postgresql://unused".to_string(),
                    None,
                    None,
                )
                .expect("server config"),
            ),
            Arc::new(db),
        );
        let address = config.workload_api_address().await.expect("address");
        assert!(
            address.deploy_log_lines().is_empty(),
            "the address given to containers must work: {:?}",
            address.problem_reason()
        );

        let image = "busybox:1.36";
        let mut pull = docker.create_image(
            Some(
                bollard::query_parameters::CreateImageOptionsBuilder::default()
                    .from_image(image)
                    .build(),
            ),
            None,
            None,
        );
        while let Some(progress) = pull.next().await {
            if let Err(error) = progress {
                println!("Cannot pull {image}, skipping: {error}");
                return;
            }
        }

        let name = format!("temps-internal-url-test-{}", std::process::id());
        let spec = temps_workload::InstanceSpec {
            owner: temps_workload::WorkloadRef::new(temps_workload::WorkloadKind::Deployment, 1),
            name: name.clone(),
            image: image.to_string(),
            platform: None,
            env: vec![("TEMPS_API_URL".to_string(), address.api_url.clone())],
            secret_files: vec![],
            command: Some(vec![
                "sh".to_string(),
                "-c".to_string(),
                "wget -q -T 10 -O - \"$TEMPS_API_URL/ping\"".to_string(),
            ]),
            entrypoint: None,
            workdir: None,
            user: None,
            ports: vec![],
            restart: temps_workload::RestartPolicy::Never,
            limits: temps_workload::InstanceLimits::default(),
            log_rotation: None,
            labels: Default::default(),
            security: temps_workload::SecurityProfile::Trusted,
            capabilities: vec![],
            read_only_root: None,
        };
        let body = temps_workload_docker::container_create_body(
            &spec,
            &temps_workload::Attachments::default(),
            vec![],
        );
        docker
            .create_container(
                Some(
                    bollard::query_parameters::CreateContainerOptionsBuilder::default()
                        .name(&name)
                        .build(),
                ),
                body,
            )
            .await
            .expect("create container");
        let outcome = async {
            docker
                .start_container(
                    &name,
                    None::<bollard::query_parameters::StartContainerOptions>,
                )
                .await
                .map_err(|e| format!("start: {e}"))?;
            let exit = docker
                .wait_container(
                    &name,
                    None::<bollard::query_parameters::WaitContainerOptions>,
                )
                .next()
                .await;
            let mut logs = docker.logs(
                &name,
                Some(
                    bollard::query_parameters::LogsOptionsBuilder::default()
                        .stdout(true)
                        .stderr(true)
                        .build(),
                ),
            );
            let mut output = String::new();
            while let Some(Ok(chunk)) = logs.next().await {
                output.push_str(&chunk.to_string());
            }
            Ok::<_, String>((exit, output))
        }
        .await;
        let _ = docker
            .remove_container(
                &name,
                Some(
                    bollard::query_parameters::RemoveContainerOptionsBuilder::default()
                        .force(true)
                        .build(),
                ),
            )
            .await;
        let (exit, output) = outcome.expect("run container");
        assert!(
            output.contains("temps-answers"),
            "TEMPS_API_URL={} did not answer from inside the container (exit {exit:?}): {output}",
            address.api_url
        );
    }
}
