// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared resolver for a container's environment variables, keyed on the
//! *selected environment*.
//!
//! Every deploy path — the normal pipeline (via [`WorkflowPlanner`]), a
//! promotion, and a rollback — resolves env through this one place, so a
//! container is NEVER created without its environment's fully-resolved set:
//! user-defined vars, external-service runtime vars (DB/Redis/… connection
//! strings), `SENTRY_DSN` / `SENTRY_TUNNEL`, `TEMPS_API_URL` /
//! `TEMPS_API_TOKEN`, `CRON_SECRET`,
//! and the `OTEL_EXPORTER_OTLP_*` instrumentation vars.
//!
//! [`WorkflowPlanner`]: super::workflow_planner::WorkflowPlanner

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use sea_orm::{ColumnTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter};
use temps_core::{EncryptionService, SecretsManagerResolver};
use temps_entities::{
    deployments, env_var_environments, env_vars, environments, preset::Preset, projects,
};
use thiserror::Error;
use tracing::{debug, info};

use super::credential_delivery::SecretVariables;
use super::deployment_token_service::{
    DeploymentTokenForDeploy, DeploymentTokenService, DeploymentTokenServiceError,
    WithheldDeploymentTokenReason,
};
use super::managed_environment_variables::{public_sentry_dsn_var, public_sentry_tunnel_var};
use super::workflow_planner::SecretsResolverSlot;

#[derive(Debug, Error)]
pub enum DeploymentEnvResolutionError {
    #[error(
        "Failed to query environment variables for project {project_id}, environment {environment_id}: {source}"
    )]
    EnvironmentVariablesQuery {
        project_id: i32,
        environment_id: i32,
        #[source]
        source: DbErr,
    },

    #[error(
        "Failed to decrypt environment variable '{key}' (id {variable_id}) for project {project_id}, environment {environment_id}: {reason}"
    )]
    EnvironmentVariableDecryption {
        project_id: i32,
        environment_id: i32,
        variable_id: i32,
        key: String,
        reason: String,
    },

    /// Already names the project, environment, group and variable key.
    #[error(transparent)]
    InheritedGroupVariables(#[from] super::group_env::GroupEnvError),

    #[error(
        "Failed to query linked services for project {project_id}, environment {environment_id}: {source}"
    )]
    LinkedServicesQuery {
        project_id: i32,
        environment_id: i32,
        #[source]
        source: DbErr,
    },

    #[error(
        "Failed to gather environment variables from linked services for project {project_id}, environment {environment_id}: {failures}"
    )]
    LinkedServiceVariables {
        project_id: i32,
        environment_id: i32,
        failures: String,
    },

    #[error(
        "Managed service binding '{target}' for template '{template_slug}' could not read '{source_variable}' from the linked {service} service in project {project_id}, environment {environment_id}"
    )]
    ManagedServiceBindingMissing {
        project_id: i32,
        environment_id: i32,
        template_slug: String,
        service: String,
        target: String,
        source_variable: String,
    },

    #[error(
        "Managed service bindings for template '{template_slug}' require a linked {service} service in project {project_id}, environment {environment_id}"
    )]
    ManagedServiceTypeMissing {
        project_id: i32,
        environment_id: i32,
        template_slug: String,
        service: String,
    },

    #[error(
        "Managed service bindings for template '{template_slug}' require exactly one linked {service} service in project {project_id}, environment {environment_id}; found {count}"
    )]
    ManagedServiceTypeAmbiguous {
        project_id: i32,
        environment_id: i32,
        template_slug: String,
        service: String,
        count: usize,
    },

    #[error(
        "Stored service template for project {project_id}, environment {environment_id} is invalid: {reason}"
    )]
    InvalidServiceTemplate {
        project_id: i32,
        environment_id: i32,
        reason: String,
    },

    #[error(
        "Secrets-manager resolution failed for project {project_id}, environment {environment_id}: {reason}. Verify provider connectivity and credentials"
    )]
    SecretsManager {
        project_id: i32,
        environment_id: i32,
        reason: String,
    },
}

async fn apply_secrets_manager_layer(
    resolved: &mut HashMap<String, String>,
    secrets: &mut SecretVariables,
    resolver: Option<Arc<dyn SecretsManagerResolver>>,
    project_id: i32,
    environment_id: i32,
) -> Result<(), DeploymentEnvResolutionError> {
    let Some(resolver) = resolver else {
        return Ok(());
    };

    let secret_bindings = resolver
        .resolve_secrets_for_deployment(project_id, environment_id)
        .await
        .map_err(|error| DeploymentEnvResolutionError::SecretsManager {
            project_id,
            environment_id,
            reason: error.to_string(),
        })?;

    info!(
        "Resolved {} secret(s) for project {} environment {}: [{}]",
        secret_bindings.len(),
        project_id,
        environment_id,
        secret_bindings
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    );
    for key in secret_bindings.keys() {
        if resolved.contains_key(key) {
            tracing::warn!(
                "Secrets binding overwrites existing env var '{}' for project {} environment {}",
                key,
                project_id,
                environment_id,
            );
        }
    }
    for (key, value) in secret_bindings {
        secrets.mark(key.clone(), value.clone());
        resolved.insert(key, value);
    }
    Ok(())
}

/// Build the OpenTelemetry SDK header-list value for a deployed project.
///
/// The OTLP endpoint a deployment is given: where its error reports go too,
/// under `/api/otel`. When the settings cannot be read, the one under the
/// `TEMPS_API_URL` it already has.
pub(super) async fn otlp_endpoint(
    config_service: &temps_config::ConfigService,
    api_url: &str,
) -> String {
    match config_service.workload_reporting_base_url().await {
        Ok(base_url) => format!("{base_url}/api/otel"),
        Err(error) => {
            tracing::warn!(
                %error, api_url,
                "could not read where containers report to; telemetry goes to the API address"
            );
            format!("{api_url}/otel")
        }
    }
}

/// What [`insert_deployment_token`] left for the rest of the plan.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct InjectedDeploymentToken {
    /// The credential the OTLP exporter may authenticate with.
    pub otel_token: Option<String>,
    /// Whether `TEMPS_API_TOKEN` may default `SENTRY_AUTH_TOKEN`: source-map
    /// uploads require `source_maps:write`.
    pub uploads_source_maps: bool,
    /// The project has an injected token and its owner stopped it.
    pub withheld: bool,
    /// Why Temps gives the deployment no token although its project did not ask
    /// for that. For the deployment's log.
    pub notice: Option<&'static str>,
}

/// For the log of a deployment whose injected token cannot be read.
pub(super) const UNREADABLE_TOKEN_NOTICE: &str =
    "Temps gives this deployment no TEMPS_API_TOKEN: the project's token was stored with another \
     encryption key than this server's, and it is not clear which of them is the right one. An \
     instance administrator settles that in the notice at the top of the console. Deploy again \
     after that: Temps then uses the token, or makes a new one";

/// For the log of a deployment for which no token was made.
pub(super) const REFUSED_TOKEN_NOTICE: &str =
    "Temps gives this deployment no TEMPS_API_TOKEN: this server's encryption key does not fit the \
     secrets that are stored, so a token made now could not be read later. An instance \
     administrator settles that in the notice at the top of the console. Deploy again after that";

/// For the log of a deployment whose telemetry has no credential, while its
/// project gives it no API token or that one may not send telemetry.
pub(super) const REFUSED_TELEMETRY_NOTICE: &str =
    "This deployment's telemetry is not accepted: this server's encryption key does not fit the \
     secrets that are stored, so a telemetry token made now could not be read later. An instance \
     administrator settles that in the notice at the top of the console. Deploy again after that";

/// What the rest of the plan may use when Temps injects no deployment token
/// (it was withheld, could not be provided, or the API address could not be
/// read): a `TEMPS_API_TOKEN` the project set itself still serves the OTLP
/// exporter, as it did before, and never the source-map upload.
pub(super) fn without_deployment_token(
    env_vars: &HashMap<String, String>,
) -> InjectedDeploymentToken {
    InjectedDeploymentToken {
        otel_token: env_vars.get("TEMPS_API_TOKEN").cloned(),
        uploads_source_maps: false,
        withheld: false,
        notice: None,
    }
}

/// Say `notices` in the log of a deployment. The deployment goes on without that.
pub(super) async fn log_notices(
    logs: &temps_deployment_logs::LogService,
    log_id: &str,
    notices: impl IntoIterator<Item = &'static str>,
) {
    for notice in notices {
        if let Err(error) = logs.log_warning(log_id, notice).await {
            tracing::warn!(log_id, %error, notice, "Could not write to the deployment's log");
        }
    }
}

/// `injected` with `notice`, unless the project set a token of its own.
fn with_notice(injected: InjectedDeploymentToken, notice: &'static str) -> InjectedDeploymentToken {
    InjectedDeploymentToken {
        notice: injected.otel_token.is_none().then_some(notice),
        ..injected
    }
}

