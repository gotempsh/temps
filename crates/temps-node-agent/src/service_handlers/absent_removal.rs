// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Clearing the data volumes of a removed service, and removing one whose
//! container Docker no longer has: idempotent, and under the name's create
//! claim.

use axum::http::StatusCode;
use axum::response::IntoResponse;
use bollard::query_parameters::InspectContainerOptions;

use super::{error_response, ok_response, CreateInProgress};

/// Whether removing a container failed only because Docker has no such
/// container.
pub(super) fn container_already_absent(error: &bollard::errors::Error) -> bool {
    matches!(
        error,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

/// A data volume Docker did not remove.
#[derive(Debug, thiserror::Error)]
#[error("'{volume}' ({source})")]
pub(super) struct VolumeLeft {
    volume: String,
    source: bollard::errors::Error,
}

/// The data volumes that are still there after a service's removal, by name.
#[derive(Debug, thiserror::Error)]
#[error("{}", .0.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "))]
pub(super) struct VolumesLeft(Vec<VolumeLeft>);

/// Remove the data volumes of service `name`, whose container is gone. `Err`
/// names the ones that are still there and why; a volume that was not there is
/// none of them. Every volume is tried.
pub(super) async fn clear_volumes(
    docker: &bollard::Docker,
    name: &str,
    volume_names: std::collections::HashSet<String>,
) -> Result<(), VolumesLeft> {
    let mut left = Vec::new();
    for volume_name in volume_names {
        match docker
            .remove_volume(
                &volume_name,
                None::<bollard::query_parameters::RemoveVolumeOptions>,
            )
            .await
        {
            Ok(()) => {
                tracing::info!(service = %name, volume = %volume_name, "Service data volume removed");
            }
            Err(error) if container_already_absent(&error) => {}
            Err(source) => {
                tracing::error!(service = %name, volume = %volume_name, "Failed to remove a service's data volume: {}", source);
                left.push(VolumeLeft {
                    volume: volume_name,
                    source,
                });
            }
        }
    }
    if left.is_empty() {
        Ok(())
    } else {
        left.sort_by(|a, b| a.volume.cmp(&b.volume));
        Err(VolumesLeft(left))
    }
}

/// The removal of service `name` whose container Docker no longer has.
///
/// Its data volume is cleared too, so a member re-added under the same
/// name starts from a fresh volume, never on a surviving `pg_autoctl.cfg`
/// with the old member's identity. That is done holding the name's create
/// claim ([`CreateInProgress`]), the one every create of `name` takes for
/// its whole run, and only once the container is confirmed still absent
/// under it: a create running now refuses the removal (409, retry), and a
/// create that finished meanwhile owns the volume, which is left alone. A
/// volume that cannot be removed fails the removal, so it is not reported
/// complete while the old identity survives.
pub(super) async fn remove_absent_service_volumes(
    docker: &bollard::Docker,
    name: &str,
    volume_names: std::collections::HashSet<String>,
) -> axum::response::Response {
    let Some(_claim) = CreateInProgress::claim(name) else {
        tracing::warn!(service = %name, "Refusing to clear an absent service's volumes: a create for this name is running");
        return error_response(
            StatusCode::CONFLICT,
            format!(
                "Service '{}' has no container, but a create for this name is running on this \
                 node, so its data volume cannot be cleared now; retry the removal",
                name
            ),
        )
        .into_response();
    };
    match docker
        .inspect_container(name, None::<InspectContainerOptions>)
        .await
    {
        Err(error) if container_already_absent(&error) => {}
        Ok(_) => {
            tracing::info!(
                service = %name,
                "A same-name service container was created after this removal found none; \
                 leaving its volumes to it"
            );
            return ok_response("already absent".to_string()).into_response();
        }
        Err(error) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "Failed to confirm service '{}' is still absent before clearing its data \
                     volume: {}",
                    name, error
                ),
            )
            .into_response();
        }
    }
    if let Err(left) = clear_volumes(docker, name, volume_names).await {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "Service '{name}' has no container, but its data volume could not be removed: \
                 {left}; retry the removal so a re-added service does not inherit it"
            ),
        )
        .into_response();
    }
    tracing::info!(service = %name, "Service container was already absent; its data volumes are cleared");
    ok_response("already absent".to_string()).into_response()
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{Method, Request, StatusCode, Uri};
    use axum::response::{IntoResponse, Response};
    use axum::{Json, Router};
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tower::ServiceExt;

    /// A Docker daemon with one container and its volume, which something else
    /// still uses while `volume_in_use`.
    struct StubDaemon {
        container: AtomicBool,
        volume: AtomicBool,
        volume_in_use: AtomicBool,
    }

    async fn answer(State(daemon): State<Arc<StubDaemon>>, method: Method, uri: Uri) -> Response {
        let failed = |status: StatusCode, message: &str| {
            (status, Json(json!({ "message": message }))).into_response()
        };
        let path: Vec<&str> = uri
            .path()
            .split('/')
            .filter(|part| !part.is_empty() && !part.starts_with("v1."))
            .collect();
        let missing = || failed(StatusCode::NOT_FOUND, "no such object");
        match (method, path.as_slice()) {
            (Method::GET, ["containers", "orders", "json"])
                if daemon.container.load(Ordering::SeqCst) =>
            {
                Json(json!({ "Id": "abc", "Name": "/orders" })).into_response()
            }
            (Method::POST, ["containers", "orders", "stop"]) => {
                StatusCode::NO_CONTENT.into_response()
            }
            (Method::DELETE, ["containers", "orders"])
                if daemon.container.swap(false, Ordering::SeqCst) =>
            {
                StatusCode::NO_CONTENT.into_response()
            }
            (Method::DELETE, ["volumes", "orders_data"])
                if daemon.volume_in_use.load(Ordering::SeqCst) =>
            {
                failed(StatusCode::CONFLICT, "volume is in use")
            }
            (Method::DELETE, ["volumes", "orders_data"])
                if daemon.volume.swap(false, Ordering::SeqCst) =>
            {
                StatusCode::NO_CONTENT.into_response()
            }
            _ => missing(),
        }
    }

    /// A volume that outlives its container is named in the answer, or the
    /// control plane would forget a cluster member whose identity one added
    /// under its name takes over. The retry, which finds no container, fails
    /// until the volume is gone.
    #[tokio::test]
    async fn a_removal_that_leaves_the_data_volume_says_so_until_it_is_gone() {
        let daemon = Arc::new(StubDaemon {
            container: AtomicBool::new(true),
            volume: AtomicBool::new(true),
            volume_in_use: AtomicBool::new(true),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new().fallback(answer).with_state(daemon.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let docker = bollard::Docker::connect_with_http(
            &format!("http://{address}"),
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        let agent = Router::new()
            .route(
                "/agent/services/{name}",
                axum::routing::delete(super::super::remove_service),
            )
            .with_state(crate::test_engines::agent_state_with_docker(
                crate::test_engines::service_runtime(),
                crate::test_engines::plugin_builder(),
                docker,
            ));
        let remove = || async {
            let request = Request::delete("/agent/services/orders")
                .body(Body::empty())
                .unwrap();
            let response = agent.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        };

        for expected in [
            StatusCode::OK,
            // The retry, without the container.
            StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            let (status, body) = remove().await;
            assert_eq!(status, expected, "{body}");
            assert!(body.contains("orders_data"), "{body}");
            assert!(body.contains("volume is in use"), "{body}");
            if expected == StatusCode::OK {
                let answer: serde_json::Value = serde_json::from_str(&body).unwrap();
                let left =
                    temps_service_protocol::removal::volumes_kept(answer["data"].as_str().unwrap());
                assert!(left.is_some(), "{body}");
            }
            assert!(!daemon.container.load(Ordering::SeqCst));
            assert!(daemon.volume.load(Ordering::SeqCst));
        }

        daemon.volume_in_use.store(false, Ordering::SeqCst);
        for _ in ["cleared", "nothing left to clear"] {
            let (status, body) = remove().await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(!body.contains("orders_data"), "{body}");
            assert!(!daemon.volume.load(Ordering::SeqCst));
        }
        server.abort();
    }
}
