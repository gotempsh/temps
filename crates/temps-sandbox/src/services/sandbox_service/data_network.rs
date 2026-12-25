// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The per-sandbox data network that connects a sandbox to its linked
//! services' containers.

use super::*;
use sea_orm::QueryTrait;
use temps_sandbox_providers::docker::SANDBOX_NO_PROXY;

/// Recorded once, before an ordinary sandbox is first attached to its
/// project's services, so a rebuild of its data network keeps them. Whether a
/// sandbox has a data network at all is Docker's answer, never the timeline's.
const DATA_NETWORK_JOINED: &str = "data_network_joined";

/// Recorded when an ordinary sandbox is disconnected from its own project, so
/// a rebuild does not bring the project's services back. The later of this and
/// [`DATA_NETWORK_JOINED`] decides.
const DATA_NETWORK_LEFT: &str = "data_network_left";

/// All that a sandbox that joined before [`DATA_NETWORK_JOINED`] existed has.
/// It is recorded when an issuance ends, so it never outranks the other two:
/// the sandbox may have been disconnected meanwhile.
const RUNTIME_CREDENTIALS_ISSUED: &str = "runtime_credentials_issued";

const WORKSPACE_READ_ATTEMPTS: u32 = 3;
const WORKSPACE_READ_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(200);

