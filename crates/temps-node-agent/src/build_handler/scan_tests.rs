// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests of `POST /agent/images/scan`.

use super::*;

/// Answers `inspect_image` for one known image, as a node would.
struct InspectOnlyBuilder;

#[async_trait::async_trait]
impl temps_deployer::ImageBuilder for InspectOnlyBuilder {
    async fn build_image(&self, _request: BuildRequest) -> Result<BuildResult, BuilderError> {
        unimplemented!("not used by scan")
    }
    async fn build_image_with_callback(
        &self,
        _request: BuildRequestWithCallback,
    ) -> Result<BuildResult, BuilderError> {
        unimplemented!("not used by scan")
    }
    async fn import_image(
        &self,
        _image_path: std::path::PathBuf,
        _tag: &str,
    ) -> Result<String, BuilderError> {
        unimplemented!("not used by scan")
    }
    async fn extract_from_image(
        &self,
        _image_name: &str,
        _source_path: &str,
        _destination_path: &Path,
    ) -> Result<(), BuilderError> {
        unimplemented!("not used by scan")
    }
    async fn save_image(&self, _image_name: &str, _output_path: &Path) -> Result<(), BuilderError> {
        unimplemented!("not used by scan")
    }
    async fn list_images(&self) -> Result<Vec<String>, BuilderError> {
        unimplemented!("not used by scan")
    }
    async fn remove_image(&self, _image_name: &str) -> Result<(), BuilderError> {
        unimplemented!("not used by scan")
    }
    async fn inspect_image(
        &self,
        image_name: &str,
    ) -> Result<temps_deployer::ImageInfo, BuilderError> {
        if image_name != "temps-app:abc" {
            return Err(BuilderError::ImageNotFound(image_name.to_string()));
        }
        Ok(temps_deployer::ImageInfo {
            id: "sha256:deadbeef".into(),
            architecture: "amd64".into(),
            os: "linux".into(),
            platform: "linux/amd64".into(),
            size_bytes: 1,
            tags: vec![image_name.to_string()],
            created: None,
            working_dir: None,
            config: None,
            repo_digests: Vec::new(),
        })
    }
    fn get_native_platform(&self) -> String {
        "linux/amd64".into()
    }
}

fn scan_router(docker: Option<bollard::Docker>) -> (axum::Router, Arc<AgentResourceLimits>) {
    use axum::routing::post;
    let remote = Arc::new(
        temps_deployer::remote::RemoteNodeDeployer::new(
            "http://127.0.0.1:9".into(),
            "unused".into(),
            "no-io".into(),
        )
        .unwrap(),
    );
    let state = Arc::new(AgentState {
        lifecycle_fence: Default::default(),
        service_runtime: crate::test_engines::service_runtime(),
        plugin_builder: crate::test_engines::plugin_builder(),
        container_deployer: remote,
        image_builder: Arc::new(InspectOnlyBuilder),
        docker,
        overlay_bridge_address: Default::default(),
        overlay_peers: Default::default(),
        platform: Default::default(),
        host_bind_address: std::sync::Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
    });
    let limits = Arc::new(AgentResourceLimits::new());
    let router = axum::Router::new()
        .route("/scan", post(scan_image))
        .layer(Extension(Arc::new(crate::auth::AgentAuth::new(
            "node-token",
        ))))
        .layer(Extension(limits.clone()))
        .with_state(state);
    (router, limits)
}

