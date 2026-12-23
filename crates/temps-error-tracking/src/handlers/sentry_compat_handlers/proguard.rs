// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! ProGuard and R8 mapping uploads from `sentry-cli upload-proguard` and the
//! Android Gradle plugin (ADR 111, D7).
//!
//! | sentry-cli endpoint | Handler |
//! |---------------------|---------|
//! | `POST /api/0/projects/{org}/{project}/files/difs/assemble/` | `assemble_debug_files` (chunked) |
//! | `POST /api/0/projects/{org}/{project}/files/dsyms/` | `upload_debug_file_archive` (a zip of `proguard/<uuid>.txt`) |
//!
//! Both take a project deployment token, as source map uploads do. Only
//! ProGuard and R8 mappings are accepted; a native debug file is refused
//! with that reason.

use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::sync::Arc;

use axum::{
    extract::{DefaultBodyLimit, Multipart, Path, State},
    http::{HeaderMap, StatusCode},
    routing::post,
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};
use temps_core::{AuditOperation, RequestMetadata};
use tracing::error;
use utoipa::{OpenApi, ToSchema};

use super::{
    artifact_error, artifact_principal, resolve_project_slug, sentry_cli_audit_context,
    BearerPrincipal, SentryCompatAppState,
};
use crate::handlers::audit::SentryCliAuditContext;
use crate::services::source_map_service::proguard::{
    parse_uuid, DifAssembly, DifFeatures, DifInfo,
};
use crate::services::source_map_service::{ARTIFACT_WORKERS, MAX_SOURCE_MAP_BYTES};

/// Files one `difs/assemble` request may name.
const MAX_ASSEMBLE_FILES: usize = 16;
/// Mappings one archive may hold.
const MAX_ARCHIVE_FILES: usize = 16;

#[derive(OpenApi)]
#[openapi(
    paths(assemble_debug_files, upload_debug_file_archive),
    components(schemas(DifAssembleFile, DifAssembly, DifInfo, DifFeatures)),
    tags((name = "sentry-compat", description = "Sentry CLI-compatible API endpoints for source map uploads"))
)]
pub struct ProguardUploadApiDoc;

pub(super) fn routes() -> Router<Arc<SentryCompatAppState>> {
    Router::new()
        .route(
            "/0/projects/{org_slug}/{project_slug}/files/difs/assemble/",
            post(assemble_debug_files),
        )
        .merge(
            Router::new()
                .route(
                    "/0/projects/{org_slug}/{project_slug}/files/dsyms/",
                    post(upload_debug_file_archive),
                )
                .layer(DefaultBodyLimit::max(MAX_SOURCE_MAP_BYTES + 65536)),
        )
}

/// One file of a `difs/assemble` request, keyed by its SHA1.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct DifAssembleFile {
    pub name: String,
    /// The ProGuard UUID; derived from the content when omitted.
    #[serde(default)]
    pub debug_id: Option<String>,
    pub chunks: Vec<String>,
}

/// Audit event for a ProGuard mapping stored through sentry-cli.
#[derive(Debug, Clone, Serialize)]
pub struct SentryProguardMappingUploadedAudit {
    pub context: SentryCliAuditContext,
    pub project_id: i32,
    pub uuid: String,
    pub sha1: String,
    pub size: i64,
}

impl AuditOperation for SentryProguardMappingUploadedAudit {
    fn operation_type(&self) -> String {
        "SENTRY_PROGUARD_MAPPING_UPLOADED".into()
    }
    fn user_id(&self) -> Option<i32> {
        None
    }
    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }
    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

async fn audit_stored(
    state: &SentryCompatAppState,
    principal: BearerPrincipal,
    metadata: &RequestMetadata,
    dif: &DifInfo,
) {
    let audit = SentryProguardMappingUploadedAudit {
        context: sentry_cli_audit_context(principal, metadata),
        project_id: principal.project_id,
        uuid: dif.uuid.clone(),
        sha1: dif.sha1.clone(),
        size: dif.size,
    };
    if let Err(error) = state.audit_service.create_audit_log(&audit).await {
        error!(project_id = principal.project_id, %error, "ProGuard mapping upload audit failed");
    }
}