/// What a sandbox's timeline says about its own project's services.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Enrollment {
    /// It never joined them, or was disconnected.
    None,
    /// It joined them before joining was recorded, and may have been
    /// disconnected since: it keeps those it is attached to and gets no others
    /// until it asks for them again.
    Unrecorded,
    /// It joined them.
    Joined,
}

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
        self.synchronize_data_network_checked(user_id, sandbox_public_id, project_ids, None)
            .await
    }

    /// Like [`Self::synchronize_data_network`], for the services of the project
    /// the sandbox is attached to. Refused when it was attached to another one
    /// before this got its lock: the services of the project it left would
    /// otherwise replace those of its new one.
    pub(super) async fn synchronize_attached_project_network(
        &self,
        user_id: i32,
        sandbox_public_id: &str,
        project_id: i32,
    ) -> Result<Vec<String>, SandboxError> {
        self.synchronize_data_network_checked(
            user_id,
            sandbox_public_id,
            &[project_id],
            Some(project_id),
        )
        .await
    }

    async fn synchronize_data_network_checked(
        &self,
        user_id: i32,
        sandbox_public_id: &str,
        project_ids: &[i32],
        attached_project: Option<i32>,
    ) -> Result<Vec<String>, SandboxError> {
        let row = self.find_by_public_id(sandbox_public_id, user_id).await?;
        let key = managed_application_id_from_name(&row.name).unwrap_or(sandbox_public_id);
        let _workspace_mutation = self.lock_application_workspace(key).await;
        let row = self.find_by_public_id(sandbox_public_id, user_id).await?;
        if attached_project.is_some() && row.project_id != attached_project {
            return Err(SandboxError::ProjectChanged {
                sandbox_id: sandbox_public_id.to_string(),
            });
        }
        self.configure_application_data_network_locked(&row, project_ids)
            .await
    }

    pub(super) async fn configure_application_data_network_locked(
        &self,
        row: &sandboxes::Model,
        project_ids: &[i32],
    ) -> Result<Vec<String>, SandboxError> {
        let ordinary = managed_application_id_from_name(&row.name).is_none();
        if ordinary {
            self.record_data_network_joined(row).await?;
        }
        let mut containers = self
            .application_data_service_containers(project_ids)
            .await?;
        if ordinary {
            // Services linked to the sandbox itself (ADR-051) share this
            // network; the project's topology must not take them off it.
            containers.extend(self.scoped_service_containers(row).await?);
            containers.sort();
            containers.dedup();
        }
        self.apply_data_network(row.id, &row.public_id, &containers)
            .await?;
        Ok(containers)
    }

    async fn apply_data_network(
        &self,
        sandbox_id: i32,
        public_id: &str,
        containers: &[String],
    ) -> Result<(), SandboxError> {
        let network_name = sandbox_data_network_name(public_id)?;
        self.registry
            .configure_application_network(sandbox_id, public_id, &network_name, containers)
            .await
            .map_err(|error| from_agent_error(public_id, error))
    }

    /// The containers an ordinary sandbox may reach: its project's services,
    /// when it joined them, and the services linked to the sandbox itself.
    async fn ordinary_sandbox_containers(
        &self,
        row: &sandboxes::Model,
    ) -> Result<Vec<String>, SandboxError> {
        let mut containers = match row.project_id {
            Some(project_id) => self.joined_project_containers(row, project_id).await?,
            None => Vec::new(),
        };
        containers.extend(self.scoped_service_containers(row).await?);
        containers.sort();
        containers.dedup();
        Ok(containers)
    }

    /// The containers of its own project's services that `row` may reach: all of
    /// them when it joined, as long as its owner may still reach the project.
    async fn joined_project_containers(
        &self,
        row: &sandboxes::Model,
        project_id: i32,
    ) -> Result<Vec<String>, SandboxError> {
        let enrollment = self.data_network_enrollment(row.id).await?;
        if enrollment == Enrollment::None
            || !self
                .projects_owner_may_reach(row, &[project_id])
                .await?
                .contains(&project_id)
        {
            return Ok(Vec::new());
        }
        let mut containers = self
            .application_data_service_containers(&[project_id])
            .await?;
        if enrollment == Enrollment::Unrecorded {
            let attached = self.data_network_containers(row).await?.unwrap_or_default();
            containers.retain(|container| attached.contains(container));
        }
        Ok(containers)
    }

    /// The containers on the sandbox's data network, or `None` when it has none.
    async fn data_network_containers(
        &self,
        row: &sandboxes::Model,
    ) -> Result<Option<Vec<String>>, SandboxError> {
        let network_name = sandbox_data_network_name(&row.public_id)?;
        self.registry
            .application_network_containers(row.id, &row.public_id, &network_name)
            .await
            .map_err(|error| from_agent_error(&row.public_id, error))
    }

    /// Bring an ordinary sandbox's data network up to date with its links, if
    /// it has one. Hold its lock: an attachment in progress either read its
    /// links after the change being applied, or is on the network by now.
    async fn reconcile_existing_data_network_locked(
        &self,
        row: &sandboxes::Model,
    ) -> Result<(), SandboxError> {
        if self.data_network_containers(row).await?.is_none() {
            return Ok(());
        }
        let containers = self.ordinary_sandbox_containers(row).await?;
        self.apply_data_network(row.id, &row.public_id, &containers)
            .await
    }

    /// Record that `row` joined its project's services. Only a local Docker
    /// container can, so nothing is recorded for other backends.
    async fn record_data_network_joined(&self, row: &sandboxes::Model) -> Result<(), SandboxError> {
        let handle = self
            .registry
            .get_or_recover(row.id, &row.public_id)
            .await
            .map_err(|error| from_agent_error(&row.public_id, error))?;
        if handle.node_id.is_some()
            || handle.backend != temps_sandbox_providers::SandboxBackend::Docker
            || self.data_network_enrollment(row.id).await? == Enrollment::Joined
        {
            return Ok(());
        }
        self.record_data_network_event(row.id, DATA_NETWORK_JOINED)
            .await
    }

    /// Record that an ordinary sandbox was disconnected from its project's
    /// services, if it had joined them.
    pub(super) async fn record_data_network_left(
        &self,
        row: &sandboxes::Model,
    ) -> Result<(), SandboxError> {
        if managed_application_id_from_name(&row.name).is_some()
            || self.data_network_enrollment(row.id).await? == Enrollment::None
        {
            return Ok(());
        }
        self.record_data_network_event(row.id, DATA_NETWORK_LEFT)
            .await
    }

    async fn record_data_network_event(
        &self,
        sandbox_id: i32,
        event_type: &str,
    ) -> Result<(), SandboxError> {
        sandbox_events::ActiveModel {
            sandbox_id: Set(sandbox_id),
            event_type: Set(event_type.to_string()),
            detail: Set(None),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await?;
        Ok(())
    }

    async fn data_network_enrollment(&self, sandbox_id: i32) -> Result<Enrollment, SandboxError> {
        let event = sandbox_events::Entity::find()
            .filter(sandbox_events::Column::SandboxId.eq(sandbox_id))
            .filter(sandbox_events::Column::EventType.is_in([
                DATA_NETWORK_JOINED,
                DATA_NETWORK_LEFT,
                RUNTIME_CREDENTIALS_ISSUED,
            ]))
            .order_by_asc(sandbox_events::Column::EventType.eq(RUNTIME_CREDENTIALS_ISSUED))
            .order_by_desc(sandbox_events::Column::Id)
            .one(self.db.as_ref())
            .await?;
        Ok(
            match event.as_ref().map(|event| event.event_type.as_str()) {
                Some(DATA_NETWORK_JOINED) => Enrollment::Joined,
                Some(RUNTIME_CREDENTIALS_ISSUED) => Enrollment::Unrecorded,
                _ => Enrollment::None,
            },
        )
    }

    /// The projects among `project_ids` that the sandbox's owner may reach, by
    /// the rules of `project_access_guard!`. Joining a project's services was
    /// authorized once; every later change to the data network asks again, so
    /// one whose owner lost the project gets none of its services. A failed
    /// check is an error.
    async fn projects_owner_may_reach(
        &self,
        row: &sandboxes::Model,
        project_ids: &[i32],
    ) -> Result<std::collections::HashSet<i32>, SandboxError> {
        let all = || project_ids.iter().copied().collect();
        if project_ids.is_empty() {
            return Ok(all());
        }
        let Some(checker) = self.project_access.get() else {
            return Ok(all());
        };
        let Some(user_id) = row.user_id else {
            return Ok(Default::default());
        };
        let unchecked = |reason: String| SandboxError::Unavailable {
            reason: format!(
                "access of user {user_id} to projects {project_ids:?} could not be checked for \
                 sandbox {}: {reason}",
                row.public_id
            ),
        };
        // Instance administrators are never restricted by team membership, so
        // failing to read it must not cost them their services.
        let role = temps_auth::current_session_role(self.db.as_ref(), user_id)
            .await
            .map_err(|error| unchecked(error.to_string()))?;
        if role == temps_auth::permissions::Role::Admin {
            return Ok(all());
        }
        let access = checker
            .user_can_access_projects(user_id, project_ids)
            .await
            .map_err(|error| unchecked(error.to_string()))?;
        Ok(project_ids
            .iter()
            .copied()
            .filter(|project_id| access.get(project_id).copied().unwrap_or(false))
            .collect())
    }

    /// Bring a stopped sandbox's data network up to date with its links before
    /// its compute starts: the topology may have changed, or failed to apply,
    /// while it was stopped. If the links cannot be resolved it starts with no
    /// data service; if its old memberships cannot be removed either, it does
    /// not start. Hold the returned guard until the row says `running`, so a
    /// topology change in between sees running compute.
    ///
    /// Application workspaces are reconciled by the workspace path instead.
    pub(super) async fn reconcile_data_network_before_start(
        &self,
        row: &sandboxes::Model,
    ) -> Result<Option<tokio::sync::OwnedMutexGuard<()>>, SandboxError> {
        if managed_application_id_from_name(&row.name).is_some() {
            return Ok(None);
        }
        let guard = self.lock_application_workspace(&row.public_id).await;
        if let Err(error) = self.reconcile_existing_data_network_locked(row).await {
            if !self.may_detach_before_start(row).await {
                return Err(error);
            }
            tracing::warn!(
                sandbox_id = %row.public_id,
                project_id = ?row.project_id,
                error = %error,
                "could not reconcile a sandbox's data network before starting it; starting it \
                 without its data services"
            );
            self.apply_data_network(row.id, &row.public_id, &[]).await?;
        }
        Ok(Some(guard))
    }

    /// Whether a sandbox about to be started may be taken off its data services.
    /// Hold its lock. `row` was read before waiting for it, and another request
    /// may have started the sandbox since: what that one attached must not be
    /// taken off live compute. So the row must still say `stopped`, or the
    /// provider must prove that the compute behind it is down (a stale
    /// `running` row). An inconclusive check is no proof.
    async fn may_detach_before_start(&self, row: &sandboxes::Model) -> bool {
        let status = match sandboxes::Entity::find_by_id(row.id)
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(current)) => Some(current.status),
            Ok(None) => return false,
            Err(error) => {
                tracing::warn!(
                    sandbox_id = %row.public_id,
                    error = %error,
                    "could not re-read a sandbox's status before starting it"
                );
                None
            }
        };
        match status.as_deref() {
            Some("stopped") => true,
            Some("running") | None => matches!(
                self.registry.probe(row.id, &row.public_id).await,
                VmProbe::Down(_)
            ),
            Some(_) => false,
        }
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
    /// containers now on it. An ordinary sandbox that joined its project's
    /// services keeps them.
    pub(super) async fn rebuild_network(
        &self,
        row: &sandboxes::Model,
    ) -> Result<Vec<String>, SandboxError> {
        let containers = if managed_application_id_from_name(&row.name).is_none() {
            self.ordinary_sandbox_containers(row).await?
        } else {
            self.scoped_service_containers(row).await?
        };
        self.apply_data_network(row.id, &row.public_id, &containers)
            .await?;
        Ok(containers)
    }

    /// The containers of the services the sandbox is linked to, as each
    /// service's engine names them. A service no engine covers contributes
    /// none, so it stays off the sandbox's network. Neither does a link made
    /// through a project the service is no longer linked to, or that the
    /// sandbox's owner can no longer reach: the project is what authorized it.
    async fn scoped_service_containers(
        &self,
        row: &sandboxes::Model,
    ) -> Result<Vec<String>, SandboxError> {
        let mut links = self.linked_services_of(row.id).await?;
        let project_ids = links
            .iter()
            .filter_map(|link| link.project_id)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        if !project_ids.is_empty() {
            let project_ids = self.projects_owner_may_reach(row, &project_ids).await?;
            let authorized = project_services::Entity::find()
                .filter(project_services::Column::ProjectId.is_in(project_ids))
                .filter(
                    project_services::Column::ServiceId
                        .is_in(links.iter().map(|link| link.service_id)),
                )
                .all(self.db.as_ref())
                .await?
                .into_iter()
                .map(|link| (link.project_id, link.service_id))
                .collect::<std::collections::HashSet<_>>();
            links.retain(|link| {
                link.project_id
                    .is_none_or(|project_id| authorized.contains(&(project_id, link.service_id)))
            });
        }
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

    /// Reconcile every sandbox and application workspace that uses a project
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

    /// Reconcile the data network of every ordinary sandbox attached to
    /// `project_id`, or linked to a service through it, so a service unlinked
    /// from the project is taken off those networks too, not only off
    /// application workspaces'. A sandbox without a data network is left
    /// alone. Application workspaces are reconciled across all their projects
    /// by the workspace path instead.
    ///
    /// A sandbox whose network cannot be reconciled loses all its data
    /// services, and a running one is also stopped and reported. One stopped
    /// already is reported only if it could neither be taken off its data
    /// services nor confirmed stopped, so a stale one cannot block linking
    /// services: [`Self::reconcile_data_network_before_start`] repeats this
    /// before its compute can use the network again. One failure never keeps
    /// the others from being reconciled.
    async fn reconcile_project_sandbox_networks(
        &self,
        project_id: i32,
    ) -> Result<(), SandboxError> {
        let linked = sandbox_services::Entity::find()
            .select_only()
            .column(sandbox_services::Column::SandboxId)
            .filter(sandbox_services::Column::ProjectId.eq(project_id))
            .into_query();
        // Only what locks and detaches a sandbox; each row is read under its
        // lock, one at a time. A data network is a local Docker network.
        let candidates = sandboxes::Entity::find()
            .select_only()
            .column(sandboxes::Column::Id)
            .column(sandboxes::Column::Name)
            .column(sandboxes::Column::PublicId)
            .filter(
                sandboxes::Column::ProjectId
                    .eq(project_id)
                    .or(sandboxes::Column::Id.in_subquery(linked)),
            )
            .filter(sandboxes::Column::Status.ne("destroyed"))
            .filter(sandboxes::Column::NodeId.is_null())
            .filter(
                sandboxes::Column::Backend
                    .is_null()
                    .or(sandboxes::Column::Backend.eq("docker")),
            )
            .into_tuple::<(i32, String, String)>()
            .all(self.db.as_ref())
            .await?;
        let mut first_error = None;
        for (sandbox_id, name, public_id) in candidates {
            if managed_application_id_from_name(&name).is_some() {
                continue;
            }
            if let Err(error) = self
                .reconcile_or_stop_sandbox_network(sandbox_id, &public_id)
                .await
            {
                first_error.get_or_insert(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn reconcile_or_stop_sandbox_network(
        &self,
        sandbox_id: i32,
        public_id: &str,
    ) -> Result<(), SandboxError> {
        let _sandbox_mutation = self.lock_application_workspace(public_id).await;
        // Read under the lock, so a resume that was starting it has finished.
        let row = match sandboxes::Entity::find_by_id(sandbox_id)
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(row)) if row.status != "destroyed" => Ok(row),
            Ok(_) => return Ok(()),
            Err(error) => Err(SandboxError::from(error)),
        };
        let (row, error) = match row {
            Ok(row) => match self.reconcile_existing_data_network_locked(&row).await {
                Ok(()) => return Ok(()),
                Err(error) => (Some(row), error),
            },
            Err(error) => (None, error),
        };
        tracing::error!(
            sandbox_id = %public_id,
            error = %error,
            "could not reconcile a sandbox's data network after a topology change; taking it \
             off its data services and stopping its compute"
        );
        let detached = match self.apply_data_network(sandbox_id, public_id, &[]).await {
            Ok(()) => true,
            Err(detach_error) => {
                tracing::error!(
                    sandbox_id = %public_id,
                    error = %detach_error,
                    "failed to take a sandbox off its data services"
                );
                false
            }
        };
        let running = row.as_ref().filter(|row| row.status == "running");
        if let Some(user_id) = running.and_then(|row| row.user_id) {
            match self.pause_sandbox(public_id, user_id).await {
                Ok(_) => return Err(error),
                Err(stop_error) => tracing::error!(
                    sandbox_id = %public_id,
                    error = %stop_error,
                    "failed to stop a sandbox after its data-network reconciliation failed"
                ),
            }
        }
        // Compute that may still reach a revoked service is stopped whatever
        // its row says: a start that failed after the container came up leaves
        // a stopped row over running compute.
        let mut stopped = true;
        if !detached {
            stopped = match self.registry.stop(sandbox_id, public_id).await {
                Ok(()) | Err(temps_agent_core::error::AgentError::SandboxNotFound { .. }) => true,
                Err(stop_error) => {
                    tracing::error!(
                        sandbox_id = %public_id,
                        error = %stop_error,
                        "failed to stop the compute of a sandbox that could not be taken off \
                         its data services"
                    );
                    false
                }
            };
        }
        if row.is_some() && running.is_none() && stopped {
            return Ok(());
        }
        Err(error)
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
            if let Err(error) = self.reconcile_workspace_network(&application).await {
                first_error.get_or_insert(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Reconcile one application's workspace, whether it runs or not: the row
    /// of one that is being started still says `stopped`, and a wake uses the
    /// memberships it finds. The lock it takes excludes the request preparing
    /// the workspace, which read the topology before it. Everything is read
    /// under that lock: a project removed while it was awaited must not be
    /// given back. Once its row is known, whatever fails ends in the workspace
    /// being detached or stopped: the change it revokes cannot be repeated.
    async fn reconcile_workspace_network(
        &self,
        application: &ai_applications::Model,
    ) -> Result<(), SandboxError> {
        let _workspace_mutation = self
            .lock_application_workspace(&application.public_id)
            .await;
        // Retried: without it nothing is known to detach or stop.
        let row = temps_core::retry::RetryConfig::new(WORKSPACE_READ_ATTEMPTS)
            .with_base_delay(WORKSPACE_READ_RETRY_DELAY)
            .retry_if(
                || self.application_workspace_row(application.created_by, &application.public_id),
                |error| matches!(error, SandboxError::Database(_)),
            )
            .await?;
        let Some(row) = row else {
            return Ok(());
        };
        if row.status != "running" {
            return self
                .reconcile_stopped_workspace_network(application, &row)
                .await;
        }
        let Err(error) = self.apply_workspace_topology(application, &row).await else {
            return Ok(());
        };
        self.quarantine_workspace(application, &error, false).await;
        if let Err(pause_error) = self
            .pause_sandbox(&row.public_id, application.created_by)
            .await
        {
            tracing::error!(
                application_id = %application.public_id,
                sandbox_id = %row.public_id,
                error = %pause_error,
                "Failed to pause workspace after data-network reconciliation failure; stopping its compute"
            );
        }
        // Whatever its row says: a pause that could not read it stopped
        // nothing, and one that found it `stopped` did not ask the provider.
        self.stop_quarantined_workspace(application, &row, &error)
            .await;
        Err(error)
    }

    /// Give a workspace the data services of its application's projects that
    /// its owner may still reach; none while it is quarantined, until it is
    /// explicitly resumed.
    async fn apply_workspace_topology(
        &self,
        application: &ai_applications::Model,
        row: &sandboxes::Model,
    ) -> Result<(), SandboxError> {
        let quarantined = ai_application_workspaces::Entity::find()
            .filter(ai_application_workspaces::Column::ApplicationId.eq(application.id))
            .one(self.db.as_ref())
            .await?
            .is_some_and(|workspace| workspace.desired_state == "quarantined");
        let mut project_ids = Vec::new();
        if !quarantined {
            project_ids = ai_application_projects::Entity::find()
                .filter(ai_application_projects::Column::ApplicationId.eq(application.id))
                .all(self.db.as_ref())
                .await?
                .into_iter()
                .map(|link| link.project_id)
                .collect();
            let reachable = self.projects_owner_may_reach(row, &project_ids).await?;
            project_ids.retain(|project_id| reachable.contains(project_id));
        }
        let containers = if project_ids.is_empty() {
            Vec::new()
        } else {
            self.application_data_service_containers(&project_ids)
                .await?
        };
        self.apply_data_network(row.id, &row.public_id, &containers)
            .await
    }

    /// [`Self::reconcile_workspace_network`] for a workspace whose row does not
    /// say `running`. One without a data network is left alone. One whose
    /// topology cannot be applied loses all its data services until the next
    /// request prepares it; if that fails too, whatever compute it has is
    /// stopped and the workspace quarantined. The caller holds its lock.
    async fn reconcile_stopped_workspace_network(
        &self,
        application: &ai_applications::Model,
        row: &sandboxes::Model,
    ) -> Result<(), SandboxError> {
        let reconciled = match self.data_network_containers(row).await {
            Ok(None) => return Ok(()),
            Ok(Some(_)) => self.apply_workspace_topology(application, row).await,
            Err(error) => Err(error),
        };
        let Err(error) = reconciled else {
            return Ok(());
        };
        tracing::error!(
            application_id = %application.public_id,
            sandbox_id = %row.public_id,
            error = %error,
            "could not reconcile the data network of a stopped workspace after a topology \
             change; taking it off its data services"
        );
        let Err(detach_error) = self.apply_data_network(row.id, &row.public_id, &[]).await else {
            return Ok(());
        };
        tracing::error!(
            application_id = %application.public_id,
            sandbox_id = %row.public_id,
            error = %detach_error,
            "failed to take a stopped workspace off its data services; stopping any compute it has"
        );
        self.quarantine_workspace(application, &error, false).await;
        self.stop_quarantined_workspace(application, row, &error)
            .await;
        Err(error)
    }

    /// Stop whatever compute a quarantined workspace has, and say so once the
    /// provider confirmed it.
    async fn stop_quarantined_workspace(
        &self,
        application: &ai_applications::Model,
        row: &sandboxes::Model,
        error: &SandboxError,
    ) {
        match self.registry.stop(row.id, &row.public_id).await {
            Ok(()) | Err(temps_agent_core::error::AgentError::SandboxNotFound { .. }) => {
                self.quarantine_workspace(application, error, true).await;
            }
            Err(stop_error) => tracing::error!(
                application_id = %application.public_id,
                sandbox_id = %row.public_id,
                error = %stop_error,
                "Failed to stop workspace after data-network reconciliation failure"
            ),
        }
    }

    /// Record the quarantine of a workspace. `stopped` says that its compute is
    /// known to be down.
    async fn quarantine_workspace(
        &self,
        application: &ai_applications::Model,
        error: &SandboxError,
        stopped: bool,
    ) {
        let compute = if stopped {
            "workspace compute was stopped"
        } else {
            "the workspace was quarantined, but its compute is not confirmed stopped"
        };
        let reason = format!("Application data-network reconciliation failed; {compute}: {error}");
        if let Err(persist_error) = ai_application_workspaces::Entity::update_many()
            .col_expr(
                ai_application_workspaces::Column::DesiredState,
                Expr::value("quarantined"),
            )
            .col_expr(
                ai_application_workspaces::Column::LastError,
                Expr::value(Some(reason)),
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
    }
}

#[async_trait::async_trait]
impl temps_core::ApplicationDataNetworkReconciler for SandboxService {
    async fn project_topology_changed(
        &self,
        project_id: i32,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // In a task of its own: the change is committed, and a request that
        // goes away while a sandbox is busy must not end the revocation of the
        // others.
        let service = self.clone();
        tokio::spawn(async move {
            service
                .reconcile_application_networks_for_project(project_id)
                .await
        })
        .await?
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
        .map(|name| temps_core::sandbox_host_name(name))
        .filter(|name| is_proxy_exempt_host(name))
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
        .chain(hosts.iter().map(AsRef::as_ref));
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

/// Whether `host` may go into `NO_PROXY`. Clients read each entry as a domain
/// suffix too (`dev` also matches `api.example.dev`), so only a single label
/// with a hyphen goes in: no top-level domain looks like that, except a
/// punycode one (`xn--…`), which is refused. Every container name Temps gives a
/// data service (`postgres-<name>`, `rustfs-<name>`) qualifies, and a dotted
/// one does through its [`temps_core::sandbox_host_name`]; an imported
/// container named otherwise is left out, and a client that honours the proxy
/// then cannot reach it, rather than other hosts skipping the proxy.
fn is_proxy_exempt_host(host: &str) -> bool {
    host.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        && host
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && host.contains('-')
        && !host.to_ascii_lowercase().starts_with("xn--")
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod docker_tests;
