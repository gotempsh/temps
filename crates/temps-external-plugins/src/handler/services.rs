// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Plugins that run as Temps services: list them with how each is doing,
//! and make a deployed service a plugin.
use super::*;
use crate::manager::ServicePluginState;
use crate::service::ServicePluginView;
use crate::service_runtime::ServiceBinding;

/// Where the console lists plugins and adds one from a service.
const SETUP_PATH: &str = "/settings/plugins";

/// One plugin that runs as a Temps service.
#[derive(Debug, Serialize, ToSchema)]
pub struct ServicePluginResponse {
    /// The plugin's name, as its manifest declares it.
    pub name: String,
    /// Whether Temps is attached to the service's running container.
    pub state: ServicePluginState,
    /// Why the plugin is not running, when it is not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The service the plugin runs as. Absent once the service was deleted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment_name: Option<String>,
    /// Whether the service stops when idle and starts on the next request,
    /// so an unused plugin holds no memory.
    pub stops_when_idle: bool,
    /// The deployment Temps is attached to, while the plugin is running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<i32>,
    /// Who stands behind the plugin. A community plugin runs in its own
    /// container and is never given Temps's database or data directory.
    pub tier: crate::tier::PluginTier,
    /// The managed databases and stores linked to the plugin's service,
    /// where it keeps its own data. Empty when it has none.
    pub own_storage: Vec<String>,
    /// The deployment whose build an administrator approved. The plugin is
    /// pinned to it: Temps attaches to no other build of the service.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_deployment_id: Option<i32>,
    /// A build the service runs that is not the approved one. It waits for
    /// an administrator and is never applied on its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_update: Option<super::updates::PendingPluginUpdateResponse>,
    /// Since when an administrator has the plugin switched off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The user who switched it off, while that user exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_by: Option<i32>,
    /// The memory and CPU the plugin's container is limited to: the limits
    /// of the deployment its service runs. Absent before it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_limits: Option<PluginResourceLimitsResponse>,
    /// The image the plugin runs, when its service was deployed from an
    /// image: the reference that was approved. Absent for a service built
    /// from a repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = "registry.example.com/acme/reports:1.2.0")]
    pub image: Option<String>,
    /// The Docker image ID the plugin's image is: what a registry image
    /// resolved to when it was deployed, or what an image uploaded from a
    /// client was imported as (such a plugin has no `image`). This is the
    /// content that was approved; a tag moved to other content later does
    /// not change it. Absent when Temps did not record it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_id: Option<String>,
}

/// The limits a plugin's container runs with. They are the limits of its
/// service, changed in the service's settings and applied by a deployment.
#[derive(Debug, Serialize, ToSchema, PartialEq, Eq)]
pub struct PluginResourceLimitsResponse {
    /// The deployment these limits were applied to.
    pub deployment_id: i32,
    /// Megabytes of memory. Absent when memory is not capped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_limit_mb: Option<i32>,
    /// Microcores of CPU: 1,000,000 is one core. Absent when not capped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_limit_microcores: Option<i32>,
}

impl From<crate::service::PluginResourceLimits> for PluginResourceLimitsResponse {
    fn from(limits: crate::service::PluginResourceLimits) -> Self {
        Self {
            deployment_id: limits.deployment_id,
            memory_limit_mb: limits.memory_limit_mb,
            cpu_limit_microcores: limits.cpu_limit_microcores,
        }
    }
}

impl From<ServicePluginView> for ServicePluginResponse {
    fn from(view: ServicePluginView) -> Self {
        Self {
            name: view.name,
            state: view.state,
            detail: view.detail,
            project_id: view.binding.map(|binding| binding.project_id),
            environment_id: view.binding.map(|binding| binding.environment_id),
            service_name: view.service_name,
            service_slug: view.service_slug,
            environment_name: view.environment_name,
            stops_when_idle: view.stops_when_idle,
            deployment_id: view.deployment_id,
            tier: view.tier,
            own_storage: view.own_storage,
            pinned_deployment_id: view.pinned_deployment_id,
            pending_update: view.pending_update.map(Into::into),
            disabled_at: view.disabled_at,
            disabled_by: view.disabled_by,
            resource_limits: view.resource_limits.map(Into::into),
            image: view.image,
            image_id: view.image_id,
        }
    }
}