/// Puts the deployment's Temps API token in `env_vars` as `TEMPS_API_TOKEN`,
/// and says what the OTLP exporter and the source-map upload may use.
///
/// A token withheld by its owner (deactivated, revoked or expired) or one
/// that could not be provided leaves the variable as the project set it;
/// a `TEMPS_API_TOKEN` the project set itself then still serves the OTLP
/// exporter, as it did before. A token narrowed below `events:write` is
/// injected but kept from the exporter, whose exports ingest would refuse,
/// and one without `source_maps:write` is kept from the source-map upload.
pub(super) fn insert_deployment_token(
    env_vars: &mut HashMap<String, String>,
    outcome: Result<DeploymentTokenForDeploy, DeploymentTokenServiceError>,
    project_id: i32,
    environment_id: i32,
) -> InjectedDeploymentToken {
    let project_token = || without_deployment_token(env_vars);
    match outcome {
        Ok(DeploymentTokenForDeploy::Issued(issued)) => {
            debug!(
                project_id,
                environment_id,
                token_id = issued.token_id,
                "Injecting the project's deployment token"
            );
            env_vars.insert("TEMPS_API_TOKEN".to_string(), issued.token.clone());
            if !issued.can_write_telemetry {
                info!(
                    project_id,
                    environment_id,
                    token_id = issued.token_id,
                    "The project's deployment token lacks events:write, so it is never used \
                     to send telemetry"
                );
            }
            if !issued.can_upload_source_maps {
                info!(
                    project_id,
                    environment_id,
                    token_id = issued.token_id,
                    "The project's deployment token lacks source_maps:write, so it does not \
                     default SENTRY_AUTH_TOKEN: allow source maps in the project's deployment \
                     tokens, or set SENTRY_AUTH_TOKEN, to upload them"
                );
            }
            InjectedDeploymentToken {
                uploads_source_maps: issued.can_upload_source_maps,
                otel_token: issued.can_write_telemetry.then_some(issued.token),
                withheld: false,
                notice: None,
            }
        }
        Ok(DeploymentTokenForDeploy::Withheld {
            token_id,
            reason: reason @ WithheldDeploymentTokenReason::Unreadable,
        }) => {
            tracing::warn!(
                project_id,
                environment_id,
                token_id,
                %reason,
                "The project's deployment token is not injected because {reason}"
            );
            with_notice(project_token(), UNREADABLE_TOKEN_NOTICE)
        }
        Ok(DeploymentTokenForDeploy::Withheld { token_id, reason }) => {
            info!(
                project_id,
                environment_id,
                token_id,
                %reason,
                "The project's deployment token is not injected because {reason}; \
                 TEMPS_API_TOKEN is left as the project set it. Reactivate the token, or \
                 delete it to have a new one minted on the next deploy"
            );
            InjectedDeploymentToken {
                withheld: true,
                ..project_token()
            }
        }
        Ok(DeploymentTokenForDeploy::TurnedOff) => {
            debug!(
                project_id,
                environment_id,
                "The project gives its deployments no API token; TEMPS_API_TOKEN is left as the \
                 project set it"
            );
            project_token()
        }
        Err(error) => {
            tracing::warn!(
                project_id,
                environment_id,
                %error,
                "Failed to get or create the deployment token; TEMPS_API_TOKEN will NOT \
                 be included"
            );
            if error.is_refused_by_key() {
                with_notice(project_token(), REFUSED_TOKEN_NOTICE)
            } else {
                project_token()
            }
        }
    }
}

/// The environment's telemetry token for a deploy, minted when it has none.
/// A project whose API token was stopped before there were telemetry tokens
/// gets none either: its exporter keeps the headers the project set, which
/// platform credentials would replace.
pub(super) async fn telemetry_token_for_deploy(
    tokens: &DeploymentTokenService,
    injected: &InjectedDeploymentToken,
    project_id: i32,
    environment_id: i32,
) -> Result<Option<DeploymentTokenForDeploy>, DeploymentTokenServiceError> {
    if injected.withheld {
        tokens
            .find_telemetry_token(project_id, environment_id)
            .await
    } else {
        tokens
            .get_or_create_telemetry_token(project_id, environment_id)
            .await
            .map(Some)
    }
}

/// What [`telemetry_credential`] left for the OTLP exporter.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct TelemetryCredential {
    pub token: Option<String>,
    /// Why there is none, when nobody asked for that. For the deployment's log.
    pub notice: Option<&'static str>,
}

/// The credential for the OTLP exporter: the environment's send-only telemetry
/// token. `fallback`, what the API token's plan would have used, serves only
/// when there is no telemetry token to speak of: none exists for a plan that
/// may not mint one, or it could not be provided. One its owner deactivated is
/// a decision, and no other credential takes its place.
pub(super) fn telemetry_credential(
    outcome: Result<Option<DeploymentTokenForDeploy>, DeploymentTokenServiceError>,
    fallback: Option<String>,
    project_id: i32,
    environment_id: i32,
) -> TelemetryCredential {
    let mut notice = None;
    let token = match outcome {
        Ok(Some(DeploymentTokenForDeploy::Issued(issued))) => {
            issued.can_write_telemetry.then_some(issued.token)
        }
        Ok(Some(DeploymentTokenForDeploy::Withheld { token_id, reason })) => {
            info!(
                project_id,
                environment_id,
                token_id,
                %reason,
                "The environment's telemetry token is not used because {reason}, so the \
                 deployment's telemetry is not accepted. Reactivate the token, or delete it to \
                 have a new one minted on the next deploy"
            );
            None
        }
        Ok(Some(DeploymentTokenForDeploy::TurnedOff) | None) => fallback,
        Err(error) => {
            tracing::warn!(
                project_id,
                environment_id,
                %error,
                "Failed to get the environment's telemetry token; the OTLP exporter uses the \
                 deployment's API token if that may send telemetry"
            );
            if fallback.is_none() && error.is_refused_by_key() {
                notice = Some(REFUSED_TELEMETRY_NOTICE);
            }
            fallback
        }
    };
    TelemetryCredential { token, notice }
}

/// Header values in `OTEL_EXPORTER_OTLP_HEADERS` use URL encoding, so the
/// space in the Bearer scheme must be encoded. The diagnostic slug uses an
/// explicit hex transport header so Unicode and delimiter characters cannot
/// corrupt the header-list grammar. Authentication still relies only on the
/// token.
fn otel_exporter_headers(
    token: Option<&str>,
    existing_headers: Option<&str>,
    project_slug: &str,
) -> String {
    let slug_header = format!(
        "X-Temps-Project-Slug-Hex={}",
        hex::encode(project_slug.as_bytes())
    );
    match token {
        Some(token) => format!(
            "Authorization=Bearer%20{},{slug_header}",
            urlencoding::encode(token),
        ),
        None => existing_headers
            .map(str::trim)
            .map(|headers| headers.trim_end_matches(',').trim_end())
            .filter(|headers| !headers.is_empty())
            .map(|headers| format!("{headers},{slug_header}"))
            .unwrap_or(slug_header),
    }
}

/// Puts the exporter's headers in `env_vars`: [`otel_exporter_headers`] over
/// what the project set there. Extending the project's own headers changes the
/// value it marked secret, so the mark moves to the new value. Headers built
/// from a token are always secret: the token is percent-encoded in them, so
/// looking for its value would not find it.
pub(super) fn apply_otel_exporter_headers(
    env_vars: &mut HashMap<String, String>,
    secrets: &mut SecretVariables,
    token: Option<&str>,
    project_slug: &str,
) {
    const HEADERS: &str = "OTEL_EXPORTER_OTLP_HEADERS";
    let existing = env_vars.get(HEADERS).map(String::as_str);
    let headers = otel_exporter_headers(token, existing, project_slug);
    if token.is_some() || existing.is_some_and(|value| secrets.is_marked(HEADERS, value)) {
        secrets.mark(HEADERS, headers.clone());
    }
    env_vars.insert(HEADERS.to_string(), headers);
}

/// Applies environment-variable layers in increasing precedence order.
///
/// Linked services provide convenient defaults such as `POSTGRES_URL`, while
/// project environment variables are explicit user configuration and must win
/// when both layers define the same key. Platform-managed variables are added
/// by the caller after this merge and therefore remain reserved.
pub(super) fn merge_environment_variable_layers(
    resolved: &mut HashMap<String, String>,
    linked_service_vars: HashMap<String, String>,
    explicit_project_vars: HashMap<String, String>,
) {
    resolved.extend(linked_service_vars);
    resolved.extend(explicit_project_vars);
}

/// Apply declarative aliases from a reviewed bundled template to the variables
/// supplied by linked Temps-managed services. Explicit project variables are
/// merged afterwards and can override these defaults.
type LinkedServiceVariables = BTreeMap<String, Vec<HashMap<String, String>>>;

/// The project's variables a container in `environment` receives, still
/// encrypted, by key. Deploys, scheduled jobs, promotions and rollbacks all
/// select through here, with the precedence the service-template upgrade path
/// uses: an environment-scoped row overrides an unlinked project-wide one, and
/// the newest ID wins within a scope. Both the junction-table model and the
/// older direct environment column remain deployable.
pub(super) async fn load_effective_environment_variables(
    db: &DatabaseConnection,
    project_id: i32,
    environment: &environments::Model,
) -> Result<BTreeMap<String, env_vars::Model>, DeploymentEnvResolutionError> {
    // One query, so a variable is never seen without its links: one deleted
    // or moved between two reads would look project-wide.
    let (variables, links): (Vec<_>, Vec<_>) = env_vars::Entity::find()
        .filter(env_vars::Column::ProjectId.eq(project_id))
        .find_with_related(env_var_environments::Entity)
        .all(db)
        .await
        .map_err(
            |source| DeploymentEnvResolutionError::EnvironmentVariablesQuery {
                project_id,
                environment_id: environment.id,
                source,
            },
        )?
        .into_iter()
        .unzip();
    let links = links.into_iter().flatten().collect::<Vec<_>>();
    Ok(select_effective_environment_variables(
        variables,
        &links,
        environment.id,
        environment.is_preview,
    ))
}

pub(super) fn select_effective_environment_variables(
    variables: Vec<env_vars::Model>,
    links: &[env_var_environments::Model],
    environment_id: i32,
    is_preview_environment: bool,
) -> BTreeMap<String, env_vars::Model> {
    let linked_ids = links
        .iter()
        .map(|link| link.env_var_id)
        .collect::<std::collections::HashSet<_>>();
    let environment_linked_ids = links
        .iter()
        .filter(|link| link.environment_id == environment_id)
        .map(|link| link.env_var_id)
        .collect::<std::collections::HashSet<_>>();
    let is_environment_specific = |variable: &env_vars::Model| {
        variable.environment_id == Some(environment_id)
            || environment_linked_ids.contains(&variable.id)
    };
    let mut effective = BTreeMap::<String, env_vars::Model>::new();
    for variable in variables {
        let environment_specific = is_environment_specific(&variable);
        let global = variable.environment_id.is_none() && !linked_ids.contains(&variable.id);
        let preview_inherited = is_preview_environment
            && variable.include_in_preview
            && variable.environment_id.is_none();
        if !environment_specific && !preview_inherited && !global {
            continue;
        }
        if is_preview_environment && global && !variable.include_in_preview {
            continue;
        }
        let replace = effective.get(&variable.key).is_none_or(|current| {
            (environment_specific, variable.id) > (is_environment_specific(current), current.id)
        });
        if replace {
            effective.insert(variable.key.clone(), variable);
        }
    }
    effective
}

