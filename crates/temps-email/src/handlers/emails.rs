// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Email sending handlers

mod body;

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use temps_authz::{permission_guard, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::{
    error_builder::{bad_request, conflict, forbidden, internal_server_error, not_found},
    problemdetails::Problem,
    RequestMetadata,
};
use tracing::error;
use uuid::Uuid;

use body::{read_send_body, SendBody};

use super::audit::{
    DeploymentEmailPrincipal, EmailResendCompletedAudit, EmailResendRequestedAudit,
    EmailSendRequestedAudit, EmailSentAudit,
};
use super::types::{
    AppState, EmailResponse, EmailStatsResponse, ListEmailsQuery, PaginatedEmailsResponse,
    SendEmailRequestBody, SendEmailResponseBody,
};
use crate::attachments::{EmailAttachment, MAX_SEND_BODY_BYTES};
use crate::services::attachment_store::StoredAttachment;
use crate::services::{ListEmailsOptions, SendEmailRequest};

#[derive(Serialize)]
struct CanonicalEmailAuditRequest<'a> {
    from: &'a str,
    from_name: &'a Option<String>,
    to: &'a [String],
    cc: &'a Option<Vec<String>>,
    bcc: &'a Option<Vec<String>>,
    reply_to: &'a Option<String>,
    subject: &'a str,
    html: &'a Option<String>,
    text: &'a Option<String>,
    headers: BTreeMap<&'a str, &'a str>,
    in_reply_to: &'a Option<String>,
    references: &'a Option<Vec<String>>,
    attachments: Vec<StoredAttachment>,
    tags: &'a Option<Vec<String>>,
    track_opens: Option<bool>,
    track_clicks: Option<bool>,
}

fn email_request_fingerprint(
    request: &SendEmailRequestBody,
    attachments: &[EmailAttachment],
) -> Result<String, serde_json::Error> {
    let headers = request
        .headers
        .as_ref()
        .map(|headers| {
            headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect()
        })
        .unwrap_or_default();
    let canonical = CanonicalEmailAuditRequest {
        from: &request.from,
        from_name: &request.from_name,
        to: &request.to,
        cc: &request.cc,
        bcc: &request.bcc,
        reply_to: &request.reply_to,
        subject: &request.subject,
        html: &request.html,
        text: &request.text,
        headers,
        in_reply_to: &request.in_reply_to,
        references: &request.references,
        attachments: attachments.iter().map(Into::into).collect(),
        tags: &request.tags,
        track_opens: request.track_opens,
        track_clicks: request.track_clicks,
    };
    serde_json::to_vec(&canonical).map(|bytes| hex::encode(Sha256::digest(bytes)))
}

/// Configure email routes
pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // Only sending takes a large body; see `body`.
        .route(
            "/emails",
            post(send_email).layer(DefaultBodyLimit::max(MAX_SEND_BODY_BYTES)),
        )
        .route("/emails", get(list_emails))
        .route("/emails/{id}", get(get_email))
        .route("/emails/{id}/resend", post(resend_email))
        .route("/emails/stats", get(get_email_stats))
}

