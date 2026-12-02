// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The per-sandbox data network that connects a sandbox to its linked
//! services' containers.

use super::*;
use temps_sandbox_providers::docker::SANDBOX_NO_PROXY;

impl SandboxService {
    /// Put the workspace and only the databases linked to its application
    /// projects on a private, internal Docker network. This grants direct
    /// data-plane reachability without placing a reusable Temps API token in
    /// the sandbox and without exposing unrelated tenants' services.
    pub async fn synchronize_application_data_network(
        &self,
        user_id: i32,
        _application_public_id: &str,
        sandbox_public_id: &str,
        project_ids: &[i32],
    ) -> Result<Vec<String>, SandboxError> {
        self.synchronize_data_network(user_id, sandbox_public_id, project_ids)
            .await
    }

    /// Reconcile the isolated data network for any sandbox from an authorized
    /// list of project IDs. The network identity belongs to the sandbox, not
    /// to whichever product surface created it.
    pub async fn synchronize_data_network(
        &self,
        user_id: i32,
        sandbox_public_id: &str,
        project_ids: &[i32],
    ) -> Result<Vec<String>, SandboxError> {
        let row = self.find_by_public_id(sandbox_public_id, user_id).await?;
        let key = managed_application_id_from_name(&row.name).unwrap_or(sandbox_public_id);
        let _workspace_mutation = self.lock_application_workspace(key).await;
        let row = self.find_by_public_id(sandbox_public_id, user_id).await?;
        self.configure_application_data_network_locked(&row, project_ids)
            .await
    }

    pub(super) async fn configure_application_data_network_locked(
        &self,
        row: &sandboxes::Model,
        project_ids: &[i32],
    ) -> Result<Vec<String>, SandboxError> {
        let containers = self
            .application_data_service_containers(project_ids)
            .await?;
        let network_name = sandbox_data_network_name(&row.public_id)?;
        self.registry
            .configure_application_network(row.id, &row.public_id, &network_name, &containers)
            .await
            .map_err(|error| from_agent_error(&row.public_id, error))?;
        Ok(containers)
    }

    /// Return the database containers currently implied by the committed
    /// project topology without changing container or network state.
    pub async fn application_data_service_count(
        &self,
        project_ids: &[i32],
    ) -> Result<usize, SandboxError> {
        Ok(self
            .application_data_service_containers(project_ids)
            .await?
            .len())
    }

    /// Rebuild the private network from the sandbox's links and return the
    /// containers now on it.
    pub(super) async fn rebuild_network(
        &self,
        row: &sandboxes::Model,
    ) -> Result<Vec<String>, SandboxError> {
        let containers = self.scoped_service_containers(row).await?;
        let network_name = sandbox_data_network_name(&row.public_id)?;
        self.registry
            .configure_application_network(row.id, &row.public_id, &network_name, &containers)
            .await
            .map_err(|error| from_agent_error(&row.public_id, error))?;
        Ok(containers)
    }

    /// The containers of the services the sandbox is linked to, as each
    /// service's engine names them. A service no engine covers contributes
    /// none, so it stays off the sandbox's network.
    async fn scoped_service_containers(
        &self,
        row: &sandboxes::Model,
    ) -> Result<Vec<String>, SandboxError> {
        let links = self.linked_services_of(row.id).await?;
        self.containers_of_links(row, &links).await
    }

    /// [`Self::scoped_service_containers`] for links already read.
    pub(super) async fn containers_of_links(
        &self,
        row: &sandboxes::Model,
        links: &[LinkedService],
    ) -> Result<Vec<String>, SandboxError> {
        if links.is_empty() {
            return Ok(Vec::new());
        }
        let provider = self.credentials_provider()?;
        let mut containers = Vec::new();
        for link in links {
            let named = provider
                .sandbox_access_containers(link.service_id)
                .await
                .map_err(|error| SandboxError::RuntimeCredentialsFailed {
                    sandbox_id: row.public_id.clone(),
                    service_id: link.service_id,
                    reason: error.to_string(),
                })?;
            containers.extend(named);
        }
        containers.sort();
        containers.dedup();
        Ok(containers)
    }