fn apply_managed_service_bindings(
    linked_service_vars: &mut HashMap<String, String>,
    linked_service_vars_by_type: &LinkedServiceVariables,
    service_template: Option<&serde_json::Value>,
    project_id: i32,
    environment_id: i32,
) -> Result<(), DeploymentEnvResolutionError> {
    let Some(value) = service_template else {
        return Ok(());
    };
    let instance =
        serde_json::from_value::<temps_presets::templates::ServiceTemplateInstance>(value.clone())
            .map_err(
                |error| DeploymentEnvResolutionError::InvalidServiceTemplate {
                    project_id,
                    environment_id,
                    reason: error.to_string(),
                },
            )?;
    instance.validate().map_err(
        |error| DeploymentEnvResolutionError::InvalidServiceTemplate {
            project_id,
            environment_id,
            reason: error.to_string(),
        },
    )?;
    let template_slug = instance.slug.clone();
    // The bindings of the service this project is (validated to exist).
    let bindings_by_type = instance
        .spec()
        .map(|spec| spec.database_bindings.clone())
        .unwrap_or_default();

    for (service, bindings) in bindings_by_type {
        let normalized_service = temps_presets::templates::canonical_managed_service_type(&service);
        let service_candidates = linked_service_vars_by_type
            .get(&normalized_service)
            .ok_or_else(|| DeploymentEnvResolutionError::ManagedServiceTypeMissing {
                project_id,
                environment_id,
                template_slug: template_slug.clone(),
                service: service.clone(),
            })?;
        if service_candidates.len() != 1 {
            return Err(DeploymentEnvResolutionError::ManagedServiceTypeAmbiguous {
                project_id,
                environment_id,
                template_slug: template_slug.clone(),
                service,
                count: service_candidates.len(),
            });
        }
        let service_variables = &service_candidates[0];
        for (target, source) in bindings {
            let value = service_variables.get(&source).cloned().ok_or_else(|| {
                DeploymentEnvResolutionError::ManagedServiceBindingMissing {
                    project_id,
                    environment_id,
                    template_slug: template_slug.clone(),
                    service: service.clone(),
                    target: target.clone(),
                    source_variable: source.clone(),
                }
            })?;
            linked_service_vars.entry(target).or_insert(value);
        }
    }

    Ok(())
}

/// Add reviewed template aliases to linked-service values, then merge those
/// defaults beneath explicit project variables. Both normal deployments and
/// rollback/promotion paths use this entry point so their containers receive
/// the same managed-service contract.
pub(super) fn merge_managed_service_environment(
    resolved: &mut HashMap<String, String>,
    linked_service_vars_by_type: LinkedServiceVariables,
    explicit_project_vars: HashMap<String, String>,
    service_template: Option<&serde_json::Value>,
    project_id: i32,
    environment_id: i32,
) -> Result<(), DeploymentEnvResolutionError> {
    let mut linked_service_vars = HashMap::new();
    for service_candidates in linked_service_vars_by_type.values() {
        for service_variables in service_candidates {
            for (key, value) in service_variables {
                linked_service_vars
                    .entry(key.clone())
                    .or_insert_with(|| value.clone());
            }
        }
    }
    apply_managed_service_bindings(
        &mut linked_service_vars,
        &linked_service_vars_by_type,
        service_template,
        project_id,
        environment_id,
    )?;
    merge_environment_variable_layers(resolved, linked_service_vars, explicit_project_vars);
    Ok(())
}

/// Apply values owned by the deployment runtime after every tenant-controlled
/// layer has been resolved. These keys must behave identically for normal,
/// promoted, and rolled-back deployments.
pub(super) fn apply_deployment_owned_variables(
    resolved: &mut HashMap<String, String>,
    preset: Preset,
    deployment_slug: &str,
    exposed_port: Option<u32>,
) {
    let asset_prefix = format!("/_temps/assets/{deployment_slug}");
    if let Some(exposed_port) = exposed_port {
        resolved.insert("PORT".to_string(), exposed_port.to_string());
    }
    resolved.insert("TEMPS_ASSET_PREFIX".to_string(), asset_prefix.clone());
    if preset == Preset::NextJs {
        resolved.insert("NEXT_PUBLIC_TEMPS_ASSET_PREFIX".to_string(), asset_prefix);
    }
}

/// Give a deployment the secret it shares with the plugin host, should its
/// service be added as a plugin. The secret belongs to this deployment alone
/// (see `temps_core::plugin_secret`), and a value a tenant set under the same
/// name is replaced.
pub(super) fn apply_plugin_secret(
    resolved: &mut HashMap<String, String>,
    encryption: &EncryptionService,
    deployment_id: i32,
) {
    resolved.insert(
        temps_core::PLUGIN_SECRET_ENV.to_string(),
        temps_core::plugin_service_secret(encryption, deployment_id),
    );
}

/// What [`DeploymentEnvResolver::resolve`] gives a container. Carries secret
/// values: never log them.
#[derive(Debug, Clone, Default)]
pub struct ResolvedVariables {
    pub values: HashMap<String, String>,
    /// Which of them were marked secret.
    pub secrets: SecretVariables,
    /// What the deployment's log says about its Temps API token.
    pub token_notice: Option<&'static str>,
}

/// The variable a deployed app compares a cron call's `Authorization`
/// header with.
pub(crate) const CRON_SECRET_ENV: &str = "CRON_SECRET";

/// The secret the cron scheduler sends deployment `deployment_id`, as
/// lowercase hex.
///
/// Derived from this instance's encryption key and the deployment's id, like
/// the plugin secret but under a label of its own, so nothing is stored and
/// no other deployment can compute it. It is not a Temps API credential and
/// grants nothing on the API, and it does not depend on the project's
/// deployment token: deactivating, narrowing or deleting that token leaves
/// the app's crons authenticated. The scheduler sends the value recorded with
/// the variables the deployment was started with, so deployments made when
/// this was the deployment token keep getting theirs.
pub(crate) fn cron_secret(encryption: &EncryptionService, deployment_id: i32) -> String {
    hex::encode(encryption.derive_subkey(&format!("temps-cron-auth-v1:deployment:{deployment_id}")))
}

/// Give a deployment the secret its cron calls carry ([`cron_secret`]). Temps
/// sets it, so a value a tenant set under the same name is replaced.
pub(super) fn apply_cron_secret(
    resolved: &mut HashMap<String, String>,
    encryption: &EncryptionService,
    deployment_id: i32,
) {
    resolved.insert(
        CRON_SECRET_ENV.to_string(),
        cron_secret(encryption, deployment_id),
    );
}

/// Resolves the full environment-variable map for a `(project, environment,
/// deployment)`. Holds the six services the resolution needs; cheap to clone
/// (every field is an `Arc`).
#[derive(Clone)]
pub struct DeploymentEnvResolver {
    pub db: Arc<DatabaseConnection>,
    pub encryption_service: Arc<EncryptionService>,
    pub config_service: Arc<temps_config::ConfigService>,
    pub external_service_manager: Arc<temps_providers::ExternalServiceManager>,
    pub dsn_service: Arc<temps_error_tracking::DSNService>,
    pub deployment_token_service: Arc<DeploymentTokenService>,
    pub secrets_resolver: SecretsResolverSlot,
}

