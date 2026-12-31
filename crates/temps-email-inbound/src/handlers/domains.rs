// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Receiving domains: capability, guided setup, health and round trip.
//! Instance-level administration: deployment tokens are refused, and what
//! reads or changes the AWS account to set receiving up, or sends from it, is
//! for instance administrators.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::{Extension, Json};
use temps_authz::{
    deny_deployment_token, permission_check, permission_guard, Permission, RequireAuth,
};
use temps_core::problemdetails::Problem;
use temps_core::RequestMetadata;
use uuid::Uuid;

use super::audit::{
    InboundDomainDeletedAudit, InboundDomainSetupAudit, InboundDomainUpdatedAudit,
    InboundRoundTripStartedAudit,
};
use super::types::*;
use super::{audit_context, record_audit, require_instance_admin, total_pages, webhook_url};
use crate::services::{is_active, normalize_pagination, SetupOutcome};

/// Whether receiving is set up
///
/// `configured` is true once a receiving domain is active. Otherwise
/// `reason` says what is missing and `setup_path` where to fix it, so the
/// console shows an onboarding state rather than hiding the feature.
#[utoipa::path(
    tag = "Email Inbound",
    get,
    path = "/email-inbound/capability",
    responses(
        (status = 200, description = "Receiving capability", body = InboundCapabilityResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_inbound_capability(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsRead);
    let domains = state.setup_service.list().await?;
    let active = domains.iter().filter(|d| is_active(d)).count();
    let (configured, reason) = match (domains.len(), active) {
        (0, _) => (
            false,
            Some(
                "No receiving domain is set up. Receiving uses a verified SES domain \
                 (a subdomain such as in.example.com is recommended)"
                    .to_string(),
            ),
        ),
        (_, 0) => (
            false,
            Some("Receiving setup has not finished; open the domain to see the next step".into()),
        ),
        _ => (true, None),
    };
    Ok(Json(InboundCapabilityResponse {
        configured,
        setup_path: (!configured).then(|| "/email?tab=inbound".to_string()),
        reason,
        receiving_domains: domains.len(),
        active_domains: active,
    }))
}

/// Preview receiving setup for a domain
///
/// Read-only: lists every AWS change setup would make (SNS topic, S3 bucket,
/// receipt rule set and rule) and the MX record to add, plus anything that
/// blocks setup with its fix. Temps never modifies a rule set it did not
/// create; when the account already has an active one, the plan says so.
/// Only for instance administrators; API keys with their own permission list
/// are refused.
#[utoipa::path(
    tag = "Email Inbound",
    post,
    path = "/email-inbound/setup/plan",
    request_body = InboundSetupPlanRequest,
    responses(
        (status = 200, description = "What setup would do", body = InboundSetupPlanResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or the caller is not an instance administrator"),
        (status = 404, description = "Email domain or provider not found"),
        (status = 502, description = "The provider's credentials could not be used")
    ),
    security(("bearer_auth" = []))
)]
pub async fn plan_inbound_setup(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Json(request): Json<InboundSetupPlanRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsCreate);
    deny_deployment_token!(auth);
    require_instance_admin(&auth, "plan receiving setup")?;
    let url = webhook_url(&state).await?;
    let plan = state
        .setup_service
        .plan(request.email_domain_id, &url)
        .await?;
    Ok(Json(InboundSetupPlanResponse::from(plan)))
}

async fn audit_setup(
    state: &InboundAppState,
    auth: &temps_authz::AuthContext,
    metadata: &RequestMetadata,
    outcome: &SetupOutcome,
) {
    let d = &outcome.domain;
    record_audit(
        state,
        &InboundDomainSetupAudit {
            context: audit_context(auth, metadata),
            inbound_domain_id: d.id,
            email_domain_id: d.domain_id,
            domain: d.domain.clone(),
            status: d.status.clone(),
            rule_set_name: d.rule_set_name.clone(),
            rule_set_owned_by_temps: d.rule_set_owned_by_temps,
            bucket: d.bucket.clone(),
            topic_arn: d.topic_arn.clone(),
            retention_days: d.retention_days,
        },
    )
    .await;
}

