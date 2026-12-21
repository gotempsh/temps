// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Environment variables a service exposes to projects, previews and sandboxes.

use crate::externalsvc::{ServiceConfig, ServiceType};
use crate::services::*;
use crate::types::EnvironmentVariableInfo;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use std::collections::HashMap;
use temps_entities::{external_services, project_services, projects};
use tracing::{error, info, warn};

impl ExternalServiceManager {
    /// Build runtime environment variables for a cluster service.
    ///
    /// For cluster topology, the standard `ExternalService::get_runtime_env_vars()` returns
    /// empty because the cluster service doesn't have access to the database to look up
    /// member addresses. This method queries `service_members` and builds the multi-host
    /// connection string with `target_session_attrs=read-write` for automatic failover.
    ///
    /// Returns `None` if the service is not a cluster (caller should fall through to
    /// the standard `get_runtime_env_vars` path).
    async fn build_cluster_env_vars(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
    ) -> Result<Option<HashMap<String, String>>, ExternalServiceError> {
        self.build_cluster_env_vars_for_resource(
            service,
            parameters,
            None,
            ClusterEnvPurpose::Preview,
        )
        .await
    }

    /// Build cluster env vars, optionally provisioning a per-tenant
    /// database on the live primary first. When `resource_name` is
    /// `Some(name)` and `purpose` is [`ClusterEnvPurpose::Deployment`]:
    ///   1. Connect to the live primary as the admin user.
    ///   2. `CREATE DATABASE "<name>" OWNER "<admin>"` if missing.
    ///   3. Emit env vars whose `POSTGRES_DB` and `POSTGRES_URL` point
    ///      at that DB (so each project/environment gets its own).
    ///
    /// When `resource_name` is `None`, fall back to the cluster's
    /// configured `database` parameter — kept for the legacy callers
    /// that want a generic cluster-level view.
    ///
    /// `purpose` decides whether the monitor is asked which member is
    /// primary (see [`ClusterEnvPurpose`]).
    async fn build_cluster_env_vars_for_resource(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
        resource_name: Option<&str>,
        purpose: ClusterEnvPurpose,
    ) -> Result<Option<HashMap<String, String>>, ExternalServiceError> {
        if service.topology != "cluster" {
            return Ok(None);
        }

        let members = self.get_service_members(service.id).await?;
        let params_str = Self::params_to_strings(parameters);

        // Extract credentials from parameters
        let username = params_str
            .get("username")
            .cloned()
            .unwrap_or_else(|| "postgres".to_string());
        let password = params_str.get("password").cloned().unwrap_or_default();
        let admin_database = params_str
            .get("database")
            .cloned()
            .unwrap_or_else(|| "postgres".to_string());

        // Running data nodes (not the monitor), in the order drivers try them.
        // A member whose node is lost is left out even while its row still
        // reads `running`: a failover queues its redeploys before it marks
        // the node's members, and a redeploy reading them in between would
        // name an address nobody answers. Read before anything is provisioned:
        // a deployment that node loss leaves with no data member is refused.
        let lost = self
            .lost_nodes(members.iter().filter_map(|member| member.node_id))
            .await?;
        let data_nodes = reachable_data_members(&members, &lost);
        if purpose != ClusterEnvPurpose::Preview {
            if let Some(node) = all_data_members_lost(&members, &data_nodes, &lost) {
                return Err(super::node_loss::service_node_lost(service, node));
            }
        }

        // Per-tenant database: when the caller passes a resource name
        // a deployment provisions a dedicated DB on the primary so each app
        // gets its own; a preview only names it, side-effect free. Falls
        // back to the cluster's admin DB when no name is given.
        let database = if let Some(name) = resource_name {
            if purpose == ClusterEnvPurpose::Deployment {
                self.ensure_cluster_app_database(service.id, &username, &password, name)
                    .await?;
            }
            name.to_string()
        } else {
            admin_database
        };

        if data_nodes.is_empty() {
            // No running data nodes — still return credentials but no URL
            warn!(
                "Cluster service {} has no running data nodes, POSTGRES_URL will be empty",
                service.id
            );
            let mut env_vars = HashMap::new();
            env_vars.insert("POSTGRES_USER".to_string(), username);
            env_vars.insert("POSTGRES_PASSWORD".to_string(), password);
            env_vars.insert("POSTGRES_DB".to_string(), database);
            return Ok(Some(env_vars));
        }

        // The stable primary endpoint follows the primary on every node, so
        // the app's variables name it whenever the cluster has one.
        // Only while every node that runs apps serves it: a node that does
        // not (Docker in a VM, an older agent, a node still starting) gives
        // its containers no name for it.
        let cluster_port = crate::externalsvc::postgres_role_reconciler::primary_endpoint_port(
            members.iter().map(|m| (m.role.as_str(), m.port)),
        );
        let endpoint_port = match cluster_port {
            Some(port)
                if self
                    .primary_endpoint_served_everywhere(&members, port)
                    .await =>
            {
                Some(port)
            }
            Some(_) | None => None,
        };

        // Without one, the single-host URL should name the writable member.
        // Only a deployment asks the monitor: previews and name listings must
        // not wait on it, and the deployment is what bakes the value in.
        let primary = if endpoint_port.is_none() && purpose != ClusterEnvPurpose::Preview {
            warn!(
                service_id = service.id,
                cluster_has_endpoint_port = cluster_port.is_some(),
                "The cluster's stable primary endpoint is not served on every node that runs \
                 apps (or the cluster has no monitor port); linked apps get the members' \
                 addresses and follow a switchover only on redeploy"
            );
            let health = self.cluster_health(service).await;
            let primary = healthy_writable_primary_nodename(&health).map(str::to_string);
            if primary.is_none() {
                warn!(
                    service_id = service.id,
                    monitor_error = health.monitor_error.as_deref().unwrap_or("none"),
                    "No single healthy writable primary reported for cluster service; \
                     POSTGRES_PRIMARY_URL falls back to the first running data member"
                );
            }
            primary
        } else {
            None
        };

        Ok(Some(cluster_app_env_vars(
            &username,
            &password,
            &database,
            &data_nodes,
            primary.as_deref(),
            endpoint_port,
        )))
    }

    /// Whether every node that runs apps serves the PostgreSQL HA primary
    /// endpoint of the cluster of `members` on `port` now: the control plane
    /// (when it runs apps) and every active or draining worker listen on it,
    /// and the workers can reach the members the control plane runs. A database error
    /// answers `false`, so apps get the members' addresses, which work
    /// everywhere.
    pub(super) async fn primary_endpoint_served_everywhere(
        &self,
        members: &[ServiceMemberInfo],
        port: u16,
    ) -> bool {
        use sea_orm::QuerySelect;
        use temps_entities::nodes;
        let workers = nodes::Entity::find()
            .select_only()
            .column(nodes::Column::Id)
            .filter(nodes::Column::Role.eq("worker"))
            .filter(nodes::Column::Status.is_in(["active", "draining"]))
            .into_tuple::<i32>()
            .all(self.db.as_ref())
            .await;
        match workers {
            Ok(workers) => {
                let reachable = workers.is_empty()
                    || crate::externalsvc::postgres_role_reconciler::workers_reach_control_plane_members(
                        members
                            .iter()
                            .map(|m| (m.role.as_str(), m.node_id, m.hostname.as_deref())),
                    );
                reachable && self.primary_endpoints.served_everywhere(&workers, port)
            }
            Err(error) => {
                warn!(
                    error = %error,
                    "Could not list worker nodes to check the PostgreSQL HA primary endpoints; \
                     linked apps get the cluster members' addresses"
                );
                false
            }
        }
    }

