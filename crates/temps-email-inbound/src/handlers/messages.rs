// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Received mail. Another project's message reads as missing, so its
//! existence is not revealed either.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::IntoResponse;
use axum::Json;
use temps_authz::{permission_guard, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use uuid::Uuid;

use super::types::*;
use super::{hidden_project_ids, total_pages, InboundAppState};
use crate::error::InboundError;
use crate::services::{normalize_pagination, MessageFilter, StatsFilter};

/// Whether the caller may read a message owned by `project_id`.
async fn ensure_visible(
    state: &InboundAppState,
    auth: &temps_authz::AuthContext,
    message_id: Uuid,
    project_id: i32,
) -> Result<(), Problem> {
    let hidden = hidden_project_ids(state, auth).await?;
    if auth.is_scoped_to_project(project_id) && !hidden.contains(&project_id) {
        Ok(())
    } else {
        Err(InboundError::MessageNotFound { id: message_id }.into())
    }
}

/// List received mail, newest first
#[utoipa::path(
    tag = "Email Inbound",
    get,
    path = "/email-inbound/messages",
    params(MessageListQuery),
    responses(
        (status = 200, description = "Received mail without bodies", body = InboundMessageListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions or no access to the project")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_inbound_messages(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Query(query): Query<MessageListQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailsRead);
    if let Some(project_id) = query.project_id {
        project_scope_guard!(auth, project_id);
        project_access_guard!(auth, project_id, state.project_access_checker);
    }
    let (page, page_size) = normalize_pagination(query.page, query.page_size);
    let filter = MessageFilter {
        project_id: auth.project_id().or(query.project_id),
        inbound_domain_id: query.inbound_domain_id,
        address_id: query.address_id,
        from: query.from,
        after: query.after,
        verdict: query.verdict.map(Into::into),
        exclude_project_ids: hidden_project_ids(&state, &auth).await?,
    };
    let (rows, total) = state
        .mailbox_service
        .list_messages(filter, page, page_size)
        .await?;
    Ok(Json(InboundMessageListResponse {
        data: rows.into_iter().map(Into::into).collect(),
        page,
        page_size,
        total,
        total_pages: total_pages(total, page_size),
    }))
}

/// Count received mail by day, SES verdict and sender domain
///
/// Totals for the last `days` days (default 30): how much mail arrived and
/// how much failed SES' spam, virus, SPF, DKIM and DMARC checks, per day and
/// for the ten busiest sender domains. Includes the unrouted count when the
/// caller may read receiving domains and does not filter by project or
/// address.
#[utoipa::path(
    tag = "Email Inbound",
    get,
    path = "/email-inbound/stats",
    params(InboundStatsQuery),
    responses(
        (status = 200, description = "Received-mail counts", body = InboundStatsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions or no access to the project")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_inbound_stats(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Query(query): Query<InboundStatsQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailsRead);
    if let Some(project_id) = query.project_id {
        project_scope_guard!(auth, project_id);
        project_access_guard!(auth, project_id, state.project_access_checker);
    }
    let project_id = auth.project_id().or(query.project_id);
    // The unrouted log belongs to no project: only for a caller who may read
    // receiving domains, looking past any one project or address.
    let include_unrouted = project_id.is_none()
        && query.address_id.is_none()
        && !auth.is_deployment_token()
        && auth.has_permission(&temps_authz::Permission::EmailDomainsRead);
    let filter = StatsFilter {
        project_id,
        inbound_domain_id: query.inbound_domain_id,
        address_id: query.address_id,
        exclude_project_ids: hidden_project_ids(&state, &auth).await?,
        days: query.days,
        include_unrouted,
    };
    let stats = state.stats_service.stats(filter).await?;
    Ok(Json(InboundStatsResponse::from(stats)))
}

/// Get a received message with its bodies and attachment list
///
/// `html_body` is the sender's HTML as received: render it only inside a
/// sandboxed frame.
#[utoipa::path(
    tag = "Email Inbound",
    get,
    path = "/email-inbound/messages/{id}",
    params(("id" = Uuid, Path, description = "Message ID")),
    responses(
        (status = 200, description = "The message", body = InboundMessageResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Message not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_inbound_message(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailsRead);
    let project_id = state.mailbox_service.message_project(id).await?;
    ensure_visible(&state, &auth, id, project_id).await?;
    let message = state
        .mailbox_service
        .get_message(id, Some(project_id))
        .await?;
    Ok(Json(InboundMessageResponse::from(message)))
}

/// Download an attachment
///
/// Decoded from the raw message in the domain's S3 bucket, so it is
/// available until the bucket's expiration removes the message.
#[utoipa::path(
    tag = "Email Inbound",
    get,
    path = "/email-inbound/messages/{id}/attachments/{attachment_id}",
    params(
        ("id" = Uuid, Path, description = "Message ID"),
        ("attachment_id" = i32, Path, description = "Attachment ID")
    ),
    responses(
        (status = 200, description = "The attachment's bytes", content_type = "application/octet-stream"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Message or attachment not found"),
        (status = 502, description = "The raw message could not be read from S3")
    ),
    security(("bearer_auth" = []))
)]
pub async fn download_inbound_attachment(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Path((id, attachment_id)): Path<(Uuid, i32)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailsRead);
    let project_id = state.mailbox_service.message_project(id).await?;
    ensure_visible(&state, &auth, id, project_id).await?;
    let (bytes, content_type, filename) =
        state.mailbox_service.attachment(id, attachment_id).await?;
    let filename = filename
        .as_deref()
        .map(sanitize_filename)
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| format!("attachment-{attachment_id}"));
    Ok((
        [
            // Always a download: a sender-supplied type is never rendered
            // inline on the console's origin.
            (header::CONTENT_TYPE, safe_content_type(&content_type)),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            (header::CACHE_CONTROL, "private, no-store".to_string()),
        ],
        bytes,
    ))
}

/// A file name safe inside a quoted `Content-Disposition` value.
fn sanitize_filename(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | '\\' | '/' | ';'))
        .filter(char::is_ascii)
        .take(200)
        .collect::<String>()
        .trim()
        .to_string()
}

/// The sender's content type when it is a plain `type/subtype`, otherwise
/// `application/octet-stream`.
fn safe_content_type(content_type: &str) -> String {
    let essence = content_type.split(';').next().unwrap_or("").trim();
    let valid = essence.split_once('/').is_some_and(|(t, s)| {
        let token = |v: &str| {
            !v.is_empty()
                && v.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "!#$&-^_.+".contains(c))
        };
        token(t) && token(s)
    });
    if valid {
        essence.to_ascii_lowercase()
    } else {
        "application/octet-stream".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames_cannot_break_the_header() {
        assert_eq!(sanitize_filename("report.pdf"), "report.pdf");
        assert_eq!(sanitize_filename("a\"b;c\r\nd/e\\f.txt"), "abcdef.txt");
        assert_eq!(sanitize_filename("résumé.pdf"), "rsum.pdf");
        assert_eq!(sanitize_filename("   "), "");
    }

    #[test]
    fn content_types_are_reduced_to_their_essence() {
        assert_eq!(
            safe_content_type("Application/PDF; name=x"),
            "application/pdf"
        );
        assert_eq!(safe_content_type("text/html"), "text/html");
        assert_eq!(safe_content_type("garbage"), "application/octet-stream");
        assert_eq!(
            safe_content_type("text/html\r\nX-Evil: 1"),
            "application/octet-stream"
        );
    }
}