/// Set up receiving for a domain
///
/// Makes the changes the plan lists. Refused (400) while the plan has
/// blockers. Only for instance administrators; API keys with their own
/// permission list are refused. Each step is persisted before the next, so a
/// failed run shows the failing step (502, with `step` and `access_denied`)
/// and can be retried. When the account's active rule set belongs to the
/// user, the domain stays `awaiting_rule` and `manual_rule` holds the rule to
/// add; run `recheck` after adding it.
#[utoipa::path(
    tag = "Email Inbound",
    post,
    path = "/email-inbound/domains",
    request_body = InboundSetupApplyRequest,
    responses(
        (status = 200, description = "Setup ran; see status", body = InboundDomainResponse),
        (status = 400, description = "Blocked: the detail lists each blocker and its fix"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or the caller is not an instance administrator"),
        (status = 404, description = "Email domain or provider not found"),
        (status = 409, description = "Another receiving domain has this name"),
        (status = 502, description = "An AWS step failed; the detail names it")
    ),
    security(("bearer_auth" = []))
)]
pub async fn apply_inbound_setup(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<InboundSetupApplyRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsCreate);
    deny_deployment_token!(auth);
    require_instance_admin(&auth, "set up receiving")?;
    // Setup on a domain that already receives edits it: it can shorten the
    // retention of mail already stored (deleting it early) and repoints its
    // AWS resources, which `PATCH` and `recheck` gate on `EmailDomainsWrite`.
    if state
        .setup_service
        .find_for_email_domain(request.email_domain_id)
        .await?
        .is_some()
    {
        permission_check!(auth, Permission::EmailDomainsWrite);
    }
    let url = webhook_url(&state).await?;
    // Checked again by the service against the row it would update, for a
    // row created by a concurrent request after the check above.
    let outcome = state
        .setup_service
        .apply_as(
            request.email_domain_id,
            request.retention_days,
            &url,
            auth.has_permission(&Permission::EmailDomainsWrite),
        )
        .await?;
    audit_setup(&state, &auth, &metadata, &outcome).await;
    Ok(Json(InboundDomainResponse::from(outcome.domain)))
}

/// Run setup again ("Check again")
///
/// Idempotent: re-creates anything missing, resubscribes the current public
/// URL and, for a domain awaiting the user's rule, completes once the rule
/// is found in the active rule set. Only for instance administrators.
#[utoipa::path(
    tag = "Email Inbound",
    post,
    path = "/email-inbound/domains/{id}/recheck",
    params(("id" = i32, Path, description = "Receiving domain ID")),
    responses(
        (status = 200, description = "Setup ran; see status", body = InboundDomainResponse),
        (status = 400, description = "Blocked: the detail lists each blocker and its fix"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or the caller is not an instance administrator"),
        (status = 404, description = "Receiving domain not found"),
        (status = 502, description = "An AWS step failed; the detail names it")
    ),
    security(("bearer_auth" = []))
)]
pub async fn recheck_inbound_domain(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsWrite);
    deny_deployment_token!(auth);
    require_instance_admin(&auth, "run receiving setup again")?;
    let row = state.setup_service.get(id).await?;
    let url = webhook_url(&state).await?;
    let outcome = state.setup_service.apply(row.domain_id, None, &url).await?;
    audit_setup(&state, &auth, &metadata, &outcome).await;
    Ok(Json(InboundDomainResponse::from(outcome.domain)))
}