    /// The containers of every local service linked to `project_ids`.
    ///
    /// Services and cluster members are read in batches and named from what
    /// is stored (a member's or the service's container name, or the type's
    /// conventional name). A service that leaves no name that way (an S3
    /// service without a stored container name) is named by its sandbox
    /// access engine, the same source that names the host in the scoped
    /// credentials, so its container joins next to the databases. A service
    /// deleted while it is being resolved is left off; any other failure to
    /// resolve one fails the reconciliation, because a partial list would
    /// detach a container that is still linked.
    async fn application_data_service_containers(
        &self,
        project_ids: &[i32],
    ) -> Result<Vec<String>, SandboxError> {
        let links = project_services::Entity::find()
            .filter(project_services::Column::ProjectId.is_in(project_ids.iter().copied()))
            .all(self.db.as_ref())
            .await?;
        let service_ids = links
            .iter()
            .map(|link| link.service_id)
            .collect::<std::collections::HashSet<_>>();
        let services = if service_ids.is_empty() {
            Vec::new()
        } else {
            external_services::Entity::find()
                .filter(external_services::Column::Id.is_in(service_ids.iter().copied()))
                .all(self.db.as_ref())
                .await?
        };
        let service_ids = services
            .iter()
            .map(|service| service.id)
            .collect::<std::collections::HashSet<_>>();
        let members = if service_ids.is_empty() {
            Vec::new()
        } else {
            service_members::Entity::find()
                .filter(service_members::Column::ServiceId.is_in(service_ids.iter().copied()))
                .filter(service_members::Column::NodeId.is_null())
                .all(self.db.as_ref())
                .await?
        };
        let mut containers = Vec::new();
        let mut unnamed = Vec::new();
        for service in services {
            if service.node_id.is_some() {
                continue;
            }
            let service_members = members
                .iter()
                .filter(|member| member.service_id == service.id)
                .map(|member| member.container_name.clone())
                .collect::<Vec<_>>();
            if !service_members.is_empty() {
                containers.extend(service_members);
                continue;
            }
            let derived =
                service
                    .container_name
                    .unwrap_or_else(|| match service.service_type.as_str() {
                        "postgres" => format!("postgres-{}", service.name),
                        "redis" => format!("redis-{}", service.name),
                        "mongodb" => format!("temps-mongodb-{}", service.name),
                        "mariadb" | "mysql" => format!("mariadb-{}", service.name),
                        _ => String::new(),
                    });
            if derived.is_empty() {
                unnamed.push(service.id);
            } else {
                containers.push(derived);
            }
        }
        if !unnamed.is_empty() {
            match self.runtime_credentials.as_ref() {
                Some(provider) => {
                    for service_id in unnamed {
                        match provider.sandbox_access_containers(service_id).await {
                            Ok(named) => containers.extend(named),
                            Err(error) => {
                                // Deleted since the batched read (the engine
                                // reads the row again): nothing left to reach.
                                // Anything else may be transient, and a
                                // partial list would detach a container that
                                // is still linked, so fail instead.
                                let still_exists =
                                    external_services::Entity::find_by_id(service_id)
                                        .one(self.db.as_ref())
                                        .await?
                                        .is_some();
                                if still_exists {
                                    return Err(SandboxError::Unavailable {
                                        reason: format!(
                                            "the containers of service {service_id}, linked to \
                                             projects {project_ids:?}, could not be resolved for \
                                             the sandbox data network: {error}"
                                        ),
                                    });
                                }
                                tracing::debug!(
                                    service_id,
                                    ?project_ids,
                                    "linked service was deleted while the sandbox data network \
                                     was being resolved; leaving it off"
                                );
                            }
                        }
                    }
                }
                None => tracing::warn!(
                    services = ?unnamed,
                    ?project_ids,
                    "left linked services off the sandbox data network: no runtime \
                     credential provider is registered to name their containers"
                ),
            }
        }
        containers.sort();
        containers.dedup();
        Ok(containers)
    }

    /// Reconcile every running application workspace linked to a project
    /// after that project's service topology changes. Revocations are applied
    /// from the committed database topology; if Docker cannot confirm the
    /// narrower membership, compute is stopped so existing sockets cannot
    /// retain access behind the control plane's back.
    pub async fn reconcile_application_networks_for_project(
        &self,
        project_id: i32,
    ) -> Result<(), SandboxError> {
        let sandboxes_result = self.reconcile_project_sandbox_networks(project_id).await;
        let workspaces_result = self
            .reconcile_workspace_networks_for_project(project_id)
            .await;
        sandboxes_result.and(workspaces_result)
    }

