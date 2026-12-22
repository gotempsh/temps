// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What an approver reads before sign-in changes (ADR-136).
//!
//! An identity provider decides who signs in and with which role, so whoever
//! configures one can sign in as somebody else. While approvals are on these
//! changes wait for a second person.

use temps_core::url_validation::redact_url_password;
use temps_core::{ApprovalDetail, ReplayableRequest};
use temps_entities::{oidc_providers, oidc_role_mappings};

use crate::oidc_types::{
    CreateOidcProviderRequest, CreateOidcRoleMappingRequest, UpdateOidcProviderRequest,
};
use crate::permissions::Permission;
use crate::ApprovalSubmission;

fn submission(
    summary: String,
    details: Vec<ApprovalDetail>,
    request: ReplayableRequest,
    precondition: Option<String>,
) -> ApprovalSubmission {
    ApprovalSubmission {
        project_id: None,
        environment_id: None,
        required_permission: Permission::SettingsWrite,
        summary,
        details,
        request,
        precondition,
    }
}

/// Everything the provider row holds, so an approved change is refused when
/// the provider is no longer the one the approver read about.
fn fingerprint(provider: &oidc_providers::Model) -> String {
    // The row does not serialize its sealed secret, so it is named here.
    temps_core::state_fingerprint(&(provider, &provider.client_secret_encrypted))
}

fn provider_detail(provider: &oidc_providers::Model) -> ApprovalDetail {
    ApprovalDetail::new(
        "Provider",
        format!(
            "{} at {} (provider {})",
            provider.name,
            redact_url_password(&provider.issuer_url),
            provider.id
        ),
    )
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

pub(super) fn create_provider(
    request: &CreateOidcProviderRequest,
    held: ReplayableRequest,
) -> ApprovalSubmission {
    submission(
        format!("Add the identity provider {}", request.name),
        vec![
            ApprovalDetail::new("Name", request.name.clone()),
            ApprovalDetail::new("Issuer", redact_url_password(&request.issuer_url)),
            ApprovalDetail::new("Client ID", request.client_id.clone()),
            ApprovalDetail::new("Client secret", "Set (not shown)"),
            ApprovalDetail::new("Template", request.template.clone()),
            ApprovalDetail::new("Scopes", request.scopes.clone()),
            ApprovalDetail::new("Enabled", yes_no(request.enabled)),
            ApprovalDetail::new(
                "Creates accounts at first sign-in",
                yes_no(request.jit_provisioning),
            ),
            ApprovalDetail::new(
                "Trusts unverified email addresses",
                yes_no(request.trust_idp_email),
            ),
            ApprovalDetail::new("Default role", request.default_role.clone()),
            ApprovalDetail::new("Group claim", request.group_claim.clone()),
            ApprovalDetail::new("Role claim", request.role_claim.clone()),
        ],
        held,
        None,
    )
}

pub(super) fn update_provider(
    provider: &oidc_providers::Model,
    request: &UpdateOidcProviderRequest,
    held: ReplayableRequest,
) -> ApprovalSubmission {
    // No `..`: a new field does not compile until the approver can see it.
    let UpdateOidcProviderRequest {
        name,
        issuer_url,
        client_id,
        client_secret,
        scopes,
        jit_provisioning,
        enabled,
        template,
        group_claim,
        role_claim,
        default_role,
        trust_idp_email,
    } = request;
    let mut details = vec![provider_detail(provider)];
    let mut change = |label: &str, now: &str, next: Option<String>| {
        if let Some(next) = next {
            details.push(ApprovalDetail::new(label, format!("{now} → {next}")));
        }
    };
    let flag = |value: &Option<bool>| value.map(|value| yes_no(value).to_string());
    change("Name", &provider.name, name.clone());
    change(
        "Issuer",
        &redact_url_password(&provider.issuer_url),
        issuer_url.as_deref().map(redact_url_password),
    );
    change("Client ID", &provider.client_id, client_id.clone());
    change(
        "Client secret",
        "current",
        client_secret
            .as_ref()
            .map(|_| "a new one (not shown)".to_string()),
    );
    change("Template", &provider.template, template.clone());
    change("Scopes", &provider.scopes, scopes.clone());
    change("Enabled", yes_no(provider.enabled), flag(enabled));
    change(
        "Creates accounts at first sign-in",
        yes_no(provider.jit_provisioning),
        flag(jit_provisioning),
    );
    change(
        "Trusts unverified email addresses",
        yes_no(provider.trust_idp_email),
        flag(trust_idp_email),
    );
    change("Default role", &provider.default_role, default_role.clone());
    change("Group claim", &provider.group_claim, group_claim.clone());
    change("Role claim", &provider.role_claim, role_claim.clone());
    submission(
        format!("Change the identity provider {}", provider.name),
        details,
        held,
        Some(fingerprint(provider)),
    )
}

pub(super) fn create_mapping(
    provider: &oidc_providers::Model,
    request: &CreateOidcRoleMappingRequest,
    held: ReplayableRequest,
) -> ApprovalSubmission {
    submission(
        format!(
            "Give the {} role to group {} of {}",
            request.role, request.idp_group, provider.name
        ),
        vec![
            provider_detail(provider),
            ApprovalDetail::new("Group", request.idp_group.clone()),
            ApprovalDetail::new("Role", request.role.clone()),
            ApprovalDetail::new("Priority", request.priority.to_string()),
        ],
        held,
        Some(fingerprint(provider)),
    )
}

/// Removing a mapping changes roles as well: the group falls through to the
/// next mapping that matches, or to the provider's default role.
pub(super) fn delete_mapping(
    provider: &oidc_providers::Model,
    mapping: &oidc_role_mappings::Model,
    held: ReplayableRequest,
) -> ApprovalSubmission {
    submission(
        format!(
            "Remove the role mapping of group {} of {}",
            mapping.idp_group, provider.name
        ),
        vec![
            provider_detail(provider),
            ApprovalDetail::new("Group", mapping.idp_group.clone()),
            ApprovalDetail::new("Role", mapping.role.clone()),
            ApprovalDetail::new("Priority", mapping.priority.to_string()),
            ApprovalDetail::new(
                "Without it",
                format!(
                    "Members get the role of the next mapping that matches, or {}",
                    provider.default_role
                ),
            ),
        ],
        held,
        Some(fingerprint(provider)),
    )
}

#[cfg(test)]
mod tests;
