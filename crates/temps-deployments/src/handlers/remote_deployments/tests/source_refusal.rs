// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A deployment whose source a plugin does not accept is refused with its
//! reason: an upload before it is read, and an image before it is claimed or
//! a deployment is recorded.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::{header, Request, StatusCode};
use sea_orm::{ActiveModelTrait, EntityTrait, PaginatorTrait, Set};
use temps_core::{GateDecision, WorkloadSource, WorkloadSourceScope};
use temps_entities::preset::Preset;
use temps_entities::source_type::SourceType;
use temps_entities::{deployments, projects};

use super::upload_request_access::{member, Api, READING_MEMBER};

/// The harness with a project of `source_type`, on a server where a plugin
/// refuses everything it is asked about and names it.
async fn refusing(source_type: SourceType) -> Option<Api> {
    let api = Api::start().await?;
    projects::ActiveModel {
        id: Set(api.project_id),
        source_type: Set(source_type),
        preset: Set(Preset::Dockerfile),
        ..Default::default()
    }
    .update(api.state.db.as_ref())
    .await
    .expect("update the project");
    let expected = WorkloadSourceScope {
        project_id: Some(api.project_id),
        environment_id: Some(api.environment_id),
    };
    let gate = move |scope: WorkloadSourceScope, sources: &[WorkloadSource]| {
        assert_eq!(scope, expected);
        GateDecision::Block {
            reason: format!("refused {sources:?}"),
        }
    };
    assert!(api
        .state
        .deployment_service
        .workload_sources
        .set_gate(Arc::new(gate)));
    Some(api)
}

impl Api {
    fn path(&self, what: &str) -> String {
        format!(
            "/projects/{}/environments/{}/deploy/{what}",
            self.project_id, self.environment_id
        )
    }

    async fn deployments(&self) -> u64 {
        deployments::Entity::find()
            .count(self.state.db.as_ref())
            .await
            .expect("count deployments")
    }
}

/// Uploads are archives of up to several gigabytes.
#[tokio::test]
async fn a_refused_upload_is_not_read() {
    for (source_type, path, source) in [
        (SourceType::DockerImage, "image-upload", "ImageUpload"),
        (SourceType::UploadedSource, "source", "SourceBuild"),
    ] {
        let Some(api) = refusing(source_type).await else {
            return;
        };
        let before = api.deployments().await;
        let read = Arc::new(AtomicBool::new(false));
        let reading = read.clone();
        let body = Body::from_stream(futures::stream::once(async move {
            reading.store(true, Ordering::SeqCst);
            Ok::<_, std::io::Error>(Bytes::from_static(b"--upload-boundary--\r\n"))
        }));
        let request = Request::post(api.path(path))
            .header(
                header::CONTENT_TYPE,
                "multipart/form-data; boundary=upload-boundary",
            )
            .body(body)
            .expect("request");

        let (status, body) = api.send(Some(member(READING_MEMBER)), request).await;

        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {body}");
        assert!(body.contains(&format!("refused [{source}]")), "{body}");
        assert!(!read.load(Ordering::SeqCst), "{path}: the upload was read");
        assert_eq!(api.deployments().await, before, "{path}");
    }
}

#[tokio::test]
async fn a_refused_image_is_neither_claimed_nor_deployed() {
    for (claim_local, source) in [(false, "example/web:1"), (true, "ImageUpload")] {
        let Some(api) = refusing(SourceType::DockerImage).await else {
            return;
        };
        let before = api.deployments().await;
        let mut request = Request::post(api.path("image"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({ "image_ref": "example/web:1", "claim_local": claim_local })
                    .to_string(),
            ))
            .expect("request");
        if claim_local {
            request
                .extensions_mut()
                .insert(super::super::VerifiedPluginApiCaller::new("reports"));
        }

        let (status, body) = api.send(Some(member(READING_MEMBER)), request).await;

        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body.contains("refused [") && body.contains(source),
            "{body}"
        );
        assert_eq!(api.deployments().await, before);
    }
}