/// An upload refused: answered as RFC 7807 Problem Details, whose `detail`
/// says why (the status and reason the shared `sentry-cli` checks produce).
#[derive(Debug)]
pub(super) struct UploadProblem {
    status: StatusCode,
    detail: String,
}

impl From<(StatusCode, String)> for UploadProblem {
    fn from((status, detail): (StatusCode, String)) -> Self {
        Self { status, detail }
    }
}

impl axum::response::IntoResponse for UploadProblem {
    fn into_response(self) -> axum::response::Response {
        temps_core::problemdetails::new(self.status)
            .with_title(self.status.canonical_reason().unwrap_or("Upload refused"))
            .with_detail(self.detail)
            .into_response()
    }
}

/// Assemble ProGuard mappings from uploaded chunks
///
/// Each file is answered by its checksum: `not_found` with the chunks to
/// upload first, `ok` once stored, or `error` with the reason (for example
/// a native debug file, which is not supported).
#[utoipa::path(
    post,
    path = "/0/projects/{org_slug}/{project_slug}/files/difs/assemble/",
    tag = "sentry-compat",
    params(("org_slug" = String, Path), ("project_slug" = String, Path)),
    request_body = BTreeMap<String, DifAssembleFile>,
    responses(
        (status = 200, description = "The state of each file", body = BTreeMap<String, DifAssembly>),
        (status = 400, description = "Too many files, or a malformed checksum or chunk list"),
        (status = 401, description = "No deployment token"),
        (status = 403, description = "Not a deployment token, or another project's"),
        (status = 429, description = "Another upload is being assembled; retry shortly")
    )
)]
pub(super) async fn assemble_debug_files(
    State(state): State<Arc<SentryCompatAppState>>,
    Path((_org, project_slug)): Path<(String, String)>,
    headers: HeaderMap,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<BTreeMap<String, DifAssembleFile>>,
) -> Result<Json<BTreeMap<String, DifAssembly>>, UploadProblem> {
    let principal = artifact_principal(&headers, &state).await?;
    resolve_project_slug(
        &project_slug,
        principal.project_id,
        &state.source_map_service,
    )
    .await?;
    if request.is_empty() || request.len() > MAX_ASSEMBLE_FILES {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("Name 1 to {MAX_ASSEMBLE_FILES} files per request"),
        )
            .into());
    }
    let _permit = ARTIFACT_WORKERS.try_acquire().map_err(|_| {
        (
            StatusCode::TOO_MANY_REQUESTS,
            "Debug file assembly busy; retry shortly".into(),
        )
    })?;
    let mut answer = BTreeMap::new();
    for (checksum, file) in request {
        let assembly = state
            .source_map_service
            .assemble_proguard(
                principal.project_id,
                checksum.clone(),
                file.name,
                file.debug_id,
                file.chunks,
            )
            .await
            .map_err(artifact_error)?;
        if let Some(dif) = &assembly.dif {
            audit_stored(&state, principal, &metadata, dif).await;
        }
        answer.insert(checksum, assembly);
    }
    Ok(Json(answer))
}

/// A mapping read from an archive: its UUID, if the entry names one, its
/// name and its content.
type ArchivedMapping = (Option<uuid::Uuid>, String, Vec<u8>);