    pub async fn get_service_environment_variables(
        &self,
        service_id_val: i32,
        project_id_val: i32,
    ) -> Result<HashMap<String, String>, ExternalServiceError> {
        let service = self.get_service(service_id_val).await?;
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id_val,
                service_type: service.service_type.clone(),
            }
        })?;
        let parameters = self.get_service_parameters(service_id_val).await?;
        let parameters = if service_type == ServiceType::Postgres {
            self.project_postgres_environment_parameters(parameters, &service, project_id_val)
                .await?
        } else {
            parameters
        };

        // Cluster services: use multi-host env vars from service_members
        if let Some(cluster_vars) = self.build_cluster_env_vars(&service, &parameters).await? {
            return Ok(cluster_vars);
        }

        // Pure computation from the parameters: no Docker daemon, so this
        // works on a control-plane-profile server and for a worker's service.
        let metadata =
            self.service_metadata(service_id_val, &service.name, service_type, &parameters)?;

        // Convert parameters to strings for the service
        let params_str = Self::params_to_strings(&parameters);

        metadata
            .environment_variables(&params_str)
            .map_err(|error| {
                ExternalServiceError::from_engine(service_id_val, error, |e| {
                    ExternalServiceError::InternalError {
                        reason: format!("Failed to get environment variables: {}", e),
                    }
                })
            })
    }

    /// The variables a deployment of `project_id` in `environment_id` gets
    /// from linked service `service_id_val`, plus the link's aliases
    /// (`DATABASE_URL` for `POSTGRES_URL`; see [`super::link_env_aliases`]).
    pub async fn get_runtime_env_vars(
        &self,
        service_id_val: i32,
        project_id: i32,
        environment_id: i32,
    ) -> Result<HashMap<String, String>, ExternalServiceError> {
        let mut aliases = std::collections::BTreeMap::new();
        let mut vars = self
            .runtime_env_vars_for_link(service_id_val, project_id, environment_id, &mut aliases)
            .await?;
        super::link_env_aliases::apply_env_aliases(&mut vars, &aliases, service_id_val, project_id);
        Ok(vars)
    }

    /// [`Self::get_runtime_env_vars`] before aliases; fills `aliases` from
    /// the link it already reads.
    async fn runtime_env_vars_for_link(
        &self,
        service_id_val: i32,
        project_id: i32,
        environment_id: i32,
        aliases: &mut std::collections::BTreeMap<String, String>,
    ) -> Result<HashMap<String, String>, ExternalServiceError> {
        // Get service
        let service = self.get_service(service_id_val).await?;
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id_val,
                service_type: service.service_type.clone(),
            }
        })?;
        let assignment_guard = if service_type == ServiceType::Postgres {
            Some(
                self.project_database_assignment_locks
                    .for_service(service_id_val)
                    .await
                    .lock_owned()
                    .await,
            )
        } else {
            None
        };

        // Verify service is linked to project
        let link = project_services::Entity::find()
            .filter(
                project_services::Column::ServiceId
                    .eq(service_id_val)
                    .and(project_services::Column::ProjectId.eq(project_id)),
            )
            .one(self.db.as_ref())
            .await?;

        let link = link.ok_or(ExternalServiceError::ServiceNotLinkedToProject {
            service_id: service_id_val,
            project_id,
        })?;
        *aliases = super::link_env_aliases::stored_env_aliases(&link.env_aliases);
        let provisioning = DatabaseProvisioningConfig::from_link(&link)?;

        // Resolve the environment inside the authorized project before
        // decrypting service configuration or provisioning any tenant
        // resource. An environment ID is not globally sufficient proof of
        // project ownership, and soft-deleted environments are not targets.
        let environment = temps_entities::environments::Entity::find_by_id(environment_id)
            .filter(temps_entities::environments::Column::ProjectId.eq(project_id))
            .filter(temps_entities::environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await?
            .ok_or(ExternalServiceError::EnvironmentNotFound {
                environment_id,
                project_id,
            })?;

        let parameters = self.get_service_parameters(service_id_val).await?;

        let project = projects::Entity::find_by_id(project_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(ExternalServiceError::ProjectNotFound { id: project_id })?;
        let (project_scope, environment_scope) = provisioning.runtime_scope(
            &project.slug,
            &environment.slug,
            service_id_val,
            project_id,
        )?;
        self.ensure_s3_scope_unambiguous(
            service_id_val,
            &service.service_type,
            &parameters,
            project_id,
            &project_scope,
            &environment_scope,
        )
        .await?;
        let resource_name = crate::externalsvc::postgres::PostgresService::normalize_database_name(
            &crate::externalsvc::scoped_resource_name(&project_scope, &environment_scope),
        );
        let scoped_postgres = if service_type == ServiceType::Postgres
            && super::project_postgres_login::project_login_applies_to_service(
                &service,
                &parameters,
            ) {
            self.enabled_postgres_login_settings(project_id).await?
        } else {
            None
        };
        let _assignment_guard = assignment_guard.filter(|_| scoped_postgres.is_some());
        let project_login = if let Some(settings) = scoped_postgres {
            self.check_project_database_assignment(service_id_val, project_id, &resource_name)
                .await?;
            let login = self
                .allocate_project_postgres_login(self.db.as_ref(), project_id, service_id_val)
                .await?;
            let adopt_existing = super::project_postgres_login::can_adopt_database(
                &settings,
                service_id_val,
                &resource_name,
            );
            Some((login, adopt_existing))
        } else {
            None
        };

        // Cluster services: build multi-host env vars from
        // service_members AND provision the per-tenant database on
        // the live primary so apps get isolation parity with the
        // standalone path.
        if service.topology == "cluster" && service.service_type == "postgres" {
            let (scoped_parameters, purpose) = if let Some((login, adopt_existing)) = &project_login
            {
                let role = self
                    .provision_cluster_project_postgres_login(
                        &service,
                        &parameters,
                        &resource_name,
                        login,
                        *adopt_existing,
                    )
                    .await?;
                let mut scoped_parameters = parameters.clone();
                scoped_parameters.insert("username".into(), serde_json::Value::String(role));
                scoped_parameters.insert(
                    "password".into(),
                    serde_json::Value::String(login.password.clone()),
                );
                (Some(scoped_parameters), ClusterEnvPurpose::ScopedDeployment)
            } else {
                (None, ClusterEnvPurpose::Deployment)
            };
            if let Some(cluster_vars) = self
                .build_cluster_env_vars_for_resource(
                    &service,
                    scoped_parameters.as_ref().unwrap_or(&parameters),
                    Some(&resource_name),
                    purpose,
                )
                .await?
            {
                return Ok(cluster_vars);
            }
        }
        // Other cluster types (none today, but keep the door open)
        // get the legacy non-tenant view.
        if let Some(cluster_vars) = self.build_cluster_env_vars(&service, &parameters).await? {
            return Ok(cluster_vars);
        }

        let mut service_config = ServiceConfig {
            name: service.name.clone(),
            service_type,
            version: service.version.clone(),
            parameters: serde_json::to_value(&parameters).map_err(|e| {
                ExternalServiceError::InternalError {
                    reason: format!("Failed to serialize parameters: {}", e),
                }
            })?,
        };

        if let ServiceExecutionRoute::Remote(node_id) = service_execution_route(service.node_id) {
            info!(
                service_id = service_id_val,
                node_id, "Dispatching external-service runtime provisioning to owning node"
            );
            // A node that stopped sending heartbeats would only make the
            // deploy wait for its agent to time out; fail now, naming the
            // service and node and what to do.
            self.ensure_service_node_reachable(&service).await?;
            let client = self.get_remote_client(node_id).await?;
            let request = crate::remote_service_client::RemoteRuntimeEnvRequest {
                service_config,
                project_slug: project_scope,
                environment_slug: environment_scope,
            };
            if let Some((login, adopt_existing)) = project_login {
                let expected = temps_providers_postgres::postgres::project_login::ProjectLoginAccess::role_name(login.id);
                let response = client
                    .get_scoped_postgres_runtime_env(
                        request,
                        temps_service_protocol::RuntimePostgresLogin {
                            id: login.id.to_string(),
                            password: login.password,
                            adopt_existing,
                        },
                    )
                    .await?;
                if response.environment.get("POSTGRES_USER") != Some(&expected) {
                    return Err(ExternalServiceError::InternalError {
                        reason: format!(
                            "Worker {node_id} did not return the PostgreSQL login expected for project {project_id} on service {service_id_val}"
                        ),
                    });
                }
                self.remember_adopted_container(&client, &service, service_type, &parameters)
                    .await;
                return Ok(response.environment);
            }
            let environment = client
                .get_runtime_env_vars(request)
                .await
                .map(|response| response.environment)
                .map_err(|error| ExternalServiceError::InternalError {
                    reason: format!(
                        "Failed to provision runtime environment for service {} on node {}: {}",
                        service_id_val, node_id, error
                    ),
                })?;
            // Its variables name the container the worker runs it in, which
            // links from other nodes must address too (#2555 review).
            self.remember_adopted_container(&client, &service, service_type, &parameters)
                .await;
            return Ok(environment);
        }

        // Provisioning connects as the service's administrator: only to its
        // own running container, at the port it publishes now. A stopped
        // service, or one whose edited port was not applied, is refused
        // before anything is sent (#2555 review).
        self.verify_endpoint(&service, service_type, &mut service_config.parameters)
            .await?;

        if let Some((login, adopt_existing)) = project_login {
            let postgres = crate::externalsvc::postgres::PostgresService::new(
                service.name.clone(),
                self.require_docker()?,
            );
            return postgres
                .project_runtime_env_vars(
                    service_config,
                    &resource_name,
                    login.id,
                    &login.password,
                    adopt_existing,
                )
                .await
                .map_err(|error| {
                    ExternalServiceError::from_engine(service_id_val, error, |error| {
                        ExternalServiceError::InternalError {
                            reason: format!(
                                "Could not provision scoped PostgreSQL access for project {project_id} on service {service_id_val}: {error}"
                            ),
                        }
                    })
                });
        }

        // Local standalone service: preserve the existing in-process provider
        // path against the control plane's Docker daemon.
        let service_instance = self.create_service_instance_for_parameters(
            service.name.clone(),
            service_type,
            &parameters,
        )?;

        // Initialize the service to populate its internal config
        service_instance
            .init(service_config.clone())
            .await
            .map_err(|error| {
                ExternalServiceError::from_engine(service_id_val, error, |e| {
                    ExternalServiceError::InternalError {
                        reason: format!("Failed to initialize service: {}", e),
                    }
                })
            })?;

        // Get runtime environment variables (this provisions resources like databases/buckets)
        // `project` and `environment` were fetched up top — reuse the slugs.
        service_instance
            .get_runtime_env_vars(service_config, &project_scope, &environment_scope)
            .await
            .map_err(|e| match e {
                // A sandbox's database refused to a deployment is a conflict
                // the operator resolves, not an internal failure.
                EngineError::SandboxNamespace(conflict) => {
                    ExternalServiceError::SandboxNamespaceConflict {
                        service_id: service_id_val,
                        conflict,
                    }
                }
                other => ExternalServiceError::from_engine(service_id_val, other, |e| {
                    ExternalServiceError::InternalError {
                        reason: format!(
                            "Failed to get runtime environment variables for service {} \
                             (project scope '{}', environment scope '{}'): {}",
                            service_id_val, project_scope, environment_scope, e
                        ),
                    }
                }),
            })
    }

    /// Credentials for the sandbox in `scope` to use `service_id_val`: a
    /// namespace of its own on the service and a credential that reaches only
    /// that namespace (ADR-051). The deployment credentials are never
    /// returned.
    ///
    /// The engine for the service's type does the provisioning (see
    /// [`crate::sandbox_engines`]); this method owns the checks every engine
    /// shares. A type with no engine fails with
    /// [`ExternalServiceError::NoSandboxAccessEngine`], which callers read as
    /// "leave this service out", never as a reason to hand out the
    /// deployment's credentials.
    pub async fn issue_sandbox_runtime_env(
        &self,
        service_id_val: i32,
        scope: &temps_core::SandboxScope,
    ) -> Result<HashMap<String, String>, ExternalServiceError> {
        let service = self.get_service(service_id_val).await?;
        let engine =
            crate::sandbox_engines::engine_for(&service.service_type).ok_or_else(|| {
                ExternalServiceError::NoSandboxAccessEngine {
                    service_id: service_id_val,
                    service_type: service.service_type.clone(),
                }
            })?;
        // A link made through a project must still be a link of that project:
        // the project is what the user was allowed to reach the service by.
        let namespace = match scope.project_id {
            Some(project_id) => {
                let linked = project_services::Entity::find()
                    .filter(
                        project_services::Column::ServiceId
                            .eq(service_id_val)
                            .and(project_services::Column::ProjectId.eq(project_id)),
                    )
                    .one(self.db.as_ref())
                    .await?
                    .is_some();
                if !linked {
                    return Err(ExternalServiceError::ServiceNotLinkedToProject {
                        service_id: service_id_val,
                        project_id,
                    });
                }
                crate::sandbox_engines::SandboxNamespace::project(
                    projects::Entity::find_by_id(project_id)
                        .one(self.db.as_ref())
                        .await?
                        .ok_or(ExternalServiceError::ProjectNotFound { id: project_id })?
                        .slug,
                )
            }
            // A link made to the service directly: a namespace of the
            // sandbox's own, named so that no project's can ever match it.
            None => {
                crate::sandbox_engines::SandboxNamespace::sandbox(scope.sandbox_public_id.clone())
            }
        };
        let mut parameters = self.get_service_parameters(service_id_val).await?;
        // The engine creates the sandbox's access with the service's
        // administrator credentials (#2555 review).
        if let Ok(service_type) = ServiceType::from_str(&service.service_type) {
            let value = serde_json::to_value(&parameters).map_err(|e| {
                ExternalServiceError::InternalError {
                    reason: format!(
                        "Failed to serialize parameters of service {service_id_val}: {e}"
                    ),
                }
            })?;
            let mut value = value;
            self.verify_endpoint(&service, service_type, &mut value)
                .await?;
            // The sandbox's access is created at the address just verified.
            if let Some(host) = value.get("host") {
                parameters.insert("host".to_string(), host.clone());
            }
        }
        engine
            .issue(
                self,
                crate::sandbox_engines::SandboxAccessRequest {
                    service: &service,
                    namespace: &namespace,
                    project_id: scope.project_id,
                    parameters: &parameters,
                },
            )
            .await
    }

    pub async fn get_service_docker_environment_variables(
        &self,
        service_id_val: i32,
        project_id_val: i32,
    ) -> Result<HashMap<String, String>, ExternalServiceError> {
        // Verify service exists
        let service = self.get_service(service_id_val).await?;
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id_val,
                service_type: service.service_type.clone(),
            }
        })?;

        // Verify service is linked to project
        let link_exists = project_services::Entity::find()
            .filter(
                project_services::Column::ServiceId
                    .eq(service_id_val)
                    .and(project_services::Column::ProjectId.eq(project_id_val)),
            )
            .one(self.db.as_ref())
            .await?;

        if link_exists.is_none() {
            return Err(ExternalServiceError::ServiceNotLinkedToProject {
                service_id: service_id_val,
                project_id: project_id_val,
            });
        }

        let parameters = self.get_service_parameters(service_id_val).await?;

        // Cluster services: use multi-host env vars from service_members
        if let Some(cluster_vars) = self.build_cluster_env_vars(&service, &parameters).await? {
            return Ok(cluster_vars);
        }

        let metadata =
            self.service_metadata(service_id_val, &service.name, service_type, &parameters)?;

        // Convert parameters to strings for the service
        let params_str = Self::params_to_strings(&parameters);

        metadata
            .docker_environment_variables(&params_str)
            .map_err(|error| {
                ExternalServiceError::from_engine(service_id_val, error, |e| {
                    ExternalServiceError::InternalError {
                        reason: format!("Failed to get docker environment variables: {}", e),
                    }
                })
            })
    }

    pub async fn get_service_environment_variable(
        &self,
        service_id_val: i32,
        project_id_val: i32,
        var_name: &str,
    ) -> Result<EnvironmentVariableInfo, ExternalServiceError> {
        let service = self.get_service(service_id_val).await?;
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id_val,
                service_type: service.service_type.clone(),
            }
        })?;
        let parameters = self.get_service_parameters(service_id_val).await?;

        // Verify project link exists
        let link_exists = project_services::Entity::find()
            .filter(
                project_services::Column::ServiceId
                    .eq(service_id_val)
                    .and(project_services::Column::ProjectId.eq(project_id_val)),
            )
            .one(self.db.as_ref())
            .await?;

        if link_exists.is_none() {
            return Err(ExternalServiceError::ServiceNotLinkedToProject {
                service_id: service_id_val,
                project_id: project_id_val,
            });
        }
        if service_type == ServiceType::Postgres
            && matches!(var_name, "POSTGRES_PASSWORD" | "POSTGRES_URL")
            && super::project_postgres_login::project_login_applies_to_service(
                &service,
                &parameters,
            )
            && self
                .enabled_postgres_login_settings(project_id_val)
                .await?
                .is_some()
        {
            return Err(ExternalServiceError::EncryptedVariableAccessDenied {
                service_id: service_id_val,
                var_name: var_name.to_string(),
            });
        }
        let parameters = if service_type == ServiceType::Postgres {
            self.project_postgres_environment_parameters(parameters, &service, project_id_val)
                .await?
        } else {
            parameters
        };

        let metadata =
            self.service_metadata(service_id_val, &service.name, service_type, &parameters)?;
        // Convert parameters to strings for the service
        let params_str = Self::params_to_strings(&parameters);

        let env_vars = metadata
            .environment_variables(&params_str)
            .map_err(|error| {
                ExternalServiceError::from_engine(service_id_val, error, |e| {
                    ExternalServiceError::InternalError {
                        reason: format!("Failed to get environment variables: {}", e),
                    }
                })
            })?;

        // Check if the variable exists
        match env_vars.get(var_name) {
            Some(value) => {
                // All config is encrypted at rest, but we can return env vars
                // Mark common sensitive variable names as sensitive
                let sensitive_vars = ["password", "secret", "key", "token", "api_key"];
                let is_sensitive = sensitive_vars
                    .iter()
                    .any(|s| var_name.to_lowercase().contains(s));

                Ok(EnvironmentVariableInfo {
                    name: var_name.to_string(),
                    value: value.clone(),
                    sensitive: is_sensitive,
                })
            }
            None => Err(ExternalServiceError::EnvironmentVariableNotFound {
                service_id: service_id_val,
                var_name: var_name.to_string(),
            }),
        }
    }

    pub async fn get_project_service_environment_variables(
        &self,
        project_id_val: i32,
    ) -> Result<HashMap<i32, HashMap<String, String>>, ExternalServiceError> {
        // Verify project exists
        let _project = projects::Entity::find_by_id(project_id_val)
            .one(self.db.as_ref())
            .await?
            .ok_or(ExternalServiceError::ProjectNotFound { id: project_id_val })?;

        // Get all services linked to this project
        let linked_services = project_services::Entity::find()
            .filter(project_services::Column::ProjectId.eq(project_id_val))
            .all(self.db.as_ref())
            .await?;

        let mut result = HashMap::new();

        // For each linked service, get its environment variables
        for linked_service in linked_services {
            match self
                .get_service_environment_variables(linked_service.service_id, project_id_val)
                .await
            {
                Ok(env_vars) => {
                    result.insert(linked_service.service_id, env_vars);
                }
                Err(e) => {
                    error!(
                        "Failed to get environment variables for service {}: {}",
                        linked_service.service_id, e
                    );
                    // Skip this service and continue with others
                    continue;
                }
            }
        }

        Ok(result)
    }

    /// Preview the env vars a deployment in `environment_id` would receive
    /// from every service linked to `project_id`. Side-effect-free: skips
    /// `CREATE DATABASE` / bucket creation that the real runtime path
    /// performs. Used by the resolved env vars UI so users can switch
    /// between environments and see the actual database selected by the link.
    pub async fn preview_project_service_environment_variables(
        &self,
        project_id_val: i32,
        environment_id: i32,
    ) -> Result<HashMap<i32, ServiceEnvPreview>, ExternalServiceError> {
        let project = projects::Entity::find_by_id(project_id_val)
            .one(self.db.as_ref())
            .await?
            .ok_or(ExternalServiceError::ProjectNotFound { id: project_id_val })?;
        let environment = temps_entities::environments::Entity::find_by_id(environment_id)
            .filter(temps_entities::environments::Column::ProjectId.eq(project_id_val))
            .filter(temps_entities::environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await?
            .ok_or(ExternalServiceError::EnvironmentNotFound {
                environment_id,
                project_id: project_id_val,
            })?;

        let linked_services = project_services::Entity::find()
            .filter(project_services::Column::ProjectId.eq(project_id_val))
            .all(self.db.as_ref())
            .await?;

        let mut result = HashMap::new();
        for linked in linked_services {
            match self
                .preview_service_environment_variables(
                    linked.service_id,
                    &linked,
                    &project.slug,
                    &environment.slug,
                )
                .await
            {
                Ok(env_vars) => {
                    result.insert(linked.service_id, env_vars);
                }
                Err(e) => {
                    error!(
                        "Failed to preview environment variables for service {}: {}",
                        linked.service_id, e
                    );
                    continue;
                }
            }
        }

        Ok(result)
    }

    /// Side-effect-free per-service env var preview. Mirrors
    /// `get_service_environment_variables` but calls
    /// `preview_runtime_env_vars` on the service instance so no databases
    /// or buckets get provisioned. Cluster services fall back to their
    /// regular env var path because `build_cluster_env_vars` reads from
    /// `service_members` and doesn't provision anything.
    async fn preview_service_environment_variables(
        &self,
        service_id_val: i32,
        link: &project_services::Model,
        project_slug: &str,
        environment_slug: &str,
    ) -> Result<ServiceEnvPreview, ExternalServiceError> {
        let service = self.get_service(service_id_val).await?;
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id_val,
                service_type: service.service_type.clone(),
            }
        })?;
        let parameters = self.get_service_parameters(service_id_val).await?;
        let parameters = if service_type == ServiceType::Postgres {
            self.project_postgres_environment_parameters(parameters, &service, link.project_id)
                .await?
        } else {
            parameters
        };
        let provisioning = DatabaseProvisioningConfig::from_link(link)?;
        let (project_scope, environment_scope) = provisioning.runtime_scope(
            project_slug,
            environment_slug,
            service_id_val,
            link.project_id,
        )?;

        let resource_name = crate::externalsvc::postgres::PostgresService::normalize_database_name(
            &crate::externalsvc::scoped_resource_name(&project_scope, &environment_scope),
        );

        if service.topology == "cluster" && service.service_type == "postgres" {
            if let Some(cluster_vars) = self
                .build_cluster_env_vars_for_resource(
                    &service,
                    &parameters,
                    Some(&resource_name),
                    ClusterEnvPurpose::Preview,
                )
                .await?
            {
                return Ok(ServiceEnvPreview::complete(cluster_vars));
            }
        }
        if let Some(cluster_vars) = self.build_cluster_env_vars(&service, &parameters).await? {
            return Ok(ServiceEnvPreview::complete(cluster_vars));
        }
        let metadata =
            self.service_metadata(service_id_val, &service.name, service_type, &parameters)?;
        let assigned_at_deploy = metadata.variables_assigned_at_deploy();

        let mut service_config = ServiceConfig {
            name: service.name.clone(),
            service_type,
            version: service.version.clone(),
            parameters: serde_json::to_value(&parameters).map_err(|e| {
                ExternalServiceError::InternalError {
                    reason: format!("Failed to serialize parameters: {}", e),
                }
            })?,
        };

        // A service on a worker is previewed by its node's agent, as it is
        // provisioned there (`get_runtime_env_vars`): this server never
        // builds an engine, let alone a container, for it.
        if let ServiceExecutionRoute::Remote(node_id) = service_execution_route(service.node_id) {
            let client = self.get_remote_client(node_id).await?;
            return client
                .preview_runtime_env_vars(crate::remote_service_client::RemoteRuntimeEnvRequest {
                    service_config,
                    project_slug: project_scope,
                    environment_slug: environment_scope,
                })
                .await
                .map(|response| {
                    ServiceEnvPreview::from_preview(response.environment, assigned_at_deploy)
                })
                .map_err(|error| ExternalServiceError::InternalError {
                    reason: format!(
                        "Failed to preview the runtime environment of service {} on node {}: {}",
                        service_id_val, node_id, error
                    ),
                });
        }

        // A preview is configuration only: the engine is never `init`ed, so
        // nothing creates, starts or replaces a container to show what a
        // deployment would receive (#2555 review). An engine that reads the
        // running service for it does so only at its own running container.
        let service_instance = self.create_service_instance_for_parameters(
            service.name.clone(),
            service_type,
            &parameters,
        )?;
        if service_instance.preview_reads_the_service() {
            self.verify_endpoint(&service, service_type, &mut service_config.parameters)
                .await?;
        }

        service_instance
            .preview_runtime_env_vars(service_config, &project_scope, &environment_scope)
            .await
            .map(|variables| ServiceEnvPreview::from_preview(variables, assigned_at_deploy))
            .map_err(|error| {
                ExternalServiceError::from_engine(service_id_val, error, |e| {
                    ExternalServiceError::InternalError {
                        reason: format!("Failed to preview runtime environment variables: {}", e),
                    }
                })
            })
    }

    /// Consolidated method for getting environment variables with flexible options
    ///
    /// This method replaces 7 separate environment variable methods:
    /// - get_service_environment_variables()
    /// - get_runtime_env_vars()
    /// - get_service_docker_environment_variables()
    /// - get_service_environment_variable()
    /// - get_project_service_environment_variables()
    /// - get_service_preview_environment_variable_names()
    /// - get_service_preview_environment_variables_masked()
    pub async fn get_environment_variables(
        &self,
        service_id: i32,
        project_id: Option<i32>,
        environment_id: Option<i32>,
        options: EnvironmentVariableOptions,
    ) -> Result<EnvironmentVariablesResponse, ExternalServiceError> {
        // Not only the runtime options below read the project: an administrator's
        // access check passes for one that doesn't exist.
        if let Some(project_id) = project_id {
            projects::Entity::find_by_id(project_id)
                .one(self.db.as_ref())
                .await?
                .ok_or(ExternalServiceError::ProjectNotFound { id: project_id })?;
        }

        let service = self.get_service(service_id).await?;
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id,
                service_type: service.service_type.clone(),
            }
        })?;

        let parameters = self.get_service_parameters(service_id).await?;
        let parameters =
            if let (ServiceType::Postgres, Some(project_id)) = (service_type, project_id) {
                self.project_postgres_environment_parameters(parameters, &service, project_id)
                    .await?
            } else {
                parameters
            };
        let params_str = Self::params_to_strings(&parameters);
        // Naming and connection variables only: no Docker daemon needed.
        let metadata =
            self.service_metadata(service_id, &service.name, service_type, &parameters)?;

        let mut all_vars = HashMap::new();

        // Cluster services: use multi-host env vars from service_members
        let is_cluster = service.topology == "cluster";
        if is_cluster {
            if let Some(cluster_vars) = self.build_cluster_env_vars(&service, &parameters).await? {
                all_vars.extend(cluster_vars);
            }
        }

        // Get basic environment variables (standalone only)
        if !is_cluster && !options.include_runtime {
            let basic_vars = metadata
                .environment_variables(&params_str)
                .map_err(|error| {
                    ExternalServiceError::from_engine(service.id, error, |e| {
                        ExternalServiceError::InternalError {
                            reason: format!("Failed to get environment variables: {}", e),
                        }
                    })
                })?;
            all_vars.extend(basic_vars);
        }

        // Get Docker-specific variables if requested (standalone only)
        if !is_cluster && options.include_docker {
            if let (Some(proj_id), Some(_env_id)) = (project_id, environment_id) {
                // Verify service is linked to project
                let link = project_services::Entity::find()
                    .filter(
                        project_services::Column::ServiceId
                            .eq(service_id)
                            .and(project_services::Column::ProjectId.eq(proj_id)),
                    )
                    .one(self.db.as_ref())
                    .await?;

                if link.is_none() {
                    return Err(ExternalServiceError::ServiceNotLinkedToProject {
                        service_id,
                        project_id: proj_id,
                    });
                }

                let docker_vars =
                    metadata
                        .docker_environment_variables(&params_str)
                        .map_err(|error| {
                            ExternalServiceError::from_engine(service.id, error, |e| {
                                ExternalServiceError::InternalError {
                                    reason: format!(
                                        "Failed to get docker environment variables: {}",
                                        e
                                    ),
                                }
                            })
                        })?;
                all_vars.extend(docker_vars);
            }
        }

        // Get runtime variables if requested (standalone only — clusters already populated above).
        // `get_runtime_env_vars` checks the link and the environment, and
        // provisions on the node that owns the service: through its agent for
        // a service on a worker, against this host's Docker otherwise.
        if !is_cluster && options.include_runtime {
            if let (Some(proj_id), Some(env_id)) = (project_id, environment_id) {
                let runtime_vars = self
                    .get_runtime_env_vars(service_id, proj_id, env_id)
                    .await?;
                all_vars.extend(runtime_vars);
            }
        }

        // Handle names_only option
        if options.names_only {
            let names_only: HashMap<String, String> = all_vars
                .keys()
                .map(|k| (k.clone(), String::new()))
                .collect();
            return Ok(EnvironmentVariablesResponse {
                variables: names_only,
                masked: false,
            });
        }

        // Handle mask_sensitive option
        let variables = if options.mask_sensitive {
            let mut masked = all_vars;
            Self::mask_environment_variable_values(&mut masked);
            masked
        } else {
            all_vars
        };

        Ok(EnvironmentVariablesResponse {
            variables,
            masked: options.mask_sensitive,
        })
    }

    /// Get environment variable names (safe preview - no sensitive values)
    pub async fn get_service_preview_environment_variable_names(
        &self,
        service_id_val: i32,
    ) -> Result<Vec<String>, ExternalServiceError> {
        let service = self.get_service(service_id_val).await?;
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id_val,
                service_type: service.service_type.clone(),
            }
        })?;
        let parameters = self.get_service_parameters(service_id_val).await?;

        // Cluster services: use multi-host env vars from service_members
        if let Some(cluster_vars) = self.build_cluster_env_vars(&service, &parameters).await? {
            return Ok(cluster_vars.keys().cloned().collect());
        }

        let metadata =
            self.service_metadata(service_id_val, &service.name, service_type, &parameters)?;

        // Convert parameters to strings for the service
        let params_str = Self::params_to_strings(&parameters);

        let env_vars = metadata
            .environment_variables(&params_str)
            .map_err(|error| {
                ExternalServiceError::from_engine(service_id_val, error, |e| {
                    ExternalServiceError::InternalError {
                        reason: format!("Failed to get environment variables: {}", e),
                    }
                })
            })?;

        // What a linked app also gets per environment (a storage service's
        // `S3_BUCKET`, a database's per-environment name): listed so the
        // preview names every variable an app receives.
        let mut names: Vec<String> = env_vars
            .into_keys()
            .chain(metadata.runtime_variable_names())
            .collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    /// Get environment variables with masked sensitive values
    pub async fn get_service_preview_environment_variables_masked(
        &self,
        service_id_val: i32,
    ) -> Result<HashMap<String, String>, ExternalServiceError> {
        let service = self.get_service(service_id_val).await?;
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id_val,
                service_type: service.service_type.clone(),
            }
        })?;
        let parameters = self.get_service_parameters(service_id_val).await?;

        // Cluster services: use multi-host env vars from service_members
        let env_vars = if let Some(cluster_vars) =
            self.build_cluster_env_vars(&service, &parameters).await?
        {
            cluster_vars
        } else {
            let metadata =
                self.service_metadata(service_id_val, &service.name, service_type, &parameters)?;
            let params_str = Self::params_to_strings(&parameters);
            metadata
                .environment_variables(&params_str)
                .map_err(|error| {
                    ExternalServiceError::from_engine(service_id_val, error, |e| {
                        ExternalServiceError::InternalError {
                            reason: format!("Failed to get environment variables: {}", e),
                        }
                    })
                })?
        };

        // Bulk previews never return plaintext. A value can contain embedded
        // credentials even when its variable name looks operational.
        let mut masked_vars = env_vars;
        Self::mask_environment_variable_values(&mut masked_vars);

        Ok(masked_vars)
    }

    pub(crate) fn mask_environment_variable_values(variables: &mut HashMap<String, String>) {
        for value in variables.values_mut() {
            *value = "***".to_string();
        }
    }

    pub(super) fn is_sensitive_parameter(param_name: &str) -> bool {
        let normalized = param_name.to_ascii_lowercase().replace('-', "_");
        let is_key = (normalized == "key" || normalized.ends_with("_key"))
            && !normalized.starts_with("public_");
        let is_url = normalized == "url"
            || normalized.ends_with("_url")
            || normalized == "uri"
            || normalized.ends_with("_uri");
        let is_connection_secret = normalized == "dsn"
            || normalized.ends_with("_dsn")
            || normalized == "connection_string"
            || normalized.ends_with("_connection_string");
        let has_secret_marker = [
            "password",
            "passwd",
            "passphrase",
            "secret",
            "token",
            "credential",
        ]
        .iter()
        .any(|marker| {
            normalized == *marker
                || normalized.starts_with(&format!("{marker}_"))
                || normalized.ends_with(&format!("_{marker}"))
        });

        is_key
            || is_url
            || is_connection_secret
            || has_secret_marker
            || normalized == "keyfile_content"
            || normalized.starts_with("private_")
    }

    /// The sensitive parameters (passwords, keys, tokens, credential URLs) to
    /// which `parameters` gives a non-empty value, sorted. Names only.
    ///
    /// The AI assistant may not supply these: a value it passes is one it
    /// typed, so it went through the model provider and the chat. Temps
    /// generates the ones a service needs when they are left out.
    pub fn supplied_sensitive_parameters(
        parameters: &HashMap<String, serde_json::Value>,
    ) -> Vec<String> {
        let mut names: Vec<String> = parameters
            .iter()
            .filter(|(name, value)| {
                Self::is_sensitive_parameter(name)
                    // Same rule as the defaults: only `null` and `""` count
                    // as omitted, so a whitespace password the assistant
                    // supplies is refused rather than kept.
                    && !temps_providers_core::externalsvc::is_empty_parameter_value(Some(value))
            })
            .map(|(name, _)| name.clone())
            .collect();
        // Container environment overrides are a map inside `env`, whose own
        // name is not sensitive: check the names in it the same way, and
        // report them as `env.NAME`. `***` keeps a stored value and `null`
        // removes one, so neither supplies a credential.
        if let Some(env) = parameters
            .get(crate::env_overrides::ENV_OVERRIDES_PARAMETER)
            .and_then(serde_json::Value::as_object)
        {
            names.extend(
                env.iter()
                    .filter(|(name, value)| {
                        (crate::env_overrides::is_secret_env_name(name)
                            || Self::is_sensitive_parameter(name))
                            && !temps_providers_core::externalsvc::is_empty_parameter_value(Some(
                                value,
                            ))
                            && value.as_str() != Some(crate::env_overrides::MASKED_ENV_VALUE)
                    })
                    .map(|(name, _)| format!("env.{name}")),
            );
        }
        names.sort();
        names
    }

    pub(super) fn mask_sensitive_parameter_values(
        parameters: &mut HashMap<String, serde_json::Value>,
    ) -> Vec<String> {
        let mut sensitive_parameters = Vec::new();
        // Secret-like environment overrides are write-only: their values
        // never leave the server, and `***` sent back keeps them.
        if let Some(env) = parameters.get_mut(crate::env_overrides::ENV_OVERRIDES_PARAMETER) {
            crate::env_overrides::mask_secret_values(env);
        }
        for (name, value) in parameters {
            if Self::is_sensitive_parameter(name) {
                sensitive_parameters.push(name.clone());
                if !value.is_null() {
                    *value = serde_json::Value::String("***".to_string());
                }
            }
        }
        sensitive_parameters.sort();
        sensitive_parameters
    }
}

