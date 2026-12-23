// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `PATCH /backups/schedules/{id}` through the real router: replacing a
//! schedule's explicit targets needs the same grants and project boundaries
//! as the dedicated attach and detach routes, and a refused replacement
//! writes nothing and records no audit entry.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use temps_auth::{AuthContext, Permission};
use temps_core::{ProjectAccessChecker, RequestMetadata};
use temps_entities::backup_schedule_services;
use tower::ServiceExt;

use super::backup_handler::configure_routes;
use super::backup_handler::CreateS3SourceRequest;
use super::test_support::{test_state, RecordingAuditLogger};
use temps_core::secret_string::SecretString;

/// The caller is a member of exactly one project.
struct MemberOf(i32);

#[async_trait]
impl ProjectAccessChecker for MemberOf {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(project_id == self.0)
    }
}

/// A project-scoped schedule targeting `own_a`, with `own_b` in the same
/// project and `foreign` in a project the caller cannot reach.
struct Fixture {
    _db: temps_test_utils::TestDatabase,
    app: axum::Router,
    audit: Arc<RecordingAuditLogger>,
    db: Arc<sea_orm::DatabaseConnection>,
    user: temps_entities::users::Model,
    schedule_id: i32,
    own_a: i32,
    own_b: i32,
    foreign: i32,
}

