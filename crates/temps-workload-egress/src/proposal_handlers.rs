// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reviewing and applying a proposed allow-list.
//!
//! - `GET /network-policy/subjects/{subject_kind}/{subject_id}/egress-proposal`
//! - `POST` the same path: allow the destinations the operator chose.
//!
//! Beside the subject's other network policy, and instance administrators
//! only, reading included: a proposal lists where a project's app connects.

use std::sync::Arc;

use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use temps_authz::{permission_guard, RequireAuth};
use temps_core::problemdetails::{self, Problem};
use temps_core::{AuditContext, AuditLogger, AuditOperation, RequestMetadata};
use temps_network_policy::handlers::NetworkPolicyRuleResponse;
use temps_network_policy::model::parse_subject;
use temps_network_policy::NetworkPolicyError;
use temps_workload::WorkloadRef;
use utoipa::{IntoParams, OpenApi, ToSchema};

use crate::error::EgressRecordingError;
use crate::proposal::{
    describe_rules, DestinationToAllow, EgressProposal, EgressProposalService, ProposalWarning,
    ProposedDestination,
};

pub struct EgressProposalAppState {
    pub service: EgressProposalService,
    pub audit: Arc<dyn AuditLogger>,
}

pub fn router(state: Arc<EgressProposalAppState>) -> Router {
    Router::new()
        .route(
            "/network-policy/subjects/{subject_kind}/{subject_id}/egress-proposal",
            get(get_egress_proposal).post(apply_egress_proposal),
        )
        .with_state(state)
}

#[derive(OpenApi)]
#[openapi(
    paths(get_egress_proposal, apply_egress_proposal),
    components(schemas(
        EgressProposal,
        ProposedDestination,
        ProposalWarning,
        ApplyEgressProposalRequest,
        DestinationToAllow,
        ApplyEgressProposalResponse
    ))
)]
pub struct EgressProposalApiDoc;

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct EgressProposalQuery {
    /// How many days of recorded connections to look at. Default and
    /// maximum 30.
    pub days: Option<u32>,
}

/// The destinations to allow, picked from a proposal.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ApplyEgressProposalRequest {
    /// 1 to 200.
    #[schema(min_items = 1, max_items = 200)]
    pub destinations: Vec<DestinationToAllow>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ApplyEgressProposalResponse {
    /// The rules this created.
    pub created: Vec<NetworkPolicyRuleResponse>,
    /// How many of the destinations a rule already allowed.
    pub already_allowed: u64,
}

#[derive(Debug, Serialize)]
struct EgressProposalAppliedAudit {
    #[serde(flatten)]
    context: AuditContext,
    subject: String,
    rule_ids: Vec<i64>,
    allowed: Vec<String>,
    already_allowed: usize,
}

impl AuditOperation for EgressProposalAppliedAudit {
    fn operation_type(&self) -> String {
        "NETWORK_POLICY_EGRESS_PROPOSAL_APPLIED".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }
    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }
    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        serde_json::to_string(self).map_err(|source| {
            temps_core::AuditError::serialize(
                format!("EgressProposalAppliedAudit for {}", self.subject),
                source,
            )
        })
    }
}

fn subject(kind: &str, id: i64) -> Result<WorkloadRef, Problem> {
    parse_subject(kind, id).map_err(|message| NetworkPolicyError::Validation { message }.into())
}

