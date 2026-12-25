// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::collections::BTreeMap;
use temps_workload::{InstanceLimits, LogRotation, NetworkAttachment, WorkloadKind, WorkloadRef};

fn spec() -> InstanceSpec {
    InstanceSpec {
        owner: WorkloadRef::new(WorkloadKind::Job, 3),
        name: "temps-job-9-a1".into(),
        image: "registry.example.test/app:1".into(),
        platform: None,
        env: vec![("APP_MODE".into(), "worker".into())],
        secret_files: Vec::new(),
        command: Some(vec!["bin/cleanup".into()]),
        entrypoint: None,
        workdir: None,
        user: None,
        ports: Vec::new(),
        restart: temps_workload::RestartPolicy::Never,
        limits: InstanceLimits {
            nano_cpus: Some(500_000_000),
            memory_bytes: Some(256 * 1024 * 1024),
            ..Default::default()
        },
        log_rotation: Some(LogRotation {
            max_size: "10m".into(),
            max_file: 3,
        }),
        labels: BTreeMap::from([("sh.temps.project_id".into(), "4".into())]),
        security: SecurityProfile::Trusted,
        capabilities: Vec::new(),
        read_only_root: None,
    }
}

fn driver() -> AgentApiDriver {
    let remote = RemoteNodeDeployer::new(
        "http://10.233.0.9:3100".into(),
        "token".into(),
        "worker-a".into(),
    )
    .expect("client");
    AgentApiDriver::new(2, "worker-a".into(), Arc::new(remote), None)
}

