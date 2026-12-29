// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sender domains a project registers and verifies for itself.
//!
//! These routes live under the project path so that a project-scoped API key
//! can reach them. Granting an existing, possibly shared, domain stays under
//! `/email-domains/{id}/projects/{project_id}` and needs instance authority.

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use temps_authz::{permission_guard, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::{problemdetails::Problem, AuditContext, RequestMetadata};
use tracing::{error, warn};

use super::audit::{
    EmailDomainCreatedAudit, EmailDomainProjectAuthorizedAudit, EmailDomainVerifiedAudit,
};
use super::domains::require_same_origin_session;
use super::types::{
    AppState, CreateProjectEmailDomainRequest, DnsRecordResponse, EmailDomainResponse,
    EmailDomainWithDnsResponse,
};
use crate::services::DomainWithDnsRecords;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/email-domains",
            post(create_project_email_domain),
        )
        .route(
            "/projects/{project_id}/email-domains/{domain_id}/verify",
            post(verify_project_email_domain),
        )
}

fn domain_with_dns_response(result: DomainWithDnsRecords) -> EmailDomainWithDnsResponse {
    EmailDomainWithDnsResponse {
        domain: EmailDomainResponse {
            id: result.domain.id,
            provider_id: result.domain.provider_id,
            domain: result.domain.domain,
            status: result.domain.status,
            last_verified_at: result.domain.last_verified_at.map(|dt| dt.to_rfc3339()),
            verification_error: result.domain.verification_error,
            created_at: result.domain.created_at.to_rfc3339(),
            updated_at: result.domain.updated_at.to_rfc3339(),
        },
        dns_records: result
            .dns_records
            .into_iter()
            .map(|r| DnsRecordResponse {
                record_type: r.record_type,
                name: r.name,
                value: r.value,
                priority: r.priority,
                status: r.status.into(),
            })
            .collect(),
    }
}