#[async_trait::async_trait]
impl temps_core::SandboxRuntimeCredentialsProvider for ExternalServiceManager {
    async fn issue(
        &self,
        service_id: i32,
        project_id: i32,
        environment_id: i32,
    ) -> Result<HashMap<String, String>, temps_core::SandboxRuntimeCredentialsError> {
        self.get_runtime_env_vars(service_id, project_id, environment_id)
            .await
            .map_err(|error| match error {
                ExternalServiceError::ServiceNotFound { id } => {
                    temps_core::SandboxRuntimeCredentialsError::ServiceNotFound { service_id: id }
                }
                ExternalServiceError::EnvironmentNotFound {
                    environment_id,
                    project_id,
                } => temps_core::SandboxRuntimeCredentialsError::EnvironmentNotFound {
                    environment_id,
                    project_id,
                },
                ExternalServiceError::ServiceNotLinkedToProject {
                    service_id,
                    project_id,
                } => temps_core::SandboxRuntimeCredentialsError::ServiceNotLinked {
                    service_id,
                    project_id,
                },
                other => temps_core::SandboxRuntimeCredentialsError::Provider {
                    service_id,
                    reason: other.to_string(),
                },
            })
    }

    async fn sandbox_access_containers(
        &self,
        service_id: i32,
    ) -> Result<Vec<String>, temps_core::SandboxRuntimeCredentialsError> {
        let service = self
            .get_service(service_id)
            .await
            .map_err(|error| match error {
                ExternalServiceError::ServiceNotFound { id } => {
                    temps_core::SandboxRuntimeCredentialsError::ServiceNotFound { service_id: id }
                }
                other => temps_core::SandboxRuntimeCredentialsError::Provider {
                    service_id,
                    reason: other.to_string(),
                },
            })?;
        let Some(engine) = crate::sandbox_engines::engine_for(&service.service_type) else {
            return Ok(Vec::new());
        };
        engine.containers(self, &service).await.map_err(|error| {
            temps_core::SandboxRuntimeCredentialsError::Provider {
                service_id,
                reason: error.to_string(),
            }
        })
    }