/// Send an email
#[utoipa::path(
    tag = "Emails",
    post,
    path = "/emails",
    request_body = SendEmailRequestBody,
    params(
        ("Idempotency-Key" = Option<String>, Header, description = "Required for deployment-token requests. Reusing a key with the same payload returns the original delivery; reusing it with a different payload returns 409.")
    ),
    responses(
        (status = 201, description = "Email sent, or captured without delivery (`status` says which; with no email provider configured every email is captured)", body = SendEmailResponseBody),
        (status = 400, description = "Invalid request or domain not verified"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or a deployment token sending from a domain not granted to its project while an email provider is configured"),
        (status = 408, description = "The body did not arrive in time"),
        (status = 409, description = "Idempotency key was already used with a different payload"),
        (status = 413, description = "The request is larger than 10 MiB, counting its attachments as base64"),
        (status = 500, description = "Internal server error"),
        (status = 503, description = "Too many large emails are being sent at once; repeat the request after the `Retry-After` delay")
    ),
    security(("bearer_auth" = []))
)]
pub async fn send_email(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    axum::Extension(metadata): axum::Extension<RequestMetadata>,
    headers: HeaderMap,
    request: Request,
) -> Result<Response, Problem> {
    permission_guard!(auth, EmailsSend);

    let SendBody {
        request,
        attachments,
        _permit,
    } = match read_send_body(&state.email_service, request).await {
        Ok(body) => body,
        Err(error) => return Ok(error.into_response()),
    };

    // Validate request
    if request.to.is_empty() {
        return Err(bad_request()
            .detail("At least one recipient is required")
            .build());
    }

    if request.html.is_none() && request.text.is_none() {
        return Err(bad_request()
            .detail("Either html or text body is required")
            .build());
    }

    if let Err(crate::errors::EmailError::Validation(msg)) =
        crate::services::validate_email_recipients(
            &request.to,
            request.cc.as_deref(),
            request.bcc.as_deref(),
            request.reply_to.as_deref(),
        )
        .and_then(|()| {
            crate::threading::validate_reply_ids(
                request.in_reply_to.as_deref(),
                request.references.as_deref(),
            )
        })
    {
        return Err(bad_request().detail(msg).build());
    }

    let send_request = SendEmailRequest {
        from: request.from.clone(),
        from_name: request.from_name.clone(),
        to: request.to.clone(),
        cc: request.cc.clone(),
        bcc: request.bcc.clone(),
        reply_to: request.reply_to.clone(),
        subject: request.subject.clone(),
        html: request.html.clone(),
        text: request.text.clone(),
        headers: request.headers.clone(),
        in_reply_to: request.in_reply_to.clone(),
        references: request.references.clone(),
        attachments: attachments.clone(),
        tags: request.tags.clone(),
        track_opens: request.track_opens.unwrap_or(false),
        track_clicks: request.track_clicks.unwrap_or(false),
    };

    let deployment = auth.deployment_token_info();
    let deployment_idempotency_key = deployment
        .as_ref()
        .map(|_| deployment_idempotency_key(&headers))
        .transpose()?;
    let deployment_principal = deployment
        .as_ref()
        .map(|principal| DeploymentEmailPrincipal {
            token_id: principal.token_id,
            token_name: principal.token_name.clone(),
            project_id: principal.project_id,
            environment_id: principal.environment_id,
            deployment_id: principal.deployment_id,
        });
    let correlation_id = Uuid::new_v4();
    let sender_domain = request
        .from
        .rsplit_once('@')
        .map(|(_, domain)| domain.to_ascii_lowercase())
        .unwrap_or_else(|| "invalid".to_string());
    let recipient_count = request.to.len()
        + request.cc.as_ref().map_or(0, Vec::len)
        + request.bcc.as_ref().map_or(0, Vec::len);
    let request_fingerprint =
        email_request_fingerprint(&request, &attachments).map_err(|serialization_error| {
            error!("Could not fingerprint email request for auditing: {serialization_error}");
            internal_server_error()
                .title("Email Audit Preparation Failed")
                .detail("The email was not sent because its audit fingerprint could not be created")
                .build()
        })?;
    let request_audit = EmailSendRequestedAudit {
        user_id: auth.user_id_opt(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
        deployment_principal: deployment_principal.clone(),
        correlation_id,
        sender_domain: sender_domain.clone(),
        recipient_count,
        request_fingerprint: request_fingerprint.clone(),
    };
    state
        .audit_service
        .create_audit_log(&request_audit)
        .await
        .map_err(|audit_error| {
            error!("Refusing unaudited email send: {audit_error}");
            internal_server_error()
                .title("Audit Log Unavailable")
                .detail("The email was not sent because its audit record could not be stored")
                .build()
        })?;

    let result = if let Some(deployment) = deployment.as_ref() {
        let Some(idempotency_key) = deployment_idempotency_key else {
            return Err(internal_server_error()
                .title("Idempotency Validation Failed")
                .detail("The validated deployment idempotency key was unavailable")
                .build());
        };
        state
            .email_service
            .send_for_project(send_request, deployment.project_id, idempotency_key)
            .await
    } else {
        state.email_service.send(send_request).await
    }
    .map_err(|e| {
        error!("Failed to send email: {}", e);
        match &e {
            crate::errors::EmailError::DomainNotVerified(msg) => {
                bad_request().detail(msg.clone()).build()
            }
            crate::errors::EmailError::Validation(msg) => bad_request().detail(msg.clone()).build(),
            crate::errors::EmailError::DomainNotAuthorized { .. } => {
                forbidden().detail(e.to_string()).build()
            }
            crate::errors::EmailError::IdempotencyConflict { .. } => {
                conflict().detail(e.to_string()).build()
            }
            _ => internal_server_error()
                .detail(format!("Failed to send email: {}", e))
                .build(),
        }
    })?;

    // Create audit log
    let audit = EmailSentAudit {
        user_id: auth.user_id_opt(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
        deployment_principal,
        correlation_id,
        email_id: result.id,
        sender_domain,
        recipient_count,
        request_fingerprint,
    };

    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    let response = SendEmailResponseBody {
        id: result.id.to_string(),
        status: result.status,
        provider_message_id: result.provider_message_id,
    };

    Ok((StatusCode::CREATED, Json(response)).into_response())
}

fn deployment_idempotency_key(headers: &HeaderMap) -> Result<String, Problem> {
    const HEADER: &str = "idempotency-key";
    let value = headers
        .get(HEADER)
        .ok_or_else(|| {
            bad_request()
                .detail("Deployment-token email requests require an Idempotency-Key header")
                .build()
        })?
        .to_str()
        .map_err(|_| {
            bad_request()
                .detail("Idempotency-Key must contain visible ASCII characters")
                .build()
        })?;

    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.'))
    {
        return Err(bad_request()
            .detail(
                "Idempotency-Key must be 1-128 characters using letters, digits, '-', '_', ':' or '.'",
            )
            .build());
    }

    Ok(value.to_string())
}

/// List emails with optional filtering
#[utoipa::path(
    tag = "Emails",
    get,
    path = "/emails",
    params(ListEmailsQuery),
    responses(
        (status = 200, description = "List of emails", body = PaginatedEmailsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_emails(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListEmailsQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailsRead);
    // A credential bound to one project lists only that project's emails,
    // and asking for a project the caller cannot access is refused.
    if let Some(project_id) = query.project_id {
        project_scope_guard!(auth, project_id);
        project_access_guard!(auth, project_id, state.project_access_checker);
    }
    let project_id = auth.project_id().or(query.project_id);
    let hidden_project_ids = hidden_email_project_ids(&state, &auth).await?;

    let options = ListEmailsOptions {
        domain_id: query.domain_id,
        project_id,
        status: query.status,
        from_address: query.from_address,
        page: query.page,
        page_size: query.page_size,
        hidden_project_ids,
    };

    let (emails, total) = state.email_service.list(options).await.map_err(|e| {
        error!("Failed to list emails: {}", e);
        internal_server_error()
            .detail("Failed to list emails")
            .build()
    })?;

    let data: Vec<EmailResponse> = emails.into_iter().map(EmailResponse::from).collect();

    let response = PaginatedEmailsResponse {
        data,
        total,
        page: query.page.unwrap_or(1),
        page_size: temps_core::pagination::clamp_page_size(query.page_size),
    };

    Ok(Json(response))
}

/// Get an email by ID
#[utoipa::path(
    tag = "Emails",
    get,
    path = "/emails/{id}",
    responses(
        (status = 200, description = "Email details", body = EmailResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Email not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = String, Path, description = "Email ID (UUID)")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_email(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailsRead);

    let email_id = Uuid::parse_str(&id)
        .map_err(|_| bad_request().detail("Invalid email ID format").build())?;

    let email = visible_email(&state, &auth, email_id).await?;

    Ok(Json(EmailResponse::from(email)))
}

/// Load email `email_id` if this caller may see it, for every `/emails/{id}`
/// endpoint.
///
/// An email in a project hidden from the caller, or outside the project a
/// scoped credential is bound to, answers exactly like an email that does not
/// exist: the same 404 and the same detail, so the endpoint does not confirm
/// that another project's email exists. Call it before anything that acts on
/// the email or records an audit entry for it.
pub(super) async fn visible_email(
    state: &AppState,
    auth: &temps_authz::AuthContext,
    email_id: Uuid,
) -> Result<temps_entities::emails::Model, Problem> {
    let email = state.email_service.get(email_id).await;
    ensure_visible(state, auth, email_id, email).await
}

/// The rule of [`visible_email`], for an email loaded in part or in full.
async fn ensure_visible(
    state: &AppState,
    auth: &temps_authz::AuthContext,
    email_id: Uuid,
    email: Result<temps_entities::emails::Model, crate::errors::EmailError>,
) -> Result<temps_entities::emails::Model, Problem> {
    let email_not_found = || {
        not_found()
            .detail(format!("Email {email_id} not found"))
            .build()
    };
    let email = match email {
        Ok(email) => email,
        Err(crate::errors::EmailError::EmailNotFound(_)) => return Err(email_not_found()),
        Err(error) => {
            error!(email_id = %email_id, error = %error, "Failed to load email");
            return Err(internal_server_error()
                .detail(format!("Could not load email {email_id}"))
                .build());
        }
    };
    let hidden_project_ids = hidden_email_project_ids(state, auth).await?;
    let visible = match email.project_id {
        Some(project_id) => {
            auth.is_scoped_to_project(project_id) && !hidden_project_ids.contains(&project_id)
        }
        None => auth.project_id().is_none(),
    };
    if !visible {
        return Err(email_not_found());
    }
    Ok(email)
}

/// Projects whose emails this caller may not read: those the project access
/// checker hides from a user who is not an instance or platform
/// administrator. Fails closed when the check cannot be completed.
async fn hidden_email_project_ids(
    state: &AppState,
    auth: &temps_authz::AuthContext,
) -> Result<Vec<i32>, Problem> {
    if auth.bypasses_project_membership() {
        return Ok(Vec::new());
    }
    let (Some(checker), Some(user_id)) =
        (state.project_access_checker.as_ref(), auth.user_id_opt())
    else {
        return Ok(Vec::new());
    };
    let hidden = checker.hidden_project_ids(user_id).await.map_err(|error| {
        error!(
            user_id,
            error = %error,
            "Project visibility check failed while reading emails"
        );
        internal_server_error()
            .title("Project Access Check Failed")
            .detail(format!(
                "Could not verify which projects' emails user {user_id} may read"
            ))
            .build()
    })?;
    Ok(hidden.unwrap_or_default())
}

/// Resend a captured email
///
/// Delivers a `captured` email again under the same ID, re-running the
/// domain, project-authorization, suppression and provider checks. Use it
/// once whatever captured the email is fixed (e.g. sending was enabled for
/// its domain). The response `status` is the new outcome and can be
/// `captured` again if the cause is still present. Deployment tokens retry by
/// repeating the send with the same `Idempotency-Key` instead.
#[utoipa::path(
    tag = "Emails",
    post,
    path = "/emails/{id}/resend",
    responses(
        (status = 200, description = "Delivery attempted; `status` is the new outcome", body = SendEmailResponseBody),
        (status = 400, description = "Invalid email ID"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or a deployment token"),
        (status = 404, description = "Email not found"),
        (status = 409, description = "The email cannot be resent in its current state (already sent, delivery outcome unknown, still sending, suppressed recipients, or attached files that are no longer kept: they are deleted 7 days after the email was captured)"),
        (status = 500, description = "Internal server error"),
        (status = 503, description = "Too many large emails are being sent at once; repeat the request after the `Retry-After` delay")
    ),
    params(
        ("id" = String, Path, description = "Email ID (UUID)")
    ),
    security(("bearer_auth" = []))
)]
pub async fn resend_email(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    axum::Extension(metadata): axum::Extension<RequestMetadata>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailsSend);

    if auth.deployment_token_info().is_some() {
        return Err(forbidden()
            .detail(
                "Deployment tokens cannot resend emails; repeat the send with the same \
                 Idempotency-Key instead",
            )
            .build());
    }

    let email_id = Uuid::parse_str(&id)
        .map_err(|_| bad_request().detail("Invalid email ID format").build())?;

    // Before the audit entry and the resend: an email the caller cannot see
    // is neither resent nor confirmed to exist. Its texts can be large and are
    // left for the resend, which bounds how many it holds.
    let outline = state.email_service.outline(email_id).await;
    let email = outline.map(|outline| outline.email);
    ensure_visible(&state, &auth, email_id, email).await?;

    let correlation_id = Uuid::new_v4();
    let request_audit = EmailResendRequestedAudit {
        user_id: auth.user_id_opt(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
        correlation_id,
        email_id,
    };
    state
        .audit_service
        .create_audit_log(&request_audit)
        .await
        .map_err(|audit_error| {
            error!("Refusing unaudited resend of email {email_id}: {audit_error}");
            internal_server_error()
                .title("Audit Log Unavailable")
                .detail("The email was not resent because its audit record could not be stored")
                .build()
        })?;

    let result = state.email_service.resend(email_id).await.map_err(|e| {
        error!("Failed to resend email {email_id}: {e}");
        Problem::from(e)
    })?;

    let audit = EmailResendCompletedAudit {
        user_id: auth.user_id_opt(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
        correlation_id,
        email_id,
        status: result.status.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log for resend of email {email_id}: {e}");
    }

    Ok(Json(SendEmailResponseBody {
        id: result.id.to_string(),
        status: result.status,
        provider_message_id: result.provider_message_id,
    }))
}

/// Get email statistics
#[utoipa::path(
    tag = "Emails",
    get,
    path = "/emails/stats",
    params(
        ("domain_id" = Option<i32>, Query, description = "Optional domain ID to filter stats")
    ),
    responses(
        (status = 200, description = "Email statistics", body = EmailStatsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_email_stats(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Query(query): Query<StatsQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailsRead);

    let stats = state
        .email_service
        .count_by_status(query.domain_id)
        .await
        .map_err(|e| {
            error!("Failed to get email stats: {}", e);
            internal_server_error()
                .detail("Failed to get email statistics")
                .build()
        })?;

    let response = EmailStatsResponse {
        total: stats.total,
        sent: stats.sent,
        failed: stats.failed,
        queued: stats.queued,
        captured: stats.captured,
        sending: stats.sending,
        delivery_unknown: stats.delivery_unknown,
    };

    Ok(Json(response))
}

#[derive(Debug, serde::Deserialize)]
pub struct StatsQuery {
    pub domain_id: Option<i32>,
}

#[cfg(test)]
pub(super) mod tests;