fn scan_request(token: Option<&str>, body: serde_json::Value) -> axum::http::Request<Body> {
    let mut builder = axum::http::Request::builder()
        .method("POST")
        .uri("/scan")
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

#[tokio::test]
async fn scan_requires_agent_authentication() {
    use tower::ServiceExt;
    let (router, _limits) = scan_router(None);
    let response = router
        .oneshot(scan_request(
            None,
            serde_json::json!({"image": "temps-app:abc"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

/// A node without a Docker client says so (503) instead of reporting a
/// clean scan; the control plane treats that as a failed, non-blocking
/// scan.
#[tokio::test]
async fn scan_without_a_docker_client_is_unavailable_and_keeps_capacity() {
    use tower::ServiceExt;
    let (router, limits) = scan_router(None);
    let slots = limits.image_import_slots.available_permits();
    let response = router
        .oneshot(scan_request(
            Some("node-token"),
            serde_json::json!({"image": "temps-app:abc"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(limits.image_import_slots.available_permits(), slots);
}

#[tokio::test]
async fn scan_rejects_invalid_image_references() {
    use tower::ServiceExt;
    let (router, _limits) = scan_router(None);
    for image in ["", "app:1; rm -rf /", "-flag"] {
        let response = router
            .clone()
            .oneshot(scan_request(
                Some("node-token"),
                serde_json::json!({"image": image}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{image:?}");
    }
}

/// The command line's last argument of the scanner container a stand-in Docker
/// API was asked to create.
type Scanned = Arc<std::sync::Mutex<Option<serde_json::Value>>>;

/// A Docker API on which a scan finishes at once with no findings, having
/// written `stderr`. An image asked for by a name with `deadbeef` in it is
/// `sha256:deadbeef`; by any other name it is another image.
async fn docker_for_a_scan(stderr: &'static str) -> (bollard::Docker, Scanned) {
    use axum::{extract::Query, http::Uri, response::IntoResponse};
    const FINDINGS: &str = r#"{"Results":[]}"#;
    let scanned = Scanned::default();
    let created = scanned.clone();
    let api = move |uri: Uri,
                    Query(asked): Query<std::collections::HashMap<String, String>>,
                    body: String| {
        let created = created.clone();
        async move {
            let path = uri.path();
            if path.ends_with("/create") {
                let config: serde_json::Value = serde_json::from_str(&body).expect("a config");
                *created.lock().expect("not poisoned") =
                    config["Cmd"].as_array().and_then(|cmd| cmd.last()).cloned();
            }
            if path.ends_with("/archive") {
                return StatusCode::NOT_FOUND.into_response();
            }
            if path.ends_with("/logs") {
                // Like Docker, only the streams that were asked for.
                let mut log = Vec::new();
                for (stream, name, text) in [(2u8, "stderr", stderr), (1, "stdout", FINDINGS)] {
                    if asked.get(name).map(String::as_str) == Some("true") && !text.is_empty() {
                        log.extend([stream, 0, 0, 0]);
                        log.extend((text.len() as u32).to_be_bytes());
                        log.extend(text.as_bytes());
                    }
                }
                return log.into_response();
            }
            if path.ends_with("/start") {
                return StatusCode::NO_CONTENT.into_response();
            }
            // By its tag, another image is found by now.
            let id = if path.contains("deadbeef") {
                "sha256:deadbeef"
            } else {
                "sha256:later"
            };
            axum::Json(serde_json::json!({"Id": id, "Warnings": [], "StatusCode": 0}))
                .into_response()
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, axum::Router::new().fallback(api)).await });
    let docker =
        bollard::Docker::connect_with_http(&address, 30, bollard::API_DEFAULT_VERSION).unwrap();
    (docker, scanned)
}

/// The tag can be re-pointed while the scan runs, so the scanner is given
/// the id the report is about.
#[tokio::test]
async fn scan_reads_the_inspected_image_and_not_its_tag() {
    use tower::ServiceExt;
    let (docker, scanned) = docker_for_a_scan(REFRESHED_STDERR).await;
    let (router, _limits) = scan_router(Some(docker));
    let response = router
        .oneshot(scan_request(
            Some("node-token"),
            serde_json::json!({"image": "temps-app:abc"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let report: ImageScanReport = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        scanned.lock().unwrap().clone(),
        Some(serde_json::json!(report.image_id))
    );
}

/// What a scan leaves on its standard error when it had to use the database
/// at hand: Trivy's failure, then the scan script's word that the retry worked.
const STALE_DATABASE_STDERR: &str = "FATAL failed to download vulnerability DB: timeout\n\
    The vulnerability database could not be refreshed; scanned with what was at hand\n";

/// What a scan that refreshed what was due ends its standard error with.
const REFRESHED_STDERR: &str = "Scanned with every database refreshed as due\n";

/// A control plane that knows about such a scan says so in its request, and
/// gets the scan with what was wrong with its database.
#[tokio::test]
async fn scan_with_an_old_database_is_reported_as_such_to_a_caller_that_accepts_it() {
    use tower::ServiceExt;
    let (docker, _scanned) = docker_for_a_scan(STALE_DATABASE_STDERR).await;
    let (router, _limits) = scan_router(Some(docker));
    let response = router
        .oneshot(scan_request(
            Some("node-token"),
            serde_json::json!({"image": "temps-app:abc", "accepts_stale_database": true}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let report: ImageScanReport = serde_json::from_slice(&body).unwrap();
    assert!(report.findings.is_empty());
    assert_eq!(
        report.database_refresh_error.as_deref(),
        Some("FATAL failed to download vulnerability DB: timeout")
    );
    assert_eq!(report.stale_database.as_deref(), Some("vulnerability"));
}

/// A control plane older than that field would read the same answer as an
/// ordinary scan that found nothing. Its request does not say it accepts such
/// a scan, so the node fails it, as a node did before it could fall back.
#[tokio::test]
async fn scan_with_an_old_database_fails_for_a_caller_that_cannot_record_it() {
    use tower::ServiceExt;
    for request in [
        serde_json::json!({"image": "temps-app:abc"}),
        serde_json::json!({"image": "temps-app:abc", "accepts_stale_database": false}),
    ] {
        let (docker, _scanned) = docker_for_a_scan(STALE_DATABASE_STDERR).await;
        let (router, limits) = scan_router(Some(docker));
        let slots = limits.image_import_slots.available_permits();
        let response = router
            .oneshot(scan_request(Some("node-token"), request.clone()))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "{request}"
        );
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let detail = problem["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("could not refresh"), "{problem}");
        assert!(detail.contains("timeout"), "{problem}");
        assert!(problem.get("findings").is_none(), "{problem}");
        assert_eq!(limits.image_import_slots.available_permits(), slots);
    }
}

/// The image checks run before any scanner container is started, so
/// they hold with a client that was never connected.
#[tokio::test]
async fn scan_refuses_missing_and_re_pointed_images_before_scanning() {
    use tower::ServiceExt;
    let Ok(docker) = bollard::Docker::connect_with_local_defaults() else {
        println!("Docker client unavailable, skipping");
        return;
    };
    let (router, limits) = scan_router(Some(docker));
    let slots = limits.image_import_slots.available_permits();

    let response = router
        .clone()
        .oneshot(scan_request(
            Some("node-token"),
            serde_json::json!({"image": "missing:1"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = router
        .clone()
        .oneshot(scan_request(
            Some("node-token"),
            serde_json::json!({
                "image": "temps-app:abc",
                "expected_image_id": "sha256:someoneelse",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(limits.image_import_slots.available_permits(), slots);
}

#[test]
fn image_ids_compare_with_or_without_the_digest_prefix() {
    assert!(same_image_id("sha256:ABCDEF", "abcdef"));
    assert!(same_image_id("abcdef", "sha256:abcdef"));
    assert!(!same_image_id("sha256:abcdef", "sha256:abcdee"));
    assert!(!same_image_id("", ""));
}