    async fn issue_for_sandbox(
        &self,
        service_id: i32,
        scope: &temps_core::SandboxScope,
    ) -> Result<HashMap<String, String>, temps_core::SandboxRuntimeCredentialsError> {
        self.issue_sandbox_runtime_env(service_id, scope)
            .await
            .map_err(|error| match error {
                ExternalServiceError::ServiceNotFound { id } => {
                    temps_core::SandboxRuntimeCredentialsError::ServiceNotFound { service_id: id }
                }
                ExternalServiceError::ServiceNotLinkedToProject {
                    service_id,
                    project_id,
                } => temps_core::SandboxRuntimeCredentialsError::ServiceNotLinked {
                    service_id,
                    project_id,
                },
                // Only a type with no engine falls through to the caller's
                // choice. A service whose engine cannot reach it (another
                // node) is a failure, never a downgrade to the shared
                // credentials.
                ExternalServiceError::NoSandboxAccessEngine {
                    service_id,
                    service_type,
                } => temps_core::SandboxRuntimeCredentialsError::NoScopedCredentials {
                    service_id,
                    service_type,
                },
                other => temps_core::SandboxRuntimeCredentialsError::Provider {
                    service_id,
                    reason: other.to_string(),
                },
            })
    }
}

/// Who the cluster variables are built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClusterEnvPurpose {
    /// A deployment or sandbox that bakes the values in: creates the app's
    /// database and asks the monitor which member is primary, so
    /// `POSTGRES_PRIMARY_URL` names it.
    Deployment,
    /// The scoped login's database was already provisioned with the service
    /// administrator. Only the cluster's current addresses are needed here.
    ScopedDeployment,
    /// A preview or listing: side-effect free and never waits on the
    /// monitor. The app's database is named, not created, and
    /// `POSTGRES_PRIMARY_URL` names the first running member.
    Preview,
}

