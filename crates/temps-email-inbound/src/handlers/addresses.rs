// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Receiving addresses: which project owns mail to `local_part@domain`.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::{Extension, Json};
use temps_authz::{permission_guard, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use temps_core::RequestMetadata;

use super::audit::{
    InboundAddressCreatedAudit, InboundAddressDeletedAudit, InboundAddressUpdatedAudit,
};
use super::types::*;
use super::{audit_context, domain_authority, hidden_project_ids, record_audit, total_pages};
use crate::services::{normalize_pagination, AddressFilter, AddressInput, AddressUpdate};

/// Create a receiving address
///
/// Mail to `local_part@domain` (and `local_part+tag@domain`) is stored for
/// the project and announced to its webhooks as `email.received`. Unless the
/// caller is an instance administrator, an administrator must have linked the
/// domain to the project (`POST /email-domains/{id}/projects/{project_id}`).
#[utoipa::path(
    tag = "Email Inbound",
    post,
    path = "/email-inbound/domains/{id}/addresses",
    params(("id" = i32, Path, description = "Receiving domain ID")),
    request_body = CreateInboundAddressRequest,
    responses(
        (status = 201, description = "Created", body = InboundAddressResponse),
        (status = 400, description = "Invalid local part"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, no access to the project, or the domain is not linked to it and the caller is not an instance administrator"),
        (status = 404, description = "Receiving domain or project not found"),
        (status = 409, description = "The address already exists")
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_inbound_address(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i32>,
    Json(request): Json<CreateInboundAddressRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsWrite);
    let project_id = request.project_id;
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let row = state
        .mailbox_service
        .create_address(
            AddressInput {
                inbound_domain_id: id,
                project_id,
                local_part: request.local_part,
                name: request.name,
                deliver_suspicious: request.deliver_suspicious,
            },
            domain_authority(&auth),
        )
        .await?;
    record_audit(
        &state,
        &InboundAddressCreatedAudit {
            context: audit_context(&auth, &metadata),
            address_id: row.id,
            inbound_domain_id: id,
            project_id,
            local_part: row.local_part.clone(),
            deliver_suspicious: row.deliver_suspicious,
        },
    )
    .await;
    let domain = state.setup_service.get(id).await.ok();
    Ok((
        StatusCode::CREATED,
        Json(InboundAddressResponse::new(
            row,
            domain.as_ref().map(|d| d.domain.as_str()),
        )),
    ))
}

/// List receiving addresses
///
/// A project-bound credential sees only its project's addresses.
#[utoipa::path(
    tag = "Email Inbound",
    get,
    path = "/email-inbound/addresses",
    params(AddressListQuery),
    responses(
        (status = 200, description = "Addresses, newest first", body = InboundAddressListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions or no access to the project")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_inbound_addresses(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Query(query): Query<AddressListQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsRead);
    if let Some(project_id) = query.project_id {
        project_scope_guard!(auth, project_id);
        project_access_guard!(auth, project_id, state.project_access_checker);
    }
    let (page, page_size) = normalize_pagination(query.page, query.page_size);
    let filter = AddressFilter {
        inbound_domain_id: query.inbound_domain_id,
        project_id: auth.project_id().or(query.project_id),
        exclude_project_ids: hidden_project_ids(&state, &auth).await?,
    };
    let (rows, total) = state
        .mailbox_service
        .list_addresses(filter, page, page_size)
        .await?;
    Ok(Json(InboundAddressListResponse {
        data: rows
            .into_iter()
            .map(|(a, d)| InboundAddressResponse::new(a, d.as_ref().map(|d| d.domain.as_str())))
            .collect(),
        page,
        page_size,
        total,
        total_pages: total_pages(total, page_size),
    }))
}

/// Update a receiving address
#[utoipa::path(
    tag = "Email Inbound",
    patch,
    path = "/email-inbound/addresses/{id}",
    params(("id" = i32, Path, description = "Address ID")),
    request_body = UpdateInboundAddressRequest,
    responses(
        (status = 200, description = "Updated", body = InboundAddressResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions or no access to the project"),
        (status = 404, description = "Address not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_inbound_address(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i32>,
    Json(request): Json<UpdateInboundAddressRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsWrite);
    let before = state.mailbox_service.get_address(id).await?;
    let project_id = before.project_id;
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let row = state
        .mailbox_service
        .update_address(
            id,
            AddressUpdate {
                name: request
                    .name
                    .map(|n| Some(n).filter(|n| !n.trim().is_empty())),
                deliver_suspicious: request.deliver_suspicious,
            },
        )
        .await?;
    record_audit(
        &state,
        &InboundAddressUpdatedAudit {
            context: audit_context(&auth, &metadata),
            address_id: id,
            project_id,
            local_part: row.local_part.clone(),
            old_name: before.name,
            new_name: row.name.clone(),
            old_deliver_suspicious: before.deliver_suspicious,
            new_deliver_suspicious: row.deliver_suspicious,
        },
    )
    .await;
    let domain = state.setup_service.get(row.inbound_domain_id).await.ok();
    Ok(Json(InboundAddressResponse::new(
        row,
        domain.as_ref().map(|d| d.domain.as_str()),
    )))
}

/// Delete a receiving address
///
/// Mail to it is logged as unrouted from then on. Mail already received
/// stays with its project until retention removes it.
#[utoipa::path(
    tag = "Email Inbound",
    delete,
    path = "/email-inbound/addresses/{id}",
    params(("id" = i32, Path, description = "Address ID")),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions or no access to the project"),
        (status = 404, description = "Address not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_inbound_address(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsDelete);
    let row = state.mailbox_service.get_address(id).await?;
    let project_id = row.project_id;
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    state.mailbox_service.delete_address(id).await?;
    record_audit(
        &state,
        &InboundAddressDeletedAudit {
            context: audit_context(&auth, &metadata),
            address_id: id,
            project_id,
            local_part: row.local_part,
        },
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}