/// List receiving domains
#[utoipa::path(
    tag = "Email Inbound",
    get,
    path = "/email-inbound/domains",
    responses(
        (status = 200, description = "Receiving domains", body = InboundDomainListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions or a deployment token")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_inbound_domains(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsRead);
    deny_deployment_token!(auth);
    let data = state
        .setup_service
        .list()
        .await?
        .into_iter()
        .map(InboundDomainResponse::from)
        .collect();
    Ok(Json(InboundDomainListResponse { data }))
}

/// Get a receiving domain
#[utoipa::path(
    tag = "Email Inbound",
    get,
    path = "/email-inbound/domains/{id}",
    params(("id" = i32, Path, description = "Receiving domain ID")),
    responses(
        (status = 200, description = "Receiving domain", body = InboundDomainResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions or a deployment token"),
        (status = 404, description = "Receiving domain not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_inbound_domain(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsRead);
    deny_deployment_token!(auth);
    Ok(Json(InboundDomainResponse::from(
        state.setup_service.get(id).await?,
    )))
}

/// Change how long received mail is kept
///
/// Updates the S3 bucket's expiration rule first, then the stored setting.
/// Only for instance administrators.
#[utoipa::path(
    tag = "Email Inbound",
    patch,
    path = "/email-inbound/domains/{id}",
    params(("id" = i32, Path, description = "Receiving domain ID")),
    request_body = UpdateInboundDomainRequest,
    responses(
        (status = 200, description = "Updated", body = InboundDomainResponse),
        (status = 400, description = "retention_days outside 1-365"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or the caller is not an instance administrator"),
        (status = 404, description = "Receiving domain not found"),
        (status = 502, description = "The bucket's expiration rule could not be changed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_inbound_domain(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i32>,
    Json(request): Json<UpdateInboundDomainRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsWrite);
    deny_deployment_token!(auth);
    require_instance_admin(&auth, "change how long received mail is kept")?;
    let before = state.setup_service.get(id).await?;
    let row = state
        .setup_service
        .set_retention(id, request.retention_days)
        .await?;
    record_audit(
        &state,
        &InboundDomainUpdatedAudit {
            context: audit_context(&auth, &metadata),
            inbound_domain_id: id,
            domain: row.domain.clone(),
            old_retention_days: before.retention_days,
            new_retention_days: row.retention_days,
        },
    )
    .await;
    Ok(Json(InboundDomainResponse::from(row)))
}

/// Stop receiving on a domain
///
/// Removes Temps' receipt rule from a rule set Temps created and deletes the
/// domain, its addresses and stored mail from Temps. The S3 bucket (with
/// the raw messages, which expire on their own), the SNS topic and any rule
/// in your own rule set are left in AWS and listed in `left_in_aws`.
#[utoipa::path(
    tag = "Email Inbound",
    delete,
    path = "/email-inbound/domains/{id}",
    params(("id" = i32, Path, description = "Receiving domain ID")),
    responses(
        (status = 200, description = "Deleted", body = DeleteInboundDomainResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions or a deployment token"),
        (status = 404, description = "Receiving domain not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_inbound_domain(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsDelete);
    deny_deployment_token!(auth);
    let row = state.setup_service.get(id).await?;
    let left_in_aws = state.setup_service.delete(id).await?;
    record_audit(
        &state,
        &InboundDomainDeletedAudit {
            context: audit_context(&auth, &metadata),
            inbound_domain_id: id,
            domain: row.domain,
            left_in_aws: left_in_aws.clone(),
        },
    )
    .await;
    Ok(Json(DeleteInboundDomainResponse { left_in_aws }))
}

/// Does receiving work? One check per step, each with its fix
///
/// Sending (provider, domain, SES sandbox), events (delivery/bounce
/// tracking) and receiving (public URL, receipt rule, bucket policy, SNS
/// subscription, MX record, last mail, last error). Reads AWS and DNS on
/// request only; cached for 60 s unless `refresh=true`.
#[utoipa::path(
    tag = "Email Inbound",
    get,
    path = "/email-inbound/domains/{id}/health",
    params(("id" = i32, Path, description = "Receiving domain ID"), HealthQuery),
    responses(
        (status = 200, description = "Health report", body = InboundHealthResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions or a deployment token"),
        (status = 404, description = "Receiving domain not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_inbound_health(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Path(id): Path<i32>,
    Query(query): Query<HealthQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsRead);
    deny_deployment_token!(auth);
    let url = webhook_url(&state).await?;
    let report = state.health_service.check(id, &url, query.refresh).await?;
    Ok(Json(InboundHealthResponse::from(report)))
}

/// Start a round-trip test
///
/// Sends a probe from the domain's SES provider to a throwaway address on
/// the domain. Poll the returned test until it is `received` (with the
/// latency) or `timed_out` (with where it stopped). Probes are never stored
/// as mail, logged or announced. Only for instance administrators.
#[utoipa::path(
    tag = "Email Inbound",
    post,
    path = "/email-inbound/domains/{id}/round-trip",
    params(("id" = i32, Path, description = "Receiving domain ID")),
    responses(
        (status = 202, description = "Probe sent (or refused by SES; see state)", body = RoundTripResponse),
        (status = 400, description = "Receiving is not set up yet"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or the caller is not an instance administrator"),
        (status = 404, description = "Receiving domain not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn start_round_trip(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsWrite);
    deny_deployment_token!(auth);
    require_instance_admin(&auth, "send a round-trip test")?;
    let status = state.probe_service.start(id).await?;
    record_audit(
        &state,
        &InboundRoundTripStartedAudit {
            context: audit_context(&auth, &metadata),
            inbound_domain_id: id,
            probe_id: status.id.to_string(),
            recipient: status.recipient.clone(),
        },
    )
    .await;
    Ok((StatusCode::ACCEPTED, Json(RoundTripResponse::from(status))))
}

/// Get a round-trip test's status
#[utoipa::path(
    tag = "Email Inbound",
    get,
    path = "/email-inbound/domains/{id}/round-trip/{probe_id}",
    params(
        ("id" = i32, Path, description = "Receiving domain ID"),
        ("probe_id" = Uuid, Path, description = "Round-trip test ID")
    ),
    responses(
        (status = 200, description = "Test status", body = RoundTripResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions or a deployment token"),
        (status = 404, description = "Receiving domain or test not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_round_trip(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Path((id, probe_id)): Path<(i32, Uuid)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsRead);
    deny_deployment_token!(auth);
    let status = state.probe_service.status(id, probe_id).await?;
    Ok(Json(RoundTripResponse::from(status)))
}

/// Mail to addresses nobody set up
///
/// Sender, recipient, subject and verdicts of mail that arrived for an
/// address with no configuration, kept 7 days. The body is never kept.
#[utoipa::path(
    tag = "Email Inbound",
    get,
    path = "/email-inbound/domains/{id}/unrouted",
    params(("id" = i32, Path, description = "Receiving domain ID"), PageQuery),
    responses(
        (status = 200, description = "Unrouted mail, newest first", body = UnroutedMailListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions or a deployment token"),
        (status = 404, description = "Receiving domain not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_unrouted_mail(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InboundAppState>>,
    Path(id): Path<i32>,
    Query(query): Query<PageQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsRead);
    deny_deployment_token!(auth);
    let (page, page_size) = normalize_pagination(query.page, query.page_size);
    let (rows, total) = state
        .mailbox_service
        .list_unrouted(id, page, page_size)
        .await?;
    Ok(Json(UnroutedMailListResponse {
        data: rows.into_iter().map(Into::into).collect(),
        page,
        page_size,
        total,
        total_pages: total_pages(total, page_size),
    }))
}
