// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::audit::{
    EnvironmentDeletedAudit, EnvironmentSettingsUpdatedAudit, EnvironmentSettingsUpdatedFields,
    EnvironmentSleepStateChangedAudit, EnvironmentSubdomainUpdatedAudit,
    EnvironmentVariableDeletedAudit, EnvironmentVariablePromotedToSecretAudit,
    EnvironmentVariableSecretSuggestionDismissedAudit, EnvironmentVariableValueRevealedAudit,
    EnvironmentVariableValuesRevealedAudit, EnvironmentVariableWrittenAudit,
    ProjectSecretDeletedAudit, ProjectSecretWrittenAudit,
};
use super::granted_project::require_granted_project_write_authority;
use super::types::AppState;
use axum::Router;
use axum::{
    extract::{Extension, Path, Query, State},
    http::{header, StatusCode},
    response::IntoResponse,
    routing::{delete, get, patch, post, put},
    Json,
};
use std::sync::Arc;
use temps_auth::{
    permission_guard, project_access_guard, project_permission_guard, project_scope_guard,
    Permission, RequireAuth,
};
use temps_core::AuditContext;
use temps_core::RequestMetadata;
use tracing::{error, info};
use utoipa::OpenApi;

use super::types::{
    AddEnvironmentDomainRequest, CreateEnvironmentRequest, CreateEnvironmentVariableRequest,
    CreateProjectSecretRequest, EnvVarIntegrationInfo, EnvironmentDomainResponse, EnvironmentInfo,
    EnvironmentResponse, EnvironmentVariableResponse, EnvironmentVariableValueResponse,
    EnvironmentVariableValuesQuery, EnvironmentVariableValuesResponse,
    GetEnvironmentVariablesQuery, GetProjectSecretsQuery, ProjectSecretEnvironmentInfo,
    ProjectSecretList, ProjectSecretResponse, ResolvedEnvVarResponse, ResolvedEnvVarSource,
    RevealedEnvironmentVariableResponse, SecretSuggestionResponse,
    UpdateEnvironmentSettingsRequest, UpdateEnvironmentSubdomainRequest,
    UpdateEnvironmentVariableRequest, UpdateProjectSecretRequest,
};
use crate::services::EnvironmentTeardownError;
use temps_core::problemdetails::Problem;

fn require_plaintext_environment_read(auth: &temps_auth::AuthContext) -> Result<(), Problem> {
    permission_guard!(auth, EnvironmentsRead);
    permission_guard!(auth, SecretsRead);
    Ok(())
}

/// Plaintext of a regular variable needs `SecretsRead` ("reveal plaintext
/// credentials and environment values"), or `EnvironmentsWrite`: whoever can
/// overwrite a value must be able to see what they are overwriting. Seeing
/// that a variable exists (`EnvironmentsRead`) is not enough, or every
/// read-only role and API key could export all of them. Secrets remain
/// write-only regardless of the caller's permissions.
fn require_environment_variable_reveal(
    auth: &temps_auth::AuthContext,
    is_secret: bool,
) -> Result<(), Problem> {
    permission_guard!(auth, EnvironmentsRead);
    if is_secret {
        return Err(temps_core::error_builder::forbidden()
            .title("Secret environment variable is write-only")
            .detail("Stored secret values cannot be revealed. Replace the value to rotate it.")
            .build());
    }
    if !auth.has_permission(&Permission::SecretsRead)
        && !auth.has_permission(&Permission::EnvironmentsWrite)
    {
        return Err(
            temps_core::error_builder::ErrorBuilder::new(StatusCode::FORBIDDEN)
                .type_("https://temps.sh/probs/insufficient-permissions")
                .title("Insufficient Permissions")
                .detail(format!(
                    "Revealing an environment variable value requires the {} or {} permission",
                    Permission::SecretsRead,
                    Permission::EnvironmentsWrite
                ))
                .value("required_permission", Permission::SecretsRead.to_string())
                .value("user_role", auth.effective_role.to_string())
                .build(),
        );
    }
    Ok(())
}

/// Whether a project-scoped permission set allows revealing values: the
/// same rule as [`require_environment_variable_reveal`], applied to the
/// caller's role on the project rather than their instance-wide role.
fn project_permissions_allow_reveal(permissions: &[String]) -> bool {
    let secrets_read = Permission::SecretsRead.to_string();
    let environments_write = Permission::EnvironmentsWrite.to_string();
    permissions
        .iter()
        .any(|permission| permission == &secrets_read || permission == &environments_write)
}

/// A team role narrows the instance-wide reveal rule to one project. A
/// project `viewer` keeps their instance-wide `EnvironmentsWrite`, so without
/// this they could reveal -- and export, through the `.env` editor -- every
/// value of a project whose variables their role does not let them change.
/// Instance administrators and deployment tokens are not narrowed, matching
/// `project_permission_guard!`; a failed lookup denies.
async fn require_project_environment_variable_reveal(
    checker: Option<&Arc<dyn temps_core::ProjectAccessChecker>>,
    auth: &temps_auth::AuthContext,
    project_id: i32,
) -> Result<(), Problem> {
    let Some(checker) = checker else {
        return Ok(());
    };
    if auth.is_deployment_token()
        || auth.is_admin()
        || auth.has_role(&temps_auth::Role::PlatformAdmin)
    {
        return Ok(());
    }
    let Some(user_id) = auth.user_id_opt() else {
        return Err(temps_core::error_builder::forbidden()
            .title("Insufficient Permissions")
            .detail(format!(
                "Could not resolve the caller's identity to check their role on project {}",
                project_id
            ))
            .build());
    };
    match checker
        .effective_project_permissions(user_id, project_id)
        .await
    {
        // No project-specific role: project_access_guard! already decided.
        Ok(None) => Ok(()),
        Ok(Some(permissions)) if project_permissions_allow_reveal(&permissions) => Ok(()),
        Ok(Some(_)) => Err(
            temps_core::error_builder::ErrorBuilder::new(StatusCode::FORBIDDEN)
                .type_("https://temps.sh/probs/project-permission-denied")
                .title("Project Permission Denied")
                .detail(format!(
                    "Your role on project {} does not include the {} permission, which revealing an environment variable value requires",
                    project_id,
                    Permission::EnvironmentsWrite
                ))
                .value("required_permission", Permission::EnvironmentsWrite.to_string())
                .build(),
        ),
        Err(e) => {
            error!(
                project_id = project_id,
                user_id = user_id,
                error = %e,
                "Could not resolve project permissions for an environment variable reveal; denying"
            );
            Err(temps_core::error_builder::internal_server_error()
                .title("Project Permission Check Failed")
                .detail(format!(
                    "Could not verify your role on project {}; please try again",
                    project_id
                ))
                .build())
        }
    }
}