/// Propose an allow-list from recorded connections
///
/// The destinations a workload was recorded connecting to, most used first,
/// each with whether a rule already allows it, and what the list may be
/// missing (`warnings`). Changes nothing. Only an environment
/// (`deployment`) has one.
#[utoipa::path(
    tag = "Network Policy",
    get,
    path = "/network-policy/subjects/{subject_kind}/{subject_id}/egress-proposal",
    params(
        ("subject_kind" = String, Path, description = "`deployment` (an environment)"),
        ("subject_id" = i64, Path, description = "Environment id"),
        EgressProposalQuery
    ),
    responses(
        (status = 200, description = "The proposed allow-list", body = EgressProposal),
        (status = 400, description = "Unknown workload kind", body = problemdetails::ProblemDetails),
        (status = 401, description = "Unauthorized", body = problemdetails::ProblemDetails),
        (status = 403, description = "Instance administrators only", body = problemdetails::ProblemDetails),
        (status = 404, description = "No such workload", body = problemdetails::ProblemDetails),
        (status = 422, description = "Address rules do not decide what this kind reaches", body = problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = problemdetails::ProblemDetails),
        (status = 503, description = "The recorded connections cannot be read, or this kind is not recorded", body = problemdetails::ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
async fn get_egress_proposal(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<EgressProposalAppState>>,
    Path((subject_kind, subject_id)): Path<(String, i64)>,
    Query(query): Query<EgressProposalQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SystemAdmin);
    let subject = subject(&subject_kind, subject_id)?;
    Ok(Json(state.service.propose(subject, query.days).await?))
}

/// Allow chosen destinations
///
/// Adds one egress allow rule per destination that no rule allows yet, all
/// or none. The workload's profile is not changed: the rules restrict
/// nothing until its egress is set to `restricted`.
#[utoipa::path(
    tag = "Network Policy",
    post,
    path = "/network-policy/subjects/{subject_kind}/{subject_id}/egress-proposal",
    params(
        ("subject_kind" = String, Path, description = "`deployment` (an environment)"),
        ("subject_id" = i64, Path, description = "Environment id")
    ),
    request_body = ApplyEgressProposalRequest,
    responses(
        (status = 200, description = "What was added", body = ApplyEgressProposalResponse),
        (status = 400, description = "Invalid destination, or none or too many", body = problemdetails::ProblemDetails),
        (status = 401, description = "Unauthorized", body = problemdetails::ProblemDetails),
        (status = 403, description = "Instance administrators only", body = problemdetails::ProblemDetails),
        (status = 404, description = "No such workload", body = problemdetails::ProblemDetails),
        (status = 422, description = "Address rules do not decide what this kind reaches", body = problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = problemdetails::ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
async fn apply_egress_proposal(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<EgressProposalAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((subject_kind, subject_id)): Path<(String, i64)>,
    Json(request): Json<ApplyEgressProposalRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SystemAdmin);
    let subject = subject(&subject_kind, subject_id)?;
    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    // On its own task: a client that disconnects cannot stop it between the
    // rules and their audit entry.
    let work = apply_and_audit(state, subject, request.destinations, context);
    let applied = tokio::spawn(work).await.map_err(|error| {
        tracing::error!(%error, %subject, "Applying an egress proposal did not complete");
        temps_core::error_builder::ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
            .type_("https://temps.sh/probs/egress-proposal-interrupted")
            .title("Change Did Not Complete")
            .detail(format!(
                "Allowing destinations of {subject} did not complete. Check its rules and retry."
            ))
            .build()
    })??;
    Ok(Json(applied))
}

async fn apply_and_audit(
    state: Arc<EgressProposalAppState>,
    subject: WorkloadRef,
    destinations: Vec<DestinationToAllow>,
    context: AuditContext,
) -> Result<ApplyEgressProposalResponse, EgressRecordingError> {
    let outcome = state
        .service
        .apply(subject, destinations, Some(context.user_id))
        .await?;
    // Nothing added is nothing to audit.
    if !outcome.created.is_empty() {
        let audit = EgressProposalAppliedAudit {
            context,
            subject: subject.to_string(),
            rule_ids: outcome.created.iter().map(|rule| rule.id).collect(),
            allowed: describe_rules(&outcome.created),
            already_allowed: outcome.already_allowed,
        };
        if let Err(error) = state.audit.create_audit_log(&audit).await {
            tracing::error!(
                %error,
                %subject,
                rules = outcome.created.len(),
                "Failed to create audit log for an applied egress proposal"
            );
        }
    }
    Ok(ApplyEgressProposalResponse {
        created: outcome.created.into_iter().map(Into::into).collect(),
        already_allowed: outcome.already_allowed as u64,
    })
}

#[cfg(test)]
mod tests;