/// Register a new sender domain for this project
///
/// Creates the domain with the email provider and grants it to this project
/// only, so the project's deployments may send from it once it is verified.
/// A domain already registered in Temps is refused with 409: an administrator
/// grants an existing domain to further projects. A project-scoped API key may
/// call this for its own project.
#[utoipa::path(
    tag = "Email Domains",
    post,
    path = "/projects/{project_id}/email-domains",
    params(("project_id" = i32, Path, description = "Project that may send from the new domain")),
    request_body = CreateProjectEmailDomainRequest,
    responses(
        (status = 201, description = "Domain registered and granted to the project", body = EmailDomainWithDnsResponse),
        (status = 400, description = "Invalid domain name, or no provider_id while zero or several active providers are configured"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, a credential scoped to another project, or a cross-origin browser request"),
        (status = 404, description = "Project or provider not found"),
        (status = 409, description = "Domain already registered in Temps"),
        (status = 500, description = "Provider or database failure")
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_project_email_domain(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    axum::Extension(metadata): axum::Extension<RequestMetadata>,
    Path(project_id): Path<i32>,
    Json(request): Json<CreateProjectEmailDomainRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsCreate);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    require_same_origin_session(&auth, &metadata)?;

    let result = state
        .domain_service
        .create_for_project(project_id, request.provider_id, &request.domain)
        .await
        .map_err(|error| {
            warn!(
                project_id,
                domain = %request.domain,
                error = %error,
                "Registering a sender domain for a project failed"
            );
            Problem::from(error)
        })?;

    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    let created = EmailDomainCreatedAudit {
        context: context.clone(),
        domain_id: result.domain.id,
        domain: result.domain.domain.clone(),
        provider_id: result.domain.provider_id,
    };
    if let Err(error) = state.audit_service.create_audit_log(&created).await {
        error!(
            domain_id = result.domain.id,
            project_id,
            error = %error,
            "Failed to audit a project's sender-domain registration"
        );
    }
    let granted = EmailDomainProjectAuthorizedAudit {
        context,
        correlation_id: uuid::Uuid::new_v4(),
        domain_id: result.domain.id,
        project_id,
        success: true,
    };
    if let Err(error) = state.audit_service.create_audit_log(&granted).await {
        error!(
            domain_id = result.domain.id,
            project_id,
            error = %error,
            "Failed to audit a project's grant of its new sender domain"
        );
    }

    Ok((StatusCode::CREATED, Json(domain_with_dns_response(result))))
}

/// Verify a sender domain granted to this project
///
/// Checks the domain's DNS records with its provider. A domain not granted to
/// this project answers 404. A project-scoped API key may call this for its
/// own project. A domain on an SMTP relay, which cannot check DNS, answers
/// 403: only an administrator verifies it, after confirming its owner.
#[utoipa::path(
    tag = "Email Domains",
    post,
    path = "/projects/{project_id}/email-domains/{domain_id}/verify",
    params(
        ("project_id" = i32, Path, description = "Project the domain is granted to"),
        ("domain_id" = i32, Path, description = "Email domain ID")
    ),
    responses(
        (status = 200, description = "Domain verification result with DNS records", body = EmailDomainWithDnsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, a credential scoped to another project, a cross-origin browser request, or a domain whose provider cannot check that the project controls it (an SMTP relay)"),
        (status = 404, description = "Domain not granted to this project"),
        (status = 500, description = "Provider or database failure")
    ),
    security(("bearer_auth" = []))
)]
pub async fn verify_project_email_domain(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    axum::Extension(metadata): axum::Extension<RequestMetadata>,
    Path((project_id, domain_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    require_same_origin_session(&auth, &metadata)?;

    let result = state
        .domain_service
        .verify_for_project(project_id, domain_id)
        .await
        .map_err(|error| {
            warn!(
                project_id,
                domain_id,
                error = %error,
                "Verifying a project's sender domain failed"
            );
            Problem::from(error)
        })?;

    let audit = EmailDomainVerifiedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        domain_id: result.domain.id,
        domain: result.domain.domain.clone(),
        status: result.domain.status.clone(),
    };
    if let Err(error) = state.audit_service.create_audit_log(&audit).await {
        error!(
            domain_id,
            project_id,
            error = %error,
            "Failed to audit a project's sender-domain verification"
        );
    }

    Ok(Json(domain_with_dns_response(result)))
}

#[cfg(test)]
mod tests {
    use super::super::emails::tests::{
        create_test_project, setup_test_env, test_request_metadata, test_user,
    };
    use super::*;
    use crate::providers::{EmailProviderType, SmtpCredentials, SmtpEncryption};
    use crate::services::{CreateProviderRequest, ProviderCredentials};
    use axum::body::Body;
    use axum::http::Request;
    use axum::middleware;
    use sea_orm::{
        ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter,
    };
    use temps_authz::{ApiKeyScope, AuthContext, Permission, Role};
    use temps_entities::{email_domain_projects, email_domains};
    use tower::ServiceExt;

    fn project_key(project_id: i32, environment_id: Option<i32>) -> AuthContext {
        AuthContext::new_api_key(
            test_user(),
            Some(Role::User),
            None,
            "project key".to_string(),
            1,
        )
        .with_api_key_scope(Some(ApiKeyScope {
            project_id,
            environment_id,
        }))
    }

    fn app(state: Arc<AppState>, auth: AuthContext) -> Router {
        let inject = middleware::from_fn(
            move |mut req: Request<Body>, next: axum::middleware::Next| {
                let auth = auth.clone();
                async move {
                    req.extensions_mut().insert(auth);
                    req.extensions_mut().insert(test_request_metadata());
                    next.run(req).await
                }
            },
        );
        routes().layer(inject).with_state(state)
    }

    fn register(project_id: i32, domain: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(format!("/projects/{project_id}/email-domains"))
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({ "domain": domain }).to_string(),
            ))
            .unwrap()
    }

    fn verify(project_id: i32, domain_id: i32) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(format!(
                "/projects/{project_id}/email-domains/{domain_id}/verify"
            ))
            .body(Body::empty())
            .unwrap()
    }

    async fn json_body(response: axum::response::Response) -> serde_json::Value {
        use http_body_util::BodyExt;
        let body = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&body).unwrap()
    }

    /// An SMTP provider registers identities without any network call.
    async fn create_smtp_provider(state: &AppState) -> i32 {
        state
            .provider_service
            .create(CreateProviderRequest {
                name: format!("Relay {}", uuid::Uuid::new_v4()),
                provider_type: EmailProviderType::Smtp,
                region: String::new(),
                credentials: ProviderCredentials::Smtp(SmtpCredentials {
                    host: "127.0.0.1".to_string(),
                    port: 2525,
                    username: None,
                    password: None,
                    encryption: SmtpEncryption::None,
                    accept_invalid_certs: false,
                }),
            })
            .await
            .unwrap()
            .id
    }

    async fn grants_for(db: &temps_test_utils::TestDatabase, project_id: i32) -> usize {
        email_domain_projects::Entity::find()
            .filter(email_domain_projects::Column::ProjectId.eq(project_id))
            .all(db.db.as_ref())
            .await
            .unwrap()
            .len()
    }

    #[tokio::test]
    async fn project_key_registers_a_sender_domain_for_its_own_project() {
        let Some((db, state)) = setup_test_env().await else {
            return;
        };
        create_smtp_provider(&state).await;
        let project = create_test_project(&db.db).await;
        let other_project = create_test_project(&db.db).await;

        let response = app(state.clone(), project_key(project, None))
            .oneshot(register(project, "mail.example.test"))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CREATED);
        let body = json_body(response).await;
        assert_eq!(body["domain"]["domain"], "mail.example.test");
        let domain_id = body["domain"]["id"].as_i64().unwrap() as i32;
        assert!(state
            .domain_service
            .is_authorized_for_project(domain_id, project)
            .await
            .unwrap());
        assert!(!state
            .domain_service
            .is_authorized_for_project(domain_id, other_project)
            .await
            .unwrap());

        // An SMTP relay cannot prove the project controls the domain, so the
        // project cannot verify it itself.
        let verified = app(state.clone(), project_key(project, None))
            .oneshot(verify(project, domain_id))
            .await
            .unwrap();
        assert_eq!(verified.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn project_key_cannot_register_or_verify_for_another_project() {
        let Some((db, state)) = setup_test_env().await else {
            return;
        };
        let provider_id = create_smtp_provider(&state).await;
        let project = create_test_project(&db.db).await;
        let other_project = create_test_project(&db.db).await;
        let owned = state
            .domain_service
            .create_for_project(other_project, Some(provider_id), "owned.example.test")
            .await
            .unwrap();

        let key = app(state.clone(), project_key(project, None));
        let response = key
            .clone()
            .oneshot(register(other_project, "mail.example.test"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = key
            .oneshot(verify(other_project, owned.domain.id))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(state.domain_service.list().await.unwrap().len(), 1);
        assert_eq!(grants_for(&db, project).await, 0);
    }

    #[tokio::test]
    async fn caller_without_email_domains_create_is_refused() {
        let Some((db, state)) = setup_test_env().await else {
            return;
        };
        create_smtp_provider(&state).await;
        let project = create_test_project(&db.db).await;
        let read_write_only = AuthContext::new_api_key(
            test_user(),
            None,
            Some(vec![
                Permission::EmailDomainsRead,
                Permission::EmailDomainsWrite,
            ]),
            "read-write key".to_string(),
            2,
        )
        .with_api_key_scope(Some(ApiKeyScope {
            project_id: project,
            environment_id: None,
        }));

        let response = app(state.clone(), read_write_only)
            .oneshot(register(project, "mail.example.test"))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(state.domain_service.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_existing_domain_is_a_conflict_and_grants_nothing() {
        let Some((db, state)) = setup_test_env().await else {
            return;
        };
        let provider_id = create_smtp_provider(&state).await;
        let project = create_test_project(&db.db).await;
        let shared = email_domains::ActiveModel {
            provider_id: Set(provider_id),
            domain: Set("shared.example.test".to_string()),
            status: Set("verified".to_string()),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let response = app(state.clone(), project_key(project, None))
            .oneshot(register(project, "Shared.Example.test"))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(grants_for(&db, project).await, 0);
        assert!(!state
            .domain_service
            .is_authorized_for_project(shared.id, project)
            .await
            .unwrap());
    }

    /// A domain an administrator stored with its root dot is the same domain
    /// a project names without it: a conflict, no second row, no grant.
    #[tokio::test]
    async fn an_existing_domain_stored_with_a_root_dot_is_a_conflict() {
        let Some((db, state)) = setup_test_env().await else {
            return;
        };
        let provider_id = create_smtp_provider(&state).await;
        let project = create_test_project(&db.db).await;
        email_domains::ActiveModel {
            provider_id: Set(provider_id),
            domain: Set("Rooted.Example.test.".to_string()),
            status: Set("verified".to_string()),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let response = app(state.clone(), project_key(project, None))
            .oneshot(register(project, "rooted.example.test"))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(grants_for(&db, project).await, 0);
        assert_eq!(
            email_domains::Entity::find()
                .count(db.db.as_ref())
                .await
                .unwrap(),
            1,
            "no second row for the same domain"
        );
    }

    #[tokio::test]
    async fn verifying_a_domain_not_granted_to_the_project_is_not_found() {
        let Some((db, state)) = setup_test_env().await else {
            return;
        };
        let provider_id = create_smtp_provider(&state).await;
        let project = create_test_project(&db.db).await;
        let shared = email_domains::ActiveModel {
            provider_id: Set(provider_id),
            domain: Set("shared.example.test".to_string()),
            status: Set("pending".to_string()),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let response = app(state.clone(), project_key(project, None))
            .oneshot(verify(project, shared.id))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let unchanged = state.domain_service.get(shared.id).await.unwrap();
        assert_eq!(unchanged.status, "pending");
    }

    #[tokio::test]
    async fn environment_scoped_key_is_refused() {
        let Some((db, state)) = setup_test_env().await else {
            return;
        };
        create_smtp_provider(&state).await;
        let project = create_test_project(&db.db).await;
        let key = app(state.clone(), project_key(project, Some(9)));

        let response = key
            .clone()
            .oneshot(register(project, "mail.example.test"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = key.oneshot(verify(project, 1)).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(state.domain_service.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn cross_origin_browser_session_is_refused() {
        let Some((db, state)) = setup_test_env().await else {
            return;
        };
        create_smtp_provider(&state).await;
        let project = create_test_project(&db.db).await;

        let response = app(
            state.clone(),
            AuthContext::new_session(test_user(), Role::Admin),
        )
        .oneshot(register(project, "mail.example.test"))
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(state.domain_service.list().await.unwrap().is_empty());
    }

    fn admin_domains_app(state: Arc<AppState>, auth: AuthContext) -> Router {
        let inject = middleware::from_fn(
            move |mut req: Request<Body>, next: axum::middleware::Next| {
                let auth = auth.clone();
                async move {
                    req.extensions_mut().insert(auth);
                    req.extensions_mut().insert(test_request_metadata());
                    next.run(req).await
                }
            },
        );
        super::super::domains::routes()
            .layer(inject)
            .with_state(state)
    }

    fn deployment_send(domain: &str) -> crate::services::SendEmailRequest {
        crate::services::SendEmailRequest {
            from: format!("app@{domain}"),
            from_name: None,
            to: vec!["someone@example.org".to_string()],
            cc: None,
            bcc: None,
            reply_to: None,
            subject: "Hello".to_string(),
            html: None,
            text: Some("Hello".to_string()),
            headers: None,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
            tags: None,
            track_opens: false,
            track_clicks: false,
        }
    }

    /// A domain a project key registers starts pending and sends nothing:
    /// the project's deployment sends are captured. The project cannot verify
    /// it on a provider that does not check DNS; once an administrator has,
    /// the same send is no longer captured as unverified.
    #[tokio::test]
    async fn a_project_registered_domain_sends_nothing_until_verified() {
        let Some((db, state)) = setup_test_env().await else {
            return;
        };
        create_smtp_provider(&state).await;
        let project = create_test_project(&db.db).await;
        let key = app(state.clone(), project_key(project, None));

        let registered = json_body(
            key.clone()
                .oneshot(register(project, "pending.example.test"))
                .await
                .unwrap(),
        )
        .await;
        let domain_id = registered["domain"]["id"].as_i64().unwrap() as i32;
        assert_eq!(registered["domain"]["status"], "pending");

        let sent = state
            .email_service
            .send_for_project(
                deployment_send("pending.example.test"),
                project,
                "send-1".into(),
            )
            .await
            .unwrap();
        assert_eq!(sent.status, "captured");
        let stored = state.email_service.get(sent.id).await.unwrap();
        assert!(
            stored
                .error_message
                .as_deref()
                .is_some_and(|message| message.contains("not verified")),
            "{stored:?}"
        );

        let refused = key.oneshot(verify(project, domain_id)).await.unwrap();
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            state.domain_service.get(domain_id).await.unwrap().status,
            "pending"
        );
    }

    /// A name a project key registered, whoever owns it, blocks every other
    /// registration of it, an administrator's included, until an
    /// administrator deletes it with `DELETE /email-domains/{id}`. The name
    /// is then free again.
    #[tokio::test]
    async fn an_administrator_removes_a_domain_a_project_registered() {
        let Some((db, state)) = setup_test_env().await else {
            return;
        };
        let provider_id = create_smtp_provider(&state).await;
        let project = create_test_project(&db.db).await;
        let other_project = create_test_project(&db.db).await;

        let registered = json_body(
            app(state.clone(), project_key(project, None))
                .oneshot(register(project, "claimed.example.test"))
                .await
                .unwrap(),
        )
        .await;
        let domain_id = registered["domain"]["id"].as_i64().unwrap() as i32;

        let other = app(state.clone(), project_key(other_project, None))
            .oneshot(register(other_project, "claimed.example.test"))
            .await
            .unwrap();
        assert_eq!(other.status(), StatusCode::CONFLICT);
        assert!(matches!(
            state
                .domain_service
                .create(crate::services::CreateDomainRequest {
                    provider_id,
                    domain: "claimed.example.test".to_string(),
                })
                .await,
            Err(crate::errors::EmailError::DomainAlreadyExists { .. })
        ));

        let deleted = admin_domains_app(
            state.clone(),
            AuthContext::new_api_key(test_user(), Some(Role::Admin), None, "admin".into(), 2),
        )
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/email-domains/{domain_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
        assert_eq!(grants_for(&db, project).await, 0);

        let again = app(state.clone(), project_key(other_project, None))
            .oneshot(register(other_project, "claimed.example.test"))
            .await
            .unwrap();
        assert_eq!(again.status(), StatusCode::CREATED);
    }

    /// A project key still cannot grant an existing domain, to its own
    /// project or any other: that stays an administrator's decision.
    #[tokio::test]
    async fn a_project_key_cannot_grant_an_existing_domain() {
        let Some((db, state)) = setup_test_env().await else {
            return;
        };
        let provider_id = create_smtp_provider(&state).await;
        let project = create_test_project(&db.db).await;
        let other_project = create_test_project(&db.db).await;
        let shared = email_domains::ActiveModel {
            provider_id: Set(provider_id),
            domain: Set("shared.example.test".to_string()),
            status: Set("verified".to_string()),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();

        let key = project_key(project, None);
        assert!(!key
            .api_key_scope()
            .is_some_and(|scope| scope.allows_request(
                &axum::http::Method::POST,
                &format!("/api/email-domains/{}/projects/{project}", shared.id)
            )));
        for target in [project, other_project] {
            let response = admin_domains_app(state.clone(), key.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/email-domains/{}/projects/{target}", shared.id))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "project {target}");
            assert_eq!(grants_for(&db, target).await, 0);
        }
    }
}