    /// Reconcile the data network of every sandbox attached to `project_id`
    /// that joined it by asking for its runtime environment, so a service
    /// unlinked from the project is taken off those networks too, not only
    /// off application workspaces'. A sandbox that never asked is left alone:
    /// it has no data network to narrow, and creating one would spend the
    /// daemon's finite address pool. Application workspaces are reconciled
    /// across all their projects by the workspace path instead.
    ///
    /// A sandbox whose network cannot be reconciled is stopped, so it cannot
    /// keep using a connection the topology no longer grants; only a running
    /// one that could not be stopped either is reported as a failure.
    async fn reconcile_project_sandbox_networks(
        &self,
        project_id: i32,
    ) -> Result<(), SandboxError> {
        let rows = sandboxes::Entity::find()
            .filter(sandboxes::Column::ProjectId.eq(project_id))
            .filter(sandboxes::Column::Status.ne("destroyed"))
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .filter(|row| managed_application_id_from_name(&row.name).is_none())
            .collect::<Vec<_>>();
        if rows.is_empty() {
            return Ok(());
        }
        let joined = sandbox_events::Entity::find()
            .select_only()
            .column(sandbox_events::Column::SandboxId)
            .distinct()
            .filter(sandbox_events::Column::EventType.eq("runtime_credentials_issued"))
            .filter(sandbox_events::Column::SandboxId.is_in(rows.iter().map(|row| row.id)))
            .into_tuple::<i32>()
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .collect::<std::collections::HashSet<_>>();
        let mut first_error = None;
        for row in rows.into_iter().filter(|row| joined.contains(&row.id)) {
            let _sandbox_mutation = self.lock_application_workspace(&row.public_id).await;
            if let Err(error) = self
                .configure_application_data_network_locked(&row, &[project_id])
                .await
            {
                tracing::error!(
                    sandbox_id = %row.public_id,
                    project_id,
                    error = %error,
                    "could not narrow a project sandbox's data network after a topology change; \
                     stopping its compute"
                );
                // Stopped compute cannot use the connection. Only a running
                // sandbox that could not be stopped may still have it: that
                // is the failure to report, not a stale one whose container
                // is gone, which would otherwise block linking services.
                let (Some(user_id), "running") = (row.user_id, row.status.as_str()) else {
                    continue;
                };
                if let Err(stop_error) = self.pause_sandbox(&row.public_id, user_id).await {
                    tracing::error!(
                        sandbox_id = %row.public_id,
                        error = %stop_error,
                        "failed to stop a sandbox after its data-network reconciliation failed"
                    );
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn reconcile_workspace_networks_for_project(
        &self,
        project_id: i32,
    ) -> Result<(), SandboxError> {
        let affected_links = ai_application_projects::Entity::find()
            .filter(ai_application_projects::Column::ProjectId.eq(project_id))
            .all(self.db.as_ref())
            .await?;
        if affected_links.is_empty() {
            return Ok(());
        }
        let application_ids = affected_links
            .iter()
            .map(|link| link.application_id)
            .collect::<Vec<_>>();
        let applications = ai_applications::Entity::find()
            .filter(ai_applications::Column::Id.is_in(application_ids))
            .filter(ai_applications::Column::Status.eq("active"))
            .all(self.db.as_ref())
            .await?;

        let mut first_error = None;
        for application in applications {
            let project_ids = ai_application_projects::Entity::find()
                .filter(ai_application_projects::Column::ApplicationId.eq(application.id))
                .all(self.db.as_ref())
                .await?
                .into_iter()
                .map(|link| link.project_id)
                .collect::<Vec<_>>();
            let Some(summary) = self
                .application_workspace_summary(application.created_by, &application.public_id)
                .await?
                .filter(|summary| matches!(summary.status.as_str(), "running" | "recovering"))
            else {
                continue;
            };
            if let Err(error) = self
                .synchronize_application_data_network(
                    application.created_by,
                    &application.public_id,
                    &summary.public_id,
                    &project_ids,
                )
                .await
            {
                let quarantine_error = format!(
                    "Application data-network reconciliation failed; workspace compute was stopped: {error}"
                );
                if let Err(persist_error) = ai_application_workspaces::Entity::update_many()
                    .col_expr(
                        ai_application_workspaces::Column::DesiredState,
                        Expr::value("quarantined"),
                    )
                    .col_expr(
                        ai_application_workspaces::Column::LastError,
                        Expr::value(Some(quarantine_error)),
                    )
                    .col_expr(
                        ai_application_workspaces::Column::UpdatedAt,
                        Expr::value(Utc::now()),
                    )
                    .filter(ai_application_workspaces::Column::ApplicationId.eq(application.id))
                    .exec(self.db.as_ref())
                    .await
                {
                    tracing::error!(
                        application_id = %application.public_id,
                        error = %persist_error,
                        "Failed to persist fail-closed application workspace quarantine"
                    );
                }
                if let Err(stop_error) = self
                    .pause_sandbox(&summary.public_id, application.created_by)
                    .await
                {
                    tracing::error!(
                        application_id = %application.public_id,
                        sandbox_id = %summary.public_id,
                        error = %stop_error,
                        "Failed to stop workspace after data-network reconciliation failure"
                    );
                }
                first_error.get_or_insert(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[async_trait::async_trait]
impl temps_core::ApplicationDataNetworkReconciler for SandboxService {
    async fn project_topology_changed(
        &self,
        project_id: i32,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reconcile_application_networks_for_project(project_id)
            .await
            .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)
    }
}

pub(super) fn sandbox_data_network_name(sandbox_public_id: &str) -> Result<String, SandboxError> {
    let opaque_id = sandbox_public_id
        .strip_prefix("sbx_")
        .unwrap_or(sandbox_public_id);
    if opaque_id.is_empty()
        || opaque_id.len() > 40
        || !opaque_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(SandboxError::Validation {
            message: "sandbox data-network identifier is invalid".to_string(),
        });
    }
    Ok(format!("temps-sandbox-data-{opaque_id}"))
}

/// Let the sandbox's HTTP clients dial the data services it was joined to
/// directly, over its data network, instead of through its egress proxy.
///
/// A client that honours `HTTP_PROXY` (S3 SDKs, `curl`, Bun's `fetch`) sends
/// plain-HTTP requests to the proxy, which refuses a private destination such
/// as `rustfs-<name>:9000` whatever the sandbox's egress policy. Listing the
/// joined containers in `NO_PROXY`/`no_proxy` makes those clients connect to
/// them directly, which the data network already allows. Nothing else is
/// added, so every other destination still goes through the proxy and its
/// policy. The defaults ([`SANDBOX_NO_PROXY`]) and any value a service issued
/// are kept, a standalone `*` as the whole value; both spellings get the same
/// list.
pub(super) fn bypass_proxy_for_data_services(
    variables: &mut HashMap<String, String>,
    containers: &[String],
) {
    let hosts = containers
        .iter()
        .map(String::as_str)
        .filter(|name| is_container_host_name(name))
        .collect::<Vec<_>>();
    if hosts.is_empty() {
        return;
    }
    let issued = ["NO_PROXY", "no_proxy"]
        .into_iter()
        .filter_map(|key| variables.get(key).cloned())
        .collect::<Vec<_>>();
    // A standalone `*` already sends everything direct, and some clients
    // only honour it as the whole value: keep it as it is.
    if issued.iter().any(|value| value.trim() == "*") {
        variables.insert("NO_PROXY".to_string(), "*".to_string());
        variables.insert("no_proxy".to_string(), "*".to_string());
        return;
    }
    let mut entries: Vec<&str> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let candidates = SANDBOX_NO_PROXY
        .split(',')
        .chain(issued.iter().flat_map(|value| value.split(',')))
        .chain(hosts.iter().copied());
    for entry in candidates {
        let entry = entry.trim();
        if !entry.is_empty() && seen.insert(entry) {
            entries.push(entry);
        }
    }
    let value = entries.join(",");
    variables.insert("NO_PROXY".to_string(), value.clone());
    variables.insert("no_proxy".to_string(), value);
}

/// Whether `name` may go into `NO_PROXY`. Clients read each entry as a domain
/// suffix too (`dev` also matches `api.example.dev`), so a name goes in only
/// when its first label has a hyphen: then it can match itself and its own
/// subdomains, never a top-level domain or someone else's domain such as
/// `example.com`. Punycode labels (`xn--…`) do not count as a hyphen. Every
/// container name Temps gives a data service (`postgres-<name>`,
/// `rustfs-<name>`, also with a dotted service name such as
/// `rustfs-files.prod`) qualifies; an imported container named otherwise is
/// left out, and a client that honours the proxy then cannot reach it, rather
/// than other hosts skipping the proxy.
fn is_container_host_name(name: &str) -> bool {
    let valid_characters = name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    let mut labels = name.split('.');
    let first = labels.next().unwrap_or_default();
    valid_characters
        && !name.split('.').any(str::is_empty)
        && first
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && first.contains('-')
        && !first.to_ascii_lowercase().starts_with("xn--")
}

#[cfg(test)]
mod tests;