/// Get all environments for a project
#[utoipa::path(
    get,
    path = "/projects/{project_id}/environments",
    tag = "Projects",
    responses(
        (status = 200, description = "List of environments", body = Vec<EnvironmentResponse>),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_environments(
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    state
        .environment_service
        .require_project(project_id)
        .await?;
    let environments = state
        .environment_service
        .get_environments(project_id)
        .await?;

    let mut response: Vec<EnvironmentResponse> = Vec::new();
    for env in environments {
        let main_url = state
            .environment_service
            .compute_environment_url(&env.subdomain)
            .await;

        response.push(EnvironmentResponse {
            id: env.id,
            project_id: env.project_id,
            name: env.name,
            slug: env.slug,
            main_url,
            subdomain: env.subdomain,
            current_deployment_id: env.current_deployment_id,
            created_at: env.created_at,
            updated_at: env.updated_at,
            branch: env.branch,
            is_preview: env.is_preview,
            deployment_config: env.deployment_config.clone(),
            protected: env.protected,
            sleeping: env.sleeping,
            attack_mode: env.attack_mode,
            shield_mode: crate::handlers::types::stored_shield_mode(env.shield_mode.as_deref()),
            shield_exempt_paths: env.shield_exempt_paths.0.clone(),
            force_https: env.force_https,
            last_activity_at: env.last_activity_at,
            placement_warning: None,
            estimated_sleep_at: if !env.sleeping {
                env.deployment_config
                    .as_ref()
                    .filter(|dc| dc.on_demand)
                    .and_then(|dc| {
                        env.last_activity_at.map(|last| {
                            last + chrono::Duration::seconds(dc.idle_timeout_seconds as i64)
                        })
                    })
            } else {
                None
            },
        });
    }

    Ok(Json(response))
}

/// Get a specific environment by ID or slug
#[utoipa::path(
    get,
    path = "/projects/{project_id}/environments/{env_id}",
    tag = "Projects",
    responses(
        (status = 200, description = "Environment details", body = EnvironmentResponse),
        (status = 404, description = "Project or environment not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("env_id" = i32, Path, description = "Environment ID or slug")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_environment(
    State(state): State<Arc<AppState>>,
    Path((project_id, env_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let env = state
        .environment_service
        .get_environment(project_id, env_id)
        .await
        .map_err(Problem::from)?;

    let main_url = state
        .environment_service
        .compute_environment_url(&env.subdomain)
        .await;

    let placement_warning = state.environment_service.placement_warning(&env).await;

    Ok(Json(EnvironmentResponse {
        id: env.id,
        project_id: env.project_id,
        name: env.name,
        slug: env.slug,
        main_url,
        subdomain: env.subdomain,
        current_deployment_id: env.current_deployment_id,
        created_at: env.created_at,
        updated_at: env.updated_at,
        branch: env.branch,
        is_preview: env.is_preview,
        deployment_config: env.deployment_config.clone(),
        protected: env.protected,
        sleeping: env.sleeping,
        attack_mode: env.attack_mode,
        shield_mode: crate::handlers::types::stored_shield_mode(env.shield_mode.as_deref()),
        shield_exempt_paths: env.shield_exempt_paths.0.clone(),
        force_https: env.force_https,
        last_activity_at: env.last_activity_at,
        placement_warning,
        estimated_sleep_at: if !env.sleeping {
            env.deployment_config
                .as_ref()
                .filter(|dc| dc.on_demand)
                .and_then(|dc| {
                    env.last_activity_at.map(|last| {
                        last + chrono::Duration::seconds(dc.idle_timeout_seconds as i64)
                    })
                })
        } else {
            None
        },
    }))
}

/// Get all environment domains for a specific environment
#[utoipa::path(
    get,
    path = "/projects/{project_id}/environments/{env_id}/domains",
    tag = "Projects",
    responses(
        (status = 200, description = "List of environment domains", body = Vec<EnvironmentDomainResponse>),
        (status = 404, description = "Project or environment not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("env_id" = i32, Path, description = "Environment ID or slug")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_environment_domains(
    State(state): State<Arc<AppState>>,
    Path((project_id, env_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let domains = state
        .environment_service
        .get_environment_domains(project_id, env_id)
        .await
        .map_err(Problem::from)?;

    let mut response: Vec<EnvironmentDomainResponse> = Vec::new();
    for d in domains {
        let url = state
            .environment_service
            .compute_custom_domain_url(&d.domain)
            .await;

        response.push(EnvironmentDomainResponse {
            id: d.id,
            environment_id: d.environment_id,
            domain: d.domain,
            created_at: d.created_at,
            url,
        });
    }

    Ok(Json(response))
}

/// Add a new environment domain
#[utoipa::path(
    post,
    path = "/projects/{project_id}/environments/{env_id}/domains",
    tag = "Projects",
    request_body = AddEnvironmentDomainRequest,
    responses(
        (status = 201, description = "Domain added successfully", body = EnvironmentDomainResponse),
        (status = 400, description = "Invalid input"),
        (status = 404, description = "Project or environment not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("env_id" = i32, Path, description = "Environment ID or slug")
    ),
    security(("bearer_auth" = []))
)]
pub async fn add_environment_domain(
    State(state): State<Arc<AppState>>,
    Path((project_id, env_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Json(request): Json<AddEnvironmentDomainRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    // ADR 045: attaching a public hostname to a granted project's environment
    // is one of the two controls (with `password`/`security`, gated on
    // update_environment_settings) on whether the platform proxy serves this
    // host-root-equivalent container publicly at all.
    require_granted_project_write_authority(
        &state.environment_service,
        &auth,
        project_id,
        "public domains",
    )
    .await?;

    let domain = state
        .environment_service
        .add_environment_domain(project_id, env_id, request.domain)
        .await
        .map_err(Problem::from)?;

    let url = state
        .environment_service
        .compute_custom_domain_url(&domain.domain)
        .await;

    let response = EnvironmentDomainResponse {
        id: domain.id,
        environment_id: domain.environment_id,
        domain: domain.domain,
        created_at: domain.created_at,
        url,
    };

    Ok((StatusCode::CREATED, Json(response)))
}

/// Delete an environment domain
#[utoipa::path(
    delete,
    path = "/projects/{project_id}/environments/{env_id}/domains/{domain_id}",
    tag = "Projects",
    responses(
        (status = 204, description = "Domain deleted successfully"),
        (status = 404, description = "Project, environment, or domain not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("env_id" = i32, Path, description = "Environment ID or slug"),
        ("domain_id" = i32, Path, description = "Domain ID")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_environment_domain(
    State(state): State<Arc<AppState>>,
    Path((project_id, env_id, domain_id)): Path<(i32, i32, i32)>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsDelete);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    state
        .environment_service
        .delete_environment_domain(project_id, env_id, domain_id)
        .await
        .map_err(|e| {
            error!("Error deleting environment domain: {:?}", e);
            Problem::from(e)
        })?;

    Ok(StatusCode::NO_CONTENT)
}

/// Get environment variables for a project, optionally filtered by environment
#[utoipa::path(
    get,
    path = "/projects/{project_id}/env-vars",
    tag = "Projects",
    responses(
        (status = 200, description = "List of environment variables", body = Vec<EnvironmentVariableResponse>),
        (status = 404, description = "Project not found"),
        (status = 409, description = "A stored value does not open with the server's encryption key"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("environment_id" = Option<i32>, Query, description = "Optional environment ID to filter by")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_environment_variables(
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(params): Query<GetEnvironmentVariablesQuery>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    // Variables are not removed with their project, so a missing or deleted
    // project would otherwise list as `200 []`; it is a 404 naming the project.
    state
        .environment_service
        .require_project(project_id)
        .await?;
    let vars = state
        .env_var_service
        .get_environment_variables(project_id, params.environment_id)
        .await?;

    // Mask values in the list response. Regular values can be read through
    // the audited per-key endpoint; marked secret values remain write-only.
    let response: Vec<EnvironmentVariableResponse> =
        vars.into_iter().map(masked_variable_response).collect();

    Ok(Json(response))
}

/// A variable as the list and single-variable reads return it.
///
/// Non-secret rows get a masked preview: reading a plaintext value needs the
/// reveal permission and is audit-logged, through
/// `GET /projects/{project_id}/env-vars/{key}/value`, and a read that only
/// needs `EnvironmentsRead` must not bypass that. Secret rows return `None`
/// so the UI can render the secret affordance (and so an accidental JSON dump
/// never contains a value at all).
fn masked_variable_response(
    v: crate::services::EnvVarWithEnvironments,
) -> EnvironmentVariableResponse {
    let value = if v.is_secret {
        None
    } else {
        Some("***".to_string())
    };
    let secret_suggestion = SecretSuggestionResponse::for_variable(v.secret_suggestion, &v.key);
    EnvironmentVariableResponse {
        id: v.id,
        key: v.key,
        value,
        created_at: v.created_at,
        updated_at: v.updated_at,
        environments: v
            .environments
            .into_iter()
            .map(|env| EnvironmentInfo {
                id: env.id,
                name: env.name,
                main_url: env.main_url,
                current_deployment_id: env.current_deployment_id,
            })
            .collect(),
        include_in_preview: v.include_in_preview,
        is_secret: v.is_secret,
        secret_suggestion,
    }
}

/// Get one environment variable of a project by its ID
///
/// Returns the variable exactly as the list does: a regular variable's value
/// is masked as `***` and a secret's is `null`. Read a regular value with
/// `GET /projects/{project_id}/env-vars/{key}/value?var_id={var_id}`, which
/// needs the reveal permission and is audit-logged.
#[utoipa::path(
    get,
    path = "/projects/{project_id}/env-vars/{var_id}",
    tag = "Projects",
    responses(
        (status = 200, description = "The environment variable, value masked", body = EnvironmentVariableResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Project or variable not found"),
        (status = 409, description = "A stored value does not open with the server's encryption key"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("var_id" = i32, Path, description = "Environment variable ID")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_environment_variable(
    State(state): State<Arc<AppState>>,
    Path((project_id, var_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let var = state
        .env_var_service
        .get_environment_variable(project_id, var_id)
        .await?;

    Ok(Json(masked_variable_response(var)))
}

/// Resolved env vars for a project (manual + integration-sourced, merged).
///
/// Returns the effective set of environment variables a deployment would see,
/// combining manually-defined vars with those contributed by linked external
/// services (Postgres, Redis, S3, etc.). Each entry is tagged with its source
/// so the UI can render an integration icon, and manual entries that shadow an
/// integration key carry a reference to the integration they override.
///
/// Values are always returned as a masked preview. Use the per-key reveal
/// endpoint for regular plaintext values (audit-logged). Marked secrets
/// cannot be revealed.
#[utoipa::path(
    get,
    path = "/projects/{project_id}/env-vars/resolved",
    tag = "Projects",
    responses(
        (status = 200, description = "Resolved environment variables", body = Vec<ResolvedEnvVarResponse>),
        (status = 404, description = "Project not found"),
        (status = 409, description = "A stored value does not open with the server's encryption key"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("environment_id" = Option<i32>, Query, description = "Optional environment ID to filter manual vars by")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_resolved_environment_variables(
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(params): Query<GetEnvironmentVariablesQuery>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    // The integration provider reports a missing project as an opaque error;
    // settle it here so that reads as a 404, not a 500. A deleted project is
    // as gone as a missing one.
    state
        .environment_service
        .require_project(project_id)
        .await?;

    // Manual vars (already includes environment memberships).
    let manual = state
        .env_var_service
        .get_environment_variables(project_id, params.environment_id)
        .await?;

    // Every environment on the project — used to surface integration vars
    // against the whole environment set since integrations are not scoped.
    let all_envs = state
        .environment_service
        .get_environments(project_id)
        .await?;
    let env_infos: Vec<EnvironmentInfo> = all_envs
        .into_iter()
        .map(|e| EnvironmentInfo {
            id: e.id,
            name: e.name,
            main_url: e.subdomain,
            current_deployment_id: e.current_deployment_id,
        })
        .collect();

    // Integration vars, if the provider is wired up. Missing provider = manual
    // only (keeps the handler useful in test harnesses that skip the providers
    // plugin).
    let integrations = match state.integration_env_provider.as_ref() {
        Some(provider) => provider
            .get_project_integration_env_vars(project_id, params.environment_id)
            .await
            .map_err(|e| {
                error!("Failed to load integration env vars: {}", e);
                temps_core::error_builder::internal_server_error()
                    .detail(format!("Failed to load integration env vars: {}", e))
                    .build()
            })?,
        None => Vec::new(),
    };

    // Flatten integrations into a lookup keyed by env var name. Last writer
    // wins on collisions between two integrations — rare in practice (Postgres
    // + Redis don't share keys) but worth a log line when it happens.
    let mut integration_by_key: std::collections::HashMap<String, EnvVarIntegrationInfo> =
        std::collections::HashMap::new();
    for svc in &integrations {
        let info = EnvVarIntegrationInfo {
            service_id: svc.service.service_id,
            service_name: svc.service.service_name.clone(),
            service_type: svc.service.service_type.clone(),
            service_slug: svc.service.service_slug.clone(),
            service_updated_at: svc.service.service_updated_at.clone(),
        };
        for var in &svc.variables {
            if let Some(prev) = integration_by_key.insert(var.key.clone(), info.clone()) {
                info!(
                    project_id,
                    key = %var.key,
                    previous_service_id = prev.service_id,
                    new_service_id = info.service_id,
                    "resolved_env_vars: two integrations produced the same key; later one wins"
                );
            }
        }
    }

    let mut manual_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut response: Vec<ResolvedEnvVarResponse> = Vec::new();

    // Manual vars first — preserves the original ordering (updated_at desc).
    for v in manual {
        let overrides_service = integration_by_key.get(&v.key).cloned();
        manual_keys.insert(v.key.clone());
        response.push(ResolvedEnvVarResponse {
            key: v.key,
            value_preview: "***".to_string(),
            source: ResolvedEnvVarSource::Manual {
                var_id: v.id,
                overrides_service,
            },
            environments: v
                .environments
                .into_iter()
                .map(|env| EnvironmentInfo {
                    id: env.id,
                    name: env.name,
                    main_url: env.main_url,
                    current_deployment_id: env.current_deployment_id,
                })
                .collect(),
            include_in_preview: v.include_in_preview,
        });
    }

    // Integration vars that are not shadowed by a manual entry.
    for svc in integrations {
        let info = EnvVarIntegrationInfo {
            service_id: svc.service.service_id,
            service_name: svc.service.service_name,
            service_type: svc.service.service_type,
            service_slug: svc.service.service_slug,
            service_updated_at: svc.service.service_updated_at,
        };
        for var in svc.variables {
            if manual_keys.contains(&var.key) {
                continue;
            }
            response.push(ResolvedEnvVarResponse {
                key: var.key,
                value_preview: "***".to_string(),
                source: ResolvedEnvVarSource::Integration {
                    service: info.clone(),
                },
                environments: env_infos.clone(),
                include_in_preview: true,
            });
        }
    }

    Ok(Json(response))
}

/// Reveal the plaintext value of a resolved environment variable.
///
/// Mirrors `GET /projects/{id}/env-vars/{key}/value` but handles keys sourced
/// from linked integrations (which are not stored in the `env_vars` table).
/// Resolution order mirrors the merged view:
///
/// 1. Manual env var with this key — this endpoint reads the manual store when
///    the key exists there, then writes its own reveal audit event so callers
///    can safely use one endpoint regardless of source.
/// 2. Integration env var supplied by a linked external service.
///
/// Returns 403 for a manual variable marked secret, and 404 when neither a
/// manual var nor an integration produces the key.
#[utoipa::path(
    get,
    path = "/projects/{project_id}/env-vars/resolved/{key}/value",
    tag = "Projects",
    responses(
        (status = 200, description = "Regular manual or integration variable value", body = EnvironmentVariableValueResponse),
        (status = 403, description = "Marked secret values are write-only"),
        (status = 404, description = "Project, key, or integration not found"),
        (status = 409, description = "Environment variable key is ambiguous, or its stored value does not open with the server's encryption key"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("key" = String, Path, description = "Environment variable key"),
        ("environment_id" = Option<i32>, Query, description = "Optional environment ID"),
        ("var_id" = Option<i32>, Query, description = "Exact manual environment-variable row ID"),
        ("service_id" = Option<i32>, Query, description = "Integration service ID shown by the resolved list")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_resolved_environment_variable_value(
    State(state): State<Arc<AppState>>,
    Path((project_id, key)): Path<(i32, String)>,
    Query(params): Query<GetEnvironmentVariablesQuery>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    require_plaintext_environment_read(&auth)?;
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    require_project_environment_variable_reveal(
        state.project_access_checker.as_ref(),
        &auth,
        project_id,
    )
    .await?;

    info!(
        user_id = auth.user_id(),
        project_id = project_id,
        env_var_key = %key,
        environment_id = ?params.environment_id,
        "env_var.reveal_resolved"
    );

    // Prefer a manual value when one exists; manual values shadow integration
    // values in the resolved view.
    if params.service_id.is_none() {
        match state
            .env_var_service
            .get_environment_variable_value_for_audited_reveal(
                project_id,
                &key,
                params.environment_id,
                params.var_id,
            )
            .await
        {
            Ok((value, _is_secret)) => {
                audit_environment_variable_reveal(
                    state.audit_service.as_ref(),
                    reveal_audit_context(&auth, &metadata),
                    EnvironmentVariableRevealTarget {
                        project_id,
                        key: &key,
                        var_id: params.var_id,
                        environment_id: params.environment_id,
                        service_id: None,
                        source: "manual",
                    },
                )
                .await?;
                return Ok(environment_variable_value_response(value));
            }
            Err(crate::services::env_var_service::EnvVarError::NotFound(_)) => {
                // Fall through to integration lookup.
            }
            Err(e) => return Err(e.into()),
        }
    }

    // No manual entry — look the key up in the integration provider.
    let provider = state.integration_env_provider.as_ref().ok_or_else(|| {
        temps_core::error_builder::not_found()
            .title("Environment variable not found")
            .detail(format!(
                "Environment variable '{}' not found for project {}",
                key, project_id
            ))
            .build()
    })?;

    // Same as the resolved list: a missing project is a 404, not a provider failure.
    state.environment_service.get_project(project_id).await?;

    let services = provider
        .get_project_integration_env_vars(project_id, params.environment_id)
        .await
        .map_err(|e| {
            error!("Failed to load integration env vars: {}", e);
            temps_core::error_builder::internal_server_error()
                .detail(format!("Failed to load integration env vars: {}", e))
                .build()
        })?;

    let resolved_value = resolve_integration_environment_variable(
        &services,
        &key,
        params.service_id,
    )
    .map_err(|IntegrationEnvironmentVariableResolutionError::Ambiguous| {
        temps_core::error_builder::conflict()
            .title("Environment variable key is ambiguous")
            .detail(format!(
                "Environment variable '{}' is provided by multiple integration services; specify service_id",
                key
            ))
            .build()
    })?;

    match resolved_value {
        Some(value) => {
            audit_environment_variable_reveal(
                state.audit_service.as_ref(),
                reveal_audit_context(&auth, &metadata),
                EnvironmentVariableRevealTarget {
                    project_id,
                    key: &key,
                    var_id: None,
                    environment_id: params.environment_id,
                    service_id: params.service_id,
                    source: "integration",
                },
            )
            .await?;
            Ok(environment_variable_value_response(value))
        }
        None => Err(temps_core::error_builder::not_found()
            .title("Environment variable not found")
            .detail(format!(
                "Environment variable '{}' not found for project {}",
                key, project_id
            ))
            .build()),
    }
}

/// Create a new environment variable
#[utoipa::path(
    post,
    path = "/projects/{project_id}/env-vars",
    tag = "Projects",
    request_body = CreateEnvironmentVariableRequest,
    responses(
        (status = 201, description = "Environment variables created successfully", body = EnvironmentVariableResponse),
        (status = 400, description = "Invalid input"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug")
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_environment_variable(
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateEnvironmentVariableRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        EnvironmentsCreate,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    require_granted_project_write_authority(
        &state.environment_service,
        &auth,
        project_id,
        "environment variables",
    )
    .await?;

    let (value, is_secret) = crate::services::generated_value::resolve_create_value(
        &request.key,
        request.value,
        request.is_secret,
        request.generate,
    )
    .map_err(Problem::from)?;
    let var = state
        .env_var_service
        .create_environment_variable(
            project_id,
            request.environment_ids,
            request.key,
            value,
            request.include_in_preview,
            is_secret,
        )
        .await
        .map_err(Problem::from)?;

    // Never carries the value. An "Import .env" in the console calls this
    // once per variable, so every imported variable is audited individually.
    let audit = EnvironmentVariableWrittenAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        operation: "ENVIRONMENT_VARIABLE_CREATED",
        project_id,
        var_id: var.id,
        key: var.key.clone(),
        environment_ids: var.environments.iter().map(|env| env.id).collect(),
        include_in_preview: var.include_in_preview,
        is_secret: var.is_secret,
        changed_fields: Vec::new(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    let secret_suggestion = SecretSuggestionResponse::for_variable(var.secret_suggestion, &var.key);
    let response = EnvironmentVariableResponse {
        id: var.id,
        key: var.key,
        value: var.value,
        created_at: var.created_at,
        updated_at: var.updated_at,
        environments: var
            .environments
            .into_iter()
            .map(|env| EnvironmentInfo {
                id: env.id,
                name: env.name,
                main_url: env.main_url,
                current_deployment_id: env.current_deployment_id,
            })
            .collect(),
        include_in_preview: var.include_in_preview,
        is_secret: var.is_secret,
        secret_suggestion,
    };

    Ok((StatusCode::CREATED, Json(response)))
}

/// Delete an environment variable
#[utoipa::path(
    delete,
    path = "/projects/{project_id}/env-vars/{var_id}",
    tag = "Projects",
    responses(
        (status = 204, description = "Environment variable deleted successfully"),
        (status = 404, description = "Project or variable not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("var_id" = i32, Path, description = "Environment variable ID")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_environment_variable(
    State(state): State<Arc<AppState>>,
    Path((project_id, var_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        EnvironmentsDelete,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    // ADR 045: deleting a variable is not itself a way to plant one, but it
    // can silently break or degrade a granted project's infrastructure
    // service on its next deploy (e.g. removing the credential it
    // authenticates with), and can re-expose a lower-precedence,
    // scope-shadowed variable -- a value change this guard exists to own.
    // Kept symmetric with create/update rather than gating 2 of 4 verbs on
    // the same resource.
    require_granted_project_write_authority(
        &state.environment_service,
        &auth,
        project_id,
        "environment variables",
    )
    .await?;

    let deleted = state
        .env_var_service
        .delete_environment_variable(project_id, var_id)
        .await?;

    let audit = EnvironmentVariableDeletedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        var_id: deleted.id,
        key: deleted.key,
        is_secret: deleted.is_secret,
        environment_ids: deleted.environment_ids,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Dismiss the "store as secret" suggestion for a regular variable
///
/// Records that the variable's current value is not a credential. The
/// suggestion comes back if the value changes.
#[utoipa::path(
    delete,
    path = "/projects/{project_id}/env-vars/{var_id}/secret-suggestion",
    tag = "Projects",
    responses(
        (status = 204, description = "Suggestion dismissed"),
        (status = 400, description = "The variable is already a secret"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Project or variable not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("var_id" = i32, Path, description = "Environment variable ID")
    ),
    security(("bearer_auth" = []))
)]
pub async fn dismiss_environment_variable_secret_suggestion(
    State(state): State<Arc<AppState>>,
    Path((project_id, var_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        EnvironmentsWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);

    let key = state
        .env_var_service
        .dismiss_secret_suggestion(project_id, var_id)
        .await?;

    info!(
        user_id = auth.user_id(),
        project_id,
        var_id,
        environment_variable_key = %key,
        "Environment variable secret suggestion dismissed"
    );
    let audit = EnvironmentVariableSecretSuggestionDismissedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        var_id,
        key,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            project_id,
            var_id, "Failed to audit secret suggestion dismissal: {}", e
        );
    }

    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Update an environment variable
#[utoipa::path(
    put,
    path = "/projects/{project_id}/env-vars/{var_id}",
    tag = "Projects",
    request_body = UpdateEnvironmentVariableRequest,
    responses(
        (status = 200, description = "Environment variables updated successfully", body = EnvironmentVariableResponse),
        (status = 400, description = "Invalid input"),
        (status = 404, description = "Project or variable not found"),
        (status = 409, description = "The key is already used in the same scope, or the stored plain value cannot become a secret while the server's encryption key is not confirmed"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("var_id" = i32, Path, description = "Environment variable ID")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_environment_variable(
    State(state): State<Arc<AppState>>,
    Path((project_id, var_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateEnvironmentVariableRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        EnvironmentsWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    require_granted_project_write_authority(
        &state.environment_service,
        &auth,
        project_id,
        "environment variables",
    )
    .await?;

    let outcome = state
        .env_var_service
        .update_environment_variable(
            project_id,
            var_id,
            request.key,
            request.value,
            request.environment_ids,
            request.include_in_preview,
            request.is_secret,
        )
        .await?;
    let var = outcome.var;

    // Every update is audited; `changed_fields` names what changed and the
    // value (old or new) is never recorded.
    let updated_audit = EnvironmentVariableWrittenAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        operation: "ENVIRONMENT_VARIABLE_UPDATED",
        project_id,
        var_id,
        key: var.key.clone(),
        environment_ids: var.environments.iter().map(|env| env.id).collect(),
        include_in_preview: var.include_in_preview,
        is_secret: var.is_secret,
        changed_fields: outcome.changed_fields,
    };
    if let Err(e) = state.audit_service.create_audit_log(&updated_audit).await {
        error!("Failed to create audit log: {}", e);
    }

    // Converting a variable to a secret is irreversible and removes the value
    // from list responses — audit it explicitly.
    if outcome.promoted_to_secret {
        info!(
            user_id = auth.user_id(),
            project_id,
            var_id,
            environment_variable_key = %var.key,
            "Environment variable promoted to secret"
        );

        let audit = EnvironmentVariablePromotedToSecretAudit {
            context: AuditContext {
                user_id: auth.user_id(),
                ip_address: Some(metadata.ip_address.clone()),
                user_agent: metadata.user_agent.clone(),
            },
            project_id,
            var_id,
            key: var.key.clone(),
            environment_ids: var.environments.iter().map(|env| env.id).collect(),
        };
        if let Err(e) = state.audit_service.create_audit_log(&audit).await {
            error!("Failed to create audit log: {}", e);
        }
    }

    let secret_suggestion = SecretSuggestionResponse::for_variable(var.secret_suggestion, &var.key);
    let response = EnvironmentVariableResponse {
        id: var.id,
        key: var.key,
        value: var.value,
        created_at: var.created_at,
        updated_at: var.updated_at,
        environments: var
            .environments
            .into_iter()
            .map(|env| EnvironmentInfo {
                id: env.id,
                name: env.name,
                main_url: env.main_url,
                current_deployment_id: env.current_deployment_id,
            })
            .collect(),
        include_in_preview: var.include_in_preview,
        is_secret: var.is_secret,
        secret_suggestion,
    };

    Ok(Json(response))
}

/// Get a regular environment variable value by key. Marked secrets return 403.
#[utoipa::path(
    get,
    path = "/projects/{project_id}/env-vars/{key}/value",
    tag = "Projects",
    responses(
        (status = 200, description = "Regular environment variable value", body = EnvironmentVariableValueResponse),
        (status = 403, description = "Marked secret values are write-only"),
        (status = 404, description = "Project or variable not found"),
        (status = 409, description = "Environment variable key is ambiguous, or its stored value does not open with the server's encryption key"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("key" = String, Path, description = "Environment variable key"),
        ("environment_id" = Option<i32>, Query, description = "Optional environment ID"),
        ("var_id" = Option<i32>, Query, description = "Exact environment-variable row ID")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_environment_variable_value(
    State(state): State<Arc<AppState>>,
    Path((project_id, key)): Path<(i32, String)>,
    Query(params): Query<GetEnvironmentVariablesQuery>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    require_project_environment_variable_reveal(
        state.project_access_checker.as_ref(),
        &auth,
        project_id,
    )
    .await?;

    info!(
        user_id = auth.user_id(),
        project_id = project_id,
        env_var_key = %key,
        environment_id = ?params.environment_id,
        "env_var.reveal"
    );

    let (value, is_secret) = state
        .env_var_service
        .get_environment_variable_value_for_audited_reveal(
            project_id,
            &key,
            params.environment_id,
            params.var_id,
        )
        .await?;

    require_environment_variable_reveal(&auth, is_secret)?;

    audit_environment_variable_reveal(
        state.audit_service.as_ref(),
        reveal_audit_context(&auth, &metadata),
        EnvironmentVariableRevealTarget {
            project_id,
            key: &key,
            var_id: params.var_id,
            environment_id: params.environment_id,
            service_id: None,
            source: "manual",
        },
    )
    .await?;

    Ok(environment_variable_value_response(value))
}

/// Reveal every regular environment variable value of a project at once
///
/// The list (`GET /projects/{project_id}/env-vars`) masks each regular value
/// as `***`. This returns the same rows with their plaintext, for a caller
/// that may already reveal them one at a time
/// (`GET /projects/{project_id}/env-vars/{key}/value`): it needs the same
/// `secrets:read` or `environments:write` permission and is one audit
/// record (`ENVIRONMENT_VARIABLE_VALUES_REVEALED`) naming every key, instead
/// of one request and one record per key. Marked secrets stay write-only:
/// their keys are listed in `omitted_secret_keys`, never their values.
#[utoipa::path(
    get,
    path = "/projects/{project_id}/env-vars/values",
    tag = "Projects",
    responses(
        (status = 200, description = "Regular variables with their plaintext values", body = EnvironmentVariableValuesResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions to reveal values"),
        (status = 404, description = "Project not found"),
        (status = 409, description = "A stored value does not open with the server's encryption key"),
        (status = 500, description = "Internal server error, or the reveal could not be audited")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        EnvironmentVariableValuesQuery
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_environment_variable_values(
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(params): Query<EnvironmentVariableValuesQuery>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    // The same rule as the per-key reveal, checked before anything is read.
    require_environment_variable_reveal(&auth, false)?;
    require_project_environment_variable_reveal(
        state.project_access_checker.as_ref(),
        &auth,
        project_id,
    )
    .await?;

    state
        .environment_service
        .require_project(project_id)
        .await?;
    let values = state
        .env_var_service
        .get_environment_variable_values(project_id, params.environment_id)
        .await?;

    let audit_event = EnvironmentVariableValuesRevealedAudit {
        context: reveal_audit_context(&auth, &metadata),
        project_id,
        environment_id: params.environment_id,
        keys: values.variables.iter().map(|v| v.key.clone()).collect(),
        var_ids: values.variables.iter().map(|v| v.id).collect(),
    };
    // Fail closed, as the per-key reveal does: no audit record, no values.
    if let Err(audit_error) = state.audit_service.create_audit_log(&audit_event).await {
        error!(
            project_id = project_id,
            environment_id = ?params.environment_id,
            key_count = audit_event.keys.len(),
            error = %audit_error,
            "Failed to audit environment variable bulk reveal"
        );
        return Err(temps_core::error_builder::internal_server_error()
            .title("Environment variables could not be revealed")
            .detail(format!(
                "The audit record for revealing {} value(s) of project {} could not be written",
                audit_event.keys.len(),
                project_id
            ))
            .build());
    }
    info!(
        user_id = auth.user_id(),
        project_id = project_id,
        environment_id = ?params.environment_id,
        key_count = audit_event.keys.len(),
        omitted_secret_count = values.omitted_secret_keys.len(),
        "env_var.reveal_bulk"
    );

    let response = EnvironmentVariableValuesResponse {
        variables: values
            .variables
            .into_iter()
            .map(|v| RevealedEnvironmentVariableResponse {
                id: v.id,
                key: v.key,
                value: v.value,
                created_at: v.created_at,
                updated_at: v.updated_at,
                environments: v
                    .environments
                    .into_iter()
                    .map(|env| EnvironmentInfo {
                        id: env.id,
                        name: env.name,
                        main_url: env.main_url,
                        current_deployment_id: env.current_deployment_id,
                    })
                    .collect(),
                include_in_preview: v.include_in_preview,
            })
            .collect(),
        omitted_secret_keys: values.omitted_secret_keys,
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(response)))
}

fn reveal_audit_context(
    auth: &temps_auth::AuthContext,
    metadata: &RequestMetadata,
) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

async fn audit_environment_variable_reveal(
    audit_service: &dyn temps_core::AuditLogger,
    context: AuditContext,
    target: EnvironmentVariableRevealTarget<'_>,
) -> Result<(), Problem> {
    let audit_event = EnvironmentVariableValueRevealedAudit {
        context,
        project_id: target.project_id,
        key: target.key.to_string(),
        var_id: target.var_id,
        environment_id: target.environment_id,
        service_id: target.service_id,
        source: target.source,
    };
    audit_service
        .create_audit_log(&audit_event)
        .await
        .map_err(|audit_error| {
            error!(
                project_id = target.project_id,
                env_var_key = %target.key,
                var_id = ?target.var_id,
                environment_id = ?target.environment_id,
                source = target.source,
                error = %audit_error,
                "Failed to audit environment variable reveal"
            );
            temps_core::error_builder::internal_server_error()
                .title("Environment variable could not be revealed")
                .detail("The audit record for this reveal could not be written")
                .build()
        })
}

struct EnvironmentVariableRevealTarget<'a> {
    project_id: i32,
    key: &'a str,
    var_id: Option<i32>,
    environment_id: Option<i32>,
    service_id: Option<i32>,
    source: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
enum IntegrationEnvironmentVariableResolutionError {
    Ambiguous,
}

fn resolve_integration_environment_variable(
    services: &[temps_core::ProjectIntegrationEnvVars],
    key: &str,
    service_id: Option<i32>,
) -> Result<Option<String>, IntegrationEnvironmentVariableResolutionError> {
    let mut matches = services
        .iter()
        .filter(|service| {
            service_id.is_none_or(|requested_id| service.service.service_id == requested_id)
        })
        .flat_map(|service| service.variables.iter())
        .filter(|variable| variable.key == key)
        .map(|variable| variable.value.clone());
    let value = matches.next();
    if matches.next().is_some() {
        return Err(IntegrationEnvironmentVariableResolutionError::Ambiguous);
    }
    Ok(value)
}

fn environment_variable_value_response(
    value: String,
) -> (
    [(header::HeaderName, &'static str); 1],
    Json<EnvironmentVariableValueResponse>,
) {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(EnvironmentVariableValueResponse { value }),
    )
}

/// Whether an environment settings write can change a granted runtime.
fn settings_change_granted_runtime(settings: &UpdateEnvironmentSettingsRequest) -> bool {
    settings.load_balancing.is_some()
        || settings.branch.is_some()
        || settings.automatic_deploy.is_some()
        || settings.protected.is_some()
        || settings.target_nodes.is_some()
        || settings.target_labels.is_some()
        || settings.exposed_port.is_some()
        || settings.health.is_some()
        || settings.password.is_some()
        || settings.security.is_some()
        || settings.force_https.is_some()
        || settings.attack_mode.is_some()
        || settings.shield_mode.is_some()
        || settings.shield_exempt_paths.is_some()
}

#[utoipa::path(
    put,
    path = "/projects/{project_id}/environments/{env_id}/settings",
    tag = "Projects",
    request_body = UpdateEnvironmentSettingsRequest,
    responses(
        (status = 200, description = "Environment settings updated successfully", body = EnvironmentResponse),
        (status = 401, description = "Missing or invalid authentication"),
        (status = 403, description = "Missing environments:write, or containers:exec when container_exec_enabled is sent; or `APPROVAL_REQUIRED`: the change of branch, or the removal of the environment's protection, now waits for a second person's approval and nothing was saved"),
        (status = 404, description = "Project or environment not found"),
        (status = 409, description = "The environment's settings changed after this request was checked (`error_code` `ENVIRONMENT_SETTINGS_CHANGED`), or an approved save no longer matches the environment it was held against (`APPROVED_CHANGE_STALE`), or approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`): send it again; nothing was saved"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("env_id" = i32, Path, description = "Environment ID or slug")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_environment_settings(
    State(state): State<Arc<AppState>>,
    Path((project_id, env_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    approved: Option<Extension<temps_core::ApprovedChange>>,
    temps_auth::HeldJson {
        value: settings,
        request: held,
    }: temps_auth::HeldJson<UpdateEnvironmentSettingsRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        EnvironmentsWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    // Turning container exec on opens a shell in every container of the
    // environment, so changing it takes the permission that using it takes
    // (#2463), on the project as well: a deployer there opens no shell, so
    // they do not decide whether others can. `environments:write` alone lets a
    // project member tune the environment, not grant themselves a shell the
    // operator withheld. The check runs whenever the field is present, an explicit `null` included,
    // so a caller without the permission cannot send it at all.
    if settings.container_exec_enabled.is_some() {
        project_permission_guard!(
            auth,
            ContainersExec,
            project_id,
            state.project_access_checker
        );
        // An approved save runs as its approver, so that guard asked about
        // them. Whoever asked can have lost the role since.
        if let Some(approved) = approved.as_deref() {
            super::approval_gates::require_requester_container_exec(
                approved,
                project_id,
                state.project_access_checker.as_deref(),
            )
            .await?;
        }
    }
    // ADR 045: `branch` is the environment-scoped twin of the project-level
    // `main_branch` field `update_project_settings_as` already gates, and
    // `automatic_deploy`/`protected` together arm the same push-deploy
    // trigger the project-level guard closes -- `protected` is the
    // query-level filter that stops a push reaching this environment at
    // all, so flipping it off re-opens the trigger even if
    // `automatic_deploy` is never touched. `target_nodes`/`target_labels`
    // can only narrow placement (the scheduler gate keeps only nodes that
    // advertise the grant regardless), but they're gated too rather than
    // arguing a narrowing-only field can never matter. `exposed_port` takes
    // priority over the project-level `exposed_port` this same guard family
    // closes at the project level -- an ungated environment override would
    // make that guard pointless. `password`/`security` are the only control
    // on whether the platform proxy serves this granted project's container
    // publicly on its subdomain (the private-address bind only protects the
    // *published host port*, not the proxy route); `force_https`/
    // `attack_mode` are the two other proxy-level protections on that same
    // public URL -- disabling the HTTPS redirect makes an operator's
    // environment password interceptable on-path, and disabling the CAPTCHA
    // challenge removes the other half of what stands in front of a
    // host-root-equivalent service's public endpoint. A health command runs
    // inside the next candidate and inherits that same Docker socket grant.
    if settings_change_granted_runtime(&settings) {
        require_granted_project_write_authority(
            &state.environment_service,
            &auth,
            project_id,
            "the tracked branch, exposed port, health command, public access or deployment triggers",
        )
        .await?;
    }

    // Get project details for audit log
    let project = state.environment_service.get_project(project_id).await?;

    if settings.health.is_some()
        && temps_core::docker_socket_grant::process_grant().declares(&project.slug)
    {
        temps_auth::require_sensitive_action(
            state.sensitive_action_authorizer.as_ref(),
            &auth,
            temps_core::SensitiveAction::ChangeDockerSocketHealth { project_id },
        )
        .await?;
    }

    // Get environment details for audit log
    let environment = state
        .environment_service
        .get_environment(project_id, env_id)
        .await?;

    // ADR-136: changing the branch an environment deploys, or removing its
    // protection, waits for a second person while approvals are on. Decided
    // on the environment as read here, so the save below is refused if it
    // changed before the save took its lock.
    let checked_state = super::approval_gates::settings_fingerprint(&environment);
    let clearance = super::approval_gates::environment_settings(
        super::approval_gates::BranchChange {
            gate: &state.approval_gate,
            auth: &auth,
            metadata: &metadata,
            approved: approved.as_deref(),
            held,
            precondition: checked_state.clone(),
        },
        &project,
        &environment,
        &settings,
    )
    .await?;

    let updated_environment = state
        .environment_service
        .update_environment_settings_checked(
            project_id,
            env_id,
            settings.clone(),
            // An operator who can edit the instance-wide ceilings is not
            // meaningfully constrained by them. An approved save is held to
            // the limits of whoever asked: its approver was asked about the
            // branch or the protection, not about these.
            temps_config::CeilingEnforcement::from_has_settings_write(
                temps_auth::RequestAuthority::of(&auth, approved.as_deref())
                    .has_permission(&temps_auth::Permission::SettingsWrite),
            ),
            &checked_state,
            &clearance,
        )
        .await?;

    // Create audit event
    let audit_context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent,
    };

    let updated_settings = EnvironmentSettingsUpdatedFields {
        // Flatten double-Option: Some(Some(n)) -> Some(n) (set),
        // Some(None) -> None (cleared), None -> None (unchanged).
        cpu_request: settings.cpu_request.flatten(),
        cpu_limit: settings.cpu_limit.flatten(),
        memory_request: settings.memory_request.flatten(),
        memory_limit: settings.memory_limit.flatten(),
        branch: settings.branch.flatten(),
        replicas: settings.replicas,
        security_updated: settings.security.is_some(),
        health_updated: settings.health.is_some(),
        attack_mode: settings.attack_mode,
        shield_mode: (settings.shield_mode.is_some() || settings.attack_mode.is_some()).then(
            || {
                crate::handlers::types::stored_shield_mode(
                    updated_environment.shield_mode.as_deref(),
                )
            },
        ),
        shield_exempt_paths: settings
            .shield_exempt_paths
            .is_some()
            .then(|| updated_environment.shield_exempt_paths.0.clone()),
        force_https: settings.force_https,
        load_balancing: settings.load_balancing,
        build_location: settings.build_location,
        // An explicit `null` changed nothing, so it is not recorded as a change.
        container_exec_enabled: settings.container_exec_enabled.flatten(),
    };

    let audit_event = EnvironmentSettingsUpdatedAudit {
        context: audit_context,
        project_id: project.id,
        project_name: project.name,
        project_slug: project.slug,
        environment_id: environment.id,
        environment_name: environment.name,
        environment_slug: environment.slug,
        updated_settings,
    };

    if let Err(e) = state.audit_service.create_audit_log(&audit_event).await {
        error!("Failed to create audit log: {:?}", e);
        // Continue with the operation even if audit logging fails
    }

    // Telemetry: emit attack_mode_enabled only on the off→on transition.
    if updated_environment.attack_mode == Some(true) && environment.attack_mode != Some(true) {
        state.telemetry.report(
            temps_core::telemetry::TelemetryEvent::new(
                temps_core::telemetry::TelemetryEventKind::AttackModeEnabled,
            )
            .with("scope", "environment"),
        );
    }

    // Telemetry: emit scale_to_zero_configured only on the off→on transition.
    let prior_on_demand = environment
        .deployment_config
        .as_ref()
        .map(|dc| dc.on_demand)
        .unwrap_or(false);
    let new_on_demand = updated_environment
        .deployment_config
        .as_ref()
        .map(|dc| dc.on_demand)
        .unwrap_or(false);
    if new_on_demand && !prior_on_demand {
        state.telemetry.report(
            temps_core::telemetry::TelemetryEvent::new(
                temps_core::telemetry::TelemetryEventKind::ScaleToZeroConfigured,
            )
            .with_opt(
                "idle_timeout_seconds",
                updated_environment
                    .deployment_config
                    .as_ref()
                    .map(|dc| dc.idle_timeout_seconds),
            ),
        );
    }

    let main_url = state
        .environment_service
        .compute_environment_url(&updated_environment.subdomain)
        .await;

    // Stacking replicas is allowed, so say so here rather than only in a deploy log.
    let placement_warning = state
        .environment_service
        .placement_warning(&updated_environment)
        .await;

    Ok(Json(EnvironmentResponse {
        id: updated_environment.id,
        project_id: updated_environment.project_id,
        name: updated_environment.name,
        slug: updated_environment.slug,
        main_url,
        subdomain: updated_environment.subdomain,
        current_deployment_id: updated_environment.current_deployment_id,
        created_at: updated_environment.created_at,
        updated_at: updated_environment.updated_at,
        branch: updated_environment.branch,
        is_preview: updated_environment.is_preview,
        deployment_config: updated_environment.deployment_config.clone(),
        protected: updated_environment.protected,
        sleeping: updated_environment.sleeping,
        attack_mode: updated_environment.attack_mode,
        shield_mode: crate::handlers::types::stored_shield_mode(
            updated_environment.shield_mode.as_deref(),
        ),
        shield_exempt_paths: updated_environment.shield_exempt_paths.0.clone(),
        force_https: updated_environment.force_https,
        last_activity_at: updated_environment.last_activity_at,
        placement_warning,
        estimated_sleep_at: if !updated_environment.sleeping {
            updated_environment
                .deployment_config
                .as_ref()
                .filter(|dc| dc.on_demand)
                .and_then(|dc| {
                    updated_environment.last_activity_at.map(|last| {
                        last + chrono::Duration::seconds(dc.idle_timeout_seconds as i64)
                    })
                })
        } else {
            None
        },
    })
    .into_response())
}

/// Rename the auto-managed subdomain for an environment.
///
/// Replaces the environment's previous subdomain entirely — the old
/// hostname stops resolving once the proxy reloads its route table.
/// Custom domains attached to the environment are unaffected.
#[utoipa::path(
    patch,
    path = "/projects/{project_id}/environments/{env_id}/subdomain",
    tag = "Projects",
    request_body = UpdateEnvironmentSubdomainRequest,
    responses(
        (status = 200, description = "Subdomain updated successfully", body = EnvironmentResponse),
        (status = 400, description = "Invalid subdomain or conflict with another environment"),
        (status = 404, description = "Project or environment not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("env_id" = i32, Path, description = "Environment ID or slug")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_environment_subdomain(
    State(state): State<Arc<AppState>>,
    Path((project_id, env_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateEnvironmentSubdomainRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    // ADR 045: the same public-reachability control as add_environment_domain.
    require_granted_project_write_authority(
        &state.environment_service,
        &auth,
        project_id,
        "public domains",
    )
    .await?;

    let project = state.environment_service.get_project(project_id).await?;
    let environment = state
        .environment_service
        .get_environment(project_id, env_id)
        .await?;
    let previous_subdomain = environment.subdomain.clone();

    let updated_environment = state
        .environment_service
        .update_environment_subdomain(project_id, env_id, request.subdomain)
        .await?;

    let audit_event = EnvironmentSubdomainUpdatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.to_string()),
            user_agent: metadata.user_agent,
        },
        project_id: project.id,
        project_name: project.name,
        project_slug: project.slug,
        environment_id: environment.id,
        environment_name: environment.name,
        environment_slug: environment.slug,
        previous_subdomain,
        new_subdomain: updated_environment.subdomain.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit_event).await {
        error!("Failed to create audit log: {:?}", e);
    }

    let main_url = state
        .environment_service
        .compute_environment_url(&updated_environment.subdomain)
        .await;

    Ok(Json(EnvironmentResponse {
        id: updated_environment.id,
        project_id: updated_environment.project_id,
        name: updated_environment.name,
        slug: updated_environment.slug,
        main_url,
        subdomain: updated_environment.subdomain,
        current_deployment_id: updated_environment.current_deployment_id,
        created_at: updated_environment.created_at,
        updated_at: updated_environment.updated_at,
        branch: updated_environment.branch,
        is_preview: updated_environment.is_preview,
        deployment_config: updated_environment.deployment_config.clone(),
        protected: updated_environment.protected,
        sleeping: updated_environment.sleeping,
        attack_mode: updated_environment.attack_mode,
        shield_mode: crate::handlers::types::stored_shield_mode(
            updated_environment.shield_mode.as_deref(),
        ),
        shield_exempt_paths: updated_environment.shield_exempt_paths.0.clone(),
        force_https: updated_environment.force_https,
        last_activity_at: updated_environment.last_activity_at,
        placement_warning: None,
        estimated_sleep_at: if !updated_environment.sleeping {
            updated_environment
                .deployment_config
                .as_ref()
                .filter(|dc| dc.on_demand)
                .and_then(|dc| {
                    updated_environment.last_activity_at.map(|last| {
                        last + chrono::Duration::seconds(dc.idle_timeout_seconds as i64)
                    })
                })
        } else {
            None
        },
    }))
}

/// Wake a sleeping on-demand environment
///
/// Manually wake an environment that has been put to sleep by the on-demand
/// idle timeout. Starts containers, waits for health checks, then sets
/// `sleeping = false`. If no OnDemandWaker is available (proxy not running
/// in same process), falls back to setting the DB flag only.
#[utoipa::path(
    post,
    path = "/projects/{project_id}/environments/{env_id}/wake",
    tag = "Environments",
    responses(
        (status = 200, description = "Environment woken up", body = EnvironmentResponse),
        (status = 400, description = "On-demand not enabled for this environment"),
        (status = 404, description = "Environment not found"),
        (status = 429, description = "Too many state transitions, retry after cooldown"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("env_id" = i32, Path, description = "Environment ID")
    ),
    security(("bearer_auth" = []))
)]
pub async fn wake_environment(
    State(state): State<Arc<AppState>>,
    Path((project_id, env_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    // Cooldown: reject if last state change was less than 30 seconds ago
    let environment = state
        .environment_service
        .get_environment(project_id, env_id)
        .await?;

    let seconds_since_update = (chrono::Utc::now() - environment.updated_at).num_seconds();
    if seconds_since_update < 30 {
        return Err(temps_core::error_builder::too_many_requests()
            .title("State Transition Cooldown")
            .detail(format!(
                "Environment {} was updated {}s ago. Please wait at least 30s between state transitions.",
                env_id, seconds_since_update
            ))
            .build());
    }

    // Use the full container lifecycle wake if available
    if let Some(ref waker) = state.on_demand_waker {
        let wake_timeout = environment
            .deployment_config
            .as_ref()
            .map(|c| c.wake_timeout_seconds)
            .unwrap_or(30);

        waker
            .wake_environment(env_id, wake_timeout)
            .await
            .map_err(|e| {
                error!(
                    environment_id = env_id,
                    error = %e,
                    "Failed to wake environment via OnDemandWaker"
                );
                temps_core::error_builder::internal_server_error()
                    .title("Wake Failed")
                    .detail(format!("Failed to wake environment {}: {}", env_id, e))
                    .build()
            })?;
    } else {
        // No OnDemandWaker available — cannot safely wake without starting containers
        return Err(temps_core::error_builder::internal_server_error()
            .title("Wake Unavailable")
            .detail(format!(
                "Cannot wake environment {}: on-demand container lifecycle manager is not available. \
                 The environment will be woken automatically when the next request arrives via the proxy.",
                env_id
            ))
            .build());
    }

    // Re-read the environment after wake
    let updated_environment = state
        .environment_service
        .get_environment(project_id, env_id)
        .await?;

    info!(
        environment_id = env_id,
        project_id = project_id,
        user_id = auth.user_id(),
        "Environment manually woken up"
    );

    let audit_context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent,
    };

    let _ = state
        .audit_service
        .create_audit_log(&EnvironmentSleepStateChangedAudit {
            context: audit_context,
            project_id,
            environment_id: env_id,
            environment_name: updated_environment.name.clone(),
            environment_slug: updated_environment.slug.clone(),
            previous_state: "sleeping",
            new_state: "awake",
        })
        .await;

    let main_url = state
        .environment_service
        .compute_environment_url(&updated_environment.subdomain)
        .await;

    Ok(Json(EnvironmentResponse {
        id: updated_environment.id,
        project_id: updated_environment.project_id,
        name: updated_environment.name,
        slug: updated_environment.slug,
        main_url,
        subdomain: updated_environment.subdomain,
        current_deployment_id: updated_environment.current_deployment_id,
        created_at: updated_environment.created_at,
        updated_at: updated_environment.updated_at,
        branch: updated_environment.branch,
        is_preview: updated_environment.is_preview,
        deployment_config: updated_environment.deployment_config.clone(),
        protected: updated_environment.protected,
        sleeping: updated_environment.sleeping,
        attack_mode: updated_environment.attack_mode,
        shield_mode: crate::handlers::types::stored_shield_mode(
            updated_environment.shield_mode.as_deref(),
        ),
        shield_exempt_paths: updated_environment.shield_exempt_paths.0.clone(),
        force_https: updated_environment.force_https,
        last_activity_at: updated_environment.last_activity_at,
        placement_warning: None,
        estimated_sleep_at: if !updated_environment.sleeping {
            updated_environment
                .deployment_config
                .as_ref()
                .filter(|dc| dc.on_demand)
                .and_then(|dc| {
                    updated_environment.last_activity_at.map(|last| {
                        last + chrono::Duration::seconds(dc.idle_timeout_seconds as i64)
                    })
                })
        } else {
            None
        },
    })
    .into_response())
}

/// Sleep an on-demand environment
///
/// Manually put an on-demand environment to sleep. Stops containers and sets
/// `sleeping = true`. If no OnDemandWaker is available, falls back to DB flag only.
#[utoipa::path(
    post,
    path = "/projects/{project_id}/environments/{env_id}/sleep",
    tag = "Environments",
    responses(
        (status = 200, description = "Environment put to sleep", body = EnvironmentResponse),
        (status = 400, description = "On-demand not enabled for this environment"),
        (status = 404, description = "Environment not found"),
        (status = 429, description = "Too many state transitions, retry after cooldown"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("env_id" = i32, Path, description = "Environment ID")
    ),
    security(("bearer_auth" = []))
)]
pub async fn sleep_environment(
    State(state): State<Arc<AppState>>,
    Path((project_id, env_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    // Cooldown: reject if last state change was less than 30 seconds ago
    let environment = state
        .environment_service
        .get_environment(project_id, env_id)
        .await?;

    let seconds_since_update = (chrono::Utc::now() - environment.updated_at).num_seconds();
    if seconds_since_update < 30 {
        return Err(temps_core::error_builder::too_many_requests()
            .title("State Transition Cooldown")
            .detail(format!(
                "Environment {} was updated {}s ago. Please wait at least 30s between state transitions.",
                env_id, seconds_since_update
            ))
            .build());
    }

    // Use the full container lifecycle sleep if available
    if let Some(ref waker) = state.on_demand_waker {
        waker.sleep_environment(env_id).await.map_err(|e| {
            error!(
                environment_id = env_id,
                error = %e,
                "Failed to sleep environment via OnDemandWaker"
            );
            temps_core::error_builder::internal_server_error()
                .title("Sleep Failed")
                .detail(format!("Failed to sleep environment {}: {}", env_id, e))
                .build()
        })?;
    } else {
        // Fallback: set DB flag only
        state
            .environment_service
            .set_sleeping(project_id, env_id, true)
            .await?;
    }

    // Re-read the environment after sleep
    let updated_environment = state
        .environment_service
        .get_environment(project_id, env_id)
        .await?;

    info!(
        environment_id = env_id,
        project_id = project_id,
        user_id = auth.user_id(),
        "Environment manually put to sleep"
    );

    let audit_context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent,
    };

    let _ = state
        .audit_service
        .create_audit_log(&EnvironmentSleepStateChangedAudit {
            context: audit_context,
            project_id,
            environment_id: env_id,
            environment_name: updated_environment.name.clone(),
            environment_slug: updated_environment.slug.clone(),
            previous_state: "awake",
            new_state: "sleeping",
        })
        .await;

    let main_url = state
        .environment_service
        .compute_environment_url(&updated_environment.subdomain)
        .await;

    Ok(Json(EnvironmentResponse {
        id: updated_environment.id,
        project_id: updated_environment.project_id,
        name: updated_environment.name,
        slug: updated_environment.slug,
        main_url,
        subdomain: updated_environment.subdomain,
        current_deployment_id: updated_environment.current_deployment_id,
        created_at: updated_environment.created_at,
        updated_at: updated_environment.updated_at,
        branch: updated_environment.branch,
        is_preview: updated_environment.is_preview,
        deployment_config: updated_environment.deployment_config.clone(),
        protected: updated_environment.protected,
        sleeping: updated_environment.sleeping,
        attack_mode: updated_environment.attack_mode,
        shield_mode: crate::handlers::types::stored_shield_mode(
            updated_environment.shield_mode.as_deref(),
        ),
        shield_exempt_paths: updated_environment.shield_exempt_paths.0.clone(),
        force_https: updated_environment.force_https,
        last_activity_at: updated_environment.last_activity_at,
        placement_warning: None,
        estimated_sleep_at: if !updated_environment.sleeping {
            updated_environment
                .deployment_config
                .as_ref()
                .filter(|dc| dc.on_demand)
                .and_then(|dc| {
                    updated_environment.last_activity_at.map(|last| {
                        last + chrono::Duration::seconds(dc.idle_timeout_seconds as i64)
                    })
                })
        } else {
            None
        },
    })
    .into_response())
}

/// Delete an environment permanently
///
/// Permanently deletes an environment and all related data. Cannot delete:
/// - Production environments (name = "Production")
///
/// Warning: This action is permanent and cannot be undone.
/// Active deployments are automatically cancelled before deletion.
#[utoipa::path(
    delete,
    path = "/projects/{project_id}/environments/{env_id}",
    tag = "Projects",
    responses(
        (status = 204, description = "Environment permanently deleted"),
        (status = 400, description = "Cannot delete production environment"),
        (status = 404, description = "Project or environment not found"),
        (status = 409, description = "The environment still has CDN delivery, or a worker holding its containers is unreachable; a retry finishes once it is back"),
        (status = 428, description = "Recent MFA verification required"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("env_id" = i32, Path, description = "Environment ID")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_environment(
    State(state): State<Arc<AppState>>,
    Path((project_id, env_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<temps_core::RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsDelete);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    require_environment_deletion_authorization(
        state.sensitive_action_authorizer.as_ref(),
        &auth,
        project_id,
        env_id,
    )
    .await?;

    // Get environment details before deletion for audit log
    let environment = state
        .environment_service
        .get_environment_for_deletion(project_id, env_id)
        .await?;

    let project = state.environment_service.get_project(project_id).await?;

    state
        .environment_teardown
        .tear_down(project_id, env_id)
        .await
        .map_err(|error| {
            error!(
                project_id,
                environment_id = env_id,
                %error,
                "Failed to tear down environment"
            );
            Problem::from(error)
        })?;

    // Create audit event
    let audit_context = temps_core::AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };

    let audit_event = EnvironmentDeletedAudit {
        context: audit_context,
        project_id: project.id,
        project_name: project.name,
        project_slug: project.slug,
        environment_id: environment.id,
        environment_name: environment.name,
        environment_slug: environment.slug,
    };

    if let Err(e) = state.audit_service.create_audit_log(&audit_event).await {
        error!("Failed to create audit log: {:?}", e);
    }

    Ok(StatusCode::NO_CONTENT)
}

impl From<EnvironmentTeardownError> for Problem {
    fn from(error: EnvironmentTeardownError) -> Self {
        match error {
            EnvironmentTeardownError::Environment(error) => Problem::from(error),
            EnvironmentTeardownError::Cancel { .. } => {
                temps_core::problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Environment Deployment Cancellation Failed")
                    .with_detail(error.to_string())
            }
            // An unreachable worker is a state to wait out, and a retry finishes.
            EnvironmentTeardownError::Cleanup(
                temps_core::ContainerCleanupError::NodeUnreachable { .. },
            ) => temps_core::problemdetails::new(StatusCode::CONFLICT)
                .with_title("Environment Container Cleanup Failed")
                .with_detail(error.to_string()),
            EnvironmentTeardownError::Cleanup(_) => {
                temps_core::problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Environment Container Cleanup Failed")
                    .with_detail(error.to_string())
            }
        }
    }
}

async fn require_environment_deletion_authorization(
    authorizer: &dyn temps_core::SensitiveActionAuthorizer,
    auth: &temps_auth::AuthContext,
    project_id: i32,
    environment_id: i32,
) -> Result<(), Problem> {
    temps_auth::require_sensitive_action(
        authorizer,
        auth,
        temps_core::SensitiveAction::DeleteEnvironment {
            project_id,
            environment_id,
        },
    )
    .await
}

/// Create a new environment for a project
#[utoipa::path(
    post,
    path = "/projects/{project_id}/environments",
    tag = "Projects",
    request_body = CreateEnvironmentRequest,
    responses(
        (status = 201, description = "Environment created successfully", body = EnvironmentResponse),
        (status = 400, description = "Invalid input"),
        (status = 401, description = "Not authenticated"),
        (status = 403, description = "Missing permission or project access, or `APPROVAL_REQUIRED`: a deleted environment with this name would come back, with its variables and secrets, on another branch, and that now waits for a second person's approval"),
        (status = 404, description = "Project not found"),
        (status = 409, description = "An environment with this name already exists in the project, or `APPROVED_CHANGE_STALE` / `ENVIRONMENT_RESTORE_NOT_CHECKED`: the deleted environment it would restore changed meanwhile, or `APPROVAL_NOW_REQUIRED`: restoring it needs a second person since the request was checked; send it again", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug")
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_environment(
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    approved: Option<Extension<temps_core::ApprovedChange>>,
    temps_auth::HeldJson {
        value: request,
        request: held,
    }: temps_auth::HeldJson<CreateEnvironmentRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsCreate);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    // ADR 045: a new environment is a new push-deploy target bound to
    // whatever branch the request names, and inherits the project's
    // `automatic_deploy` -- the same class of attack `update_environment_settings`
    // gates for an *existing* environment. Gated unconditionally: this
    // endpoint always sets a tracked branch, so there is no "unrelated field"
    // case to carve out.
    require_granted_project_write_authority(
        &state.environment_service,
        &auth,
        project_id,
        "environments and the branches they track",
    )
    .await?;

    // ADR-136: the name of a deleted environment brings that one back, with
    // its variables and secrets. On another branch than it had, that is a
    // change of what code receives them.
    let restore = super::approval_gates::environment_restore(
        &state.environment_service,
        super::approval_gates::RestoreCall {
            gate: &state.approval_gate,
            auth: &auth,
            metadata: &metadata,
            approved: approved.as_deref(),
            held,
        },
        project_id,
        &request.name,
        &request.branch,
    )
    .await?;

    let environment = state
        .environment_service
        .create_new_environment_checked(project_id, request.name, request.branch, None, restore)
        .await?;

    let main_url = state
        .environment_service
        .compute_environment_url(&environment.subdomain)
        .await;

    state.telemetry.report(
        temps_core::telemetry::TelemetryEvent::new(
            temps_core::telemetry::TelemetryEventKind::EnvironmentCreated,
        )
        .with(
            "kind",
            if environment.is_preview {
                "preview"
            } else {
                "persistent"
            },
        ),
    );

    Ok((
        StatusCode::CREATED,
        Json(EnvironmentResponse {
            id: environment.id,
            project_id: environment.project_id,
            name: environment.name,
            slug: environment.slug,
            main_url,
            subdomain: environment.subdomain,
            current_deployment_id: environment.current_deployment_id,
            created_at: environment.created_at,
            updated_at: environment.updated_at,
            branch: environment.branch,
            is_preview: environment.is_preview,
            deployment_config: environment.deployment_config.clone(),
            protected: environment.protected,
            sleeping: environment.sleeping,
            attack_mode: environment.attack_mode,
            shield_mode: crate::handlers::types::stored_shield_mode(
                environment.shield_mode.as_deref(),
            ),
            shield_exempt_paths: environment.shield_exempt_paths.0.clone(),
            force_https: environment.force_https,
            last_activity_at: environment.last_activity_at,
            placement_warning: None,
            estimated_sleep_at: if !environment.sleeping {
                environment
                    .deployment_config
                    .as_ref()
                    .filter(|dc| dc.on_demand)
                    .and_then(|dc| {
                        environment.last_activity_at.map(|last| {
                            last + chrono::Duration::seconds(dc.idle_timeout_seconds as i64)
                        })
                    })
            } else {
                None
            },
        }),
    )
        .into_response())
}

// ======================================================================
// Secrets: file-mounted secret values.
//
// Secrets are delivered to containers as files under /run/secrets/<KEY>
// via a read-only mount rather than as environment variables. Plaintext is
// NEVER returned from the API after creation — GET responses always
// carry only metadata. The mounted file inside the running container is
// the source of truth for reads.
// ======================================================================

/// List project secrets (metadata only — values never returned), newest first.
#[utoipa::path(
    get,
    path = "/projects/{project_id}/secrets",
    tag = "Secrets",
    operation_id = "listProjectSecrets",
    responses(
        (status = 200, description = "One page of secrets (metadata only, no values), newest first", body = ProjectSecretList),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = Option<i32>, Query, description = "Only secrets attached to this environment"),
        ("page" = Option<u64>, Query, description = "Page number, starting at 1 (default 1)"),
        ("page_size" = Option<u64>, Query, description = "Items per page (default 20, max 100)")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_project_secrets(
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(params): Query<GetProjectSecretsQuery>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let page = params.page();
    let (secrets, total) = state
        .secret_service
        .list_page(project_id, params.environment_id, page)
        .await?;

    Ok(Json(ProjectSecretList::new(
        secrets
            .into_iter()
            .map(ProjectSecretResponse::from)
            .collect(),
        total,
        page,
    )))
}

/// Get one project secret (metadata only — the value is never returned).
#[utoipa::path(
    get,
    path = "/projects/{project_id}/secrets/{secret_id}",
    tag = "Secrets",
    operation_id = "getProjectSecret",
    responses(
        (status = 200, description = "The secret's metadata, without its value", body = ProjectSecretResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "No secret with this ID in the project"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("secret_id" = i32, Path, description = "Secret ID")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_project_secret(
    State(state): State<Arc<AppState>>,
    Path((project_id, secret_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
) -> Result<Json<ProjectSecretResponse>, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let secret = state.secret_service.get(project_id, secret_id).await?;
    Ok(Json(ProjectSecretResponse::from(secret)))
}

/// Create a new secret. The value is encrypted before storage and will be
/// mounted as a file at `/run/secrets/<KEY>` on the next deployment.
/// The plaintext value is NOT returned — the response carries only metadata.
#[utoipa::path(
    post,
    path = "/projects/{project_id}/secrets",
    tag = "Secrets",
    operation_id = "createProjectSecret",
    request_body = CreateProjectSecretRequest,
    responses(
        (status = 201, description = "Secret created", body = ProjectSecretResponse),
        (status = 400, description = "Invalid key or value too large"),
        (status = 409, description = "Key already exists in project"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID")
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_project_secret(
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateProjectSecretRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsCreate);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    require_granted_project_write_authority(
        &state.environment_service,
        &auth,
        project_id,
        "secrets",
    )
    .await?;

    let secret = state
        .secret_service
        .create(
            project_id,
            request.environment_ids,
            request.key,
            request.value,
            request.include_in_preview,
            request.compose_services,
        )
        .await?;
    record_secret_write(
        &state,
        &auth,
        metadata,
        "PROJECT_SECRET_CREATED",
        &secret,
        true,
    )
    .await;

    let response = ProjectSecretResponse {
        id: secret.id,
        project_id: secret.project_id,
        key: secret.key,
        include_in_preview: secret.include_in_preview,
        created_at: secret.created_at,
        updated_at: secret.updated_at,
        environments: secret
            .environments
            .into_iter()
            .map(|env| ProjectSecretEnvironmentInfo {
                id: env.id,
                name: env.name,
                main_url: env.main_url,
            })
            .collect(),
        compose_services: secret.compose_services,
    };

    Ok((StatusCode::CREATED, Json(response)))
}

/// Audit failures are logged and never fail the write that already committed.
async fn record_secret_write(
    state: &AppState,
    auth: &temps_auth::AuthContext,
    metadata: RequestMetadata,
    operation: &'static str,
    secret: &crate::services::SecretWithEnvironments,
    value_rotated: bool,
) {
    let audit = ProjectSecretWrittenAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address),
            user_agent: metadata.user_agent,
        },
        operation,
        project_id: secret.project_id,
        secret_id: secret.id,
        key: secret.key.clone(),
        value_rotated,
        environment_ids: secret.environments.iter().map(|env| env.id).collect(),
        compose_services: secret.compose_services.clone(),
        include_in_preview: secret.include_in_preview,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for {operation} on secret {}: {e}",
            secret.id
        );
    }
}

/// Update a project secret. Only the fields in the body change: a field left
/// out keeps its stored value, so rotating the value alone keeps the secret's
/// environments, preview flag and compose services. Value rotation requires a
/// redeploy to take effect — running containers keep their currently-mounted
/// values until the next deployment.
#[utoipa::path(
    put,
    path = "/projects/{project_id}/secrets/{secret_id}",
    tag = "Secrets",
    operation_id = "updateProjectSecret",
    request_body = UpdateProjectSecretRequest,
    responses(
        (status = 200, description = "Secret updated", body = ProjectSecretResponse),
        (status = 400, description = "Value too large or an invalid compose service name"),
        (status = 404, description = "The secret, or a requested environment, was not found in the project"),
        (status = 409, description = "Another secret with the same key already applies to one of the requested environments"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("secret_id" = i32, Path, description = "Secret ID")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_project_secret(
    State(state): State<Arc<AppState>>,
    Path((project_id, secret_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateProjectSecretRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    require_granted_project_write_authority(
        &state.environment_service,
        &auth,
        project_id,
        "secrets",
    )
    .await?;

    let value_rotated = request.value.is_some();
    let secret = state
        .secret_service
        .update(
            project_id,
            secret_id,
            request.value,
            request.environment_ids,
            request.include_in_preview,
            request.compose_services,
        )
        .await?;
    record_secret_write(
        &state,
        &auth,
        metadata,
        "PROJECT_SECRET_UPDATED",
        &secret,
        value_rotated,
    )
    .await;

    let response = ProjectSecretResponse {
        id: secret.id,
        project_id: secret.project_id,
        key: secret.key,
        include_in_preview: secret.include_in_preview,
        created_at: secret.created_at,
        updated_at: secret.updated_at,
        environments: secret
            .environments
            .into_iter()
            .map(|env| ProjectSecretEnvironmentInfo {
                id: env.id,
                name: env.name,
                main_url: env.main_url,
            })
            .collect(),
        compose_services: secret.compose_services,
    };

    Ok(Json(response))
}

/// Delete a project secret. Running containers keep their mounted secret files
/// until they are redeployed.
#[utoipa::path(
    delete,
    path = "/projects/{project_id}/secrets/{secret_id}",
    tag = "Secrets",
    operation_id = "deleteProjectSecret",
    responses(
        (status = 204, description = "Secret deleted"),
        (status = 404, description = "Secret not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("secret_id" = i32, Path, description = "Secret ID")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_project_secret(
    State(state): State<Arc<AppState>>,
    Path((project_id, secret_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsDelete);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    // ADR 045: kept symmetric with create/update for the same reason as
    // `delete_environment_variable` -- a non-admin silently degrading a
    // granted project's infrastructure service by deleting the secret it
    // depends on is exactly the failure this guard family exists to prevent,
    // even though it can't be used to plant a new value.
    require_granted_project_write_authority(
        &state.environment_service,
        &auth,
        project_id,
        "secrets",
    )
    .await?;

    let key = state.secret_service.delete(project_id, secret_id).await?;
    let audit = ProjectSecretDeletedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address),
            user_agent: metadata.user_agent,
        },
        project_id,
        secret_id,
        key,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log for secret {secret_id} deletion: {e}");
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub fn configure_routes() -> Router<Arc<AppState>> {
    Router::new()
        // Environment routes
        .route("/projects/{project_id}/environments", get(get_environments))
        .route(
            "/projects/{project_id}/environments",
            post(create_environment),
        )
        .route(
            "/projects/{project_id}/environments/{id_or_slug}",
            get(get_environment).delete(delete_environment),
        )
        .route(
            "/projects/{project_id}/environments/{id_or_slug}/settings",
            put(update_environment_settings),
        )
        .route(
            "/projects/{project_id}/environments/{id_or_slug}/subdomain",
            patch(update_environment_subdomain),
        )
        // Environment wake/sleep (on-demand)
        .route(
            "/projects/{project_id}/environments/{env_id}/wake",
            post(wake_environment),
        )
        .route(
            "/projects/{project_id}/environments/{env_id}/sleep",
            post(sleep_environment),
        )
        // Environment domains
        .route(
            "/projects/{project_id}/environments/{environment_id}/domains",
            get(get_environment_domains),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/domains",
            post(add_environment_domain),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/domains/{domain_id}",
            delete(delete_environment_domain),
        )
        // Environment variables
        .route(
            "/projects/{project_id}/env-vars",
            get(get_environment_variables),
        )
        .route(
            "/projects/{project_id}/env-vars/resolved",
            get(get_resolved_environment_variables),
        )
        .route(
            "/projects/{project_id}/env-vars/values",
            get(get_environment_variable_values),
        )
        .route(
            "/projects/{project_id}/env-vars",
            post(create_environment_variable),
        )
        .route(
            "/projects/{project_id}/env-vars/{var_id}",
            get(get_environment_variable).put(update_environment_variable),
        )
        .route(
            "/projects/{project_id}/env-vars/{var_id}",
            delete(delete_environment_variable),
        )
        .route(
            "/projects/{project_id}/env-vars/{var_id}/secret-suggestion",
            delete(dismiss_environment_variable_secret_suggestion),
        )
        .route(
            "/projects/{project_id}/env-vars/{key}/value",
            get(get_environment_variable_value),
        )
        .route(
            "/projects/{project_id}/env-vars/resolved/{key}/value",
            get(get_resolved_environment_variable_value),
        )
        .merge(temps_auth::never_for_plugins(secret_routes(), "Secrets"))
}

/// Secrets (file-mounted values at `/run/secrets/<KEY>`).
fn secret_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/secrets",
            get(list_project_secrets).post(create_project_secret),
        )
        .route(
            "/projects/{project_id}/secrets/{secret_id}",
            get(get_project_secret)
                .put(update_project_secret)
                .delete(delete_project_secret),
        )
}

#[derive(OpenApi)]
#[openapi(
    paths(
        get_environments,
        get_environment,
        create_environment,
        update_environment_settings,
        update_environment_subdomain,
        wake_environment,
        sleep_environment,
        delete_environment,
        get_environment_domains,
        add_environment_domain,
        delete_environment_domain,
        get_environment_variables,
        get_environment_variable,
        get_resolved_environment_variables,
        create_environment_variable,
        update_environment_variable,
        delete_environment_variable,
        dismiss_environment_variable_secret_suggestion,
        get_environment_variable_value,
        get_environment_variable_values,
        get_resolved_environment_variable_value,
        list_project_secrets,
        get_project_secret,
        create_project_secret,
        update_project_secret,
        delete_project_secret,
    ),
    components(
        schemas(
            temps_core::repo_config::HealthCheckConfig,
            EnvironmentResponse,
            CreateEnvironmentRequest,
            UpdateEnvironmentSettingsRequest,
            UpdateEnvironmentSubdomainRequest,
            EnvironmentDomainResponse,
            AddEnvironmentDomainRequest,
            EnvironmentVariableResponse,
            SecretSuggestionResponse,
            crate::services::secret_suggestion::SecretSuggestionReason,
            CreateEnvironmentVariableRequest,
            crate::services::generated_value::GenerateValueRequest,
            crate::services::generated_value::GeneratedValueKind,
            UpdateEnvironmentVariableRequest,
            EnvironmentVariableValueResponse,
            EnvironmentVariableValuesResponse,
            RevealedEnvironmentVariableResponse,
            GetEnvironmentVariablesQuery,
            EnvironmentInfo,
            ResolvedEnvVarResponse,
            ResolvedEnvVarSource,
            EnvVarIntegrationInfo,
            CreateProjectSecretRequest,
            UpdateProjectSecretRequest,
            ProjectSecretResponse,
            ProjectSecretList,
            ProjectSecretEnvironmentInfo,
            GetProjectSecretsQuery,
        )
    ),
    tags(
        (name = "Environments", description = "Environment management operations"),
        (name = "Secrets", description = "File-mounted secrets (/run/secrets/<KEY>)")
    )
)]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::granted_project::require_granted_project_write_authority_against;

    /// Not a failure of the server: the caller can enter the value again.
    #[test]
    fn a_value_the_key_does_not_open_is_a_conflict() {
        let variable = crate::services::env_var_service::EnvVarError::DecryptionFailed {
            var_id: 5,
            key: "API_TOKEN".to_string(),
            reason: "the key does not open it".to_string(),
        };
        let secret = crate::services::secret_service::SecretError::DecryptionFailed {
            secret_id: 7,
            key: "API_TOKEN".to_string(),
            reason: "the key does not open it".to_string(),
        };
        let not_confirmed = crate::services::env_var_service::EnvVarError::KeyNotRecorded {
            var_id: 5,
            key: "API_TOKEN".to_string(),
        };
        assert_eq!(Problem::from(variable).status_code, StatusCode::CONFLICT);
        assert_eq!(Problem::from(secret).status_code, StatusCode::CONFLICT);
        assert_eq!(
            Problem::from(not_confirmed).status_code,
            StatusCode::CONFLICT
        );
    }

    /// An unreachable worker is a 409 the caller can retry; any other
    /// teardown failure is a 500 naming the environment.
    #[test]
    fn teardown_failures_map_to_retryable_or_internal_problems() {
        let unreachable =
            EnvironmentTeardownError::Cleanup(temps_core::ContainerCleanupError::NodeUnreachable {
                project_id: 3,
                environment_id: 7,
                container_id: "container-1".to_string(),
                node_id: Some(2),
                reason: "connection refused".to_string(),
            });
        assert_eq!(Problem::from(unreachable).status_code, StatusCode::CONFLICT);

        let removal =
            EnvironmentTeardownError::Cleanup(temps_core::ContainerCleanupError::Removal {
                project_id: 3,
                environment_id: 7,
                container_id: "container-1".to_string(),
                node_id: None,
                reason: "device busy".to_string(),
            });
        assert_eq!(
            Problem::from(removal).status_code,
            StatusCode::INTERNAL_SERVER_ERROR
        );

        let cancel = EnvironmentTeardownError::Cancel {
            environment_id: 7,
            reason: "workflow store unavailable".to_string(),
        };
        let problem = Problem::from(cancel);
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        let detail = problem
            .body
            .get("detail")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(detail.contains("environment 7"), "{detail}");

        let refused =
            EnvironmentTeardownError::Environment(crate::services::EnvironmentError::InvalidInput(
                "Cannot delete production environment".to_string(),
            ));
        assert_eq!(Problem::from(refused).status_code, StatusCode::BAD_REQUEST);
    }
    use std::sync::Mutex;
    use temps_core::{AuditLogger, AuditOperation};

    /// Reading one variable needs only `EnvironmentsRead`, so it masks a
    /// regular value exactly like the list does; the plaintext stays behind
    /// the audited reveal endpoint.
    #[test]
    fn single_variable_read_masks_the_value_like_the_list() {
        let variable = |is_secret: bool| crate::services::EnvVarWithEnvironments {
            id: 5,
            project_id: 10,
            key: "DATABASE_URL".to_string(),
            value: if is_secret {
                None
            } else {
                Some("postgres://db".to_string())
            },
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            environments: Vec::new(),
            include_in_preview: false,
            is_secret,
            secret_suggestion: None,
        };

        let regular = masked_variable_response(variable(false));
        assert_eq!(regular.id, 5);
        assert_eq!(regular.value.as_deref(), Some("***"));

        let secret = masked_variable_response(variable(true));
        assert!(secret.value.is_none());

        let source = include_str!("handler.rs");
        let handler = source
            .split("pub async fn get_environment_variable(")
            .nth(1)
            .and_then(|tail| tail.split("\n}\n").next())
            .expect("get_environment_variable source is present");
        assert!(handler.contains("permission_guard!(auth, EnvironmentsRead)"));
        assert!(handler.contains("project_scope_guard!(auth, project_id)"));
        assert!(handler.contains("project_access_guard!("));
        assert!(handler.contains("masked_variable_response"));
        assert!(source.contains("get(get_environment_variable).put(update_environment_variable)"));
    }

    #[test]
    fn environment_settings_write_uses_project_scoped_permission_guard() {
        let source = include_str!("handler.rs");
        let handler = source
            .split("pub async fn update_environment_settings")
            .nth(1)
            .and_then(|tail| tail.split("// Get project details for audit log").next())
            .expect("update_environment_settings source is present");

        assert!(handler.contains("project_permission_guard!("));
        assert!(!handler.contains("project_access_guard!("));
    }

    #[test]
    fn an_environment_save_asks_the_requester_whether_the_ceilings_bind() {
        let handler: String = include_str!("handler.rs")
            .split("pub async fn update_environment_settings(")
            .nth(1)
            .and_then(|tail| tail.split("\n}\n").next())
            .expect("update_environment_settings source is present")
            .split_whitespace()
            .collect();
        assert!(handler.contains(
            "CeilingEnforcement::from_has_settings_write(\
             temps_auth::RequestAuthority::of(&auth,approved.as_deref())\
             .has_permission(&temps_auth::Permission::SettingsWrite)"
        ));
    }

    struct RequireDeletionVerification;

    #[temps_core::async_trait::async_trait]
    impl temps_core::SensitiveActionAuthorizer for RequireDeletionVerification {
        async fn authorize(
            &self,
            action: &temps_core::SensitiveAction,
            _principal: &temps_core::SensitiveActionPrincipal,
        ) -> Result<
            temps_core::SensitiveActionDecision,
            temps_core::SensitiveActionAuthorizationError,
        > {
            assert_eq!(
                action,
                &temps_core::SensitiveAction::DeleteEnvironment {
                    project_id: 17,
                    environment_id: 23,
                }
            );
            Ok(temps_core::SensitiveActionDecision::RequireVerification {
                mfa_setup_required: false,
            })
        }
    }

    #[derive(Default)]
    struct RecordingAuditLogger {
        serialized_operations: Mutex<Vec<(String, String)>>,
        fail: bool,
    }

    #[temps_core::async_trait::async_trait]
    impl AuditLogger for RecordingAuditLogger {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            if self.fail {
                return Err(temps_core::AuditError::write(
                    operation.operation_type(),
                    "audit database unavailable",
                ));
            }
            self.serialized_operations
                .lock()
                .expect("recording audit mutex should not be poisoned")
                .push((operation.operation_type(), operation.serialize()?));
            Ok(())
        }
    }

    fn test_audit_context() -> AuditContext {
        AuditContext {
            user_id: 42,
            ip_address: Some("127.0.0.1".to_string()),
            user_agent: "environment-reveal-test".to_string(),
        }
    }

    fn test_auth_context(role: temps_auth::Role) -> temps_auth::AuthContext {
        let user = temps_entities::users::Model {
            id: 1,
            name: "Test User".to_string(),
            email: "test@example.com".to_string(),
            password_hash: Some("hashed_password".to_string()),
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        temps_auth::AuthContext::new_session(user, role)
    }

    #[tokio::test]
    async fn environment_deletion_stops_at_sensitive_action_gate() {
        let auth = temps_auth::AuthContext::new_persisted_session(
            test_auth_context(temps_auth::Role::Admin)
                .user
                .expect("test auth should contain a user"),
            temps_auth::Role::Admin,
            99,
        );

        let error =
            require_environment_deletion_authorization(&RequireDeletionVerification, &auth, 17, 23)
                .await
                .expect_err("environment deletion must require recent verification");

        assert_eq!(error.status_code, StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(
            error.body.get("action"),
            Some(&serde_json::json!("delete_environment"))
        );
    }

    #[test]
    fn secret_reveal_through_the_legacy_service_maps_to_forbidden() {
        let problem = Problem::from(
            crate::services::env_var_service::EnvVarError::SecretValueRequiresAuditedReveal {
                var_id: 7,
                key: "API_KEY".to_string(),
            },
        );

        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn empty_secret_value_maps_to_bad_request() {
        let problem = Problem::from(
            crate::services::env_var_service::EnvVarError::SecretValueRequired {
                key: "API_KEY".to_string(),
                omit_keeps_stored: true,
            },
        );

        assert_eq!(problem.into_response().status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn reader_cannot_reveal_plaintext_environment_values() {
        let problem =
            require_plaintext_environment_read(&test_auth_context(temps_auth::Role::Reader))
                .expect_err("reader must not reveal plaintext environment values");

        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn admin_can_reveal_plaintext_environment_values() {
        require_plaintext_environment_read(&test_auth_context(temps_auth::Role::Admin))
            .expect("admin should be allowed to reveal plaintext environment values");
    }

    #[test]
    fn user_can_reveal_a_non_secret_environment_variable() {
        // Role::User has EnvironmentsRead/EnvironmentsWrite but not
        // SecretsRead. A regular (non-secret) variable must still be
        // revealable, otherwise editing it loses the ability to see the
        // value it's about to overwrite.
        require_environment_variable_reveal(&test_auth_context(temps_auth::Role::User), false)
            .expect("a non-admin who can edit a plain variable must be able to reveal it");
    }

    #[test]
    fn reader_cannot_reveal_a_non_secret_environment_variable() {
        // Reader holds EnvironmentsRead, which shows that a variable exists.
        // Without this check it could export every plaintext value through
        // the per-variable reveal, one request per key.
        let problem = require_environment_variable_reveal(
            &test_auth_context(temps_auth::Role::Reader),
            false,
        )
        .expect_err("a read-only role must not reveal plaintext environment values");

        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
    }

    fn test_api_key_context(permissions: Vec<Permission>) -> temps_auth::AuthContext {
        let user = test_auth_context(temps_auth::Role::User)
            .user
            .expect("session context has a user");
        temps_auth::AuthContext::new_api_key(user, None, Some(permissions), "ci".to_string(), 7)
    }

    #[test]
    fn api_key_with_only_environments_read_cannot_reveal_values() {
        let problem = require_environment_variable_reveal(
            &test_api_key_context(vec![Permission::EnvironmentsRead]),
            false,
        )
        .expect_err("environments:read alone must not reveal plaintext");

        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn api_key_with_secrets_read_can_reveal_values() {
        require_environment_variable_reveal(
            &test_api_key_context(vec![Permission::EnvironmentsRead, Permission::SecretsRead]),
            false,
        )
        .expect("secrets:read is the permission for revealing environment values");
    }

    #[test]
    fn api_key_with_environments_write_can_reveal_values() {
        require_environment_variable_reveal(
            &test_api_key_context(vec![
                Permission::EnvironmentsRead,
                Permission::EnvironmentsWrite,
            ]),
            false,
        )
        .expect("a key that can overwrite a value must be able to read it first");
    }

    /// Answers `effective_project_permissions` with a fixed result, as a
    /// team-membership checker would for one (user, project) pair.
    struct FixedProjectPermissions(Result<Option<Vec<Permission>>, ()>);

    #[temps_core::async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for FixedProjectPermissions {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(true)
        }

        async fn effective_project_permissions(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
            match &self.0 {
                Ok(permissions) => Ok(permissions
                    .as_ref()
                    .map(|perms| perms.iter().map(ToString::to_string).collect())),
                Err(()) => Err("membership lookup failed".into()),
            }
        }
    }

    fn checker(
        result: Result<Option<Vec<Permission>>, ()>,
    ) -> Arc<dyn temps_core::ProjectAccessChecker> {
        Arc::new(FixedProjectPermissions(result))
    }

    /// What the fixed `viewer` team role grants on environments.
    fn project_viewer() -> Vec<Permission> {
        vec![Permission::ProjectsRead, Permission::EnvironmentsRead]
    }

    #[tokio::test]
    async fn project_viewer_cannot_reveal_values_despite_instance_environments_write() {
        let viewer_checker = checker(Ok(Some(project_viewer())));

        let problem = require_project_environment_variable_reveal(
            Some(&viewer_checker),
            &test_auth_context(temps_auth::Role::User),
            7,
        )
        .await
        .expect_err("a project viewer must not reveal that project's values");

        let response = problem.into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn project_role_with_environments_write_can_reveal_values() {
        let mut deployer = project_viewer();
        deployer.push(Permission::EnvironmentsWrite);
        let deployer_checker = checker(Ok(Some(deployer)));

        require_project_environment_variable_reveal(
            Some(&deployer_checker),
            &test_auth_context(temps_auth::Role::User),
            7,
        )
        .await
        .expect("a role that can change values can read them");
    }

    #[tokio::test]
    async fn api_key_of_a_project_viewer_cannot_reveal_values_with_secrets_read() {
        let viewer_checker = checker(Ok(Some(project_viewer())));

        let problem = require_project_environment_variable_reveal(
            Some(&viewer_checker),
            &test_api_key_context(vec![Permission::EnvironmentsRead, Permission::SecretsRead]),
            7,
        )
        .await
        .expect_err("the project role caps what an API key may do on that project");

        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn instance_admin_is_not_narrowed_by_a_project_role() {
        let viewer_checker = checker(Ok(Some(project_viewer())));

        require_project_environment_variable_reveal(
            Some(&viewer_checker),
            &test_auth_context(temps_auth::Role::Admin),
            7,
        )
        .await
        .expect("instance administrators are never restricted by team membership");
    }

    #[tokio::test]
    async fn reveal_is_unrestricted_without_a_project_role_or_checker() {
        let no_role = checker(Ok(None));
        let user = test_auth_context(temps_auth::Role::User);

        require_project_environment_variable_reveal(Some(&no_role), &user, 7)
            .await
            .expect("no project-specific role leaves the instance-wide rule in charge");
        require_project_environment_variable_reveal(None, &user, 7)
            .await
            .expect("without a checker there are no project roles to apply");
    }

    #[tokio::test]
    async fn reveal_is_denied_when_the_project_role_cannot_be_resolved() {
        let failing = checker(Err(()));

        let problem = require_project_environment_variable_reveal(
            Some(&failing),
            &test_auth_context(temps_auth::Role::User),
            7,
        )
        .await
        .expect_err("a failed role lookup must deny, not allow");

        assert_eq!(
            problem.into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn user_cannot_reveal_a_secret_environment_variable() {
        let problem =
            require_environment_variable_reveal(&test_auth_context(temps_auth::Role::User), true)
                .expect_err("a secret must be write-only for a regular user");

        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn admin_cannot_reveal_a_secret_environment_variable() {
        let problem =
            require_environment_variable_reveal(&test_auth_context(temps_auth::Role::Admin), true)
                .expect_err("a secret must be write-only even for an administrator");

        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
    }

    // ── ADR 045: env vars and secrets are an equivalent-payload channel ──
    //
    // Same "plant the input a later deployment executes as host root" attack
    // the runtime-write and source-field guards in temps-projects close, but
    // through a channel neither of those covers: neither request carries an
    // env var or a secret.
    mod granted_project_write {
        use super::*;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_config::{ConfigService, ServerConfig};
        use temps_core::docker_socket_grant::DockerSocketGrant;
        use temps_entities::{preset::Preset, projects};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        #[tokio::test]
        async fn health_and_routing_only_settings_enforce_granted_project_authority() {
            use sea_orm::{DatabaseBackend, MockDatabase};
            for body in [
                serde_json::json!({"health":{"type":"exec","command":["check-worker"]}}),
                serde_json::json!({"health":null}),
                serde_json::json!({"load_balancing":{"strategy":"preferred_nodes"}}),
                serde_json::json!({"load_balancing":null}),
            ] {
                let request: UpdateEnvironmentSettingsRequest =
                    serde_json::from_value(body).unwrap();
                assert!(
                    settings_change_granted_runtime(&request),
                    "setting and clearing health or routing must both be guarded"
                );
                for (slug, role, allowed) in [
                    ("node-daemon", temps_auth::Role::User, false),
                    ("node-daemon", temps_auth::Role::Admin, true),
                    ("ordinary-app", temps_auth::Role::User, true),
                ] {
                    let project: projects::Model = serde_json::from_value(serde_json::json!({
                        "id":10,"name":"Worker","slug":slug,"repo_name":"worker","repo_owner":"operator","directory":"/","main_branch":"main","preset":"dockerfile",
                        "pull_only_root_directory":false,"created_at":chrono::Utc::now(),"updated_at":chrono::Utc::now(),"is_deleted":false,"is_public_repo":false,"attack_mode":false,"shield_mode":"log","ai_write_actions_enabled":false,
                        "error_source_context_enabled":false,"vulnerability_scanning_enabled":false,"enable_preview_environments":false,"preview_envs_on_demand":false,"preview_envs_idle_timeout_seconds":300,"preview_envs_wake_timeout_seconds":30,
                        "source_type":"docker_image","project_type":"Server","cross_project_trace_sharing":true,"cloud_telemetry_fidelity":"metered","cloud_telemetry_attribute_allowlist":[],"cloud_telemetry_write_mode":"local","cloud_analytics_write_mode":"local","hosting":"hosted"
                    })).unwrap();
                    let db = Arc::new(
                        MockDatabase::new(DatabaseBackend::Postgres)
                            .append_query_results([vec![project]])
                            .into_connection(),
                    );
                    let config = Arc::new(ConfigService::new(
                        Arc::new(
                            ServerConfig::new(
                                "127.0.0.1:3000".into(),
                                "postgres://localhost/test".into(),
                                None,
                                None,
                            )
                            .unwrap(),
                        ),
                        db.clone(),
                    ));
                    let service =
                        crate::services::environment_service::EnvironmentService::new(db, config);
                    let result = require_granted_project_write_authority_against(
                        &service,
                        &DockerSocketGrant::parse(Some("node-daemon")),
                        &test_auth_context(role),
                        10,
                        "health command",
                    )
                    .await;
                    assert_eq!(result.is_ok(), allowed);
                    if let Err(problem) = result {
                        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
                    }
                }
            }
        }

        async fn test_database() -> Option<TestDatabase> {
            match TestDatabase::with_migrations().await {
                Ok(database) => Some(database),
                Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                    eprintln!(
                        "Docker unavailable, skipping granted-project-write integration test: \
                         {error:#}"
                    );
                    None
                }
                Err(error) => panic!("granted-project-write test database setup failed: {error:#}"),
            }
        }

        fn environment_service(
            test_db: &TestDatabase,
        ) -> crate::services::environment_service::EnvironmentService {
            let server_config = ServerConfig::new(
                "127.0.0.1:3000".to_string(),
                "postgres://localhost/test".to_string(),
                None,
                None,
            )
            .unwrap();
            let config_service = Arc::new(ConfigService::new(
                Arc::new(server_config),
                test_db.db.clone(),
            ));
            crate::services::environment_service::EnvironmentService::new(
                test_db.db.clone(),
                config_service,
            )
        }

        async fn insert_project(test_db: &TestDatabase, name: &str, slug: &str) -> i32 {
            let project = projects::ActiveModel {
                name: Set(name.to_string()),
                slug: Set(slug.to_string()),
                repo_name: Set(slug.to_string()),
                repo_owner: Set("operator".to_string()),
                directory: Set("/".to_string()),
                main_branch: Set("main".to_string()),
                preset: Set(Preset::Nixpacks),
                ..Default::default()
            }
            .insert(test_db.db.as_ref())
            .await
            .unwrap();
            project.id
        }

        /// `Role::User` holds `EnvironmentsCreate`/`EnvironmentsWrite`, and
        /// OSS never registers a `ProjectAccessChecker`, so this is the
        /// non-admin's actual path to planting an env var on a granted
        /// project.
        #[tokio::test]
        async fn a_project_writer_cannot_write_an_env_var_on_a_granted_project() {
            let Some(test_db) = test_database().await else {
                return;
            };
            let project_id = insert_project(&test_db, "Node Daemon", "node-daemon").await;
            let grant = DockerSocketGrant::parse(Some("node-daemon"));

            let error = require_granted_project_write_authority_against(
                &environment_service(&test_db),
                &grant,
                &test_auth_context(temps_auth::Role::User),
                project_id,
                "environment variables",
            )
            .await
            .expect_err("a non-admin must not plant an env var on a granted project");

            assert_eq!(error.into_response().status(), StatusCode::FORBIDDEN);
        }

        #[tokio::test]
        async fn a_project_writer_cannot_write_a_secret_on_a_granted_project() {
            let Some(test_db) = test_database().await else {
                return;
            };
            let project_id = insert_project(&test_db, "Node Daemon", "node-daemon").await;
            let grant = DockerSocketGrant::parse(Some("node-daemon"));

            let error = require_granted_project_write_authority_against(
                &environment_service(&test_db),
                &grant,
                &test_auth_context(temps_auth::Role::User),
                project_id,
                "secrets",
            )
            .await
            .expect_err("a non-admin must not plant a secret on a granted project");

            assert_eq!(error.into_response().status(), StatusCode::FORBIDDEN);
        }

        #[tokio::test]
        async fn an_instance_admin_may_write_either() {
            let Some(test_db) = test_database().await else {
                return;
            };
            let project_id = insert_project(&test_db, "Node Daemon", "node-daemon").await;
            let grant = DockerSocketGrant::parse(Some("node-daemon"));
            let service = environment_service(&test_db);

            require_granted_project_write_authority_against(
                &service,
                &grant,
                &test_auth_context(temps_auth::Role::Admin),
                project_id,
                "environment variables",
            )
            .await
            .expect("an admin may write an env var on a granted project");

            require_granted_project_write_authority_against(
                &service,
                &grant,
                &test_auth_context(temps_auth::Role::Admin),
                project_id,
                "secrets",
            )
            .await
            .expect("an admin may write a secret on a granted project");
        }

        #[tokio::test]
        async fn an_undeclared_project_is_writable_by_any_project_writer() {
            let Some(test_db) = test_database().await else {
                return;
            };
            let ordinary_id = insert_project(&test_db, "Ordinary App", "ordinary-app").await;
            let granted_id = insert_project(&test_db, "Node Daemon", "node-daemon").await;
            let service = environment_service(&test_db);

            require_granted_project_write_authority_against(
                &service,
                &DockerSocketGrant::parse(Some("node-daemon")),
                &test_auth_context(temps_auth::Role::User),
                ordinary_id,
                "environment variables",
            )
            .await
            .expect("an undeclared project's env vars are untouched by ADR 045");

            // An install that never set the variable declares nothing.
            require_granted_project_write_authority_against(
                &service,
                &DockerSocketGrant::default(),
                &test_auth_context(temps_auth::Role::User),
                granted_id,
                "secrets",
            )
            .await
            .expect("an install that never set TEMPS_DOCKER_SOCKET_PROJECTS declares nothing");
        }
    }

    #[tokio::test]
    async fn environment_variable_reveal_audit_records_identifiers_without_value() {
        let audit_logger = RecordingAuditLogger::default();

        audit_environment_variable_reveal(
            &audit_logger,
            test_audit_context(),
            EnvironmentVariableRevealTarget {
                project_id: 17,
                key: "DATABASE_URL",
                var_id: None,
                environment_id: Some(9),
                service_id: Some(23),
                source: "integration",
            },
        )
        .await
        .expect("audit write should succeed");

        let operations = audit_logger
            .serialized_operations
            .lock()
            .expect("recording audit mutex should not be poisoned");
        assert_eq!(operations.len(), 1);
        assert_eq!(operations[0].0, "ENVIRONMENT_VARIABLE_VALUE_REVEALED");
        let payload: serde_json::Value =
            serde_json::from_str(&operations[0].1).expect("audit payload should be valid JSON");
        assert_eq!(payload["project_id"], 17);
        assert_eq!(payload["key"], "DATABASE_URL");
        assert_eq!(payload["environment_id"], 9);
        assert_eq!(payload["service_id"], 23);
        assert_eq!(payload["source"], "integration");
        assert!(
            payload.get("value").is_none(),
            "audit payload must never contain revealed plaintext"
        );
    }

    #[tokio::test]
    async fn environment_variable_reveal_fails_closed_when_audit_write_fails() {
        let audit_logger = RecordingAuditLogger {
            fail: true,
            ..Default::default()
        };

        let problem = audit_environment_variable_reveal(
            &audit_logger,
            test_audit_context(),
            EnvironmentVariableRevealTarget {
                project_id: 17,
                key: "DATABASE_URL",
                var_id: None,
                environment_id: None,
                service_id: None,
                source: "manual",
            },
        )
        .await
        .expect_err("reveal must fail if the audit cannot be persisted");

        assert_eq!(
            problem.body["title"],
            "Environment variable could not be revealed"
        );
        assert_eq!(
            problem.body["detail"],
            "The audit record for this reveal could not be written"
        );
        assert_eq!(
            problem.into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn environment_variable_reveal_response_disables_storage() {
        let response =
            environment_variable_value_response("revealed-value".to_string()).into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL),
            Some(&header::HeaderValue::from_static("no-store"))
        );
    }

    #[test]
    fn integration_reveal_selects_the_requested_service_during_key_collision() {
        let services = vec![
            temps_core::ProjectIntegrationEnvVars {
                service: temps_core::IntegrationServiceInfo {
                    service_id: 10,
                    service_name: "Postgres A".to_string(),
                    service_type: "postgres".to_string(),
                    service_slug: Some("postgres-a".to_string()),
                    service_updated_at: "2026-01-01T00:00:00Z".to_string(),
                },
                variables: vec![temps_core::IntegrationEnvVar {
                    key: "DATABASE_URL".to_string(),
                    value: "postgres://first-secret".to_string(),
                }],
            },
            temps_core::ProjectIntegrationEnvVars {
                service: temps_core::IntegrationServiceInfo {
                    service_id: 11,
                    service_name: "Postgres B".to_string(),
                    service_type: "postgres".to_string(),
                    service_slug: Some("postgres-b".to_string()),
                    service_updated_at: "2026-01-02T00:00:00Z".to_string(),
                },
                variables: vec![temps_core::IntegrationEnvVar {
                    key: "DATABASE_URL".to_string(),
                    value: "postgres://second-secret".to_string(),
                }],
            },
        ];

        assert_eq!(
            resolve_integration_environment_variable(&services, "DATABASE_URL", Some(10))
                .expect("service-specific lookup should not be ambiguous")
                .as_deref(),
            Some("postgres://first-secret")
        );
        assert_eq!(
            resolve_integration_environment_variable(&services, "DATABASE_URL", Some(11))
                .expect("service-specific lookup should not be ambiguous")
                .as_deref(),
            Some("postgres://second-secret")
        );
        assert_eq!(
            resolve_integration_environment_variable(&services, "DATABASE_URL", None),
            Err(IntegrationEnvironmentVariableResolutionError::Ambiguous)
        );
    }

    /// `DELETE /projects/{project_id}/env-vars/{var_id}/secret-suggestion`
    /// through the router: guards, status, audit and Problem Details.
    mod dismiss_secret_suggestion_route {
        use super::*;
        use crate::services::EnvVarService;
        use axum::body::Body;
        use axum::http::{HeaderMap, Request};
        use sea_orm::{ActiveModelTrait, DatabaseBackend, EntityTrait, MockDatabase, Set};
        use temps_config::{ConfigService, ServerConfig};
        use temps_core::EncryptionService;
        use temps_entities::{env_vars, preset::Preset, projects};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        use tower::ServiceExt;

        pub(super) const ENCRYPTION_KEY: &str =
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        struct NoDeployments;

        #[temps_core::async_trait::async_trait]
        impl temps_core::DeploymentCanceller for NoDeployments {
            async fn cancel_all_project_deployments(
                &self,
                _project_id: i32,
            ) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
                Ok(0)
            }
            async fn cancel_all_environment_deployments(
                &self,
                _environment_id: i32,
            ) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
                Ok(0)
            }
        }

        #[temps_core::async_trait::async_trait]
        impl temps_core::DeploymentContainerCleaner for NoDeployments {
            async fn cleanup_project_containers(
                &self,
                _project_id: i32,
            ) -> Result<u64, temps_core::ContainerCleanupError> {
                Ok(0)
            }
            async fn cleanup_environment_containers(
                &self,
                _project_id: i32,
                _environment_id: i32,
            ) -> Result<u64, temps_core::ContainerCleanupError> {
                Ok(0)
            }
        }

        struct AllowSensitiveActions;

        #[temps_core::async_trait::async_trait]
        impl temps_core::SensitiveActionAuthorizer for AllowSensitiveActions {
            async fn authorize(
                &self,
                _action: &temps_core::SensitiveAction,
                _principal: &temps_core::SensitiveActionPrincipal,
            ) -> Result<
                temps_core::SensitiveActionDecision,
                temps_core::SensitiveActionAuthorizationError,
            > {
                Ok(temps_core::SensitiveActionDecision::Allow)
            }
        }

        pub(super) fn app(
            db: Arc<temps_database::DbConnection>,
            audit: Arc<RecordingAuditLogger>,
            project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
        ) -> axum::Router {
            let encryption = Arc::new(EncryptionService::new(ENCRYPTION_KEY).unwrap());
            let config = Arc::new(ConfigService::new(
                Arc::new(
                    ServerConfig::new(
                        "127.0.0.1:3000".to_string(),
                        "postgres://localhost/test".to_string(),
                        None,
                        None,
                    )
                    .unwrap(),
                ),
                db.clone(),
            ));
            let environment_service = Arc::new(
                crate::services::environment_service::EnvironmentService::new(db.clone(), config),
            );
            let state = Arc::new(AppState {
                environment_service: environment_service.clone(),
                env_var_service: Arc::new(EnvVarService::new(db.clone(), encryption.clone())),
                secret_service: Arc::new(crate::services::SecretService::new(db, encryption)),
                audit_service: audit,
                environment_teardown: Arc::new(crate::services::EnvironmentTeardownService::new(
                    environment_service.clone(),
                    Arc::new(NoDeployments),
                    Arc::new(NoDeployments),
                )),
                on_demand_waker: None,
                integration_env_provider: None,
                telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
                project_access_checker,
                sensitive_action_authorizer: Arc::new(AllowSensitiveActions),
                approval_gate: temps_auth::ApprovalGate::new(
                    Arc::new(AllowSensitiveActions),
                    Arc::new(temps_core::NoChangeApprovals),
                    Arc::new(temps_core::NoopAuditLogger),
                ),
            });
            configure_routes().with_state(state)
        }

        /// A database that fails every query: the guard tests prove the
        /// request is refused before anything is read or written.
        pub(super) fn untouchable_db() -> Arc<temps_database::DbConnection> {
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection())
        }

        async fn dismiss(
            app: axum::Router,
            project_id: i32,
            var_id: i32,
            auth: Option<temps_auth::AuthContext>,
        ) -> (StatusCode, HeaderMap, serde_json::Value) {
            let mut request = Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/projects/{project_id}/env-vars/{var_id}/secret-suggestion"
                ))
                .body(Body::empty())
                .unwrap();
            request.extensions_mut().insert(RequestMetadata {
                ip_address: "127.0.0.1".to_string(),
                user_agent: "dismiss-test".to_string(),
                headers: HeaderMap::new(),
                visitor_id_cookie: None,
                session_id_cookie: None,
                base_url: "https://cp.example.test".to_string(),
                scheme: "https".to_string(),
                host: "cp.example.test".to_string(),
                is_secure: true,
            });
            if let Some(auth) = auth {
                request.extensions_mut().insert(auth);
            }
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = if bytes.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap()
            };
            (status, headers, body)
        }

        pub(super) fn is_problem(headers: &HeaderMap) -> bool {
            headers
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("application/problem+json"))
        }

        #[tokio::test]
        async fn resolved_variables_of_a_missing_project_are_a_404() {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<temps_entities::projects::Model>::new()])
                .into_connection();
            let audit = Arc::new(RecordingAuditLogger::default());
            let mut request = Request::builder()
                .uri("/projects/999/env-vars/resolved")
                .body(Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(test_auth_context(temps_auth::Role::Admin));

            let response = app(Arc::new(db), audit, None)
                .oneshot(request)
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }

        async fn list(
            db: sea_orm::DatabaseConnection,
            uri: &str,
        ) -> (StatusCode, HeaderMap, serde_json::Value) {
            let mut request = Request::builder().uri(uri).body(Body::empty()).unwrap();
            request
                .extensions_mut()
                .insert(test_auth_context(temps_auth::Role::Admin));
            let response = app(
                Arc::new(db),
                Arc::new(RecordingAuditLogger::default()),
                None,
            )
            .oneshot(request)
            .await
            .unwrap();
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, headers, serde_json::from_slice(&bytes).unwrap())
        }

        /// A plugin granted every read permission still learns nothing about
        /// the secrets of a project, while its variables stay readable.
        #[tokio::test]
        async fn secrets_are_never_read_by_a_plugin() {
            for (uri, refused) in [
                ("/projects/7/secrets", true),
                ("/projects/7/secrets/3", true),
                ("/projects/7/env-vars", false),
            ] {
                let (plugin, delegation) = test_auth_context(temps_auth::Role::Admin)
                    .delegated_to_plugin(
                        Permission::all(),
                        Permission::all()
                            .into_iter()
                            .map(|permission| (permission, temps_auth::GrantedProjects::All)),
                    );
                let mut request = Request::builder().uri(uri).body(Body::empty()).unwrap();
                request.extensions_mut().insert(plugin);
                let response = app(
                    untouchable_db(),
                    Arc::new(RecordingAuditLogger::default()),
                    None,
                )
                .oneshot(request)
                .await
                .unwrap();
                assert_eq!(response.status() == StatusCode::FORBIDDEN, refused, "{uri}");
                assert_eq!(
                    matches!(
                        delegation.last_denial(),
                        Some(temps_auth::DelegationDenial::NeverDelegable(_))
                    ),
                    refused,
                    "{uri}"
                );
            }
        }

        /// A deleted (or never created) project's variables are a 404 naming
        /// the project, as documented, not `200 []`. The live-project lookup
        /// filters deleted rows in SQL, so it returns nothing for both.
        #[tokio::test]
        async fn variables_of_a_deleted_project_are_a_404_naming_it() {
            for uri in ["/projects/999/env-vars", "/projects/999/env-vars/resolved"] {
                let db = MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([Vec::<temps_entities::projects::Model>::new()])
                    .into_connection();
                let (status, headers, body) = list(db, uri).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
                assert!(is_problem(&headers), "{uri}");
                assert!(
                    body["detail"].as_str().unwrap_or_default().contains("999"),
                    "{uri}: {body}"
                );
            }
        }

        #[tokio::test]
        async fn variables_of_a_live_project_list() {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[std::collections::BTreeMap::from([(
                    "id".to_string(),
                    sea_orm::Value::Int(Some(7)),
                )])]])
                .append_query_results([Vec::<temps_entities::env_vars::Model>::new()])
                .append_query_results([Vec::<temps_entities::env_var_environments::Model>::new()])
                .into_connection();
            let (status, _, body) = list(db, "/projects/7/env-vars").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body, serde_json::json!([]));
        }

        #[tokio::test]
        async fn without_a_token_it_is_401() {
            let audit = Arc::new(RecordingAuditLogger::default());
            let (status, _, _) =
                dismiss(app(untouchable_db(), audit.clone(), None), 3, 9, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert!(audit.serialized_operations.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_reader_is_refused_with_a_problem() {
            let audit = Arc::new(RecordingAuditLogger::default());
            let (status, headers, body) = dismiss(
                app(untouchable_db(), audit.clone(), None),
                3,
                9,
                Some(test_auth_context(temps_auth::Role::Reader)),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert!(is_problem(&headers), "403 must be Problem Details");
            assert!(body["title"].is_string());
            assert!(audit.serialized_operations.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_project_viewer_is_refused_despite_an_instance_role_that_could() {
            let audit = Arc::new(RecordingAuditLogger::default());
            let (status, _, _) = dismiss(
                app(
                    untouchable_db(),
                    audit.clone(),
                    Some(checker(Ok(Some(project_viewer())))),
                ),
                3,
                9,
                Some(test_auth_context(temps_auth::Role::User)),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert!(audit.serialized_operations.lock().unwrap().is_empty());
        }

        pub(super) async fn test_database() -> Option<TestDatabase> {
            match TestDatabase::with_migrations().await {
                Ok(database) => Some(database),
                Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                    eprintln!("Docker unavailable, skipping dismiss route test: {error:#}");
                    None
                }
                Err(error) => panic!("dismiss route test database setup failed: {error:#}"),
            }
        }

        pub(super) async fn insert_project(test_db: &TestDatabase) -> i32 {
            projects::ActiveModel {
                name: Set("Shop".to_string()),
                slug: Set("shop".to_string()),
                repo_name: Set("shop".to_string()),
                repo_owner: Set("operator".to_string()),
                directory: Set("/".to_string()),
                main_branch: Set("main".to_string()),
                preset: Set(Preset::Nixpacks),
                ..Default::default()
            }
            .insert(test_db.connection())
            .await
            .unwrap()
            .id
        }

        pub(super) async fn insert_variable(
            test_db: &TestDatabase,
            project_id: i32,
            is_secret: bool,
        ) -> i32 {
            EnvVarService::new(
                test_db.connection_arc(),
                Arc::new(EncryptionService::new(ENCRYPTION_KEY).unwrap()),
            )
            .create_environment_variable(
                project_id,
                vec![],
                "DATABASE_URL".to_string(),
                "postgres://app:hunter2@db/app".to_string(),
                false,
                is_secret,
            )
            .await
            .unwrap()
            .id
        }

        #[tokio::test]
        async fn a_writer_dismisses_and_the_dismissal_is_audited() {
            let Some(test_db) = test_database().await else {
                return;
            };
            let project_id = insert_project(&test_db).await;
            let var_id = insert_variable(&test_db, project_id, false).await;
            let audit = Arc::new(RecordingAuditLogger::default());

            let (status, _, body) = dismiss(
                app(test_db.connection_arc(), audit.clone(), None),
                project_id,
                var_id,
                Some(test_auth_context(temps_auth::Role::User)),
            )
            .await;

            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(body, serde_json::Value::Null);
            let stored = env_vars::Entity::find_by_id(var_id)
                .one(test_db.connection())
                .await
                .unwrap()
                .unwrap();
            assert!(stored.secret_suggestion_dismissed_at.is_some());
            let records = audit.serialized_operations.lock().unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(
                records[0].0,
                "ENVIRONMENT_VARIABLE_SECRET_SUGGESTION_DISMISSED"
            );
            let record: serde_json::Value = serde_json::from_str(&records[0].1).unwrap();
            assert_eq!(record["project_id"], project_id);
            assert_eq!(record["var_id"], var_id);
            assert_eq!(record["key"], "DATABASE_URL");
            assert!(
                !records[0].1.contains("hunter2"),
                "the audit record never carries the value"
            );
        }

        #[tokio::test]
        async fn a_secret_is_a_400_problem_and_a_missing_variable_a_404() {
            let Some(test_db) = test_database().await else {
                return;
            };
            let project_id = insert_project(&test_db).await;
            let secret_id = insert_variable(&test_db, project_id, true).await;
            let audit = Arc::new(RecordingAuditLogger::default());
            let app = app(test_db.connection_arc(), audit.clone(), None);
            let writer = || Some(test_auth_context(temps_auth::Role::User));

            let (status, headers, body) =
                dismiss(app.clone(), project_id, secret_id, writer()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(is_problem(&headers));
            assert!(body["detail"].as_str().unwrap().contains("DATABASE_URL"));

            let missing = secret_id + 1000;
            let (status, headers, body) = dismiss(app, project_id, missing, writer()).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert!(is_problem(&headers));
            assert!(body["detail"]
                .as_str()
                .unwrap()
                .contains(&missing.to_string()));

            assert!(audit.serialized_operations.lock().unwrap().is_empty());
        }

        async fn get_variable(
            app: axum::Router,
            project_id: i32,
            var_id: i32,
            auth: Option<temps_auth::AuthContext>,
        ) -> (StatusCode, HeaderMap, serde_json::Value) {
            let mut request = Request::builder()
                .uri(format!("/projects/{project_id}/env-vars/{var_id}"))
                .body(Body::empty())
                .unwrap();
            if let Some(auth) = auth {
                request.extensions_mut().insert(auth);
            }
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = if bytes.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap()
            };
            (status, headers, body)
        }

        #[tokio::test]
        async fn reading_one_variable_needs_a_token() {
            let audit = Arc::new(RecordingAuditLogger::default());
            let (status, _, _) = get_variable(app(untouchable_db(), audit, None), 3, 9, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }

        #[tokio::test]
        async fn one_variable_is_read_masked_and_only_within_its_project() {
            let Some(test_db) = test_database().await else {
                return;
            };
            let project_id = insert_project(&test_db).await;
            let var_id = insert_variable(&test_db, project_id, false).await;
            let app = app(
                test_db.connection_arc(),
                Arc::new(RecordingAuditLogger::default()),
                None,
            );
            let reader = || Some(test_auth_context(temps_auth::Role::Reader));

            let (status, _, body) = get_variable(app.clone(), project_id, var_id, reader()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["id"], var_id);
            assert_eq!(body["key"], "DATABASE_URL");
            assert_eq!(body["value"], "***");
            assert!(!body.to_string().contains("hunter2"));

            // The same ID under another project is not found, not leaked.
            let (status, headers, body) =
                get_variable(app.clone(), project_id + 1000, var_id, reader()).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert!(is_problem(&headers));
            assert!(body["detail"]
                .as_str()
                .unwrap()
                .contains(&var_id.to_string()));

            // `resolved` is still its own route, not a variable ID.
            let request = Request::builder()
                .uri(format!("/projects/{project_id}/env-vars/resolved"))
                .body(Body::empty())
                .unwrap();
            let mut request = request;
            request
                .extensions_mut()
                .insert(test_auth_context(temps_auth::Role::Admin));
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }

        async fn get_json(
            app: axum::Router,
            uri: &str,
            auth: Option<temps_auth::AuthContext>,
        ) -> (StatusCode, HeaderMap, serde_json::Value) {
            let mut request = Request::builder().uri(uri).body(Body::empty()).unwrap();
            if let Some(auth) = auth {
                request.extensions_mut().insert(auth);
            }
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            (status, headers, body)
        }

        async fn insert_secret(test_db: &TestDatabase, project_id: i32, key: &str) -> i32 {
            crate::services::SecretService::new(
                test_db.connection_arc(),
                Arc::new(EncryptionService::new(ENCRYPTION_KEY).unwrap()),
            )
            .create(
                project_id,
                vec![],
                key.to_string(),
                "s3cr3t-value".to_string(),
                false,
                vec![],
            )
            .await
            .unwrap()
            .id
        }

        /// Reading one secret, or the list, needs a token with
        /// `environments:read`; nothing is read before the guards pass.
        #[tokio::test]
        async fn reading_secrets_needs_a_token_with_environments_read() {
            for uri in ["/projects/3/secrets/9", "/projects/3/secrets?page=2"] {
                let app = || {
                    app(
                        untouchable_db(),
                        Arc::new(RecordingAuditLogger::default()),
                        None,
                    )
                };
                let (status, _, _) = get_json(app(), uri, None).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");

                let (status, headers, _) = get_json(
                    app(),
                    uri,
                    Some(test_api_key_context(vec![Permission::ProjectsRead])),
                )
                .await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
                assert!(is_problem(&headers), "{uri}");
            }
        }

        /// One secret reads back as the list shows it, never with its value;
        /// another project's ID is a 404 naming it; the list is one page of
        /// the newest first with the total.
        #[tokio::test]
        async fn one_secret_is_read_without_its_value_and_the_list_is_paginated() {
            let Some(test_db) = test_database().await else {
                return;
            };
            let project_id = insert_project(&test_db).await;
            let mut ids = Vec::new();
            for key in ["FIRST_TOKEN", "SECOND_TOKEN", "THIRD_TOKEN"] {
                ids.push(insert_secret(&test_db, project_id, key).await);
            }
            let app = app(
                test_db.connection_arc(),
                Arc::new(RecordingAuditLogger::default()),
                None,
            );
            let reader = || Some(test_auth_context(temps_auth::Role::Reader));

            let uri = format!("/projects/{project_id}/secrets/{}", ids[1]);
            let (status, _, body) = get_json(app.clone(), &uri, reader()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["id"], ids[1]);
            assert_eq!(body["key"], "SECOND_TOKEN");
            assert!(body["created_at"].as_str().unwrap().ends_with('Z'));
            assert!(!body.to_string().contains("s3cr3t-value"));

            let uri = format!("/projects/{}/secrets/{}", project_id + 1000, ids[1]);
            let (status, headers, body) = get_json(app.clone(), &uri, reader()).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert!(is_problem(&headers));
            assert!(body["detail"]
                .as_str()
                .unwrap()
                .contains(&ids[1].to_string()));

            let uri = format!("/projects/{project_id}/secrets?page=1&page_size=2");
            let (status, _, body) = get_json(app.clone(), &uri, reader()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["total"], 3);
            assert_eq!(body["page"], 1);
            assert_eq!(body["page_size"], 2);
            let keys: Vec<&str> = body["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["key"].as_str().unwrap())
                .collect();
            assert_eq!(keys, ["THIRD_TOKEN", "SECOND_TOKEN"]);

            let uri = format!("/projects/{project_id}/secrets?page=2&page_size=2");
            let (_, _, body) = get_json(app, &uri, reader()).await;
            assert_eq!(body["items"].as_array().unwrap().len(), 1);
            assert_eq!(body["items"][0]["key"], "FIRST_TOKEN");
        }
    }

    /// `GET /projects/{project_id}/env-vars/values`, through the router.
    mod bulk_reveal_route;

    /// A held save of the container exec setting, and a requester whose role
    /// another server lowered while it waited.
    mod container_exec_replay;

    /// #2463: `PUT /projects/{project_id}/environments/{env_id}/settings`
    /// with `container_exec_enabled`, through the router. Nothing could turn
    /// container exec on, so the terminal refused every request; switching it
    /// on opens a shell in the environment's containers, so it takes
    /// `containers:exec` on top of `environments:write` and is audit-logged.
    mod container_exec_setting_route {
        use super::dismiss_secret_suggestion_route::{
            app, insert_project, is_problem, test_database, untouchable_db,
        };
        use super::*;
        use axum::body::Body;
        use axum::http::{HeaderMap, Request};
        use sea_orm::{ActiveModelTrait, EntityTrait, Set};
        use temps_entities::environments;
        use temps_test_utils::TestDatabase;
        use tower::ServiceExt;

        pub(super) async fn put_settings(
            app: axum::Router,
            project_id: i32,
            env_id: i32,
            body: serde_json::Value,
            auth: Option<temps_auth::AuthContext>,
        ) -> (StatusCode, HeaderMap, serde_json::Value) {
            let mut request = Request::builder()
                .method("PUT")
                .uri(format!(
                    "/projects/{project_id}/environments/{env_id}/settings"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            request.extensions_mut().insert(RequestMetadata {
                ip_address: "127.0.0.1".to_string(),
                user_agent: "container-exec-setting-test".to_string(),
                headers: HeaderMap::new(),
                visitor_id_cookie: None,
                session_id_cookie: None,
                base_url: "https://cp.example.test".to_string(),
                scheme: "https".to_string(),
                host: "cp.example.test".to_string(),
                is_secure: true,
            });
            if let Some(auth) = auth {
                request.extensions_mut().insert(auth);
            }
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = if bytes.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap()
            };
            (status, headers, body)
        }

        pub(super) async fn insert_environment(test_db: &TestDatabase, project_id: i32) -> i32 {
            environments::ActiveModel {
                project_id: Set(project_id),
                name: Set("production".to_string()),
                slug: Set("production".to_string()),
                host: Set("production.shop.example.test".to_string()),
                subdomain: Set("shop-production".to_string()),
                upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
                created_at: Set(chrono::Utc::now()),
                updated_at: Set(chrono::Utc::now()),
                ..Default::default()
            }
            .insert(test_db.connection())
            .await
            .unwrap()
            .id
        }

        pub(super) async fn stored_exec_setting(test_db: &TestDatabase, env_id: i32) -> bool {
            environments::Entity::find_by_id(env_id)
                .one(test_db.connection())
                .await
                .unwrap()
                .expect("environment row")
                .deployment_config
                .is_some_and(|config| config.container_exec_enabled)
        }

        #[tokio::test]
        async fn without_a_token_it_is_401() {
            let audit = Arc::new(RecordingAuditLogger::default());
            let (status, _, _) = put_settings(
                app(untouchable_db(), audit.clone(), None),
                3,
                4,
                serde_json::json!({ "container_exec_enabled": true }),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert!(audit.serialized_operations.lock().unwrap().is_empty());
        }

        /// A `user` may edit the environment's settings but holds no
        /// `containers:exec`, so it cannot give itself a shell. Refused before
        /// anything is read or written.
        #[tokio::test]
        async fn an_environment_writer_without_containers_exec_cannot_turn_it_on() {
            let audit = Arc::new(RecordingAuditLogger::default());
            let user = test_auth_context(temps_auth::Role::User);
            assert!(user.has_permission(&temps_auth::Permission::EnvironmentsWrite));

            let (status, headers, body) = put_settings(
                app(untouchable_db(), audit.clone(), None),
                3,
                4,
                serde_json::json!({ "container_exec_enabled": true }),
                Some(user),
            )
            .await;

            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert!(is_problem(&headers), "403 must be Problem Details");
            assert!(
                body.to_string().contains("containers:exec")
                    || body.to_string().contains("ContainersExec"),
                "the refusal names the missing permission: {body}"
            );
            assert!(audit.serialized_operations.lock().unwrap().is_empty());
        }

        /// The setting follows the project role like the terminal it allows:
        /// a deployer may save the environment's other settings, not this one.
        #[tokio::test]
        async fn only_a_project_admin_or_owner_changes_it() {
            use temps_entities::TeamRole;

            let caller = || {
                test_api_key_context(vec![
                    Permission::EnvironmentsWrite,
                    Permission::ContainersExec,
                ])
            };
            let with_role = |role| -> Option<Arc<dyn temps_core::ProjectAccessChecker>> {
                Some(Arc::new(FixedProjectPermissions(Ok(Some(
                    temps_teams::fixed_role_permissions(role),
                )))))
            };
            let Some(test_db) = test_database().await else {
                return;
            };
            let project_id = insert_project(&test_db).await;
            let env_id = insert_environment(&test_db, project_id).await;
            let audit = Arc::new(RecordingAuditLogger::default());

            for (enabled, role) in [(true, TeamRole::Admin), (false, TeamRole::Owner)] {
                let (status, _, body) = put_settings(
                    app(test_db.connection_arc(), audit.clone(), with_role(role)),
                    project_id,
                    env_id,
                    serde_json::json!({ "container_exec_enabled": enabled }),
                    Some(caller()),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{role:?}: {body}");
                assert_eq!(stored_exec_setting(&test_db, env_id).await, enabled);
            }

            audit.serialized_operations.lock().unwrap().clear();
            let (status, headers, body) = put_settings(
                app(
                    test_db.connection_arc(),
                    audit.clone(),
                    with_role(TeamRole::Deployer),
                ),
                project_id,
                env_id,
                serde_json::json!({ "container_exec_enabled": true }),
                Some(caller()),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert!(is_problem(&headers), "403 must be Problem Details");
            assert_eq!(body["title"], "Project Permission Denied", "{body}");
            assert!(body.to_string().contains("containers:exec"), "{body}");
            assert!(!stored_exec_setting(&test_db, env_id).await);
            assert!(audit.serialized_operations.lock().unwrap().is_empty());

            let (status, _, body) = put_settings(
                app(
                    test_db.connection_arc(),
                    audit,
                    with_role(TeamRole::Deployer),
                ),
                project_id,
                env_id,
                serde_json::json!({ "session_recording_enabled": true }),
                Some(caller()),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }

        /// An explicit `null` is the field being sent, so it takes
        /// `containers:exec` like a value does. It used to deserialize as
        /// "absent", skip the check, and save the other settings beside it.
        #[tokio::test]
        async fn sending_null_without_containers_exec_is_refused() {
            let audit = Arc::new(RecordingAuditLogger::default());
            let user = test_auth_context(temps_auth::Role::User);
            assert!(user.has_permission(&temps_auth::Permission::EnvironmentsWrite));
            assert!(!user.has_permission(&temps_auth::Permission::ContainersExec));

            let (status, headers, body) = put_settings(
                app(untouchable_db(), audit.clone(), None),
                3,
                4,
                serde_json::json!({
                    "container_exec_enabled": null,
                    "session_recording_enabled": true,
                }),
                Some(user),
            )
            .await;

            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert!(is_problem(&headers), "403 must be Problem Details");
            assert!(
                body.to_string().contains("containers:exec")
                    || body.to_string().contains("ContainersExec"),
                "the refusal names the missing permission: {body}"
            );
            assert!(audit.serialized_operations.lock().unwrap().is_empty());
        }

        /// With `containers:exec`, a `null` is accepted and changes nothing:
        /// exec stays on, and the audit entry records no exec change.
        #[tokio::test]
        async fn sending_null_with_containers_exec_leaves_the_setting_unchanged() {
            let Some(test_db) = test_database().await else {
                return;
            };
            let project_id = insert_project(&test_db).await;
            let env_id = insert_environment(&test_db, project_id).await;
            let admin = test_auth_context(temps_auth::Role::Admin);
            assert!(admin.has_permission(&temps_auth::Permission::ContainersExec));
            let audit = Arc::new(RecordingAuditLogger::default());

            let (status, _, body) = put_settings(
                app(test_db.connection_arc(), audit.clone(), None),
                project_id,
                env_id,
                serde_json::json!({ "container_exec_enabled": true }),
                Some(admin.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(stored_exec_setting(&test_db, env_id).await);

            let (status, _, body) = put_settings(
                app(test_db.connection_arc(), audit.clone(), None),
                project_id,
                env_id,
                serde_json::json!({ "container_exec_enabled": null }),
                Some(admin),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["deployment_config"]["containerExecEnabled"], true);
            assert!(
                stored_exec_setting(&test_db, env_id).await,
                "null must not turn exec off"
            );

            let operations = audit.serialized_operations.lock().unwrap().clone();
            let recorded: Vec<serde_json::Value> = operations
                .iter()
                .filter(|(operation, _)| operation == "ENVIRONMENT_SETTINGS_UPDATED")
                .map(|(_, data)| {
                    serde_json::from_str::<serde_json::Value>(data).unwrap()["updated_settings"]
                        ["container_exec_enabled"]
                        .clone()
                })
                .collect();
            assert_eq!(
                recorded,
                vec![serde_json::json!(true), serde_json::Value::Null],
                "the null write records no exec change"
            );
        }

        #[tokio::test]
        async fn an_admin_turns_container_exec_on_and_off_and_each_change_is_audited() {
            let Some(test_db) = test_database().await else {
                return;
            };
            let project_id = insert_project(&test_db).await;
            let env_id = insert_environment(&test_db, project_id).await;
            assert!(
                !stored_exec_setting(&test_db, env_id).await,
                "off by default"
            );
            let audit = Arc::new(RecordingAuditLogger::default());

            let (status, _, body) = put_settings(
                app(test_db.connection_arc(), audit.clone(), None),
                project_id,
                env_id,
                serde_json::json!({ "container_exec_enabled": true }),
                Some(test_auth_context(temps_auth::Role::Admin)),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["deployment_config"]["containerExecEnabled"], true);
            assert!(stored_exec_setting(&test_db, env_id).await);

            let (status, _, body) = put_settings(
                app(test_db.connection_arc(), audit.clone(), None),
                project_id,
                env_id,
                serde_json::json!({ "container_exec_enabled": false }),
                Some(test_auth_context(temps_auth::Role::Admin)),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(!stored_exec_setting(&test_db, env_id).await);

            let operations = audit.serialized_operations.lock().unwrap().clone();
            let recorded: Vec<serde_json::Value> = operations
                .iter()
                .filter(|(operation, _)| operation == "ENVIRONMENT_SETTINGS_UPDATED")
                .map(|(_, data)| {
                    serde_json::from_str::<serde_json::Value>(data).unwrap()["updated_settings"]
                        ["container_exec_enabled"]
                        .clone()
                })
                .collect();
            assert_eq!(
                recorded,
                vec![serde_json::json!(true), serde_json::json!(false)]
            );
        }

        /// An approved save runs as the approver, who may edit the instance's
        /// ceilings. They were asked about the branch, so the memory limit
        /// sent along stays under the ceiling the requester is held to.
        #[tokio::test]
        async fn an_approved_save_stays_under_the_ceilings_of_whoever_asked() {
            let Some(test_db) = test_database().await else {
                return;
            };
            let project_id = insert_project(&test_db).await;
            let env_id = insert_environment(&test_db, project_id).await;
            temps_entities::settings::ActiveModel {
                id: Set(1),
                data: Set(serde_json::to_value(temps_config::AppSettings {
                    tenant_resource_ceilings: temps_config::TenantResourceCeilings {
                        max_memory_limit_mb: 512,
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .unwrap()),
                created_at: Set(chrono::Utc::now()),
                updated_at: Set(chrono::Utc::now()),
            }
            .insert(test_db.connection())
            .await
            .unwrap();

            for (permissions, expected, branch) in [
                (
                    vec![temps_auth::Permission::EnvironmentsWrite],
                    StatusCode::BAD_REQUEST,
                    None,
                ),
                (
                    vec![
                        temps_auth::Permission::EnvironmentsWrite,
                        temps_auth::Permission::SettingsWrite,
                    ],
                    StatusCode::OK,
                    Some("release"),
                ),
            ] {
                let approved = temps_core::ApprovedChange::new(41, "change_project_source")
                    .with_requested_by(Some(404))
                    .with_requester_rights(temps_core::RequesterRights {
                        administers: false,
                        permissions: permissions.iter().map(ToString::to_string).collect(),
                    });
                let (status, _, body) = put_settings(
                    app(
                        test_db.connection_arc(),
                        Arc::new(RecordingAuditLogger::default()),
                        None,
                    )
                    .layer(axum::Extension(approved)),
                    project_id,
                    env_id,
                    serde_json::json!({ "branch": "release", "memory_limit": 4096 }),
                    Some(test_auth_context(temps_auth::Role::Admin)),
                )
                .await;
                assert_eq!(status, expected, "{body}");
                let stored = environments::Entity::find_by_id(env_id)
                    .one(test_db.connection())
                    .await
                    .unwrap()
                    .expect("environment row");
                assert_eq!(stored.branch.as_deref(), branch);
            }
        }

        /// Knows one member, `REQUESTER`, and what their project role allows.
        struct RequesterRole(Result<Option<temps_entities::TeamRole>, ()>);
        const REQUESTER: i32 = 404;

        #[temps_core::async_trait::async_trait]
        impl temps_core::ProjectAccessChecker for RequesterRole {
            async fn user_can_access_project(
                &self,
                user_id: i32,
                _project_id: i32,
            ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
                Ok(user_id == REQUESTER)
            }

            async fn effective_project_permissions(
                &self,
                user_id: i32,
                _project_id: i32,
            ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
                if user_id != REQUESTER {
                    return Ok(Some(Vec::new()));
                }
                match self.0 {
                    Ok(role) => Ok(role.map(|role| {
                        temps_teams::fixed_role_permissions(role)
                            .iter()
                            .map(ToString::to_string)
                            .collect()
                    })),
                    Err(()) => Err("membership lookup failed".into()),
                }
            }
        }

        /// An approved save runs as the approver, an administrator who may
        /// turn exec on. They were asked about the branch: whoever asked must
        /// still be a project admin or owner for the exec setting beside it. A
        /// save refused for that leaves the branch as it was too.
        #[tokio::test]
        async fn an_approved_save_turns_exec_on_only_if_whoever_asked_still_may() {
            use temps_entities::TeamRole;

            let Some(test_db) = test_database().await else {
                return;
            };
            let project_id = insert_project(&test_db).await;
            let exec = temps_auth::Permission::ContainersExec;
            let write = temps_auth::Permission::EnvironmentsWrite;
            let on = serde_json::json!(true);
            let forbidden = StatusCode::FORBIDDEN;
            let failed = StatusCode::INTERNAL_SERVER_ERROR;

            for (case, role, held, administers, setting, expected) in [
                (
                    "still admin",
                    Ok(Some(TeamRole::Admin)),
                    vec![write, exec],
                    false,
                    &on,
                    StatusCode::OK,
                ),
                (
                    "demoted",
                    Ok(Some(TeamRole::Deployer)),
                    vec![write, exec],
                    false,
                    &on,
                    forbidden,
                ),
                (
                    "demoted, null",
                    Ok(Some(TeamRole::Deployer)),
                    vec![write, exec],
                    false,
                    &serde_json::Value::Null,
                    forbidden,
                ),
                (
                    "no team",
                    Ok(None),
                    vec![write, exec],
                    false,
                    &on,
                    StatusCode::OK,
                ),
                (
                    "key without exec",
                    Ok(Some(TeamRole::Owner)),
                    vec![write],
                    false,
                    &on,
                    forbidden,
                ),
                (
                    "instance admin",
                    Ok(Some(TeamRole::Viewer)),
                    vec![write, exec],
                    true,
                    &on,
                    StatusCode::OK,
                ),
                (
                    "unreadable role",
                    Err(()),
                    vec![write, exec],
                    false,
                    &on,
                    failed,
                ),
            ] {
                // Each case starts from an environment nothing was saved to.
                environments::Entity::delete_many()
                    .exec(test_db.connection())
                    .await
                    .unwrap();
                let env_id = insert_environment(&test_db, project_id).await;
                let approved = temps_core::ApprovedChange::new(41, "change_project_source")
                    .with_requested_by(Some(REQUESTER))
                    .with_requester_rights(temps_core::RequesterRights {
                        administers,
                        permissions: held.iter().map(ToString::to_string).collect(),
                    });
                let audit = Arc::new(RecordingAuditLogger::default());
                let (status, headers, body) = put_settings(
                    app(
                        test_db.connection_arc(),
                        audit.clone(),
                        Some(Arc::new(RequesterRole(role))),
                    )
                    .layer(axum::Extension(approved)),
                    project_id,
                    env_id,
                    serde_json::json!({ "branch": "release", "container_exec_enabled": setting }),
                    Some(test_auth_context(temps_auth::Role::Admin)),
                )
                .await;

                assert_eq!(status, expected, "{case}: {body}");
                let saved = expected == StatusCode::OK;
                let stored = environments::Entity::find_by_id(env_id)
                    .one(test_db.connection())
                    .await
                    .unwrap()
                    .expect("environment row");
                assert_eq!(stored.branch.as_deref() == Some("release"), saved, "{case}");
                assert_eq!(stored_exec_setting(&test_db, env_id).await, saved, "{case}");
                assert_eq!(
                    audit.serialized_operations.lock().unwrap().is_empty(),
                    !saved,
                    "{case}"
                );
                if !saved {
                    assert!(is_problem(&headers), "{case}: must be Problem Details");
                    assert!(
                        body.to_string().contains("containers:exec"),
                        "{case}: {body}"
                    );
                }
            }

            // A demotion leaves the rest of what they asked for to be approved.
            let env_id = environments::Entity::find()
                .one(test_db.connection())
                .await
                .unwrap()
                .expect("environment row")
                .id;
            let approved = temps_core::ApprovedChange::new(42, "change_project_source")
                .with_requested_by(Some(REQUESTER));
            let (status, _, body) = put_settings(
                app(
                    test_db.connection_arc(),
                    Arc::new(RecordingAuditLogger::default()),
                    Some(Arc::new(RequesterRole(Ok(Some(TeamRole::Deployer))))),
                )
                .layer(axum::Extension(approved)),
                project_id,
                env_id,
                serde_json::json!({ "branch": "release" }),
                Some(test_auth_context(temps_auth::Role::Admin)),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }

        /// A settings save that does not mention exec leaves it as it was and
        /// needs no `containers:exec`: the console resends the other fields
        /// on every save.
        #[tokio::test]
        async fn other_settings_saves_leave_container_exec_untouched() {
            let Some(test_db) = test_database().await else {
                return;
            };
            let project_id = insert_project(&test_db).await;
            let env_id = insert_environment(&test_db, project_id).await;
            let audit = Arc::new(RecordingAuditLogger::default());
            let (status, _, body) = put_settings(
                app(test_db.connection_arc(), audit.clone(), None),
                project_id,
                env_id,
                serde_json::json!({ "container_exec_enabled": true }),
                Some(test_auth_context(temps_auth::Role::Admin)),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");

            let (status, _, body) = put_settings(
                app(test_db.connection_arc(), audit.clone(), None),
                project_id,
                env_id,
                serde_json::json!({ "session_recording_enabled": true }),
                Some(test_auth_context(temps_auth::Role::User)),
            )
            .await;

            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(stored_exec_setting(&test_db, env_id).await);
        }
    }
}