/// A plugin an earlier version installed as an executable. It does not run:
/// a plugin runs only as a Temps service.
#[derive(Debug, Serialize, ToSchema)]
pub struct RetiredPluginResponse {
    pub name: String,
    /// The version that was installed, when its record still says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Why it does not run and what to do about it.
    pub reason: String,
}

impl From<crate::retired::RetiredPlugin> for RetiredPluginResponse {
    fn from(plugin: crate::retired::RetiredPlugin) -> Self {
        Self {
            name: plugin.name,
            version: plugin.version,
            reason: crate::retired::RETIRED_REASON.to_string(),
        }
    }
}

/// Whether this server can run plugins as services, and the ones it runs.
#[derive(Debug, Serialize, ToSchema)]
pub struct PluginServicesResponse {
    /// Whether a service can be added as a plugin on this server.
    pub configured: bool,
    /// Why not, when it cannot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Where the console explains what is missing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup_path: Option<String>,
    /// One page of the plugins, ordered by name.
    pub plugins: Vec<ServicePluginResponse>,
    /// How many plugins match in all, across every page.
    pub total: u64,
    /// The page served, starting at 1.
    pub page: u64,
    /// The page size served: 20 unless asked for, at most 100.
    pub page_size: u64,
    /// Plugins installed as executables, which no longer run. Each stays
    /// listed, with the reason, until an administrator removes it.
    pub retired: Vec<RetiredPluginResponse>,
}

/// Which plugins to list, and which page of them.
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PluginServicesQuery {
    /// Page number, starting at 1 (default 1).
    #[param(example = 1, minimum = 1)]
    pub page: Option<u64>,
    /// Plugins per page (default 20, max 100).
    #[param(example = 20, minimum = 1, maximum = 100)]
    pub page_size: Option<u64>,
    /// Only the plugin with this name.
    pub name: Option<String>,
    /// Only the plugin that runs as this service.
    pub project_id: Option<i32>,
}

/// The service to set aside for a plugin.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReservePluginService {
    /// The service (project) a plugin's image is about to be deployed to.
    pub project_id: i32,
}

/// The service that is set aside for a plugin.
#[derive(Debug, Serialize, ToSchema)]
pub struct ReservedPluginServiceResponse {
    pub project_id: i32,
    /// What changed, and how it is undone.
    pub message: String,
}

/// The deployed service to add as a plugin.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AddServicePlugin {
    /// The service (project) the plugin runs as.
    pub project_id: i32,
    /// The environment of that service whose deployment is the plugin.
    pub environment_id: i32,
    /// The deployment that was looked at. When given, the service is added
    /// only if this is the deployment it runs; another one is refused with
    /// 409 and nothing is added.
    #[serde(default)]
    #[schema(nullable = false)]
    pub deployment_id: Option<i32>,
}

/// The plugin a service was added as.
#[derive(Debug, Serialize, ToSchema)]
pub struct AddedServicePluginResponse {
    pub name: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub project_id: i32,
    pub environment_id: i32,
}

#[derive(Serialize)]
struct ServicePluginAudit {
    context: temps_core::audit::AuditContext,
    #[serde(skip)]
    operation: &'static str,
    project_id: i32,
    environment_id: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<String>,
}

impl temps_core::audit::AuditOperation for ServicePluginAudit {
    fn operation_type(&self) -> String {
        self.operation.into()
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
        temps_core::serialize_audit_operation(self)
    }
}