/// This server's image store: one image, whose ID each look at it takes
/// from `ids` (the last one repeats).
struct OneImage {
    ids: std::sync::Mutex<Vec<&'static str>>,
    tags: std::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl ImageBuilder for OneImage {
    async fn build_image(
        &self,
        _: temps_deployer::BuildRequest,
    ) -> Result<temps_deployer::BuildResult, temps_deployer::BuilderError> {
        unimplemented!("not used")
    }
    async fn build_image_with_callback(
        &self,
        _: temps_deployer::BuildRequestWithCallback,
    ) -> Result<temps_deployer::BuildResult, temps_deployer::BuilderError> {
        unimplemented!("not used")
    }
    async fn import_image(
        &self,
        _: std::path::PathBuf,
        _: &str,
    ) -> Result<String, temps_deployer::BuilderError> {
        unimplemented!("not used")
    }
    async fn tag_image(&self, _: &str, tag: &str) -> Result<(), temps_deployer::BuilderError> {
        self.tags.lock().unwrap().push(tag.to_string());
        Ok(())
    }
    async fn save_image(
        &self,
        _: &str,
        _: &std::path::Path,
    ) -> Result<(), temps_deployer::BuilderError> {
        unimplemented!("not used")
    }
    async fn export_image_stream(
        &self,
        name: &str,
    ) -> Result<temps_deployer::ImageImportStream, temps_deployer::BuilderError> {
        assert!(
            self.tags.lock().unwrap().iter().any(|tag| tag == name),
            "Docker exports by tag, not '{name}'"
        );
        Ok(Box::pin(futures::stream::iter([Ok(bytes::Bytes::from(
            "archive",
        ))])))
    }
    async fn extract_from_image(
        &self,
        _: &str,
        _: &str,
        _: &std::path::Path,
    ) -> Result<(), temps_deployer::BuilderError> {
        unimplemented!("not used")
    }
    async fn list_images(&self) -> Result<Vec<String>, temps_deployer::BuilderError> {
        unimplemented!("not used")
    }
    async fn remove_image(&self, _: &str) -> Result<(), temps_deployer::BuilderError> {
        unimplemented!("not used")
    }
    async fn inspect_image(
        &self,
        _: &str,
    ) -> Result<temps_deployer::ImageInfo, temps_deployer::BuilderError> {
        let mut ids = self.ids.lock().unwrap();
        let id = if ids.len() > 1 { ids.remove(0) } else { ids[0] };
        Ok(temps_deployer::ImageInfo {
            id: id.to_string(),
            architecture: "amd64".to_string(),
            os: "linux".to_string(),
            platform: "linux/amd64".to_string(),
            size_bytes: 0,
            tags: self.tags.lock().unwrap().clone(),
            created: None,
            working_dir: None,
            config: None,
            repo_digests: Vec::new(),
        })
    }
    fn get_native_platform(&self) -> String {
        "linux/amd64".to_string()
    }
}

/// The image a node gets for a digest is kept under a name made from it,
/// and refused when its tag moved while it was exported. An image whose tag
/// names a newer one by now is sent under that name too. One the node has
/// under it is not sent again, unless the content is another image's.
#[tokio::test]
async fn an_image_sent_to_a_node_is_the_one_asked_for_and_stays_it() {
    use axum::{
        body::Body,
        extract::State,
        http::{HeaderMap, StatusCode},
        routing, Json, Router,
    };
    type Names = Arc<std::sync::Mutex<Vec<String>>>;

    let digits = "a".repeat(64);
    let held_as = format!("registry.example.test/app:temps-{digits}");
    let tag = || vec!["registry.example.test/app:1".to_string()];
    let wanted = format!("sha256:{digits}");
    for (ids, tags, on_node, expected) in [
        (vec!["sha256:one"], tag(), None, Some(held_as.clone())),
        (vec!["sha256:one", "sha256:two"], tag(), None, None),
        (vec!["sha256:one"], vec![], None, Some(held_as.clone())),
        (
            vec!["sha256:one"],
            tag(),
            Some(wanted.clone()),
            Some(held_as.clone()),
        ),
        (
            vec!["sha256:one"],
            tag(),
            Some("sha256:other".to_string()),
            Some(held_as.clone()),
        ),
    ] {
        let reused = on_node.as_ref() == Some(&wanted);
        let names = Names::default();
        let agent = Router::new()
            .route(
                "/agent/images/import",
                routing::post(
                    |State(names): State<Names>, headers: HeaderMap, body: Body| async move {
                        // Like an agent: the name comes after the archive.
                        axum::body::to_bytes(body, usize::MAX)
                            .await
                            .map_err(|_| StatusCode::BAD_REQUEST)?;
                        let name = headers["x-image-tag"].to_str().unwrap().to_string();
                        names.lock().unwrap().push(name);
                        Ok::<_, StatusCode>(Json(
                            serde_json::json!({ "success": true, "data": "sha256:one" }),
                        ))
                    },
                ),
            )
            .fallback(move |uri: axum::http::Uri| {
                // An agent answers an inspection with the bare image.
                let answer = match &on_node {
                    Some(id) if uri.path().ends_with("/inspect") => serde_json::json!({
                        "id": id, "architecture": "amd64", "os": "linux",
                        "platform": "linux/amd64", "size_bytes": 0, "tags": [],
                    }),
                    _ => serde_json::json!({ "success": true, "data": false }),
                };
                async move { Json(answer) }
            })
            .with_state(names.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, agent).await });
        let remote = RemoteNodeDeployer::new(url, "token".into(), "worker-a".into()).unwrap();
        let store = OneImage {
            ids: std::sync::Mutex::new(ids),
            tags: std::sync::Mutex::new(tags),
        };
        let driver = AgentApiDriver::new(
            2,
            "worker-a".into(),
            Arc::new(remote),
            Some(Arc::new(store)),
        );

        let prepared = driver
            .prepare(&Artifact::OciImage {
                reference: "registry.example.test/app:1".into(),
                digest: Some(format!("sha256:{digits}")),
            })
            .await;

        server.abort();
        assert_eq!(
            *names.lock().unwrap(),
            expected
                .iter()
                .filter(|_| !reused)
                .cloned()
                .collect::<Vec<_>>(),
            "a name is given to the right image only"
        );
        match (prepared, expected) {
            (Ok(prepared), Some(expected)) => assert_eq!(prepared.local_ref, expected),
            (Err(error), None) => {
                assert!(error.to_string().contains("it was replaced"), "{error}")
            }
            (other, expected) => panic!("{other:?}, expected {expected:?}"),
        }
    }
}