impl DeploymentEnvResolver {
    /// Gather every environment variable a container for this deployment should
    /// receive. Returns an error only when a linked external service fails to
    /// provide its runtime vars (a missing DB connection string must fail the
    /// deploy, not silently boot a broken container); Sentry/token failures are
    /// logged and skipped (optional instrumentation).
    ///
    /// IMPORTANT: If any external service fails to provide env vars, the entire
    /// deployment fails with a meaningful error — this prevents silent failures
    /// where containers would be missing critical configuration.
    pub async fn resolve(
        &self,
        project: &projects::Model,
        environment: &environments::Model,
        deployment: &deployments::Model,
    ) -> Result<ResolvedVariables, DeploymentEnvResolutionError> {
        use temps_entities::project_services;

        let mut env_vars_map = HashMap::new();
        let mut explicit_project_vars = HashMap::new();
        let mut secrets = SecretVariables::default();

        // Add default HOST environment variable
        // This ensures containers bind to all network interfaces (0.0.0.0)
        // which is required for external access via port mapping
        // Can be overridden by user-defined environment variables
        env_vars_map.insert("HOST".to_string(), "0.0.0.0".to_string());

        // 1. The project's own variables for this environment.
        let effective_variables =
            load_effective_environment_variables(self.db.as_ref(), project.id, environment).await?;

        for env_var in effective_variables.into_values() {
            let value = if env_var.is_encrypted {
                self.encryption_service
                    .decrypt_string(&env_var.value)
                    .map_err(|error| {
                        DeploymentEnvResolutionError::EnvironmentVariableDecryption {
                            project_id: project.id,
                            environment_id: environment.id,
                            variable_id: env_var.id,
                            key: env_var.key.clone(),
                            reason: error.to_string(),
                        }
                    })?
            } else {
                env_var.value
            };
            if env_var.is_secret {
                secrets.mark(env_var.key.clone(), value.clone());
            }
            explicit_project_vars.insert(env_var.key, value);
        }

        debug!(
            "📦 Loaded {} effective project environment variables",
            explicit_project_vars.len()
        );

        // 1b. Variables inherited from the project's group sit beneath the
        // project's own values (which win) and above linked-service defaults.
        let inherited = crate::services::group_env::inherited_group_env_vars(
            self.db.as_ref(),
            self.encryption_service.as_ref(),
            project.id,
            environment,
        )
        .await?;
        secrets.mark_inherited(&explicit_project_vars, &inherited);
        // Promotion and rollback run no build, so which values are public
        // is of no use here.
        crate::services::group_env::merge_inherited_beneath(&mut explicit_project_vars, inherited);

        // 2. Get runtime environment variables from external services
        // First, get all services linked to this project
        let project_services_list = project_services::Entity::find()
            .filter(project_services::Column::ProjectId.eq(project.id))
            .all(self.db.as_ref())
            .await
            .map_err(|source| DeploymentEnvResolutionError::LinkedServicesQuery {
                project_id: project.id,
                environment_id: environment.id,
                source,
            })?;

        debug!(
            "🔌 Found {} external services linked to project {}",
            project_services_list.len(),
            project.id
        );

        // Track failed services to provide detailed error messages
        let mut failed_services: Vec<(i32, String)> = Vec::new();
        let mut linked_service_vars: LinkedServiceVariables = BTreeMap::new();

        // Get runtime environment variables from each external service
        for project_service in project_services_list {
            debug!(
                "Fetching runtime env vars for service ID {} (project: {}, environment: {})",
                project_service.service_id, project.id, environment.id
            );

            let service = match self
                .external_service_manager
                .get_service(project_service.service_id)
                .await
            {
                Ok(service) => service,
                Err(error) => {
                    failed_services.push((project_service.service_id, error.to_string()));
                    continue;
                }
            };
            let service_type =
                temps_presets::templates::canonical_managed_service_type(&service.service_type);
            match self
                .external_service_manager
                .get_runtime_env_vars(project_service.service_id, project.id, environment.id)
                .await
            {
                Ok(service_env_vars) => {
                    debug!(
                        "Got {} env vars from service {}: {}",
                        service_env_vars.len(),
                        project_service.service_id,
                        service_env_vars
                            .keys()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                    linked_service_vars
                        .entry(service_type)
                        .or_default()
                        .push(service_env_vars);
                }
                Err(e) => {
                    // Collect the error - we'll fail the entire deployment if any service fails
                    let error_msg = format!("{}", e);
                    failed_services.push((project_service.service_id, error_msg));
                    tracing::error!(
                        "Failed to get runtime env vars for service {}: {}",
                        project_service.service_id,
                        e
                    );
                }
            }
        }

        // CRITICAL: If any external service failed, fail the entire deployment
        // This prevents silent failures where containers would be missing critical environment variables
        if !failed_services.is_empty() {
            let failure_details = failed_services
                .iter()
                .map(|(service_id, error)| format!("  • Service ID {}: {}", service_id, error))
                .collect::<Vec<_>>()
                .join("\n");

            return Err(DeploymentEnvResolutionError::LinkedServiceVariables {
                project_id: project.id,
                environment_id: environment.id,
                failures: format!("{} service(s):\n{failure_details}", failed_services.len()),
            });
        }

        merge_managed_service_environment(
            &mut env_vars_map,
            linked_service_vars,
            explicit_project_vars,
            project.service_template.as_ref(),
            project.id,
            environment.id,
        )?;

        // Secrets-manager bindings are operator-controlled and therefore
        // override linked-service defaults and explicit project variables.
        // Platform-owned values are injected after this layer and remain
        // authoritative. Resolution is fail-closed: a deployment must never
        // continue with silently missing secrets.
        let maybe_secrets_resolver = {
            let guard = self.secrets_resolver.read().await;
            guard.as_ref().cloned()
        };
        apply_secrets_manager_layer(
            &mut env_vars_map,
            &mut secrets,
            maybe_secrets_resolver,
            project.id,
            environment.id,
        )
        .await?;

        // 3. Get or create Sentry DSN for error tracking
        // Generate/fetch DSN for this project/environment combination
        // This ensures each environment has its own DSN for proper error isolation
        debug!(
            "🔑 Fetching or generating Sentry DSN for project {} environment {}",
            project.id, environment.id
        );

        // The DSN is reported to by the application and by browser SDKs it
        // ships, so it is built from the public ingress URL (ADR-051), which
        // defaults to the external URL.
        match self.config_service.get_public_ingress_url().await {
            Ok(base_url) => {
                match self
                    .dsn_service
                    .get_or_create_project_dsn(
                        project.id,
                        Some(environment.id),
                        None, // deployment_id is None - DSN is per environment, not per deployment
                        &base_url,
                    )
                    .await
                {
                    Ok(project_dsn) => {
                        debug!(
                            "Got DSN for project {} environment {}: {}",
                            project.id, environment.id, project_dsn.dsn
                        );
                        // Always add SENTRY_DSN for server-side usage. The app's
                        // server reports from inside its container: when the
                        // public URL would point it at itself, it reports to the
                        // internal URL. The browser variable below keeps the
                        // public one.
                        let server_dsn =
                            match self.config_service.workload_reporting_base_url().await {
                                Ok(server_base) if server_base != base_url => {
                                    temps_error_tracking::sentry::build_dsn(
                                        &server_base,
                                        &project_dsn.public_key,
                                        project.id,
                                    )
                                }
                                _ => project_dsn.dsn.clone(),
                            };
                        env_vars_map.insert("SENTRY_DSN".to_string(), server_dsn);

                        let sentry_tunnel =
                            format!("/api{}", temps_error_tracking::SENTRY_TUNNEL_ROUTE_PATH);
                        env_vars_map.insert("SENTRY_TUNNEL".to_string(), sentry_tunnel.clone());

                        // Add framework-specific public DSN env var based on preset.
                        // Each client bundler only exposes vars matching its own prefix
                        // convention to the browser bundle, so we mirror that mapping.
                        if let Some(public_var) = public_sentry_dsn_var(project.preset) {
                            env_vars_map.insert(public_var.to_string(), project_dsn.dsn);
                        }

                        // Add the same-origin tunnel path browser SDKs should pass as
                        // `Sentry.init({ tunnel })`. The value is a constant (not
                        // project-specific), but injecting it as an env var — rather
                        // than hardcoding it in every framework's setup snippet — means
                        // the path can change in one place (here) without touching
                        // deployed apps' source or docs.
                        if let Some(tunnel_var) = public_sentry_tunnel_var(project.preset) {
                            env_vars_map.insert(tunnel_var.to_string(), sentry_tunnel);
                        }
                    }
                    Err(e) => {
                        // Warn about Sentry DSN failure but don't fail the deployment
                        // Sentry is optional for monitoring, not required for app functionality
                        tracing::error!(
                            "Failed to get or create DSN for project {} environment {}: {}. \
                            Sentry DSN environment variables will NOT be included.",
                            project.id,
                            environment.id,
                            e
                        );
                    }
                }
            }
            Err(e) => {
                // Warn about external URL failure but don't fail the deployment
                // Sentry is optional for monitoring, not required for app functionality
                tracing::error!(
                    "Failed to get external URL from config: {}. \
                    Sentry DSN environment variables will NOT be included.",
                    e
                );
            }
        }

        apply_plugin_secret(&mut env_vars_map, &self.encryption_service, deployment.id);
        apply_cron_secret(&mut env_vars_map, &self.encryption_service, deployment.id);

        // 4. Get or create deployment token for API access
        // This provides TEMPS_API_URL and TEMPS_API_TOKEN environment variables
        // allowing deployed applications to access Temps APIs for:
        // - Enriching visitor data
        // - Sending emails
        // - Other platform features
        debug!(
            "🔑 Getting or creating deployment token for project {} environment {}",
            project.id, environment.id
        );

        // The external URL, or the internal URL when the external one is unset
        // or names the machine itself and would point the container at itself.
        let injected = match self.config_service.workload_api_base_url().await {
            Ok(base_url) => {
                // Set the API URL - this is always available
                env_vars_map.insert("TEMPS_API_URL".to_string(), format!("{}/api", base_url));

                let outcome = self
                    .deployment_token_service
                    .get_or_create_deployment_token(
                        project.id,
                        Some(environment.id),
                        Some(deployment.id),
                    )
                    .await;
                let mut injected =
                    insert_deployment_token(&mut env_vars_map, outcome, project.id, environment.id);
                let telemetry = telemetry_credential(
                    telemetry_token_for_deploy(
                        &self.deployment_token_service,
                        &injected,
                        project.id,
                        environment.id,
                    )
                    .await,
                    injected.otel_token.take(),
                    project.id,
                    environment.id,
                );
                injected.otel_token = telemetry.token;
                injected.notice = injected.notice.or(telemetry.notice);
                injected
            }
            Err(e) => {
                // Warn about external URL failure but don't fail the deployment
                tracing::warn!(
                    "Failed to get external URL from config: {}. \
                    TEMPS_API_URL and TEMPS_API_TOKEN environment variables will NOT be included.",
                    e
                );
                without_deployment_token(&env_vars_map)
            }
        };

        // 5. OpenTelemetry environment variables for automatic instrumentation
        // Standard OTel SDK env vars so deployed apps can send traces/metrics/logs
        // without any manual configuration. Authenticates with the environment's
        // telemetry token, which can do nothing else.
        // See: https://opentelemetry.io/docs/specs/otel/configuration/sdk-environment-variables/
        if let Some(api_url) = env_vars_map.get("TEMPS_API_URL").cloned() {
            env_vars_map.insert(
                "OTEL_EXPORTER_OTLP_ENDPOINT".to_string(),
                otlp_endpoint(&self.config_service, &api_url).await,
            );
            env_vars_map.insert(
                "OTEL_EXPORTER_OTLP_PROTOCOL".to_string(),
                "http/protobuf".to_string(),
            );

            // Always include the project slug so authentication failures retain
            // project context. Authorization is added when there is a
            // credential that may write telemetry.
            apply_otel_exporter_headers(
                &mut env_vars_map,
                &mut secrets,
                injected.otel_token.as_deref(),
                &project.slug,
            );

            env_vars_map.insert("OTEL_SERVICE_NAME".to_string(), project.name.clone());

            // Use commit SHA as service version when available
            if let Some(ref commit_sha) = deployment.commit_sha {
                env_vars_map
                    .entry("OTEL_SERVICE_VERSION".to_string())
                    .or_insert_with(|| commit_sha.clone());
            }

            debug!(
                "Set OTEL_EXPORTER_OTLP_ENDPOINT for project {} environment {}",
                project.id, environment.id
            );
        }

        // Release identity is a platform-provided default, but advanced users
        // may supply a semantic release name. Keep the explicit/secret value
        // when present, matching the normal Git and image planners.
        if let Some(ref commit_sha) = deployment.commit_sha {
            env_vars_map
                .entry("SENTRY_RELEASE".to_string())
                .or_insert_with(|| commit_sha.clone());
        }

        info!(
            "Gathered {} total environment variables for deployment: {}",
            env_vars_map.len(),
            env_vars_map.keys().cloned().collect::<Vec<_>>().join(", ")
        );
        Ok(ResolvedVariables {
            values: env_vars_map,
            secrets,
            token_notice: injected.notice,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;

    use async_trait::async_trait;
    use temps_core::SecretsManagerResolver;
    use temps_entities::preset::Preset;

    use super::super::credential_delivery::SecretVariables;
    use super::{
        apply_cron_secret, apply_deployment_owned_variables, apply_managed_service_bindings,
        apply_otel_exporter_headers, apply_secrets_manager_layer, cron_secret,
        insert_deployment_token, load_effective_environment_variables,
        merge_environment_variable_layers, merge_managed_service_environment,
        otel_exporter_headers, otlp_endpoint, select_effective_environment_variables,
        telemetry_credential, without_deployment_token, DeploymentEnvResolutionError,
        InjectedDeploymentToken, TelemetryCredential, CRON_SECRET_ENV, REFUSED_TELEMETRY_NOTICE,
        REFUSED_TOKEN_NOTICE, UNREADABLE_TOKEN_NOTICE,
    };
    use crate::services::deployment_token_service::{
        DeploymentTokenForDeploy, DeploymentTokenServiceError, IssuedDeploymentToken,
        WithheldDeploymentTokenReason,
    };
    use temps_core::{EncryptionError, EncryptionService};

    fn issued(can_write_telemetry: bool, can_upload_source_maps: bool) -> DeploymentTokenForDeploy {
        DeploymentTokenForDeploy::Issued(IssuedDeploymentToken {
            token: "dt_issued".to_string(),
            token_id: 3,
            can_write_telemetry,
            can_upload_source_maps,
        })
    }

    /// The issued token becomes TEMPS_API_TOKEN, never CRON_SECRET, the OTLP
    /// exporter's credential only when it may write telemetry, and the
    /// source-map upload's only with the permission for it.
    #[test]
    fn an_issued_deployment_token_is_injected_and_shared_only_as_its_grants_allow() {
        let mut env = HashMap::new();
        let injected = insert_deployment_token(&mut env, Ok(issued(true, true)), 1, 2);
        assert_eq!(injected.otel_token.as_deref(), Some("dt_issued"));
        assert!(injected.uploads_source_maps);
        assert_eq!(
            env.get("TEMPS_API_TOKEN").map(String::as_str),
            Some("dt_issued")
        );
        assert!(
            !env.contains_key("CRON_SECRET"),
            "the API token does not double as the cron secret"
        );

        let mut env = HashMap::new();
        let injected = insert_deployment_token(&mut env, Ok(issued(false, false)), 1, 2);
        assert_eq!(
            injected.otel_token, None,
            "a narrowed token is not handed to the exporter"
        );
        assert!(!injected.uploads_source_maps);
        assert_eq!(
            env.get("TEMPS_API_TOKEN").map(String::as_str),
            Some("dt_issued")
        );
        assert!(
            !otel_exporter_headers(injected.otel_token.as_deref(), None, "app")
                .contains("Authorization")
        );

        let injected = insert_deployment_token(&mut HashMap::new(), Ok(issued(true, false)), 1, 2);
        assert_eq!(injected.otel_token.as_deref(), Some("dt_issued"));
        assert!(!injected.uploads_source_maps);
    }

    fn not_issued() -> Vec<Result<DeploymentTokenForDeploy, DeploymentTokenServiceError>> {
        vec![
            Ok(DeploymentTokenForDeploy::Withheld {
                token_id: 3,
                reason: WithheldDeploymentTokenReason::Deactivated,
            }),
            Ok(DeploymentTokenForDeploy::Withheld {
                token_id: 3,
                reason: WithheldDeploymentTokenReason::Expired {
                    expires_at: chrono::Utc::now(),
                },
            }),
            Ok(DeploymentTokenForDeploy::TurnedOff),
            Err(DeploymentTokenServiceError::InternalServerError(
                "decrypt failed".to_string(),
            )),
        ]
    }

    /// The exporter sends with the telemetry token, not the API token. A
    /// telemetry token its owner deactivated is not replaced by the API token;
    /// one that is missing or could not be read is.
    #[test]
    fn the_exporter_uses_the_telemetry_token_and_respects_its_state() {
        let api = || Some("dt_api".to_string());
        assert_eq!(
            telemetry_credential(Ok(Some(issued(true, false))), api(), 1, 2)
                .token
                .as_deref(),
            Some("dt_issued")
        );
        assert_eq!(
            telemetry_credential(Ok(Some(issued(false, false))), api(), 1, 2).token,
            None
        );
        assert_eq!(
            telemetry_credential(
                Ok(Some(DeploymentTokenForDeploy::Withheld {
                    token_id: 3,
                    reason: WithheldDeploymentTokenReason::Deactivated,
                })),
                api(),
                1,
                2,
            ),
            TelemetryCredential {
                token: None,
                notice: None
            }
        );
        assert_eq!(telemetry_credential(Ok(None), api(), 1, 2).token, api());
        assert_eq!(
            telemetry_credential(
                Err(DeploymentTokenServiceError::InternalServerError(
                    "decrypt failed".to_string(),
                )),
                api(),
                1,
                2,
            )
            .token,
            api()
        );
    }

    /// An encryption key that does not fit leaves a deployment without telemetry
    /// when its project gives it no API token, and its log says so.
    #[test]
    fn telemetry_missing_for_the_encryption_key_is_said_in_the_deployments_log() {
        let refused = |fallback| {
            telemetry_credential(
                Err(DeploymentTokenServiceError::NotStored {
                    project_id: 1,
                    source: EncryptionError::KeyDoesNotFit,
                }),
                fallback,
                1,
                2,
            )
        };
        assert_eq!(
            refused(None),
            TelemetryCredential {
                token: None,
                notice: Some(REFUSED_TELEMETRY_NOTICE)
            }
        );
        let own = refused(Some("dt_own".to_string()));
        assert_eq!(own.token.as_deref(), Some("dt_own"));
        assert_eq!(own.notice, None);
    }

    /// #2410: a withheld token, or a failure, injects nothing.
    #[test]
    fn a_withheld_or_failed_deployment_token_injects_nothing() {
        for outcome in not_issued() {
            let mut env = HashMap::new();
            let withheld = matches!(outcome, Ok(DeploymentTokenForDeploy::Withheld { .. }));
            assert_eq!(
                insert_deployment_token(&mut env, outcome, 1, 2),
                InjectedDeploymentToken {
                    withheld,
                    ..InjectedDeploymentToken::default()
                }
            );
            assert!(env.is_empty(), "{env:?}");
        }
    }

    /// The deployment's log says why there is no token when nobody asked for that:
    /// the encryption key does not fit. A token of the project's own is no gap.
    #[test]
    fn a_token_missing_for_the_encryption_key_is_said_in_the_deployments_log() {
        let unreadable = || {
            Ok(DeploymentTokenForDeploy::Withheld {
                token_id: 3,
                reason: WithheldDeploymentTokenReason::Unreadable,
            })
        };
        let refused = |source| {
            Err(DeploymentTokenServiceError::NotStored {
                project_id: 1,
                source,
            })
        };
        let notice = |outcome| {
            let mut env = HashMap::new();
            let injected = insert_deployment_token(&mut env, outcome, 1, 2);
            assert!(env.is_empty(), "{env:?}");
            injected.notice
        };
        assert_eq!(notice(unreadable()), Some(UNREADABLE_TOKEN_NOTICE));
        for source in [
            EncryptionError::KeyDoesNotFit,
            EncryptionError::AnotherKeyIsOnRecord,
        ] {
            assert_eq!(notice(refused(source)), Some(REFUSED_TOKEN_NOTICE));
        }

        let mut env = HashMap::from([("TEMPS_API_TOKEN".to_string(), "dt_own".to_string())]);
        let injected = insert_deployment_token(&mut env, unreadable(), 1, 2);
        assert_eq!(injected.notice, None);
        assert_eq!(injected.otel_token.as_deref(), Some("dt_own"));
    }

    /// When the API address cannot be read, no token is injected, and a
    /// TEMPS_API_TOKEN the project set still authenticates the OTLP exporter.
    #[test]
    fn without_an_injected_token_the_projects_own_serves_otlp() {
        let env = HashMap::from([("TEMPS_API_TOKEN".to_string(), "dt_project_set".to_string())]);
        let fallback = without_deployment_token(&env);
        assert_eq!(fallback.otel_token.as_deref(), Some("dt_project_set"));
        assert!(!fallback.uploads_source_maps);
        assert!(
            otel_exporter_headers(fallback.otel_token.as_deref(), None, "app")
                .contains("Authorization=Bearer%20dt_project_set")
        );
        assert_eq!(
            without_deployment_token(&HashMap::new()),
            InjectedDeploymentToken::default()
        );
    }

    /// A TEMPS_API_TOKEN the project set itself is left in place and still
    /// authenticates the OTLP exporter when Temps provides none.
    #[test]
    fn a_projects_own_api_token_still_serves_otlp_when_none_is_injected() {
        for outcome in not_issued() {
            let mut env =
                HashMap::from([("TEMPS_API_TOKEN".to_string(), "dt_project_set".to_string())]);
            let injected = insert_deployment_token(&mut env, outcome, 1, 2);
            assert_eq!(injected.otel_token.as_deref(), Some("dt_project_set"));
            assert!(!injected.uploads_source_maps);
            assert_eq!(
                env.get("TEMPS_API_TOKEN").map(String::as_str),
                Some("dt_project_set")
            );
            assert!(!env.contains_key("CRON_SECRET"));
        }
    }

    /// #2585: a deployment's cron secret is its own, whatever happened to the
    /// project's deployment token, and replaces a value the project set.
    #[test]
    fn the_cron_secret_is_the_deployments_own_whatever_the_token() {
        let instance = EncryptionService::new(&"7a".repeat(32)).expect("a key");
        let mut outcomes = not_issued();
        outcomes.push(Ok(issued(true, true)));
        for outcome in outcomes {
            let mut env = HashMap::from([(
                CRON_SECRET_ENV.to_string(),
                "set by the project".to_string(),
            )]);
            insert_deployment_token(&mut env, outcome, 1, 2);
            apply_cron_secret(&mut env, &instance, 41);
            let secret = env.get(CRON_SECRET_ENV).expect("a cron secret");
            assert_eq!(secret, &cron_secret(&instance, 41));
            assert_eq!(secret.len(), 64);
            assert!(secret.bytes().all(|byte| byte.is_ascii_hexdigit()));
            assert_ne!(env.get("TEMPS_API_TOKEN"), Some(secret));
        }
        // Another deployment, or another instance, derives another one, and
        // it is not the plugin secret.
        assert_ne!(cron_secret(&instance, 41), cron_secret(&instance, 42));
        let other = EncryptionService::new(&"3c".repeat(32)).expect("a key");
        assert_ne!(cron_secret(&instance, 41), cron_secret(&other, 41));
        assert_ne!(
            cron_secret(&instance, 41),
            temps_core::plugin_service_secret(&instance, 41)
        );
    }

    fn keycloak_release_json() -> serde_json::Value {
        serde_json::to_value(temps_presets::templates::ServiceTemplateInstance::new(
            temps_presets::templates::SERVICE_TEMPLATE_SCHEMA_VERSION,
            temps_presets::templates::bundled_template_by_slug("keycloak")
                .expect("Keycloak service template must be bundled"),
        ))
        .expect("service release should serialize")
    }

    struct TestSecretsResolver {
        result: Result<HashMap<String, String>, String>,
    }

    #[async_trait]
    impl SecretsManagerResolver for TestSecretsResolver {
        async fn resolve_secrets_for_deployment(
            &self,
            _project_id: i32,
            _environment_id: i32,
        ) -> Result<HashMap<String, String>, Box<dyn std::error::Error + Send + Sync>> {
            self.result
                .clone()
                .map_err(|reason| std::io::Error::other(reason).into())
        }
    }

    #[test]
    fn explicit_project_vars_override_linked_service_defaults() {
        let mut resolved = HashMap::from([("HOST".to_string(), "0.0.0.0".to_string())]);
        let linked_service_vars = HashMap::from([
            (
                "POSTGRES_URL".to_string(),
                "postgresql://linked-database/app".to_string(),
            ),
            ("POSTGRES_HOST".to_string(), "linked-database".to_string()),
        ]);
        let explicit_project_vars = HashMap::from([(
            "POSTGRES_URL".to_string(),
            "postgresql://user-selected-database/app".to_string(),
        )]);

        merge_environment_variable_layers(
            &mut resolved,
            linked_service_vars,
            explicit_project_vars,
        );

        assert_eq!(
            resolved.get("POSTGRES_URL").map(String::as_str),
            Some("postgresql://user-selected-database/app")
        );
        assert_eq!(
            resolved.get("POSTGRES_HOST").map(String::as_str),
            Some("linked-database")
        );
        assert_eq!(resolved.get("HOST").map(String::as_str), Some("0.0.0.0"));
    }

    #[test]
    fn environment_variable_selection_includes_globals_and_prefers_current_scope() {
        let now = chrono::Utc::now();
        let variable = |id: i32, key: &str, value: &str, environment_id: Option<i32>| {
            temps_entities::env_vars::Model {
                id,
                project_id: 7,
                environment_id,
                key: key.to_string(),
                value: value.to_string(),
                created_at: now,
                updated_at: now,
                include_in_preview: false,
                is_encrypted: false,
                is_secret: false,
                secret_suggestion_dismissed_at: None,
            }
        };
        let variables = vec![
            variable(1, "GLOBAL_ONLY", "global", None),
            variable(2, "SHARED", "global-fallback", None),
            variable(3, "SHARED", "production", None),
            variable(4, "LEGACY_DIRECT", "legacy", Some(20)),
            variable(5, "PREVIEW_ONLY", "preview", None),
        ];
        let links = vec![
            temps_entities::env_var_environments::Model {
                id: 1,
                env_var_id: 3,
                environment_id: 20,
                created_at: now,
            },
            temps_entities::env_var_environments::Model {
                id: 2,
                env_var_id: 5,
                environment_id: 21,
                created_at: now,
            },
        ];

        let selected = select_effective_environment_variables(variables, &links, 20, false);

        assert_eq!(selected["GLOBAL_ONLY"].value, "global");
        assert_eq!(selected["SHARED"].value, "production");
        assert_eq!(selected["LEGACY_DIRECT"].value, "legacy");
        assert!(!selected.contains_key("PREVIEW_ONLY"));
    }

    /// Read in two queries, a staging-only secret deleted between them would
    /// come back without its link, and so look project-wide.
    #[tokio::test]
    async fn variables_and_their_links_are_read_in_one_query() {
        let now = chrono::Utc::now();
        let staging_secret = temps_entities::env_vars::Model {
            id: 1,
            project_id: 7,
            environment_id: None,
            key: "STAGING_SECRET".to_string(),
            value: "secret".to_string(),
            created_at: now,
            updated_at: now,
            include_in_preview: false,
            is_encrypted: false,
            is_secret: true,
            secret_suggestion_dismissed_at: None,
        };
        let staging_link = temps_entities::env_var_environments::Model {
            id: 1,
            env_var_id: 1,
            environment_id: 21,
            created_at: now,
        };
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![(staging_secret, staging_link)]])
            .into_connection();
        let production = crate::test_utils::environment_row(20, 7, "production");

        let selected = load_effective_environment_variables(&db, 7, &production)
            .await
            .expect("one query is enough");

        assert!(selected.is_empty(), "{:?}", selected.keys());
        assert_eq!(db.into_transaction_log().len(), 1);
    }

    #[test]
    fn preview_environment_excludes_global_values_without_explicit_opt_in() {
        let now = chrono::Utc::now();
        let variable =
            |id: i32, key: &str, include_in_preview: bool| temps_entities::env_vars::Model {
                id,
                project_id: 7,
                environment_id: None,
                key: key.to_string(),
                value: "value".to_string(),
                created_at: now,
                updated_at: now,
                include_in_preview,
                is_encrypted: false,
                is_secret: key == "PRODUCTION_SECRET",
                secret_suggestion_dismissed_at: None,
            };

        let selected = select_effective_environment_variables(
            vec![
                variable(1, "PRODUCTION_SECRET", false),
                variable(2, "PREVIEW_ALLOWED", true),
            ],
            &[],
            21,
            true,
        );

        assert!(!selected.contains_key("PRODUCTION_SECRET"));
        assert_eq!(selected["PREVIEW_ALLOWED"].value, "value");
    }

    #[test]
    fn preview_opt_in_inherits_production_linked_variable_and_prefers_preview_override() {
        let now = chrono::Utc::now();
        let variable =
            |id: i32, value: &str, include_in_preview: bool| temps_entities::env_vars::Model {
                id,
                project_id: 7,
                environment_id: None,
                key: "DATABASE_URL".to_string(),
                value: value.to_string(),
                created_at: now,
                updated_at: now,
                include_in_preview,
                is_encrypted: false,
                is_secret: true,
                secret_suggestion_dismissed_at: None,
            };
        let production_link = temps_entities::env_var_environments::Model {
            id: 1,
            env_var_id: 1,
            environment_id: 20,
            created_at: now,
        };
        let preview_link = temps_entities::env_var_environments::Model {
            id: 2,
            env_var_id: 2,
            environment_id: 21,
            created_at: now,
        };

        let inherited = select_effective_environment_variables(
            vec![variable(1, "production", true)],
            std::slice::from_ref(&production_link),
            22,
            true,
        );
        assert_eq!(inherited["DATABASE_URL"].value, "production");

        let excluded = select_effective_environment_variables(
            vec![variable(1, "production", false)],
            std::slice::from_ref(&production_link),
            22,
            true,
        );
        assert!(!excluded.contains_key("DATABASE_URL"));

        let overridden = select_effective_environment_variables(
            vec![
                variable(1, "production", true),
                variable(2, "preview", false),
            ],
            &[production_link, preview_link],
            21,
            true,
        );
        assert_eq!(overridden["DATABASE_URL"].value, "preview");
    }

    #[test]
    fn keycloak_aliases_are_derived_from_managed_postgres() {
        let linked = HashMap::from([
            ("POSTGRES_HOST".to_string(), "postgres-12".to_string()),
            ("POSTGRES_PORT".to_string(), "5432".to_string()),
            ("POSTGRES_DB".to_string(), "keycloak".to_string()),
            ("POSTGRES_USER".to_string(), "temps".to_string()),
            ("POSTGRES_PASSWORD".to_string(), "secret".to_string()),
        ]);

        let mut resolved = HashMap::new();
        let service_template = keycloak_release_json();
        merge_managed_service_environment(
            &mut resolved,
            BTreeMap::from([
                ("postgres".to_string(), vec![linked]),
                (
                    "redis".to_string(),
                    vec![HashMap::from([(
                        "POSTGRES_HOST".to_string(),
                        "wrong-provider".to_string(),
                    )])],
                ),
            ]),
            HashMap::new(),
            Some(&service_template),
            4,
            8,
        )
        .expect("the reviewed Keycloak bindings should resolve");

        assert_eq!(
            resolved.get("KC_DB_URL_HOST"),
            Some(&"postgres-12".to_string())
        );
        assert_eq!(resolved.get("KC_DB_URL_PORT"), Some(&"5432".to_string()));
        assert_eq!(
            resolved.get("KC_DB_URL_DATABASE"),
            Some(&"keycloak".to_string())
        );
        assert_eq!(resolved.get("KC_DB_USERNAME"), Some(&"temps".to_string()));
        assert_eq!(resolved.get("KC_DB_PASSWORD"), Some(&"secret".to_string()));
    }

    #[test]
    fn managed_service_binding_type_lookup_is_case_insensitive() {
        let linked = HashMap::from([
            ("POSTGRES_HOST".to_string(), "postgres-12".to_string()),
            ("POSTGRES_PORT".to_string(), "5432".to_string()),
            ("POSTGRES_DB".to_string(), "keycloak".to_string()),
            ("POSTGRES_USER".to_string(), "temps".to_string()),
            ("POSTGRES_PASSWORD".to_string(), "secret".to_string()),
        ]);
        let mut instance = serde_json::from_value::<
            temps_presets::templates::ServiceTemplateInstance,
        >(keycloak_release_json())
        .expect("valid Keycloak service instance");
        let bindings = instance.template.services[0]
            .database_bindings
            .remove("postgres")
            .expect("Keycloak PostgreSQL bindings");
        instance.template.services[0]
            .database_bindings
            .insert("Postgres".to_string(), bindings);

        let mut resolved = HashMap::new();
        merge_managed_service_environment(
            &mut resolved,
            BTreeMap::from([("postgres".to_string(), vec![linked])]),
            HashMap::new(),
            Some(&serde_json::to_value(instance).expect("serialize service instance")),
            4,
            8,
        )
        .expect("service binding type matching must be case insensitive");

        assert_eq!(
            resolved.get("KC_DB_URL_HOST"),
            Some(&"postgres-12".to_string())
        );
    }

    #[test]
    fn each_service_of_an_app_gets_its_own_bindings() {
        let template: temps_presets::templates::ProjectTemplate = yaml_serde::from_str(
            r#"
slug: secrets-manager
name: Secrets manager
version: 1.0.0
kind: app
git:
  url: https://github.com/example/secrets.git
  ref: v1.2.3
databases: [postgres]
services:
  - name: backend
    preset: dockerfile
    directory: backend
    database_bindings:
      postgres:
        DB_CONNECTION_URI: POSTGRES_URL
  - name: frontend
    preset: vite
    directory: frontend
"#,
        )
        .expect("multi-service template");
        let release = temps_presets::templates::ServiceTemplateInstance::new(
            temps_presets::templates::SERVICE_TEMPLATE_SCHEMA_VERSION,
            template,
        );
        let linked = HashMap::from([(
            "POSTGRES_URL".to_string(),
            "postgres://db/secrets".to_string(),
        )]);
        let resolve = |service: &str| {
            let mut resolved = HashMap::new();
            merge_managed_service_environment(
                &mut resolved,
                BTreeMap::from([("postgres".to_string(), vec![linked.clone()])]),
                HashMap::new(),
                Some(
                    &serde_json::to_value(release.clone().for_service(service))
                        .expect("serialize release"),
                ),
                4,
                8,
            )
            .expect("bindings resolve");
            resolved
        };

        assert_eq!(
            resolve("backend")
                .get("DB_CONNECTION_URI")
                .map(String::as_str),
            Some("postgres://db/secrets")
        );
        assert!(!resolve("frontend").contains_key("DB_CONNECTION_URI"));
    }

    #[test]
    fn missing_required_managed_binding_fails_with_context() {
        let mut linked = HashMap::new();
        let linked_by_type = BTreeMap::from([("postgres".to_string(), vec![linked.clone()])]);
        let service_template = keycloak_release_json();
        let error = apply_managed_service_bindings(
            &mut linked,
            &linked_by_type,
            Some(&service_template),
            4,
            8,
        )
        .expect_err("missing managed PostgreSQL values must fail closed");

        assert!(matches!(
            error,
            DeploymentEnvResolutionError::ManagedServiceBindingMissing {
                project_id: 4,
                environment_id: 8,
                ..
            }
        ));
    }

    #[test]
    fn duplicate_managed_service_type_is_only_ambiguous_for_template_binding() {
        let postgres_candidates = vec![
            HashMap::from([("POSTGRES_HOST".to_string(), "postgres-a".to_string())]),
            HashMap::from([("POSTGRES_HOST".to_string(), "postgres-b".to_string())]),
        ];
        let service_template = keycloak_release_json();
        let error = merge_managed_service_environment(
            &mut HashMap::new(),
            BTreeMap::from([("postgres".to_string(), postgres_candidates)]),
            HashMap::new(),
            Some(&service_template),
            4,
            8,
        )
        .expect_err("a template binding must identify exactly one provider");

        assert!(matches!(
            error,
            DeploymentEnvResolutionError::ManagedServiceTypeAmbiguous {
                project_id: 4,
                environment_id: 8,
                count: 2,
                ..
            }
        ));
    }

    #[test]
    fn ordinary_projects_can_still_receive_multiple_services_of_the_same_type() {
        let mut resolved = HashMap::new();
        merge_managed_service_environment(
            &mut resolved,
            BTreeMap::from([(
                "postgres".to_string(),
                vec![
                    HashMap::from([("DATABASE_A".to_string(), "postgres-a".to_string())]),
                    HashMap::from([("DATABASE_B".to_string(), "postgres-b".to_string())]),
                ],
            )]),
            HashMap::new(),
            None,
            4,
            8,
        )
        .expect("projects without template bindings are not ambiguous");

        assert_eq!(resolved.get("DATABASE_A"), Some(&"postgres-a".to_string()));
        assert_eq!(resolved.get("DATABASE_B"), Some(&"postgres-b".to_string()));
    }

    #[test]
    fn each_deployment_is_given_its_own_plugin_secret() {
        let encryption = temps_core::EncryptionService::new(&"7a".repeat(32)).expect("a key");
        let mut approved = HashMap::from([(
            "TEMPS_PLUGIN_SECRET".to_string(),
            "set-by-the-tenant".to_string(),
        )]);
        let mut update = HashMap::new();

        super::apply_plugin_secret(&mut approved, &encryption, 41);
        super::apply_plugin_secret(&mut update, &encryption, 42);

        assert_eq!(
            approved.get("TEMPS_PLUGIN_SECRET"),
            Some(&temps_core::plugin_service_secret(&encryption, 41))
        );
        assert_ne!(
            approved.get("TEMPS_PLUGIN_SECRET"),
            update.get("TEMPS_PLUGIN_SECRET"),
            "a new build does not hold the secret of the one before it"
        );
    }

    #[test]
    fn platform_managed_vars_still_override_explicit_project_vars() {
        let mut resolved = HashMap::new();
        let explicit_project_vars = HashMap::from([(
            "SENTRY_DSN".to_string(),
            "https://user-defined.example/1".to_string(),
        )]);

        merge_environment_variable_layers(&mut resolved, HashMap::new(), explicit_project_vars);
        resolved.insert(
            "SENTRY_DSN".to_string(),
            "https://temps-managed.example/2".to_string(),
        );

        assert_eq!(
            resolved.get("SENTRY_DSN").map(String::as_str),
            Some("https://temps-managed.example/2")
        );
    }

    #[tokio::test]
    async fn secrets_manager_values_override_tenant_layers() {
        let mut resolved = HashMap::from([("DATABASE_URL".to_string(), "tenant".to_string())]);
        let resolver = Arc::new(TestSecretsResolver {
            result: Ok(HashMap::from([
                ("DATABASE_URL".to_string(), "secret".to_string()),
                ("API_KEY".to_string(), "managed".to_string()),
            ])),
        });

        let mut secrets = SecretVariables::default();
        apply_secrets_manager_layer(&mut resolved, &mut secrets, Some(resolver), 41, 52)
            .await
            .expect("the test secrets resolver should succeed");
        // Everything a secrets manager supplies is a secret, whatever its name.
        assert_eq!(
            secrets.names_in(&resolved),
            ["API_KEY".to_string(), "DATABASE_URL".to_string()].into()
        );

        assert_eq!(
            resolved.get("DATABASE_URL").map(String::as_str),
            Some("secret")
        );
        assert_eq!(resolved.get("API_KEY").map(String::as_str), Some("managed"));
    }

    #[tokio::test]
    async fn secrets_manager_failure_is_typed_and_contextual() {
        let resolver = Arc::new(TestSecretsResolver {
            result: Err("provider unavailable".to_string()),
        });

        let error = apply_secrets_manager_layer(
            &mut HashMap::new(),
            &mut SecretVariables::default(),
            Some(resolver),
            41,
            52,
        )
        .await
        .expect_err("secret resolution must fail closed");

        assert!(matches!(
            error,
            DeploymentEnvResolutionError::SecretsManager {
                project_id: 41,
                environment_id: 52,
                ..
            }
        ));
        assert!(error.to_string().contains("provider unavailable"));
    }

    #[tokio::test]
    async fn missing_secrets_manager_is_a_no_op() {
        let mut resolved = HashMap::from([("DATABASE_URL".to_string(), "tenant".to_string())]);

        apply_secrets_manager_layer(&mut resolved, &mut SecretVariables::default(), None, 41, 52)
            .await
            .expect("an unconfigured optional secrets manager should be a no-op");

        assert_eq!(
            resolved.get("DATABASE_URL").map(String::as_str),
            Some("tenant")
        );
    }

    #[test]
    fn deployment_owned_vars_override_tenant_layers() {
        let mut resolved = HashMap::from([
            ("PORT".to_string(), "9999".to_string()),
            (
                "TEMPS_ASSET_PREFIX".to_string(),
                "/tenant-controlled".to_string(),
            ),
            (
                "NEXT_PUBLIC_TEMPS_ASSET_PREFIX".to_string(),
                "/tenant-controlled".to_string(),
            ),
        ]);

        apply_deployment_owned_variables(&mut resolved, Preset::NextJs, "deploy-abc", Some(3000));

        assert_eq!(resolved.get("PORT").map(String::as_str), Some("3000"));
        assert_eq!(
            resolved.get("TEMPS_ASSET_PREFIX").map(String::as_str),
            Some("/_temps/assets/deploy-abc")
        );
        assert_eq!(
            resolved
                .get("NEXT_PUBLIC_TEMPS_ASSET_PREFIX")
                .map(String::as_str),
            Some("/_temps/assets/deploy-abc")
        );
    }

    #[test]
    fn compose_deployments_do_not_receive_a_global_port() {
        let mut resolved = HashMap::from([("PORT".to_string(), "service-owned".to_string())]);

        apply_deployment_owned_variables(
            &mut resolved,
            Preset::DockerCompose,
            "deploy-compose",
            None,
        );

        assert_eq!(
            resolved.get("PORT").map(String::as_str),
            Some("service-owned")
        );
        assert_eq!(
            resolved.get("TEMPS_ASSET_PREFIX").map(String::as_str),
            Some("/_temps/assets/deploy-compose")
        );
    }

    /// Telemetry follows the public ingress URL: the external URL can be a
    /// private address for operators that no container can connect to.
    #[tokio::test]
    async fn the_otlp_endpoint_is_on_the_public_ingress_when_one_is_set() {
        let config = |db: sea_orm::MockDatabase| {
            let server = temps_config::ServerConfig::new(
                "127.0.0.1:3000".to_string(),
                "postgres://localhost/test".to_string(),
                None,
                None,
            )
            .expect("server config");
            temps_config::ConfigService::new(Arc::new(server), Arc::new(db.into_connection()))
        };
        let mock = || sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres);
        let console = "https://console.internal.example:8443";
        let endpoint = async |data: serde_json::Value| {
            let now = chrono::Utc::now();
            let row = temps_entities::settings::Model {
                id: 1,
                data,
                created_at: now,
                updated_at: now,
            };
            let config = config(mock().append_query_results([vec![row]]));
            otlp_endpoint(&config, &format!("{console}/api")).await
        };
        assert_eq!(
            endpoint(serde_json::json!({
                "external_url": console,
                "public_ingress_url": "https://hooks.example.com",
            }))
            .await,
            "https://hooks.example.com/api/otel"
        );
        assert_eq!(
            endpoint(serde_json::json!({ "external_url": console })).await,
            format!("{console}/api/otel")
        );

        // Unreadable settings: the API address the deployment already has.
        let config =
            config(mock().append_query_errors([sea_orm::DbErr::Custom("gone".to_string())]));
        assert_eq!(
            otlp_endpoint(&config, &format!("{console}/api")).await,
            format!("{console}/api/otel")
        );
    }

    #[test]
    fn otel_headers_include_encoded_token_and_project_slug() {
        assert_eq!(
            otel_exporter_headers(Some("dt_example"), None, "example-project"),
            "Authorization=Bearer%20dt_example,X-Temps-Project-Slug-Hex=6578616d706c652d70726f6a656374"
        );
    }

    #[test]
    fn otel_headers_preserve_project_slug_without_token() {
        assert_eq!(
            otel_exporter_headers(None, None, "example-project"),
            "X-Temps-Project-Slug-Hex=6578616d706c652d70726f6a656374"
        );
    }

    #[test]
    fn otel_headers_hex_encode_unicode_and_delimiters_in_project_slug() {
        assert_eq!(
            otel_exporter_headers(None, None, "café,slug=value"),
            "X-Temps-Project-Slug-Hex=636166c3a92c736c75673d76616c7565"
        );
    }

    #[test]
    fn otel_headers_preserve_manual_auth_when_platform_token_is_missing() {
        assert_eq!(
            otel_exporter_headers(
                None,
                Some("Authorization=Bearer%20manual-token"),
                "example-project"
            ),
            "Authorization=Bearer%20manual-token,X-Temps-Project-Slug-Hex=6578616d706c652d70726f6a656374"
        );
    }

    /// The headers a container gets when the project set `headers`, marked
    /// secret or not, delivered as `file` delivery does.
    fn delivered_headers(
        headers: Option<(&str, bool)>,
        token: Option<&str>,
    ) -> temps_workload_env::Delivered {
        let mut values = HashMap::new();
        let mut secrets = SecretVariables::default();
        if let Some((headers, is_secret)) = headers {
            values.insert(
                "OTEL_EXPORTER_OTLP_HEADERS".to_string(),
                headers.to_string(),
            );
            if is_secret {
                secrets.mark("OTEL_EXPORTER_OTLP_HEADERS", headers);
            }
        }
        if let Some(token) = token {
            values.insert("TEMPS_API_TOKEN".to_string(), token.to_string());
        }
        apply_otel_exporter_headers(&mut values, &mut secrets, token, "example-project");
        let secret_names = secrets.names_in(&values);
        super::super::credential_delivery::deliver(
            temps_workload_env::CredentialDelivery::File,
            values,
            HashMap::new(),
            &secret_names,
        )
        .expect("file delivery")
    }

    #[test]
    fn marked_otel_headers_stay_secret_once_the_project_header_is_added() {
        let delivered =
            delivered_headers(Some(("Authorization=Bearer%20manual-token", true)), None);
        assert_eq!(
            delivered.secret_files["OTEL_EXPORTER_OTLP_HEADERS"],
            "Authorization=Bearer%20manual-token,X-Temps-Project-Slug-Hex=6578616d706c652d70726f6a656374"
        );
        assert!(!delivered.env.contains_key("OTEL_EXPORTER_OTLP_HEADERS"));
        assert!(!delivered.env.values().any(|v| v.contains("manual-token")));
    }

    #[test]
    fn otel_headers_built_from_a_token_are_secret_however_it_is_encoded() {
        // A token the project set itself may need percent-encoding.
        for token in ["dt_0123456789abcdef", "own+token/0123456789==", "short"] {
            let delivered = delivered_headers(None, Some(token));
            assert!(
                delivered.secret_files["OTEL_EXPORTER_OTLP_HEADERS"]
                    .contains(&*urlencoding::encode(token)),
                "{token}"
            );
            assert!(!delivered.env.contains_key("OTEL_EXPORTER_OTLP_HEADERS"));
        }
    }

    #[test]
    fn otel_headers_nobody_marked_and_the_project_header_alone_stay_variables() {
        let unmarked = delivered_headers(Some(("x-tenant=example", false)), None);
        assert_eq!(
            unmarked.env["OTEL_EXPORTER_OTLP_HEADERS"],
            "x-tenant=example,X-Temps-Project-Slug-Hex=6578616d706c652d70726f6a656374"
        );
        let alone = delivered_headers(None, None);
        assert_eq!(
            alone.env["OTEL_EXPORTER_OTLP_HEADERS"],
            "X-Temps-Project-Slug-Hex=6578616d706c652d70726f6a656374"
        );
        assert!(unmarked.secret_files.is_empty() && alone.secret_files.is_empty());
    }

    // ── Group-layer merge-precedence tests (ADR 050) ───────────────────────
    //
    // Precedence from lowest to highest:
    //   linked-service defaults < group vars < project vars < platform-owned
    //
    // `merge_environment_variable_layers` merges linked_service_vars first
    // (lowest), then project vars (already include group vars merged with
    // or_insert, so project wins over group). Platform-owned values are
    // inserted last by the caller.

    #[test]
    fn service_var_overrides_group_var_with_same_key() {
        // Simulate: group provides DATABASE_URL, project also sets DATABASE_URL
        // → project must win (or_insert semantics: group is applied with
        //   or_insert so that project's existing entry is kept).
        let group_database_url = "postgres://group-host/db".to_string();
        let project_database_url = "postgres://project-host/db".to_string();

        // Start with group var as if group layer was applied first.
        let mut project_vars: HashMap<String, String> =
            HashMap::from([("DATABASE_URL".to_string(), project_database_url.clone())]);

        // Group applies via or_insert: existing project key is kept.
        project_vars
            .entry("DATABASE_URL".to_string())
            .or_insert(group_database_url);

        assert_eq!(
            project_vars.get("DATABASE_URL").map(String::as_str),
            Some(project_database_url.as_str()),
            "project var must win over group var with same key"
        );
    }

    #[test]
    fn group_var_fills_key_absent_from_project() {
        // Group provides a key the project didn't set → group var should appear.
        let group_redis_url = "redis://group-host:6379".to_string();
        let mut project_vars: HashMap<String, String> = HashMap::new();

        project_vars
            .entry("REDIS_URL".to_string())
            .or_insert(group_redis_url.clone());

        assert_eq!(
            project_vars.get("REDIS_URL").map(String::as_str),
            Some(group_redis_url.as_str()),
            "group var must reach the project when the project didn't set it"
        );
    }

    #[test]
    fn group_var_overrides_linked_service_default() {
        // Merge order: linked-service defaults < group/project vars.
        // merge_environment_variable_layers:
        //   resolved.extend(linked_service_vars)  — linked-service defaults
        //   resolved.extend(explicit_project_vars) — group + project (project wins)
        let linked_service_default = "redis://linked-service/0".to_string();
        let group_value = "redis://group-override/0".to_string();

        let linked_service_vars =
            HashMap::from([("REDIS_URL".to_string(), linked_service_default)]);
        // Project vars contain the group value (or_insert kept it because
        // project didn't override it).
        let mut explicit_project_vars: HashMap<String, String> = HashMap::new();
        explicit_project_vars
            .entry("REDIS_URL".to_string())
            .or_insert(group_value.clone());

        let mut resolved = HashMap::new();
        merge_environment_variable_layers(
            &mut resolved,
            linked_service_vars,
            explicit_project_vars,
        );

        assert_eq!(
            resolved.get("REDIS_URL").map(String::as_str),
            Some(group_value.as_str()),
            "group var must override linked-service default"
        );
    }

    #[test]
    fn platform_owned_var_overrides_group_and_project() {
        // Platform-owned vars (e.g. PORT) are written last via
        // apply_deployment_owned_variables, which uses direct insert (not
        // or_insert), so they always win.
        let group_port = "9000".to_string();
        let platform_port = "3000".to_string();

        let mut explicit_project_vars: HashMap<String, String> = HashMap::new();
        // Group sets PORT.
        explicit_project_vars
            .entry("PORT".to_string())
            .or_insert(group_port);

        let mut resolved = HashMap::new();
        merge_environment_variable_layers(&mut resolved, HashMap::new(), explicit_project_vars);
        // Platform writes over it.
        resolved.insert("PORT".to_string(), platform_port.clone());

        assert_eq!(
            resolved.get("PORT").map(String::as_str),
            Some(platform_port.as_str()),
            "platform-owned PORT must override group var"
        );
    }

    #[test]
    fn host_can_be_overridden_by_project_var() {
        // HOST is not in the platform-owned set (apply_deployment_owned_variables
        // sets PORT and a few others, but not HOST), so a project-level HOST
        // variable must survive the merge.
        let project_host = "0.0.0.0".to_string();
        let explicit_project_vars = HashMap::from([("HOST".to_string(), project_host.clone())]);

        let mut resolved = HashMap::new();
        merge_environment_variable_layers(&mut resolved, HashMap::new(), explicit_project_vars);

        assert_eq!(
            resolved.get("HOST").map(String::as_str),
            Some(project_host.as_str()),
            "project-level HOST must reach the deployment"
        );
    }
}