/// One page of the plugins that run as services, ordered by name, and
/// whether one can be added here. `name` or `project_id` narrows the list to
/// one plugin, for a caller that follows a single one.
#[utoipa::path(
    tag = "External Plugins",
    get,
    path = "/x/plugins/services",
    operation_id = "get_plugin_services",
    params(PluginServicesQuery),
    responses(
        (status = 200, description = "Plugins that run as Temps services", body = PluginServicesResponse),
        (status = 401, description = "Unauthorized", body = temps_core::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::ProblemDetails),
        (status = 500, description = "The services plugins run as could not be read", body = temps_core::ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub(super) async fn get_plugin_services(
    RequireAuth(auth): RequireAuth,
    State(state): State<ExternalPluginsAppState>,
    axum::extract::Query(query): axum::extract::Query<PluginServicesQuery>,
) -> Result<Json<PluginServicesResponse>, Problem> {
    permission_guard!(auth, SystemAdmin);
    let configured = state.service.manager().can_run_services().await;
    let page = temps_core::pagination::PageQuery {
        page: query.page,
        page_size: query.page_size,
    };
    let filter = crate::service::ServicePluginFilter {
        name: query.name,
        project_id: query.project_id,
    };
    let (plugins, total) = state
        .service
        .service_plugins(&filter, page)
        .await
        .map_err(|error| service_problem(&error))?;
    let (page, page_size) = page.normalize();
    Ok(Json(PluginServicesResponse {
        configured,
        reason: (!configured)
            .then(|| crate::service_runtime::ServiceAttachError::Unavailable.public_reason()),
        setup_path: (!configured).then(|| SETUP_PATH.to_string()),
        plugins: plugins
            .into_iter()
            .map(ServicePluginResponse::from)
            .collect(),
        total,
        page,
        page_size,
        retired: state
            .service
            .manager()
            .retired_plugins()
            .await
            .into_iter()
            .map(RetiredPluginResponse::from)
            .collect(),
    }))
}

/// Set a service aside for a plugin, before a plugin's image is deployed to
/// it. From then on the API refuses the service's deployment tokens, as it
/// does once the service is a plugin, so the image never holds a token that
/// opens anything, not even between its first start and being added.
///
/// It stays that way until the plugin is removed, the service is given back
/// (`POST /x/plugins/services/release`) or the service is deleted.
/// Setting aside a service that already is takes nothing away and gives
/// nothing: it asks for no further verification.
#[utoipa::path(
    tag = "External Plugins",
    post,
    path = "/x/plugins/services/reserve",
    operation_id = "reserve_plugin_service",
    request_body = ReservePluginService,
    responses(
        (status = 200, description = "The service is set aside for a plugin", body = ReservedPluginServiceResponse),
        (status = 400, description = "Invalid request body", body = temps_core::ProblemDetails),
        (status = 401, description = "Unauthorized", body = temps_core::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::ProblemDetails),
        (status = 404, description = "The service does not exist", body = temps_core::ProblemDetails),
        (status = 415, description = "Request body is not JSON", body = temps_core::ProblemDetails),
        (status = 422, description = "Request body does not name a service", body = temps_core::ProblemDetails),
        (status = 500, description = "The service could not be read", body = temps_core::ProblemDetails),
        (status = 503, description = "The reservation could not be saved", body = temps_core::ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub(super) async fn reserve_plugin_service(
    RequireAuth(auth): RequireAuth,
    State(state): State<ExternalPluginsAppState>,
    Extension(metadata): Extension<temps_core::RequestMetadata>,
    request: Result<Json<ReservePluginService>, JsonRejection>,
) -> Result<Json<ReservedPluginServiceResponse>, Problem> {
    permission_guard!(auth, SystemAdmin);
    let Json(request) = request.map_err(|rejection| {
        temps_core::problemdetails::new(rejection.status())
            .with_title("Invalid Plugin Service Reservation")
            .with_detail(
                "Setting a service aside for a plugin requires an application/json body with \
                 the project_id of the service",
            )
    })?;
    let project_id = request.project_id;
    let audit = |operation: &'static str, failure: Option<String>| ServiceReservationAudit {
        context: audit_context(&auth, &metadata),
        operation,
        project_id,
        failure,
    };
    if let Err(error) = state
        .service
        .reserve_plugin_service(project_id, auth.user_id())
        .await
    {
        record_audit(
            &state,
            &audit(
                "EXTERNAL_PLUGIN_SERVICE_RESERVE_FAILED",
                Some(public_error_detail(&error)),
            ),
        )
        .await;
        return Err(service_problem(&error));
    }
    // The service is already set aside: a failed audit write is logged and
    // the call still succeeds.
    record_audit(&state, &audit("EXTERNAL_PLUGIN_SERVICE_RESERVED", None)).await;
    Ok(Json(ReservedPluginServiceResponse {
        project_id,
        message: format!(
            "Service {project_id} is set aside for a plugin: the API refuses its deployment tokens until the plugin is removed, the service is given back or the service is deleted"
        ),
    }))
}

/// Give back a service that was set aside for a plugin and did not become
/// one, for example because the plugin's image never became live. The API
/// takes the service's deployment tokens again.
///
/// A service that runs a plugin is refused with 409: removing the plugin is
/// what gives its service back. Giving back a service that was not set
/// aside changes nothing and says so.
#[utoipa::path(
    tag = "External Plugins",
    post,
    path = "/x/plugins/services/release",
    operation_id = "release_plugin_service",
    request_body = ReservePluginService,
    responses(
        (status = 200, description = "The service is not set aside for a plugin", body = ReservedPluginServiceResponse),
        (status = 400, description = "Invalid request body", body = temps_core::ProblemDetails),
        (status = 401, description = "Unauthorized", body = temps_core::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::ProblemDetails),
        (status = 409, description = "The service runs a plugin; remove the plugin instead", body = temps_core::ProblemDetails),
        (status = 415, description = "Request body is not JSON", body = temps_core::ProblemDetails),
        (status = 422, description = "Request body does not name a service", body = temps_core::ProblemDetails),
        (status = 503, description = "The service could not be given back", body = temps_core::ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub(super) async fn release_plugin_service(
    RequireAuth(auth): RequireAuth,
    State(state): State<ExternalPluginsAppState>,
    Extension(metadata): Extension<temps_core::RequestMetadata>,
    request: Result<Json<ReservePluginService>, JsonRejection>,
) -> Result<Json<ReservedPluginServiceResponse>, Problem> {
    permission_guard!(auth, SystemAdmin);
    let Json(request) = request.map_err(|rejection| {
        temps_core::problemdetails::new(rejection.status())
            .with_title("Invalid Plugin Service Release")
            .with_detail(
                "Giving back a service that was set aside for a plugin requires an \
                 application/json body with the project_id of the service",
            )
    })?;
    let project_id = request.project_id;
    let audit = |operation: &'static str, failure: Option<String>| ServiceReservationAudit {
        context: audit_context(&auth, &metadata),
        operation,
        project_id,
        failure,
    };
    let released = match state
        .service
        .release_plugin_service(project_id, auth.user_id())
        .await
    {
        Ok(released) => released,
        Err(error) => {
            record_audit(
                &state,
                &audit(
                    "EXTERNAL_PLUGIN_SERVICE_RELEASE_FAILED",
                    Some(public_error_detail(&error)),
                ),
            )
            .await;
            return Err(service_problem(&error));
        }
    };
    // Nothing was written for a service that was not set aside.
    if released {
        record_audit(&state, &audit("EXTERNAL_PLUGIN_SERVICE_RELEASED", None)).await;
    }
    Ok(Json(ReservedPluginServiceResponse {
        project_id,
        message: if released {
            format!(
                "Service {project_id} is no longer set aside for a plugin: the API takes its deployment tokens again"
            )
        } else {
            format!("Service {project_id} was not set aside for a plugin; nothing changed")
        },
    }))
}

#[derive(Serialize)]
struct ServiceReservationAudit {
    context: temps_core::audit::AuditContext,
    #[serde(skip)]
    operation: &'static str,
    project_id: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<String>,
}

impl temps_core::audit::AuditOperation for ServiceReservationAudit {
    fn operation_type(&self) -> String {
        self.operation.into()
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
        temps_core::serialize_audit_operation(self)
    }
}

/// Make a deployed service a plugin: Temps attaches to its running
/// container, reads its manifest and routes requests to it. The plugin
/// starts with no grants, and the service itself is not changed.
#[utoipa::path(
    tag = "External Plugins",
    post,
    path = "/x/plugins/services",
    operation_id = "add_service_plugin",
    request_body = AddServicePlugin,
    responses(
        (status = 201, description = "The service is now a plugin", body = AddedServicePluginResponse),
        (status = 400, description = "Invalid request body, or the service is not a plugin Temps accepts", body = temps_core::ProblemDetails),
        (status = 401, description = "Unauthorized", body = temps_core::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::ProblemDetails),
        (status = 404, description = "The service or environment does not exist", body = temps_core::ProblemDetails),
        (status = 409, description = "The service is stopped or not deployed, its plugin name is already installed, or it runs another deployment than the one named", body = temps_core::ProblemDetails),
        (status = 415, description = "Request body is not JSON", body = temps_core::ProblemDetails),
        (status = 422, description = "Request body does not name a service and an environment", body = temps_core::ProblemDetails),
        (status = 428, description = "Recent sensitive-action verification required", body = temps_core::ProblemDetails),
        (status = 500, description = "The plugin could not be recorded", body = temps_core::ProblemDetails),
        (status = 502, description = "The service did not answer as a plugin", body = temps_core::ProblemDetails),
        (status = 503, description = "Audit unavailable, or this server runs no services", body = temps_core::ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub(super) async fn add_service_plugin(
    RequireAuth(auth): RequireAuth,
    State(state): State<ExternalPluginsAppState>,
    Extension(metadata): Extension<temps_core::RequestMetadata>,
    request: Result<Json<AddServicePlugin>, JsonRejection>,
) -> Result<(StatusCode, Json<AddedServicePluginResponse>), Problem> {
    permission_guard!(auth, SystemAdmin);
    let Json(request) = request.map_err(|rejection| {
        temps_core::problemdetails::new(rejection.status())
            .with_title("Invalid Service Plugin Request")
            .with_detail(
                "Adding a service as a plugin requires an application/json body with the \
                 project_id of the service and the environment_id of the environment it runs in",
            )
    })?;
    let binding = ServiceBinding {
        project_id: request.project_id,
        environment_id: request.environment_id,
    };
    temps_auth::require_sensitive_action(
        state.sensitive_action_authorizer.as_ref(),
        &auth,
        temps_core::SensitiveAction::InstallExternalPlugin {
            name: binding.source_identity(),
        },
    )
    .await?;
    let context = audit_context(&auth, &metadata);
    let audit = |operation: &'static str,
                 plugin: Option<&PluginManifest>,
                 failure: Option<String>| ServicePluginAudit {
        context: context.clone(),
        operation,
        project_id: binding.project_id,
        environment_id: binding.environment_id,
        plugin: plugin.map(|manifest| manifest.name.clone()),
        version: plugin.map(|manifest| manifest.version.clone()),
        failure,
    };
    // Attaching lets the service's code act as a plugin, so the attempt is on
    // record before Temps connects to it.
    record_required_audit(
        &state,
        &audit("EXTERNAL_PLUGIN_SERVICE_ADD_REQUESTED", None, None),
    )
    .await?;
    let manifest = match state
        .service
        .add_service_plugin(binding, request.deployment_id)
        .await
    {
        Ok(manifest) => manifest,
        Err(error) => {
            record_audit(
                &state,
                &audit(
                    "EXTERNAL_PLUGIN_SERVICE_ADD_FAILED",
                    None,
                    Some(public_error_detail(&error)),
                ),
            )
            .await;
            return Err(service_problem(&error));
        }
    };
    record_audit(
        &state,
        &audit("EXTERNAL_PLUGIN_SERVICE_ADDED", Some(&manifest), None),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(AddedServicePluginResponse {
            name: manifest.name,
            version: manifest.version,
            display_name: manifest.display_name,
            project_id: binding.project_id,
            environment_id: binding.environment_id,
        }),
    ))
}

#[cfg(test)]
pub(super) mod tests;