/// One digest can name images for several platforms. This server's copy, or
/// one sent earlier, that the node cannot run is left alone, and the node
/// pulls its own; when it cannot, the refusal names both platforms.
#[tokio::test]
async fn an_image_for_another_platform_is_pulled_by_the_node_instead() {
    use axum::{http::StatusCode, response::IntoResponse, Json, Router};

    let digits = "a".repeat(64);
    let wanted = format!("sha256:{digits}");
    let reference = format!("registry.example.test/app:1@{wanted}");
    for (held_on_node, registry_has_it) in [(false, true), (true, true), (true, false)] {
        let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let (seen, id) = (asked.clone(), wanted.clone());
        let agent = Router::new().fallback(move |uri: axum::http::Uri| {
            let path = uri.path().to_string();
            let answer = if path.ends_with("/health") {
                Json(serde_json::json!({
                    "success": true, "data": { "platform": "linux/arm64" },
                }))
                .into_response()
            } else if path.ends_with("/inspect") && held_on_node {
                Json(serde_json::json!({
                    "id": id, "architecture": "amd64", "os": "linux",
                    "platform": "linux/amd64", "size_bytes": 0, "tags": [],
                }))
                .into_response()
            } else if path.ends_with("/pull") && !registry_has_it {
                (StatusCode::INTERNAL_SERVER_ERROR, "no such image").into_response()
            } else if path.ends_with("/pull") {
                Json(serde_json::json!({
                    "success": true, "data": { "image_id": "sha256:arm" },
                }))
                .into_response()
            } else {
                Json(serde_json::json!({ "success": true, "data": false })).into_response()
            };
            seen.lock().unwrap().push(path);
            async move { answer }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, agent).await });
        let remote = RemoteNodeDeployer::new(url, "token".into(), "worker-a".into()).unwrap();
        let store = OneImage {
            ids: std::sync::Mutex::new(vec!["sha256:one"]),
            tags: std::sync::Mutex::new(vec!["registry.example.test/app:1".to_string()]),
        };
        let prepared = AgentApiDriver::new(
            2,
            "worker-a".into(),
            Arc::new(remote),
            Some(Arc::new(store)),
        )
        .prepare(&Artifact::OciImage {
            reference: "registry.example.test/app:1".into(),
            digest: Some(wanted.clone()),
        })
        .await;
        server.abort();

        let asked = asked.lock().unwrap().clone();
        assert!(
            asked.iter().any(|path| path.ends_with("/pull")),
            "{asked:?}"
        );
        assert!(
            !asked.iter().any(|path| path.ends_with("/import")),
            "{asked:?}"
        );
        match prepared {
            Ok(prepared) => {
                assert!(registry_has_it);
                assert_eq!(prepared.local_ref, reference);
            }
            Err(error) => {
                assert!(!registry_has_it, "{error}");
                let error = error.to_string();
                assert!(
                    error.contains("linux/amd64") && error.contains("linux/arm64"),
                    "{error}"
                );
            }
        }
    }
}

#[test]
fn a_job_instance_becomes_an_agent_deploy_request() {
    let attach = Attachments {
        network: NetworkAttachment {
            primary: Some("temps".into()),
            required: vec!["db-net".into()],
            ..Default::default()
        },
        volumes: Vec::new(),
    };
    let request = driver().deploy_request(&spec(), &attach).expect("request");
    assert_eq!(request.container_name, "temps-job-9-a1");
    assert_eq!(request.network_name.as_deref(), Some("temps"));
    assert_eq!(request.extra_networks, vec!["db-net".to_string()]);
    assert!(matches!(
        request.restart_policy,
        temps_deployer::RestartPolicy::Never
    ));
    assert_eq!(request.resource_limits.memory_limit_mb, Some(256));
    assert_eq!(request.resource_limits.cpu_limit, Some(0.5));
    assert_eq!(
        request.environment_vars.get("APP_MODE").map(String::as_str),
        Some("worker")
    );
    assert!(!request.control_plane_grants_socket);
    // Without the ownership marker every agent's info/stop/remove
    // endpoints report the container as absent and the run as lost.
    assert_eq!(
        request.labels.get("sh.temps.managed").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        request
            .labels
            .get("sh.temps.project_id")
            .map(String::as_str),
        Some("4")
    );
}