async fn fixture() -> Option<Fixture> {
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(test_db) => test_db,
        Err(error) => {
            println!("TestDatabase unavailable, skipping: {error}");
            return None;
        }
    };
    let db = test_db.db.clone();
    let now = chrono::Utc::now();
    let user = temps_entities::users::ActiveModel {
        name: Set("Schedule operator".to_string()),
        email: Set("schedule-operator@example.com".to_string()),
        email_verified: Set(true),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("user is stored");

    let mut project_ids = Vec::new();
    for slug in ["schedule-own", "schedule-foreign"] {
        let project = temps_entities::projects::ActiveModel {
            name: Set(slug.to_string()),
            repo_name: Set("repo".to_string()),
            repo_owner: Set("owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            slug: Set(slug.to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("project is stored");
        project_ids.push(project.id);
    }
    let (own_project, foreign_project) = (project_ids[0], project_ids[1]);

    let mut service_ids = Vec::new();
    for (name, project_id) in [
        ("own-a", own_project),
        ("own-b", own_project),
        ("foreign", foreign_project),
    ] {
        let service = temps_entities::external_services::ActiveModel {
            name: Set(name.to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("service is stored");
        temps_entities::project_services::ActiveModel {
            project_id: Set(project_id),
            service_id: Set(service.id),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("project link is stored");
        service_ids.push(service.id);
    }
    let (own_a, own_b, foreign) = (service_ids[0], service_ids[1], service_ids[2]);

    let audit = Arc::new(RecordingAuditLogger::default());
    let state = test_state(
        db.clone(),
        audit.clone(),
        Some(Arc::new(MemberOf(own_project))),
    );
    let source = state
        .backup_service
        .persist_verified_s3_source(CreateS3SourceRequest {
            name: "schedule-route-test".to_string(),
            bucket_name: "backups".to_string(),
            bucket_path: "schedule-route-test".to_string(),
            access_key_id: SecretString::new("access".to_string()),
            secret_key: SecretString::new("secret".to_string()),
            region: "us-east-1".to_string(),
            endpoint: Some("http://storage.example.test:9000".to_string()),
            use_tls: None,
            force_path_style: Some(true),
            is_default: None,
            backing_service_id: None,
            worker_credentials: None,
        })
        .await
        .expect("source is stored");
    let schedule = temps_entities::backup_schedules::ActiveModel {
        name: Set("nightly".to_string()),
        backup_type: Set("full".to_string()),
        retention_period: Set(7),
        s3_source_id: Set(source.id),
        schedule_expression: Set("0 0 3 * * *".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        tags: Set("[]".to_string()),
        target_all_services: Set(false),
        include_control_plane: Set(false),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("schedule is stored");
    backup_schedule_services::ActiveModel {
        schedule_id: Set(schedule.id),
        service_id: Set(own_a),
        created_at: Set(now),
    }
    .insert(db.as_ref())
    .await
    .expect("membership is stored");

    Some(Fixture {
        _db: test_db,
        app: configure_routes().with_state(state),
        audit,
        db,
        user,
        schedule_id: schedule.id,
        own_a,
        own_b,
        foreign,
    })
}

impl Fixture {
    fn key(&self, grants: &[Permission]) -> AuthContext {
        AuthContext::new_api_key(
            self.user.clone(),
            None,
            Some(grants.to_vec()),
            "scheduler".to_string(),
            7,
        )
    }

    async fn patch(
        &self,
        auth: Option<AuthContext>,
        body: serde_json::Value,
    ) -> (StatusCode, Option<String>, serde_json::Value) {
        let mut request = Request::builder()
            .method(Method::PATCH)
            .uri(format!("/backups/schedules/{}", self.schedule_id))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("request builds");
        request.extensions_mut().insert(RequestMetadata {
            ip_address: "203.0.113.10".to_string(),
            user_agent: "schedule-update-route-test".to_string(),
            headers: HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".to_string(),
            scheme: "http".to_string(),
            host: "localhost".to_string(),
            is_secure: false,
        });
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("router answers");
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let body = if bytes.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("JSON body")
        };
        (status, content_type, body)
    }

    async fn members(&self) -> Vec<backup_schedule_services::Model> {
        backup_schedule_services::Entity::find()
            .filter(backup_schedule_services::Column::ScheduleId.eq(self.schedule_id))
            .all(self.db.as_ref())
            .await
            .expect("memberships load")
    }

    async fn member_ids(&self) -> BTreeSet<i32> {
        self.members().await.iter().map(|m| m.service_id).collect()
    }

    fn audit_count(&self) -> usize {
        self.audit
            .operations
            .lock()
            .expect("recording audit mutex should not be poisoned")
            .len()
    }

    async fn assert_refused_without_writes(
        &self,
        grants: &[Permission],
        service_ids: &[i32],
        why: &str,
    ) {
        let before = self.members().await;
        let (status, content_type, body) = self
            .patch(
                Some(self.key(grants)),
                serde_json::json!({ "service_ids": service_ids }),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{why}: {body}");
        assert_eq!(
            content_type.as_deref(),
            Some("application/problem+json"),
            "{why}"
        );
        assert_eq!(body["title"], "Insufficient Permissions", "{why}: {body}");
        assert_eq!(self.members().await, before, "{why}: memberships changed");
        assert_eq!(self.audit_count(), 0, "{why}: a refused update was audited");
    }
}

const ALL_MEMBERSHIP_GRANTS: [Permission; 3] = [
    Permission::BackupsWrite,
    Permission::BackupsCreate,
    Permission::BackupsDelete,
];

#[tokio::test]
async fn without_a_token_it_is_401() {
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let app = configure_routes().with_state(test_state(
        db,
        Arc::new(RecordingAuditLogger::default()),
        None,
    ));
    let request = Request::builder()
        .method(Method::PATCH)
        .uri("/backups/schedules/1")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"service_ids":[9]}"#))
        .expect("request builds");
    let response = app.oneshot(request).await.expect("router answers");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_write_only_key_cannot_replace_targets() {
    let Some(fx) = fixture().await else {
        return;
    };
    fx.assert_refused_without_writes(
        &[Permission::BackupsWrite],
        &[fx.own_b],
        "backups:write alone replacing one target with another",
    )
    .await;
    fx.assert_refused_without_writes(
        &[Permission::BackupsWrite, Permission::BackupsCreate],
        &[fx.own_b],
        "a replacement that detaches without backups:delete",
    )
    .await;
    fx.assert_refused_without_writes(
        &[Permission::BackupsWrite, Permission::BackupsDelete],
        &[fx.own_a, fx.own_b],
        "a replacement that attaches without backups:create",
    )
    .await;
}

#[tokio::test]
async fn a_replacement_outside_the_callers_projects_is_refused() {
    let Some(fx) = fixture().await else {
        return;
    };
    fx.assert_refused_without_writes(
        &ALL_MEMBERSHIP_GRANTS,
        &[fx.own_a, fx.foreign],
        "attaching a service from a project the key cannot reach",
    )
    .await;
}

#[tokio::test]
async fn every_membership_grant_replaces_only_the_changed_targets() {
    let Some(fx) = fixture().await else {
        return;
    };
    // Keep `own_a` and add `own_b`, then swap `own_a` out: the kept row
    // must be the original one, not a delete-and-reinsert.
    let (status, _, body) = fx
        .patch(
            Some(fx.key(&ALL_MEMBERSHIP_GRANTS)),
            serde_json::json!({ "service_ids": [fx.own_a, fx.own_b] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let kept = fx
        .members()
        .await
        .into_iter()
        .find(|m| m.service_id == fx.own_b)
        .expect("own_b was attached");

    let (status, _, body) = fx
        .patch(
            Some(fx.key(&ALL_MEMBERSHIP_GRANTS)),
            serde_json::json!({ "service_ids": [fx.own_b] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], fx.schedule_id, "{body}");
    assert_eq!(fx.member_ids().await, BTreeSet::from([fx.own_b]));
    let still = fx
        .members()
        .await
        .into_iter()
        .find(|m| m.service_id == fx.own_b)
        .expect("own_b is still attached");
    assert_eq!(still.created_at, kept.created_at, "own_b was re-inserted");
    assert_eq!(fx.audit_count(), 2, "each successful update is audited");
}

#[tokio::test]
async fn a_write_only_key_can_still_edit_metadata() {
    let Some(fx) = fixture().await else {
        return;
    };
    let (status, _, body) = fx
        .patch(
            Some(fx.key(&[Permission::BackupsWrite])),
            serde_json::json!({ "name": "renamed" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "renamed", "{body}");
    assert_eq!(fx.member_ids().await, BTreeSet::from([fx.own_a]));
    assert_eq!(fx.audit_count(), 1);
}