/// The variables an app linked to a PostgreSQL HA cluster gets, from its
/// running data members (non-empty, in the order drivers should try them).
///
/// With `endpoint_port` (the cluster's stable primary endpoint, served on
/// every node as [`NODE_ENDPOINT_HOST`], see
/// [`temps_network::primary_endpoint`]):
/// - `POSTGRES_PRIMARY_URL`: a single-host URL naming the endpoint, which
///   follows a switchover or failover without a redeploy, for drivers that
///   cannot parse the multi-host form (node-postgres).
/// - `POSTGRES_URL`: the multi-host URL libpq-family drivers fail over with
///   (see [`temps_providers_postgres::app_connection`] for its parameters),
///   listing the endpoint first and the members after it, so a node that
///   does not serve the endpoint still connects.
///
/// Without one (a monitor with no recorded port), both name the members as
/// they were at deploy time: `POSTGRES_PRIMARY_URL` the member `primary`
/// (the one the monitor reports writable) or, when that is unknown, the
/// first.
///
/// - `PGCONNECT_TIMEOUT`: the per-host connect bound, a variable because in
///   the URL it breaks asyncpg.
/// - `POSTGRES_HOST` / `POSTGRES_PORT`: the same hosts, always paired (see
///   [`host_and_port`]): the endpoint alone when there is one, otherwise the
///   members with one port per host.
fn cluster_app_env_vars(
    username: &str,
    password: &str,
    database: &str,
    data_nodes: &[&ServiceMemberInfo],
    primary: Option<&str>,
    endpoint_port: Option<u16>,
) -> HashMap<String, String> {
    use temps_network::primary_endpoint::NODE_ENDPOINT_HOST;
    use temps_providers_postgres::app_connection as conn;

    let hosts: Vec<(String, i32)> = data_nodes
        .iter()
        .map(|n| {
            (
                n.hostname
                    .clone()
                    .unwrap_or_else(|| n.container_name.clone()),
                n.port.unwrap_or(DEFAULT_POSTGRES_PORT),
            )
        })
        .collect();
    let host_refs: Vec<(&str, i32)> = hosts.iter().map(|(h, p)| (h.as_str(), *p)).collect();
    let endpoint = endpoint_port.map(|port| (NODE_ENDPOINT_HOST, i32::from(port)));
    let url_hosts: Vec<(&str, i32)> = endpoint
        .into_iter()
        .chain(host_refs.iter().copied())
        .collect();

    let mut env_vars = HashMap::new();
    env_vars.insert("POSTGRES_USER".to_string(), username.to_string());
    env_vars.insert("POSTGRES_PASSWORD".to_string(), password.to_string());
    env_vars.insert("POSTGRES_DB".to_string(), database.to_string());
    env_vars.insert(
        "POSTGRES_URL".to_string(),
        conn::ha_app_url(username, password, &url_hosts, database),
    );

    let member_primary = || {
        primary
            .and_then(|name| data_nodes.iter().position(|n| n.container_name == name))
            .or((!host_refs.is_empty()).then_some(0))
            .and_then(|index| host_refs.get(index).copied())
    };
    if let Some((host, port)) = endpoint.or_else(member_primary) {
        env_vars.insert(
            conn::PRIMARY_URL_ENV.to_string(),
            conn::single_host_app_url(username, password, host, port, database),
        );
    }
    env_vars.insert(
        conn::CONNECT_TIMEOUT_ENV.to_string(),
        conn::CONNECT_TIMEOUT_SECS.to_string(),
    );
    let (host, port) = host_and_port(endpoint, &host_refs);
    env_vars.insert("POSTGRES_HOST".to_string(), host);
    env_vars.insert("POSTGRES_PORT".to_string(), port);
    env_vars
}

/// The running data members (not the monitor) whose node is not in `lost`,
/// in the order drivers try them.
pub(super) fn reachable_data_members<'a>(
    members: &'a [ServiceMemberInfo],
    lost: &HashMap<i32, super::node_loss::LostNode>,
) -> Vec<&'a ServiceMemberInfo> {
    members
        .iter()
        .filter(|member| !is_role_monitor(&member.role) && member.status == "running")
        .filter(|member| {
            member
                .node_id
                .is_none_or(|node_id| !lost.contains_key(&node_id))
        })
        .collect()
}

/// The lost node of a cluster with no reachable data member because its
/// data members sit on lost nodes, whether still `running` (failover not
/// done yet) or already marked `unreachable` by it: a deployment must then
/// be refused rather than provision a database or get credentials without
/// addresses. `None` when a data member remains, or none was running or
/// lost (a stopped cluster).
fn all_data_members_lost<'a>(
    members: &[ServiceMemberInfo],
    reachable: &[&ServiceMemberInfo],
    lost: &'a HashMap<i32, super::node_loss::LostNode>,
) -> Option<&'a super::node_loss::LostNode> {
    if !reachable.is_empty() {
        return None;
    }
    members
        .iter()
        .filter(|member| {
            !is_role_monitor(&member.role)
                && (member.status == "running"
                    || member.status == super::node_loss::MEMBER_STATUS_UNREACHABLE)
        })
        .find_map(|member| member.node_id.and_then(|node_id| lost.get(&node_id)))
}