#[test]
fn dockerfile_runtime_overrides_reach_the_agent() {
    for entrypoint in [None, Some(vec![]), Some(vec!["/app/start".into()])] {
        let mut spec = spec();
        spec.entrypoint = entrypoint.clone();
        let request = driver()
            .deploy_request(&spec, &Attachments::default())
            .unwrap();
        assert_eq!(request.command, spec.command);
        assert_eq!(request.entrypoint, entrypoint);
    }
}

#[test]
fn what_the_agent_api_cannot_express_is_refused_by_name() {
    let mut with_workdir = spec();
    with_workdir.workdir = Some("/app".into());
    let error = driver()
        .deploy_request(&with_workdir, &Attachments::default())
        .expect_err("refused");
    assert!(error.to_string().contains("working directory"), "{error}");
    assert!(error.to_string().contains("temps-job-9-a1"), "{error}");
}

#[test]
fn only_a_socket_workload_carries_the_control_plane_declaration() {
    let declared = driver().with_project(Some("infra-agent".into()), true);
    let plain = declared
        .deploy_request(&spec(), &Attachments::default())
        .expect("request");
    assert!(!plain.control_plane_grants_socket);
    assert_eq!(plain.project_slug.as_deref(), Some("infra-agent"));
    let mut privileged = spec();
    privileged.security = SecurityProfile::HostPrivileged;
    let request = declared
        .deploy_request(&privileged, &Attachments::default())
        .expect("request");
    assert!(request.control_plane_grants_socket);
}

#[test]
fn the_capability_is_read_from_the_heartbeat_capacity() {
    assert!(advertises_state_stream(&serde_json::json!({
        "cpu_usage": 3.0,
        "node_capabilities": ["state_stream"]
    })));
    assert!(!advertises_state_stream(
        &serde_json::json!({ "cpu_usage": 3.0 })
    ));
    assert!(!advertises_state_stream(&serde_json::json!({
        "node_capabilities": "state_stream"
    })));
}

/// An older agent would ignore the setting and start the container with a
/// writable root filesystem.
#[test]
fn a_read_only_root_is_streamed_only_to_a_node_that_applies_it() {
    let older = serde_json::json!({ "node_capabilities": ["state_stream"] });
    let current = serde_json::json!({
        "node_capabilities": ["state_stream", "read_only_root"]
    });
    let mut process = temps_workload::Process::default();
    assert!(streams(&older, &process) && streams(&current, &process));
    process.read_only_root = Some(temps_workload::ReadOnlyRoot::default());
    assert!(!streams(&older, &process) && streams(&current, &process));
}

#[test]
fn job_targets_take_the_environment_then_the_project() {
    let config = |nodes: Option<Vec<i32>>, labels: Option<serde_json::Value>| DeploymentConfig {
        target_nodes: nodes,
        target_labels: labels,
        ..Default::default()
    };
    let project = config(Some(vec![3]), Some(serde_json::json!({"zone": "a"})));
    let environment = config(Some(vec![5]), None);
    let targets = job_targets(Some(&environment), Some(&project), Some("shop".into()));
    assert_eq!(targets.target_nodes, Some(vec![5]));
    assert_eq!(
        targets.target_labels,
        Some(serde_json::json!({"zone": "a"}))
    );
    assert_eq!(targets.project_slug.as_deref(), Some("shop"));

    // An empty override is the API's "inherit" sentinel.
    let inherit = config(Some(vec![]), Some(serde_json::json!({})));
    let targets = job_targets(Some(&inherit), Some(&project), None);
    assert_eq!(targets.target_nodes, Some(vec![3]));
    assert_eq!(
        targets.target_labels,
        Some(serde_json::json!({"zone": "a"}))
    );
    assert_eq!(job_targets(None, None, None), JobTargets::default());
}