/// The mappings of a `sentry-cli` debug file archive: entries
/// `proguard/<uuid>.txt`, at most [`MAX_ARCHIVE_FILES`] and 50 MiB
/// uncompressed in all. Nothing is extracted to disk.
fn read_archive(bytes: &[u8]) -> Result<Vec<ArchivedMapping>, &'static str> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| "the upload is not a zip archive")?;
    let mut budget = MAX_SOURCE_MAP_BYTES;
    let mut mappings = Vec::new();
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|_| "the archive has an unreadable entry")?;
        if entry.is_dir() {
            continue;
        }
        let name = entry
            .name()
            .map_err(|_| "the archive has an entry with an invalid name")?
            .to_string();
        if entry.enclosed_name().is_none() {
            return Err("the archive has an entry outside its root");
        }
        let Some(stem) = name
            .strip_prefix("proguard/")
            .and_then(|rest| rest.strip_suffix(".txt"))
        else {
            return Err("only proguard/<uuid>.txt mappings are supported, not native debug files");
        };
        if mappings.len() == MAX_ARCHIVE_FILES {
            return Err("the archive holds more than 16 mappings");
        }
        let mut data = Vec::new();
        entry
            .take(budget as u64 + 1)
            .read_to_end(&mut data)
            .map_err(|_| "an archive entry could not be read")?;
        budget = budget
            .checked_sub(data.len())
            .ok_or("the archive expands past 50 MiB")?;
        mappings.push((parse_uuid(stem), name, data));
    }
    if mappings.is_empty() {
        return Err("the archive holds no mapping");
    }
    Ok(mappings)
}