/// `POSTGRES_HOST` and `POSTGRES_PORT` for a cluster, always describing the
/// same hosts (F-ha-10).
///
/// With the stable primary endpoint they name it alone, like
/// `POSTGRES_PRIMARY_URL`: one host and one port any driver accepts, and a
/// switchover needs no redeploy. Without it they list the members in libpq's
/// `PGHOST`/`PGPORT` form: one port per host, collapsed to one value when
/// every member listens on the same port. A single port beside several hosts
/// would send every host but the first to the wrong port.
fn host_and_port(endpoint: Option<(&str, i32)>, members: &[(&str, i32)]) -> (String, String) {
    if let Some((host, port)) = endpoint {
        return (host.to_string(), port.to_string());
    }
    let Some((_, first_port)) = members.first() else {
        return (String::new(), DEFAULT_POSTGRES_PORT.to_string());
    };
    let hosts = members
        .iter()
        .map(|(host, _)| *host)
        .collect::<Vec<_>>()
        .join(",");
    let port = if members.iter().all(|(_, port)| port == first_port) {
        first_port.to_string()
    } else {
        members
            .iter()
            .map(|(_, port)| port.to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    (hosts, port)
}

const DEFAULT_POSTGRES_PORT: i32 = 5432;

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "docker-tests")]
    use crate::externalsvc::ServiceType;
    use crate::services::test_support::*;
    use chrono::Utc;
    #[cfg(feature = "docker-tests")]
    use serde_json::Value as JsonValue;
    use std::collections::HashMap;
    use std::sync::Arc;
    use temps_entities::project_services;

    fn data_member(ordinal: i32, hostname: Option<&str>, port: Option<i32>) -> ServiceMemberInfo {
        ServiceMemberInfo {
            id: ordinal,
            role: "replica".to_string(),
            node_id: Some(ordinal),
            container_name: format!("postgres-orders-node-{ordinal}"),
            hostname: hostname.map(str::to_string),
            port,
            status: "running".to_string(),
            ordinal,
            compute_ip: None,
            provisioning_step: None,
            provisioning_error: None,
            monitor_dropped_at: None,
            created_at: chrono::Utc::now(),
            live_state: None,
        }
    }

    /// CodeRabbit on #2287: a failover queues its redeploys before it marks
    /// the lost node's members, so the connection settings leave out a
    /// member on a lost node even while its row still reads `running`, and
    /// keep the others.
    #[test]
    fn members_on_a_lost_node_are_left_out_of_the_connection_settings() {
        let mut members = two_members();
        members.push(data_member(
            3,
            Some("orders-3.orders.temps.local"),
            Some(6043),
        ));
        let mut monitor = data_member(4, None, None);
        monitor.role = "monitor".to_string();
        members.push(monitor);
        let lost = HashMap::from([(
            2,
            super::super::node_loss::LostNode {
                node_id: 2,
                node_name: "worker-2".to_string(),
            },
        )]);
        let kept: Vec<i32> = reachable_data_members(&members, &lost)
            .iter()
            .map(|member| member.ordinal)
            .collect();
        assert_eq!(kept, vec![1, 3]);
        let all: Vec<i32> = reachable_data_members(&members, &HashMap::new())
            .iter()
            .map(|member| member.ordinal)
            .collect();
        assert_eq!(all, vec![1, 2, 3], "the monitor is never a data member");
    }

    /// CodeRabbit on #2287: when node loss leaves a cluster no data member,
    /// a deployment is refused naming the lost node instead of getting
    /// credentials without addresses; with one left, or none running anyway,
    /// nothing is refused.
    #[test]
    fn a_cluster_whose_data_members_are_all_lost_names_the_lost_node() {
        let members = two_members();
        let both_lost = HashMap::from([
            (
                1,
                super::super::node_loss::LostNode {
                    node_id: 1,
                    node_name: "worker-1".to_string(),
                },
            ),
            (
                2,
                super::super::node_loss::LostNode {
                    node_id: 2,
                    node_name: "worker-2".to_string(),
                },
            ),
        ]);
        let reachable = reachable_data_members(&members, &both_lost);
        assert_eq!(
            all_data_members_lost(&members, &reachable, &both_lost).map(|node| node.node_id),
            Some(1)
        );

        let one_lost = HashMap::from([(
            2,
            super::super::node_loss::LostNode {
                node_id: 2,
                node_name: "worker-2".to_string(),
            },
        )]);
        let reachable = reachable_data_members(&members, &one_lost);
        assert!(all_data_members_lost(&members, &reachable, &one_lost).is_none());

        // CodeRabbit on #2287: once failover marked them `unreachable` they
        // are still lost, and the deployment is still refused.
        let mut marked = two_members();
        for member in &mut marked {
            member.status = "unreachable".to_string();
        }
        let reachable = reachable_data_members(&marked, &both_lost);
        assert_eq!(
            all_data_members_lost(&marked, &reachable, &both_lost).map(|node| node.node_id),
            Some(1)
        );

        let mut stopped = two_members();
        for member in &mut stopped {
            member.status = "stopped".to_string();
        }
        let reachable = reachable_data_members(&stopped, &both_lost);
        assert!(
            all_data_members_lost(&stopped, &reachable, &both_lost).is_none(),
            "no member was running: not a node loss"
        );
    }

    fn two_members() -> Vec<ServiceMemberInfo> {
        vec![
            data_member(1, Some("orders-1.orders.temps.local"), Some(6041)),
            data_member(2, Some("orders-2.orders.temps.local"), Some(6042)),
        ]
    }

    /// The variables a linked app reads keep their names and shapes, and the
    /// multi-host URL gains the dead-peer bound (F-ha-5).
    #[test]
    fn a_cluster_link_keeps_every_existing_variable_and_bounds_the_hang() {
        let members = two_members();
        let refs: Vec<&ServiceMemberInfo> = members.iter().collect();
        let env = cluster_app_env_vars("app", "secret", "orders_prod", &refs, None, None);

        assert_eq!(
            env["POSTGRES_URL"],
            "postgresql://app:secret@orders-1.orders.temps.local:6041,\
             orders-2.orders.temps.local:6042/orders_prod\
             ?target_session_attrs=read-write&tcp_user_timeout=30000"
        );
        assert_eq!(
            env["POSTGRES_HOST"],
            "orders-1.orders.temps.local,orders-2.orders.temps.local"
        );
        assert_eq!(
            env["POSTGRES_PORT"], "6041,6042",
            "one port per host: the second member does not listen on 6041 (F-ha-10)"
        );
        assert_eq!(env["POSTGRES_USER"], "app");
        assert_eq!(env["POSTGRES_PASSWORD"], "secret");
        assert_eq!(env["POSTGRES_DB"], "orders_prod");
        assert_eq!(env["PGCONNECT_TIMEOUT"], "3");
    }

    /// node-postgres cannot parse the multi-host URL (F-app-5); it gets a
    /// single-host one naming the member the monitor reports writable.
    #[test]
    fn the_single_host_url_names_the_live_primary() {
        let members = two_members();
        let refs: Vec<&ServiceMemberInfo> = members.iter().collect();
        let env = cluster_app_env_vars(
            "app",
            "secret",
            "orders_prod",
            &refs,
            Some("postgres-orders-node-2"),
            None,
        );
        assert_eq!(
            env["POSTGRES_PRIMARY_URL"],
            "postgresql://app:secret@orders-2.orders.temps.local:6042/orders_prod"
        );
    }

    /// With the primary unknown (monitor unreachable, or a member the list
    /// does not hold), the first member stands in: the same host libpq tries
    /// first.
    #[test]
    fn the_single_host_url_falls_back_to_the_first_member() {
        let members = two_members();
        let refs: Vec<&ServiceMemberInfo> = members.iter().collect();
        for primary in [None, Some("postgres-orders-node-9")] {
            let env = cluster_app_env_vars("app", "secret", "orders_prod", &refs, primary, None);
            assert_eq!(
                env["POSTGRES_PRIMARY_URL"],
                "postgresql://app:secret@orders-1.orders.temps.local:6041/orders_prod",
                "primary {primary:?}"
            );
        }
    }

    /// F-ha-7: with the cluster's stable primary endpoint, the single-host
    /// URL names it instead of whichever member was primary at deploy time,
    /// so a running app follows a switchover; the multi-host URL tries it
    /// first and keeps the members as the fallback, with every #2281
    /// parameter. The other variables keep their names and values.
    #[test]
    fn both_urls_name_the_stable_endpoint_and_the_members_stay_the_fallback() {
        let members = two_members();
        let refs: Vec<&ServiceMemberInfo> = members.iter().collect();
        for primary in [None, Some("postgres-orders-node-2")] {
            let env =
                cluster_app_env_vars("app", "secret", "orders_prod", &refs, primary, Some(6040));
            assert_eq!(
                env["POSTGRES_PRIMARY_URL"],
                "postgresql://app:secret@temps-node.internal:6040/orders_prod",
                "the endpoint, not the member primary at deploy time ({primary:?})"
            );
            assert_eq!(
                env["POSTGRES_URL"],
                "postgresql://app:secret@temps-node.internal:6040,\
                 orders-1.orders.temps.local:6041,orders-2.orders.temps.local:6042/orders_prod\
                 ?target_session_attrs=read-write&tcp_user_timeout=30000"
            );
            assert_eq!(env["PGCONNECT_TIMEOUT"], "3");
            assert_eq!(
                (env["POSTGRES_HOST"].as_str(), env["POSTGRES_PORT"].as_str()),
                ("temps-node.internal", "6040"),
                "the endpoint alone, like POSTGRES_PRIMARY_URL (F-ha-10)"
            );
        }
    }

    /// F-ha-10: `POSTGRES_HOST` and `POSTGRES_PORT` read together as libpq
    /// reads `PGHOST`/`PGPORT` reach every member on its own port; members on
    /// one port keep a single value, which drivers that want a number accept.
    #[test]
    fn host_and_port_describe_the_same_members() {
        let members = two_members();
        let refs: Vec<&ServiceMemberInfo> = members.iter().collect();
        let env = cluster_app_env_vars("app", "secret", "orders_prod", &refs, None, None);
        let hosts: Vec<&str> = env["POSTGRES_HOST"].split(',').collect();
        let ports: Vec<&str> = env["POSTGRES_PORT"].split(',').collect();
        assert_eq!(hosts.len(), ports.len());
        assert_eq!(
            hosts.into_iter().zip(ports).collect::<Vec<_>>(),
            vec![
                ("orders-1.orders.temps.local", "6041"),
                ("orders-2.orders.temps.local", "6042"),
            ]
        );

        let same_port = [
            data_member(1, Some("orders-1.orders.temps.local"), Some(5432)),
            data_member(2, Some("orders-2.orders.temps.local"), Some(5432)),
        ];
        let refs: Vec<&ServiceMemberInfo> = same_port.iter().collect();
        let env = cluster_app_env_vars("app", "secret", "orders_prod", &refs, None, None);
        assert_eq!(env["POSTGRES_PORT"], "5432");

        let env = cluster_app_env_vars("app", "secret", "orders_prod", &[], None, None);
        assert_eq!(
            (env["POSTGRES_HOST"].as_str(), env["POSTGRES_PORT"].as_str()),
            ("", "5432"),
            "no member: no host, the default port"
        );
    }

    /// Both URLs still parse as libpq-family drivers read them
    /// (tokio-postgres here), with the endpoint first.
    #[test]
    fn the_endpoint_urls_parse_in_both_driver_families() {
        let members = two_members();
        let refs: Vec<&ServiceMemberInfo> = members.iter().collect();
        let env = cluster_app_env_vars("app", "p@ss", "orders_prod", &refs, None, Some(6040));

        let multi: tokio_postgres::Config = env["POSTGRES_URL"].parse().unwrap();
        assert_eq!(multi.get_ports(), &[6040, 6041, 6042]);
        assert_eq!(
            multi.get_target_session_attrs(),
            tokio_postgres::config::TargetSessionAttrs::ReadWrite
        );
        // The single-host URL is `single_host_app_url`'s, whose WHATWG
        // parsing `app_connection` tests; here only its host and port change.
        let single: tokio_postgres::Config = env["POSTGRES_PRIMARY_URL"].parse().unwrap();
        assert_eq!(
            single.get_hosts(),
            &[tokio_postgres::config::Host::Tcp(
                "temps-node.internal".to_string()
            )]
        );
        assert_eq!(single.get_ports(), &[6040]);
        assert_eq!(single.get_password(), Some(&b"p@ss"[..]));
    }

    #[test]
    fn a_member_without_hostname_or_port_is_addressed_by_container_name_and_5432() {
        let members = [data_member(1, None, None)];
        let refs: Vec<&ServiceMemberInfo> = members.iter().collect();
        let env = cluster_app_env_vars("app", "secret", "orders_prod", &refs, None, None);
        assert_eq!(
            env["POSTGRES_URL"],
            "postgresql://app:secret@postgres-orders-node-1:5432/orders_prod\
             ?target_session_attrs=read-write&tcp_user_timeout=30000"
        );
        assert_eq!(
            env["POSTGRES_PRIMARY_URL"],
            "postgresql://app:secret@postgres-orders-node-1:5432/orders_prod"
        );
        assert_eq!(env["POSTGRES_HOST"], "postgres-orders-node-1");
        assert_eq!(env["POSTGRES_PORT"], "5432");
    }

    /// How many database queries building a cluster's variables runs for
    /// `purpose`. The cluster has no monitor, so the health probe stops
    /// right after loading the members: a second query means the monitor
    /// lookup ran, with no network involved.
    async fn cluster_env_queries(
        purpose: ClusterEnvPurpose,
        resource_name: Option<&str>,
    ) -> Option<usize> {
        let members = vec![
            cluster_member(1, "replica", "running"),
            cluster_member(2, "replica", "running"),
        ];
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![members.clone(), members])
                .into_connection(),
        );
        let manager = mock_manager(db.clone())?;
        let mut service = encrypted_service_model(7, serde_json::json!({}));
        service.topology = "cluster".to_string();

        let vars = manager
            .build_cluster_env_vars_for_resource(&service, &HashMap::new(), resource_name, purpose)
            .await
            .unwrap()
            .expect("a cluster yields variables");
        let database = resource_name.unwrap_or("postgres");
        assert_eq!(vars["POSTGRES_DB"], database);
        assert_eq!(
            vars["POSTGRES_PRIMARY_URL"],
            format!("postgresql://postgres:@postgres-ha-1:5432/{database}")
        );

        drop(manager);
        let db = Arc::try_unwrap(db).expect("the manager held the only other handle");
        Some(db.into_transaction_log().len())
    }

    /// Previews and listings must not wait on the monitor; only a
    /// deployment asks it which member is primary.
    #[tokio::test]
    async fn only_a_deployment_asks_the_monitor_for_the_primary() {
        let Some(preview) = cluster_env_queries(ClusterEnvPurpose::Preview, None).await else {
            println!("Docker not available, skipping test");
            return;
        };
        let deployment = cluster_env_queries(ClusterEnvPurpose::Deployment, None)
            .await
            .expect("Docker client was available a moment ago");
        assert_eq!(preview, 1, "a preview only loads the members");
        assert_eq!(deployment, 2, "a deployment also probes the cluster health");
    }

    /// The members of a cluster with a monitor port, its data members on
    /// worker 3, and the worker node ids the database lists as running apps.
    fn endpoint_cluster_db(workers: &[i32]) -> Arc<sea_orm::DatabaseConnection> {
        let on_worker = |ordinal| {
            let mut member = cluster_member(ordinal, "replica", "running");
            member.node_id = Some(3);
            member
        };
        endpoint_cluster_db_with(vec![on_worker(1), on_worker(2)], workers)
    }

    fn endpoint_cluster_db_with(
        data_members: Vec<temps_entities::service_members::Model>,
        workers: &[i32],
    ) -> Arc<sea_orm::DatabaseConnection> {
        let mut monitor = cluster_member(0, "monitor", "running");
        monitor.port = Some(6040);
        let mut members = vec![monitor];
        members.extend(data_members);
        let worker_rows: Vec<std::collections::BTreeMap<&str, sea_orm::Value>> = workers
            .iter()
            .map(|id| std::collections::BTreeMap::from([("id", sea_orm::Value::Int(Some(*id)))]))
            .collect();
        // The members' nodes, read to leave out members on a lost one: all
        // active and reporting.
        let mut member_nodes: Vec<temps_entities::nodes::Model> = members
            .iter()
            .filter_map(|member| member.node_id)
            .collect::<std::collections::BTreeSet<i32>>()
            .into_iter()
            .map(|id| {
                let mut node = nodes_test_model(id);
                node.last_heartbeat = Some(Utc::now());
                node
            })
            .collect();
        member_nodes.sort_by_key(|node| node.id);
        let mut db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results(vec![members]);
        if !member_nodes.is_empty() {
            db = db.append_query_results(vec![member_nodes]);
        }
        Arc::new(db.append_query_results(vec![worker_rows]).into_connection())
    }

    async fn endpoint_cluster_vars(
        manager: &ExternalServiceManager,
        purpose: ClusterEnvPurpose,
    ) -> HashMap<String, String> {
        let mut service = encrypted_service_model(7, serde_json::json!({}));
        service.topology = "cluster".to_string();
        manager
            .build_cluster_env_vars_for_resource(&service, &HashMap::new(), None, purpose)
            .await
            .unwrap()
            .expect("a cluster yields variables")
    }

    /// A cluster with a stable primary endpoint that every node serves does
    /// not ask the monitor at deploy time: the endpoint, not the deploy-time
    /// primary, is what the app's variables name.
    #[tokio::test]
    async fn a_deployment_with_a_primary_endpoint_does_not_ask_the_monitor() {
        let db = endpoint_cluster_db(&[3]);
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker not available, skipping test");
            return;
        };
        manager.primary_endpoints.worker_serves(3, [6040]);

        let vars = endpoint_cluster_vars(&manager, ClusterEnvPurpose::Deployment).await;
        assert_eq!(
            vars["POSTGRES_PRIMARY_URL"],
            "postgresql://postgres:@temps-node.internal:6040/postgres"
        );
        assert!(
            vars["POSTGRES_URL"]
                .starts_with("postgresql://postgres:@temps-node.internal:6040,postgres-ha-1:5432,"),
            "{}",
            vars["POSTGRES_URL"]
        );

        drop(manager);
        let db = Arc::try_unwrap(db).expect("the manager held the only other handle");
        assert_eq!(
            db.into_transaction_log().len(),
            3,
            "only the members, their nodes and the worker nodes are loaded"
        );
    }

    /// One worker that does not serve the endpoint (Docker in a VM, an agent
    /// older than the endpoint) would give its app containers a name they
    /// cannot resolve, so every app keeps the members' addresses.
    #[tokio::test]
    async fn a_worker_that_does_not_serve_the_endpoint_keeps_apps_on_member_addresses() {
        let db = endpoint_cluster_db(&[3, 4]);
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker not available, skipping test");
            return;
        };
        manager.primary_endpoints.worker_serves(3, [6040]);

        let vars = endpoint_cluster_vars(&manager, ClusterEnvPurpose::Preview).await;
        assert_eq!(
            vars["POSTGRES_PRIMARY_URL"],
            "postgresql://postgres:@postgres-ha-1:5432/postgres"
        );
        assert!(
            !vars["POSTGRES_URL"].contains("temps-node.internal"),
            "{}",
            vars["POSTGRES_URL"]
        );
    }

    /// Control-plane members addressed by overlay name are published on
    /// loopback only, so a worker's endpoint cannot dial them: with workers
    /// running apps, every app keeps the members' addresses.
    #[tokio::test]
    async fn control_plane_members_workers_cannot_reach_keep_apps_on_member_addresses() {
        let overlay = |ordinal| {
            let mut member = cluster_member(ordinal, "replica", "running");
            member.hostname = Some(format!("ha-{ordinal}.ha.temps.local"));
            member
        };
        let db = endpoint_cluster_db_with(vec![overlay(1), overlay(2)], &[3]);
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker not available, skipping test");
            return;
        };
        manager.primary_endpoints.worker_serves(3, [6040]);

        let vars = endpoint_cluster_vars(&manager, ClusterEnvPurpose::Preview).await;
        assert!(
            !vars["POSTGRES_PRIMARY_URL"].contains("temps-node.internal"),
            "{}",
            vars["POSTGRES_PRIMARY_URL"]
        );
    }

    /// A project's variable preview names the app's database without
    /// creating it: creating one would query the monitor and the primary,
    /// and fail the preview whenever the monitor is down.
    #[tokio::test]
    async fn a_preview_names_the_app_database_without_creating_it() {
        let Some(queries) =
            cluster_env_queries(ClusterEnvPurpose::Preview, Some("shop_production")).await
        else {
            println!("Docker not available, skipping test");
            return;
        };
        assert_eq!(queries, 1, "a preview only loads the members");
    }

    /// A generated or operator-set password can hold any character; both
    /// URLs percent-encode it while the plain variable keeps it verbatim.
    #[test]
    fn a_password_with_uri_delimiters_is_escaped_in_both_urls() {
        let password = "p@ss:w/rd?#%";
        let members = two_members();
        let refs: Vec<&ServiceMemberInfo> = members.iter().collect();
        let env = cluster_app_env_vars("app", password, "orders_prod", &refs, None, None);
        let encoded = "p%40ss%3Aw%2Frd%3F%23%25";
        assert!(
            env["POSTGRES_URL"].starts_with(&format!("postgresql://app:{encoded}@orders-1.")),
            "{}",
            env["POSTGRES_URL"]
        );
        assert!(
            env["POSTGRES_PRIMARY_URL"]
                .starts_with(&format!("postgresql://app:{encoded}@orders-1.")),
            "{}",
            env["POSTGRES_PRIMARY_URL"]
        );
        assert_eq!(env["POSTGRES_PASSWORD"], password);
    }

    /// With no runtime option set nothing else reads the project, and an
    /// administrator's access check passes for one that doesn't exist.
    #[tokio::test]
    async fn a_project_that_does_not_exist_is_not_found_whatever_the_options() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<projects::Model>::new()])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db) else {
            println!("Docker not available, skipping test");
            return;
        };
        let error = manager
            .get_environment_variables(7, Some(999), None, EnvironmentVariableOptions::default())
            .await
            .unwrap_err();
        assert!(
            matches!(error, ExternalServiceError::ProjectNotFound { id: 999 }),
            "{error:?}"
        );
    }

    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn test_service_environment_variables() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let random_unused_port = get_unused_port();
        // Create a postgres service
        let mut params = HashMap::new();
        params.insert(
            "database".to_string(),
            JsonValue::String("envtest".to_string()),
        );
        params.insert(
            "username".to_string(),
            JsonValue::String("envuser".to_string()),
        );
        params.insert(
            "password".to_string(),
            JsonValue::String("envpass-1".to_string()),
        );
        params.insert(
            "port".to_string(),
            JsonValue::String(random_unused_port.to_string()),
        );
        params.insert(
            "host".to_string(),
            JsonValue::String("localhost".to_string()),
        );

        let request = CreateExternalServiceRequest {
            name: "env-test-service".to_string(),
            service_type: ServiceType::Postgres,
            version: Some("16".to_string()),
            parameters: params,
            node_id: None,
            topology: "standalone".to_string(),
            members: Vec::new(),
        };

        let service = manager.create_service(request).await.unwrap();
        let service_id = service.id;

        // Create a dummy project for testing
        let project_id = 1; // Assuming project with ID 1 exists or will be created

        // Get environment variables
        let env_vars_result = manager
            .get_service_environment_variables(service_id, project_id)
            .await;
        assert!(env_vars_result.is_ok());

        let env_vars = env_vars_result.unwrap();
        assert!(env_vars.contains_key("POSTGRES_DB"));
        assert!(env_vars.contains_key("POSTGRES_USER"));
        assert!(env_vars.contains_key("POSTGRES_PASSWORD"));
        assert_eq!(env_vars.get("POSTGRES_DB"), Some(&"envtest".to_string()));
        assert_eq!(env_vars.get("POSTGRES_USER"), Some(&"envuser".to_string()));

        // Cleanup
        let _ = manager.delete_service(service_id).await;
    }

    #[test]
    fn test_bulk_environment_variable_masking_is_content_agnostic() {
        let mut variables = HashMap::from([
            ("PORT".to_string(), "5432".to_string()),
            (
                "RUSTFS_OBS_ENDPOINT_METRICS_HEADERS".to_string(),
                "Authorization=Bearer%20ingest-secret".to_string(),
            ),
        ]);

        ExternalServiceManager::mask_environment_variable_values(&mut variables);

        assert_eq!(variables["PORT"], "***");
        assert_eq!(variables["RUSTFS_OBS_ENDPOINT_METRICS_HEADERS"], "***");
        assert!(!serde_json::to_string(&variables)
            .expect("masked environment variables should serialize")
            .contains("ingest-secret"));
    }

    /// A credential the assistant nests in the `env` overrides is refused
    /// like a top-level one, by name only; ordinary variables, removals and
    /// the `***` keep-marker are not credentials.
    #[test]
    fn supplied_sensitive_parameters_checks_env_overrides() {
        let supplied = ExternalServiceManager::supplied_sensitive_parameters(&HashMap::from([(
            "env".to_string(),
            serde_json::json!({
                "API_TOKEN": "typed-in-chat",
                "DB_PASSWORD": "***",
                "SENTRY_DSN": null,
                "WEBHOOK_URL": "",
                "TZ": "UTC",
            }),
        )]));
        assert_eq!(supplied, vec!["env.API_TOKEN".to_string()]);
        assert!(!supplied.join(",").contains("typed-in-chat"));
    }

    #[test]
    fn test_service_parameter_policy_does_not_mask_operational_settings() {
        assert!(ExternalServiceManager::is_sensitive_parameter("password"));
        let supplied = ExternalServiceManager::supplied_sensitive_parameters(&HashMap::from([
            ("password".to_string(), serde_json::json!("typed-in-chat")),
            ("root_password".to_string(), serde_json::json!("")),
            ("api_token".to_string(), serde_json::Value::Null),
            ("admin_password".to_string(), serde_json::json!("   ")),
            ("database".to_string(), serde_json::json!("app")),
        ]));
        assert_eq!(
            supplied,
            vec!["admin_password".to_string(), "password".to_string()]
        );
        assert!(ExternalServiceManager::is_sensitive_parameter("api_token"));
        assert!(ExternalServiceManager::is_sensitive_parameter(
            "DATABASE_URL"
        ));
        assert!(ExternalServiceManager::is_sensitive_parameter(
            "connection_string"
        ));
        assert!(ExternalServiceManager::is_sensitive_parameter(
            "keyfile_content"
        ));

        assert!(!ExternalServiceManager::is_sensitive_parameter(
            "max_connections"
        ));
        assert!(!ExternalServiceManager::is_sensitive_parameter("ssl_mode"));
        assert!(!ExternalServiceManager::is_sensitive_parameter("tls_mode"));
        assert!(!ExternalServiceManager::is_sensitive_parameter(
            "accept_invalid_certs"
        ));
    }

    #[test]
    fn test_mask_sensitive_parameter_values_returns_authoritative_names() {
        let mut parameters = HashMap::from([
            ("password".to_string(), serde_json::json!("database-secret")),
            ("api_token".to_string(), serde_json::json!("token-secret")),
            (
                "keyfile_content".to_string(),
                serde_json::json!("mongodb-replica-key"),
            ),
            ("username".to_string(), serde_json::json!("temps")),
            ("port".to_string(), serde_json::json!(5432)),
            ("max_connections".to_string(), serde_json::json!(100)),
            ("ssl_mode".to_string(), serde_json::json!("prefer")),
        ]);

        let sensitive_parameters =
            ExternalServiceManager::mask_sensitive_parameter_values(&mut parameters);

        assert_eq!(
            sensitive_parameters,
            vec!["api_token", "keyfile_content", "password"]
        );
        assert_eq!(parameters["password"], serde_json::json!("***"));
        assert_eq!(parameters["api_token"], serde_json::json!("***"));
        assert_eq!(parameters["keyfile_content"], serde_json::json!("***"));
        assert_eq!(parameters["username"], serde_json::json!("temps"));
        assert_eq!(parameters["port"], serde_json::json!(5432));
        assert_eq!(parameters["max_connections"], serde_json::json!(100));
        assert_eq!(parameters["ssl_mode"], serde_json::json!("prefer"));
    }

    #[test]
    fn test_masked_sensitive_updates_are_ignored() {
        let mut parameters = HashMap::from([
            ("password".to_string(), serde_json::json!("***")),
            ("api_token".to_string(), serde_json::json!("replacement")),
            ("username".to_string(), serde_json::json!("temps")),
        ]);

        parameters.retain(|name, value| {
            !(ExternalServiceManager::is_sensitive_parameter(name)
                && value.as_str().is_some_and(|value| value == "***"))
        });

        assert!(!parameters.contains_key("password"));
        assert_eq!(parameters["api_token"], serde_json::json!("replacement"));
        assert_eq!(parameters["username"], serde_json::json!("temps"));
    }

    async fn assert_preview_rejects_unavailable_environment(environment_id: i32) {
        let project_id = 10;
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![environment_preview_project(project_id)]])
            // The scoped `id + project_id + deleted_at IS NULL` query returns
            // no row for both foreign-project and soft-deleted environments.
            .append_query_results([Vec::<temps_entities::environments::Model>::new()])
            .into_connection();
        let manager = mock_service_manager_with_db(Arc::new(db));

        let error = manager
            .preview_project_service_environment_variables(project_id, environment_id)
            .await
            .expect_err("unavailable environment must not be used for a service preview");

        assert!(matches!(
            error,
            ExternalServiceError::EnvironmentNotFound {
                environment_id: actual_environment_id,
                project_id: 10,
            } if actual_environment_id == environment_id
        ));
    }

    #[tokio::test]
    async fn service_preview_rejects_cross_project_environment() {
        assert_preview_rejects_unavailable_environment(20).await;
    }

    #[tokio::test]
    async fn service_preview_rejects_soft_deleted_environment() {
        assert_preview_rejects_unavailable_environment(21).await;
    }

    /// The per-environment preview of a database on a worker node, asked of
    /// a server with no Docker. It used to build a local engine (failing
    /// here with "Docker unavailable", and on a server with Docker letting
    /// the engine create a container on the wrong host); the worker service
    /// was then left out of the preview. It goes to its node's agent now:
    /// this node has only a plain http:// address, so the request is refused
    /// by the agent client (credentials are only sent sealed), naming the
    /// node, and no engine is ever built here.
    #[tokio::test]
    async fn a_worker_service_is_previewed_by_its_agent_never_a_local_engine() {
        let encryption =
            temps_core::EncryptionService::new_from_password("service-parameter-reveal-test");
        let mut node = nodes_test_model(3);
        node.address = "http://127.0.0.1:9".to_string();
        node.token_encrypted = Some(encryption.encrypt_string("node-token").unwrap());
        let mut service = encrypted_service_model(
            11,
            serde_json::json!({
                "host": "localhost",
                "port": "5561",
                "username": "app",
                "password": "s3cret",
                "database": "orders",
            }),
        );
        service.node_id = Some(3);
        let link = project_services::Model {
            id: 9,
            project_id: 10,
            service_id: 11,
            database_provisioning_mode: "project_environment".to_string(),
            custom_database_name: None,
            env_aliases: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![service.clone()], vec![service]])
                .append_query_results([
                    Vec::<temps_entities::project_postgres_login_settings::Model>::new(),
                ])
                .append_query_results([vec![node]])
                .into_connection(),
        );
        let manager = control_plane_manager_with_db(db);
        assert!(
            manager.require_docker().is_err(),
            "no Docker on this server"
        );

        let error = manager
            .preview_service_environment_variables(11, &link, "shop", "production")
            .await
            .expect_err("a plain-http node is never sent the service's credentials");

        assert!(
            !matches!(error, ExternalServiceError::DockerUnavailable { .. }),
            "a local engine was built: {error}"
        );
        let message = error.to_string();
        assert!(
            message.contains("Failed to preview the runtime environment of service 11 on node 3"),
            "{message}"
        );
        assert!(message.contains("plain http://"), "{message}");
    }

    fn preview_manager(
        fake: &temps_docker_capture::FakeDocker,
        db: sea_orm::MockDatabase,
    ) -> ExternalServiceManager {
        let db = Arc::new(db.into_connection());
        ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "service-parameter-reveal-test",
            )),
            Arc::new(fake.docker()),
            Arc::new(temps_dns::DnsRegistry::new(db)),
        )
    }

    fn preview_link(service_id: i32) -> project_services::Model {
        project_services::Model {
            id: 9,
            project_id: 10,
            service_id,
            database_provisioning_mode: "project_environment".to_string(),
            custom_database_name: None,
            env_aliases: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// Review of #2555: previewing a project's environment ran the engine's
    /// `init`, which created the service's container when it was missing.
    /// A preview is configuration only: it shows the stored values and
    /// touches no container.
    #[tokio::test]
    async fn a_preview_never_creates_or_starts_a_container() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let service = encrypted_service_model(
            11,
            serde_json::json!({
                "host": "localhost",
                "port": "5561",
                "username": "app",
                "password": "s3cret",
                "database": "orders",
            }),
        );
        let manager = preview_manager(
            &fake,
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![service.clone()], vec![service]])
                .append_query_results([Vec::<
                    temps_entities::project_postgres_login_settings::Model,
                >::new()]),
        );

        let environment = manager
            .preview_service_environment_variables(11, &preview_link(11), "shop", "production")
            .await
            .expect("the stored configuration is enough");
        assert_eq!(
            environment
                .variables
                .get("POSTGRES_PASSWORD")
                .map(String::as_str),
            Some("s3cret")
        );
        assert!(
            fake.calls().is_empty(),
            "a preview reached Docker: {:?}",
            fake.calls()
        );
    }

    /// A preview that reads the running service (Redis's database number)
    /// is refused for a service that is not running where it is stored,
    /// and sends its password nowhere.
    #[tokio::test]
    async fn a_preview_that_reads_the_service_only_reads_its_own_running_container() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind a loopback port");
        let port = listener.local_addr().expect("local address").port();
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let mut service = encrypted_service_model(
            12,
            serde_json::json!({
                "host": "localhost",
                "port": port.to_string(),
                "password": "redis-password",
            }),
        );
        service.service_type = "redis".to_string();
        let container =
            crate::externalsvc::RedisService::new(service.name.clone(), Arc::new(fake.docker()))
                .get_docker_container_name();
        fake.respond(
            temps_docker_capture::Method::GET,
            &format!("/containers/{container}/json"),
            200,
            serde_json::json!({
                "Id": container,
                "Config": { "Labels": { "temps.service_name": service.name.clone() } },
                "State": { "Running": false },
                "NetworkSettings": { "Ports": {} },
            }),
        );
        let manager = preview_manager(
            &fake,
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![service.clone()], vec![service]]),
        );

        let error = manager
            .preview_service_environment_variables(12, &preview_link(12), "shop", "production")
            .await
            .expect_err("a stopped service is not read");
        assert!(error.to_string().contains("not running"), "{error}");
        assert!(
            fake.calls()
                .iter()
                .all(|call| call.to_string().starts_with("GET ")),
            "a preview changed a container: {:?}",
            fake.calls()
        );
        let contacted =
            tokio::time::timeout(std::time::Duration::from_millis(300), listener.accept()).await;
        assert!(contacted.is_err(), "the stored port was connected to");
    }

    #[tokio::test]
    async fn runtime_credentials_reject_cross_project_environment_before_provisioning() {
        let service = encrypted_service_model(
            71,
            serde_json::json!({
                "username": "app",
                "password": "secret",
                "database": "postgres"
            }),
        );
        let link = project_services::Model {
            id: 9,
            project_id: 10,
            service_id: 71,
            database_provisioning_mode: "project_environment".to_string(),
            custom_database_name: None,
            env_aliases: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![service]])
            .append_query_results([vec![link]])
            // Environment 20 belongs to another project, so the combined
            // id + project_id + deleted_at query returns no row.
            .append_query_results([Vec::<temps_entities::environments::Model>::new()])
            .into_connection();
        let manager = mock_service_manager_with_db(Arc::new(db));

        let error = manager
            .get_runtime_env_vars(71, 10, 20)
            .await
            .expect_err("cross-project environment must be rejected");

        assert!(matches!(
            error,
            ExternalServiceError::EnvironmentNotFound {
                environment_id: 20,
                project_id: 10
            }
        ));
    }

    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn test_masked_environment_variables() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        // Find a random unused port on the system

        let random_unused_port = get_unused_port();

        // Create a service with sensitive parameters
        let mut params = HashMap::new();
        params.insert(
            "database".to_string(),
            JsonValue::String("testdb".to_string()),
        );
        params.insert(
            "username".to_string(),
            JsonValue::String("user".to_string()),
        );
        params.insert(
            "password".to_string(),
            JsonValue::String("secret123".to_string()),
        );
        params.insert(
            "port".to_string(),
            JsonValue::String(random_unused_port.to_string()),
        );

        let request = CreateExternalServiceRequest {
            name: "masked-test".to_string(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: params,
            node_id: None,
            topology: "standalone".to_string(),
            members: Vec::new(),
        };

        let service = manager.create_service(request).await.unwrap();
        let service_id = service.id;

        // Get masked environment variables
        let masked_vars = manager
            .get_service_preview_environment_variables_masked(service_id)
            .await;

        assert!(masked_vars.is_ok());
        let vars = masked_vars.unwrap();

        // Bulk responses mask every value; credential-bearing content can
        // appear under otherwise operational-looking keys.
        assert_eq!(vars.get("POSTGRES_PASSWORD"), Some(&"***".to_string()));
        assert_eq!(vars.get("POSTGRES_DB"), Some(&"***".to_string()));
        assert_eq!(vars.get("POSTGRES_USER"), Some(&"***".to_string()));

        // Cleanup
        let _ = manager.delete_service(service_id).await;
    }
}