/// Upload a zip of ProGuard mappings (`proguard/<uuid>.txt`)
#[utoipa::path(
    post,
    path = "/0/projects/{org_slug}/{project_slug}/files/dsyms/",
    tag = "sentry-compat",
    params(("org_slug" = String, Path), ("project_slug" = String, Path)),
    responses(
        (status = 200, description = "The stored mappings", body = Vec<DifInfo>),
        (status = 400, description = "Not a zip of ProGuard mappings, or one is not a mapping"),
        (status = 401, description = "No deployment token"),
        (status = 403, description = "Not a deployment token, or another project's"),
        (status = 413, description = "Larger than 50 MiB"),
        (status = 429, description = "Another upload is being stored; retry shortly")
    )
)]
pub(super) async fn upload_debug_file_archive(
    State(state): State<Arc<SentryCompatAppState>>,
    Path((_org, project_slug)): Path<(String, String)>,
    headers: HeaderMap,
    Extension(metadata): Extension<RequestMetadata>,
    mut multipart: Multipart,
) -> Result<Json<Vec<DifInfo>>, UploadProblem> {
    let principal = artifact_principal(&headers, &state).await?;
    resolve_project_slug(
        &project_slug,
        principal.project_id,
        &state.source_map_service,
    )
    .await?;
    // Before the body is read: a busy worker refuses the upload without
    // buffering up to 50 MiB of it.
    let _permit = ARTIFACT_WORKERS.try_acquire().map_err(|_| {
        (
            StatusCode::TOO_MANY_REQUESTS,
            "Debug file upload busy; retry shortly".into(),
        )
    })?;
    let mut archive: Option<Vec<u8>> = None;
    while let Some(mut field) = multipart.next_field().await.map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "Invalid multipart request".to_string(),
        )
    })? {
        if field.name() != Some("file") || archive.is_some() {
            continue;
        }
        let mut bytes = Vec::new();
        while let Some(part) = field
            .chunk()
            .await
            .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid file body".to_string()))?
        {
            if bytes.len() + part.len() > MAX_SOURCE_MAP_BYTES {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "The archive exceeds 50 MiB".to_string(),
                )
                    .into());
            }
            bytes.extend_from_slice(&part);
        }
        archive = Some(bytes);
    }
    let archive = archive.ok_or((
        StatusCode::BAD_REQUEST,
        "Missing the `file` field".to_string(),
    ))?;
    let mappings = tokio::task::spawn_blocking(move || read_archive(&archive))
        .await
        .map_err(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "The archive could not be read".to_string(),
            )
        })?
        .map_err(|reason| (StatusCode::BAD_REQUEST, reason.to_string()))?;
    let mut stored = Vec::with_capacity(mappings.len());
    for (uuid, name, data) in mappings {
        let dif = state
            .source_map_service
            .store_proguard_mapping(principal.project_id, uuid, &name, data)
            .await
            .map_err(artifact_error)?
            .map_err(|error| (StatusCode::BAD_REQUEST, format!("{name}: {error}")))?;
        audit_stored(&state, principal, &metadata, &dif).await;
        stored.push(dif);
    }
    Ok(Json(stored))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in entries {
            writer
                .start_file(*name, SimpleFileOptions::default())
                .expect("entry");
            writer.write_all(data).expect("write");
        }
        writer.finish().expect("finish").into_inner()
    }

    #[test]
    fn an_archive_of_mappings_is_read_with_their_uuids() {
        let uuid = "5b3c1f0e-8d2a-4e61-9c7b-2a4f6e8d0c13";
        let mappings = read_archive(&archive(&[(
            &format!("proguard/{uuid}.txt"),
            b"a.B -> a:\n",
        )]))
        .expect("read");
        assert_eq!(mappings.len(), 1);
        assert_eq!(mappings[0].0, parse_uuid(uuid));
        assert_eq!(mappings[0].2, b"a.B -> a:\n");
    }

    #[test]
    fn an_archive_with_native_files_or_nothing_usable_is_refused() {
        for (bytes, reason) in [
            (b"not a zip".to_vec(), "not a zip"),
            (archive(&[("DebugSymbols/app.dSYM", b"\x7fELF")]), "native"),
            (archive(&[]), "no mapping"),
        ] {
            let error = read_archive(&bytes).expect_err("refused");
            assert!(error.contains(reason), "{error}");
        }
        let many: Vec<(String, &[u8])> = (0..=MAX_ARCHIVE_FILES)
            .map(|i| (format!("proguard/{i}.txt"), &b"x"[..]))
            .collect();
        let refs: Vec<(&str, &[u8])> = many.iter().map(|(n, d)| (n.as_str(), *d)).collect();
        assert!(read_archive(&archive(&refs))
            .expect_err("too many")
            .contains("16"));
    }

    /// Through the router with a real deployment token: the archive upload
    /// stores and audits, `difs/assemble` asks for missing chunks, and
    /// another project's slug, a token without the build permission and a
    /// malformed request are refused as Problem Details on both routes.
    #[tokio::test]
    async fn a_deployment_token_uploads_mappings_to_its_own_project_only() {
        use sea_orm::{ActiveModelTrait, Set};
        use sha2::{Digest, Sha256};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        use tower::ServiceExt;
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping ProGuard upload handler test: {error}");
                return;
            }
            Err(error) => panic!("ProGuard upload handler test setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project = |name: &'static str| {
            let db = db.clone();
            async move {
                temps_entities::projects::ActiveModel {
                    name: Set(name.into()),
                    slug: Set(format!("{name}-{}", uuid::Uuid::new_v4())),
                    repo_name: Set("synthetic".into()),
                    repo_owner: Set("synthetic".into()),
                    directory: Set("/synthetic".into()),
                    main_branch: Set("main".into()),
                    preset: Set(temps_entities::preset::Preset::NextJs),
                    ..Default::default()
                }
                .insert(db.as_ref())
                .await
                .expect("project")
            }
        };
        let shop = project("shop").await;
        let other = project("other").await;
        let token = "dt_synthetic_proguard_upload_token";
        temps_entities::deployment_tokens::ActiveModel {
            project_id: Set(shop.id),
            name: Set("Synthetic build".into()),
            token_hash: Set(hex::encode(Sha256::digest(token.as_bytes()))),
            token_prefix: Set(token.chars().take(8).collect()),
            permissions: Set(Some(serde_json::json!(["full_access"]))),
            is_active: Set(true),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("token");
        // A token of the same project without the build permission.
        let limited = "dt_synthetic_analytics_only_token";
        temps_entities::deployment_tokens::ActiveModel {
            project_id: Set(shop.id),
            name: Set("Synthetic analytics".into()),
            token_hash: Set(hex::encode(Sha256::digest(limited.as_bytes()))),
            token_prefix: Set(limited.chars().take(8).collect()),
            permissions: Set(Some(serde_json::json!(["analytics_read"]))),
            is_active: Set(true),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("limited token");
        let recorder = Arc::new(
            crate::handlers::group_workflow_handler::tests::RecordingAuditLogger::default(),
        );
        let state = Arc::new(SentryCompatAppState {
            source_map_service: Arc::new(
                crate::services::source_map_service::SourceMapService::new(db.clone()),
            ),
            audit_service: recorder.clone(),
        });
        let send_as = |token: &'static str, uri: String, content_type: String, body: Vec<u8>| {
            let state = state.clone();
            async move {
                let response = routes()
                    .with_state(state)
                    .oneshot(
                        axum::http::Request::builder()
                            .method("POST")
                            .uri(uri)
                            .header("authorization", format!("Bearer {token}"))
                            .header("content-type", content_type)
                            .extension(crate::handlers::group_workflow_handler::tests::metadata())
                            .body(axum::body::Body::from(body))
                            .expect("request"),
                    )
                    .await
                    .expect("the router answers");
                let status = response.status();
                let content_type = response
                    .headers()
                    .get("content-type")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .expect("body");
                (status, content_type, body)
            }
        };
        let send = |uri: String, content_type: String, body: Vec<u8>| {
            let reply = send_as(token, uri, content_type, body);
            async move {
                let (status, _, body) = reply.await;
                (status, body)
            }
        };
        // A refusal is Problem Details whose detail says why.
        let problem = |status: StatusCode, content_type: &str, body: &[u8], what: &str| {
            assert!(
                content_type.starts_with("application/problem+json"),
                "{what}: {content_type}"
            );
            let problem: serde_json::Value = serde_json::from_slice(body).expect("json");
            assert!(problem["title"].is_string(), "{what}: {problem}");
            assert!(problem["detail"].is_string(), "{what}: {problem}");
            assert_eq!(
                status,
                problem["status"]
                    .as_u64()
                    .map_or(status.as_u16(), |s| s as u16)
            );
        };

        let uuid = "5b3c1f0e-8d2a-4e61-9c7b-2a4f6e8d0c13";
        let zip = archive(&[(
            &format!("proguard/{uuid}.txt"),
            b"com.example.shop.Cart -> a.b:\n    1:2:int total():40:41 -> a\n",
        )]);
        let boundary = "synthetic-boundary";
        let mut multipart = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; \
             filename=\"debug-files.zip\"\r\nContent-Type: application/zip\r\n\r\n"
        )
        .into_bytes();
        multipart.extend_from_slice(&zip);
        multipart.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        // While another upload is being stored, one is refused before its
        // body is read.
        {
            let held = ARTIFACT_WORKERS.try_acquire().expect("the worker is free");
            let read = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let body = {
                let read = read.clone();
                let multipart = multipart.clone();
                futures::stream::once(async move {
                    read.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok::<_, std::io::Error>(axum::body::Bytes::from(multipart))
                })
            };
            let response = routes()
                .with_state(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!("/0/projects/acme/{}/files/dsyms/", shop.slug))
                        .header("authorization", format!("Bearer {token}"))
                        .header(
                            "content-type",
                            format!("multipart/form-data; boundary={boundary}"),
                        )
                        .extension(crate::handlers::group_workflow_handler::tests::metadata())
                        .body(axum::body::Body::from_stream(body))
                        .expect("request"),
                )
                .await
                .expect("the router answers");
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            assert!(
                !read.load(std::sync::atomic::Ordering::SeqCst),
                "the archive was not read"
            );
            drop(held);
        }

        let (status, body) = send(
            format!("/0/projects/acme/{}/files/dsyms/", shop.slug),
            format!("multipart/form-data; boundary={boundary}"),
            multipart,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let stored: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(stored[0]["uuid"], uuid);
        assert_eq!(stored[0]["objectName"], "proguard-mapping");

        let checksum = "a".repeat(40);
        let request = serde_json::json!({
            checksum.clone(): {"name": "mapping.txt", "debug_id": uuid, "chunks": [checksum.clone()]}
        });
        let (status, body) = send(
            format!("/0/projects/acme/{}/files/difs/assemble/", shop.slug),
            "application/json".into(),
            serde_json::to_vec(&request).expect("json"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let answer: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(answer[&checksum]["state"], "not_found");
        assert_eq!(answer[&checksum]["missingChunks"][0], checksum);

        // Another project's slug, on both routes.
        let (status, content_type, body) = send_as(
            token,
            format!("/0/projects/acme/{}/files/difs/assemble/", other.slug),
            "application/json".into(),
            serde_json::to_vec(&request).expect("json"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "another project's slug");
        problem(status, &content_type, &body, "assemble, another project");
        let (status, content_type, body) = send_as(
            token,
            format!("/0/projects/acme/{}/files/dsyms/", other.slug),
            format!("multipart/form-data; boundary={boundary}"),
            Vec::new(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "another project's slug");
        problem(status, &content_type, &body, "dsyms, another project");

        // A token without the build permission, on both routes.
        for (uri, content_type) in [
            (
                format!("/0/projects/acme/{}/files/difs/assemble/", shop.slug),
                "application/json".to_string(),
            ),
            (
                format!("/0/projects/acme/{}/files/dsyms/", shop.slug),
                format!("multipart/form-data; boundary={boundary}"),
            ),
        ] {
            let (status, reply_type, body) =
                send_as(limited, uri.clone(), content_type, b"{}".to_vec()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri} with a limited token");
            problem(status, &reply_type, &body, &uri);
        }

        // A malformed request is a 400 Problem that says what is wrong.
        let (status, content_type, body) = send_as(
            token,
            format!("/0/projects/acme/{}/files/difs/assemble/", shop.slug),
            "application/json".into(),
            b"{}".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        problem(status, &content_type, &body, "an empty assemble request");

        let entries = recorder.entries.lock().expect("lock");
        assert_eq!(entries.len(), 1, "only stored mappings are audited");
        assert_eq!(entries[0].0, "SENTRY_PROGUARD_MAPPING_UPLOADED");
        assert_eq!(entries[0].1["project_id"], shop.id);
        assert_eq!(entries[0].1["uuid"], uuid);
    }

    #[tokio::test]
    async fn uploads_without_a_deployment_token_are_401() {
        use tower::ServiceExt;
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let state = Arc::new(SentryCompatAppState {
            source_map_service: Arc::new(
                crate::services::source_map_service::SourceMapService::new(db),
            ),
            audit_service: Arc::new(
                crate::handlers::group_workflow_handler::tests::RecordingAuditLogger::default(),
            ),
        });
        for (uri, auth) in [
            ("/0/projects/acme/shop/files/difs/assemble/", None),
            ("/0/projects/acme/shop/files/dsyms/", None),
            (
                "/0/projects/acme/shop/files/difs/assemble/",
                Some("Bearer 0123456789abcdef0123456789abcdef"),
            ),
            (
                "/0/projects/acme/shop/files/dsyms/",
                Some("Bearer 0123456789abcdef0123456789abcdef"),
            ),
        ] {
            let mut request = axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header(
                    "content-type",
                    if uri.ends_with("dsyms/") {
                        "multipart/form-data; boundary=synthetic-boundary"
                    } else {
                        "application/json"
                    },
                )
                .extension(crate::handlers::group_workflow_handler::tests::metadata());
            if let Some(auth) = auth {
                request = request.header("authorization", auth);
            }
            let response = routes()
                .with_state(state.clone())
                .oneshot(request.body(axum::body::Body::from("{}")).expect("request"))
                .await
                .expect("the router answers");
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{uri} with {auth:?}"
            );
            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            assert!(
                content_type.starts_with("application/problem+json"),
                "{uri} with {auth:?}: {content_type}"
            );
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .expect("body");
            let problem: serde_json::Value = serde_json::from_slice(&body).expect("json");
            assert!(problem["detail"].is_string(), "{problem}");
        }
    }
}
