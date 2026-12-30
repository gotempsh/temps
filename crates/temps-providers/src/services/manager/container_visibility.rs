// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which containers on this server a caller may be offered for import.
//!
//! An imported container's data and credentials are the importer's from then
//! on, so a container that belongs to a project the caller may not see must be
//! neither listed nor imported, and must answer like one that does not exist.
//!
//! What a container belongs to is read from three places, and each of them may
//! know something the others do not:
//!
//! - the records of the containers deployments run, preview environments and
//!   Compose services included. They are written once a deployment has started;
//! - the labels Temps gives a container when it creates it, which are there
//!   from the first moment;
//! - the managed services, by the names of their containers.
//!
//! Everything found has to be visible to the caller. A container that carries
//! labels of Temps and cannot be traced to something that still exists is left
//! to instance administrators.

use std::collections::{HashMap, HashSet};

use sea_orm::{
    ColumnTrait, DatabaseBackend, EntityTrait, FromQueryResult, QueryFilter, QuerySelect, Statement,
};
use temps_entities::external_services;
use temps_providers_core::service_errors::ContainerNameOwner;
use temps_workload::labels;

use crate::services::container_names::container_name_holders;
use crate::services::*;

const PROJECT_LABEL: &str = "sh.temps.project_id";
const DEPLOYMENT_LABEL: &str = "sh.temps.deploy_id";
const ENVIRONMENT_LABELS: [&str; 2] = [labels::ENVIRONMENT, "sh.temps.environment_id"];
/// What the labels of databases created by older versions start with.
const OLD_LABEL_PREFIX: &str = "temps.";
/// `docker compose ps` reports ids of this length, and they are stored so.
const SHORT_ID: usize = 12;

/// Whose containers a caller may import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportReach {
    /// Any container on this server: instance administrators.
    Everything,
    /// Containers of what the caller sees, and those that are not Temps' own.
    Projects {
        /// Projects closed to the caller.
        hidden: Vec<i32>,
        /// The only projects the caller's credential is for, when it is bound
        /// to some.
        only: Option<Vec<i32>>,
        /// Sees the services they created and have not linked yet.
        user_id: Option<i32>,
    },
}

impl ImportReach {
    fn has_project(&self, project_id: i32) -> bool {
        match self {
            Self::Everything => true,
            Self::Projects { hidden, only, .. } => {
                !hidden.contains(&project_id)
                    && only.as_ref().is_none_or(|only| only.contains(&project_id))
            }
        }
    }

    /// A credential bound to projects reaches nothing that is not theirs, a
    /// container Temps does not know included.
    fn is_bound_to_projects(&self) -> bool {
        matches!(self, Self::Projects { only: Some(_), .. })
    }

    /// The services the caller's own service list shows.
    fn has_service(&self, service: &ExternalServiceProjectScope) -> bool {
        match self {
            Self::Everything => true,
            Self::Projects { only, user_id, .. } if service.project_ids.is_empty() => {
                only.is_none() && user_id.is_some() && service.created_by_user_id == *user_id
            }
            Self::Projects { .. } => service.project_ids.iter().any(|id| self.has_project(*id)),
        }
    }
}

/// A container as Docker describes it, never as a caller named it.
#[derive(Debug, Clone, Default)]
pub(super) struct LocalContainer {
    pub id: String,
    pub names: Vec<String>,
    pub labels: HashMap<String, String>,
}

impl LocalContainer {
    fn has_name(&self, name: &str) -> bool {
        let name = name.trim_start_matches('/');
        self.names.iter().any(|own| own == name)
    }

    fn has_id(&self, id: &str) -> bool {
        self.id == id || (id.len() == SHORT_ID && self.id.starts_with(id))
    }

    fn is_labelled_by_temps(&self) -> bool {
        self.labels
            .keys()
            .any(|key| labels::is_reserved(key) || key.starts_with(OLD_LABEL_PREFIX))
    }

    /// The id a label holds. `Err` for a value that is not an id. An empty one
    /// says nothing: `labels::pin_identity` sets it so that an image cannot.
    fn label_id(&self, key: &str) -> Option<Result<i32, ()>> {
        self.labels
            .get(key)
            .filter(|value| !value.is_empty())
            .map(|value| value.parse().map_err(|_| ()))
    }

    /// The service a plane-created container says it is of.
    fn labelled_service(&self) -> Option<Result<i32, ()>> {
        (self.labels.get(labels::KIND).map(String::as_str) == Some("service"))
            .then(|| self.label_id(labels::OWNER_ID))
            .flatten()
    }
}

/// What a container was found to belong to.
#[derive(Debug, Default)]
struct Owners {
    projects: HashSet<i32>,
    services: HashSet<i32>,
    /// It names something that does not exist, or no longer does.
    lost: bool,
}

impl Owners {
    fn add_project(&mut self, project_id: Option<i32>) {
        match project_id {
            Some(project_id) => {
                self.projects.insert(project_id);
            }
            None => self.lost = true,
        }
    }
}

/// The project of each id some label names, if both still exist.
#[derive(Default)]
struct LabelledProjects {
    projects: HashMap<i32, i32>,
    deployments: HashMap<i32, i32>,
    environments: HashMap<i32, i32>,
}

#[derive(FromQueryResult)]
struct RecordedContainer {
    container_id: String,
    container_name: String,
    /// `NULL` when the project was deleted.
    project_id: Option<i32>,
}

/// A record found by its id counts whatever became of the deployment: the
/// container is still there. Names are used again, so only a current record on
/// this server counts by name.
const RECORDED: &str = "\
SELECT dc.container_id, dc.container_name,
       CASE WHEN p.is_deleted THEN NULL ELSE p.id END AS project_id
  FROM deployment_containers dc
  JOIN deployments d ON d.id = dc.deployment_id
  JOIN projects p ON p.id = d.project_id
 WHERE dc.container_id = ANY($1::text[])
    OR (dc.container_name = ANY($2::text[]) AND dc.node_id IS NULL AND dc.deleted_at IS NULL)";

const LABELLED: &str = "\
SELECT 'project' AS kind, p.id, p.id AS project_id
  FROM projects p WHERE p.id = ANY($1::int[]) AND NOT p.is_deleted
UNION ALL
SELECT 'deployment', d.id, d.project_id
  FROM deployments d JOIN projects p ON p.id = d.project_id AND NOT p.is_deleted
 WHERE d.id = ANY($2::int[])
UNION ALL
SELECT 'environment', e.id, e.project_id
  FROM environments e JOIN projects p ON p.id = e.project_id AND NOT p.is_deleted
 WHERE e.id = ANY($3::int[]) AND e.deleted_at IS NULL";

impl ExternalServiceManager {
    /// The ids of those of `containers` that the caller must not learn of.
    pub(super) async fn containers_out_of_reach(
        &self,
        reach: &ImportReach,
        containers: &[LocalContainer],
    ) -> Result<HashSet<String>, ExternalServiceError> {
        if *reach == ImportReach::Everything || containers.is_empty() {
            return Ok(HashSet::new());
        }
        let mut owners: Vec<Owners> = containers.iter().map(|_| Owners::default()).collect();
        self.add_recorded_projects(containers, &mut owners).await?;
        self.add_labelled_projects(containers, &mut owners).await?;
        self.add_services(reach, containers, &mut owners).await?;

        let service_ids: Vec<i32> = owners
            .iter()
            .flat_map(|owners| owners.services.iter().copied())
            .collect();
        let reachable_services: HashSet<i32> = self
            .project_scopes_for_services(&service_ids)
            .await?
            .into_iter()
            .filter(|service| reach.has_service(service))
            .map(|service| service.service_id)
            .collect();

        Ok(containers
            .iter()
            .zip(owners)
            .filter(|(container, owners)| {
                let traced = !owners.projects.is_empty() || !owners.services.is_empty();
                let within_reach = !owners.lost
                    && (traced
                        || !(container.is_labelled_by_temps() || reach.is_bound_to_projects()))
                    && owners.projects.iter().all(|id| reach.has_project(*id))
                    && owners.services.is_subset(&reachable_services);
                !within_reach
            })
            .map(|(container, _)| container.id.clone())
            .collect())
    }

    async fn add_recorded_projects(
        &self,
        containers: &[LocalContainer],
        owners: &mut [Owners],
    ) -> Result<(), ExternalServiceError> {
        let ids: Vec<String> = containers
            .iter()
            .flat_map(|container| [Some(container.id.as_str()), container.id.get(..SHORT_ID)])
            .flatten()
            .map(str::to_string)
            .collect();
        let names: Vec<String> = containers
            .iter()
            .flat_map(|container| &container.names)
            .flat_map(|name| [name.clone(), format!("/{name}")])
            .collect();
        let recorded = RecordedContainer::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            RECORDED,
            [ids.into(), names.into()],
        ))
        .all(self.db.as_ref())
        .await?;
        for row in recorded {
            for (container, owners) in containers.iter().zip(owners.iter_mut()) {
                if container.has_id(&row.container_id) || container.has_name(&row.container_name) {
                    owners.add_project(row.project_id);
                }
            }
        }
        Ok(())
    }

    async fn add_labelled_projects(
        &self,
        containers: &[LocalContainer],
        owners: &mut [Owners],
    ) -> Result<(), ExternalServiceError> {
        let named = |keys: &[&str]| -> Vec<i32> {
            containers
                .iter()
                .flat_map(|container| keys.iter().filter_map(|key| container.label_id(key)))
                .flatten()
                .collect()
        };
        let known = self
            .labelled_projects(
                named(&[PROJECT_LABEL]),
                named(&[DEPLOYMENT_LABEL]),
                named(&ENVIRONMENT_LABELS),
            )
            .await?;
        for (container, owners) in containers.iter().zip(owners.iter_mut()) {
            for (key, known) in [
                (PROJECT_LABEL, &known.projects),
                (DEPLOYMENT_LABEL, &known.deployments),
                (ENVIRONMENT_LABELS[0], &known.environments),
                (ENVIRONMENT_LABELS[1], &known.environments),
            ] {
                if let Some(id) = container.label_id(key) {
                    owners.add_project(id.ok().and_then(|id| known.get(&id).copied()));
                }
            }
        }
        Ok(())
    }

    async fn labelled_projects(
        &self,
        projects: Vec<i32>,
        deployments: Vec<i32>,
        environments: Vec<i32>,
    ) -> Result<LabelledProjects, ExternalServiceError> {
        #[derive(FromQueryResult)]
        struct Row {
            kind: String,
            id: i32,
            project_id: i32,
        }

        let mut known = LabelledProjects::default();
        if projects.is_empty() && deployments.is_empty() && environments.is_empty() {
            return Ok(known);
        }
        let rows = Row::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            LABELLED,
            [projects.into(), deployments.into(), environments.into()],
        ))
        .all(self.db.as_ref())
        .await?;
        for row in rows {
            let of_kind = match row.kind.as_str() {
                "project" => &mut known.projects,
                "deployment" => &mut known.deployments,
                _ => &mut known.environments,
            };
            of_kind.insert(row.id, row.project_id);
        }
        Ok(known)
    }

    async fn add_services(
        &self,
        reach: &ImportReach,
        containers: &[LocalContainer],
        owners: &mut [Owners],
    ) -> Result<(), ExternalServiceError> {
        let names: Vec<String> = containers
            .iter()
            .flat_map(|container| container.names.iter().cloned())
            .collect();
        let holders = container_name_holders(
            self.db.as_ref(),
            &self.encryption_service,
            &names,
            None,
            None,
        )
        .await?;
        for holder in holders
            .into_iter()
            .filter(|holder| holder.may_have_a_container())
        {
            for (container, owners) in containers.iter().zip(owners.iter_mut()) {
                if !container.has_name(&holder.container) {
                    continue;
                }
                match &holder.owner {
                    ContainerNameOwner::Service { id, .. } => {
                        owners.services.insert(*id);
                    }
                    // The service it is for has no row yet, so nobody sees it.
                    ContainerNameOwner::Restore { .. } => owners.lost = true,
                }
            }
        }

        let labelled: Vec<i32> = containers
            .iter()
            .filter_map(|container| container.labelled_service()?.ok())
            .collect();
        let existing: HashSet<i32> = if labelled.is_empty() {
            HashSet::new()
        } else {
            external_services::Entity::find()
                .select_only()
                .column(external_services::Column::Id)
                .filter(external_services::Column::Id.is_in(labelled))
                .into_tuple()
                .all(self.db.as_ref())
                .await?
                .into_iter()
                .collect()
        };
        for (container, owners) in containers.iter().zip(owners.iter_mut()) {
            match container.labelled_service() {
                Some(Ok(id)) if existing.contains(&id) => {
                    owners.services.insert(id);
                }
                Some(_) => owners.lost = true,
                None => {}
            }
        }

        for (service_id, name) in self.containers_named_in_parameters(reach).await? {
            for (container, owners) in containers.iter().zip(owners.iter_mut()) {
                if container.has_name(&name) || container.has_id(&name) {
                    owners.services.insert(service_id);
                }
            }
        }
        Ok(())
    }

    /// The containers of services out of reach that were imported before a
    /// container's name had a column: only their encrypted parameters have it.
    async fn containers_named_in_parameters(
        &self,
        reach: &ImportReach,
    ) -> Result<Vec<(i32, String)>, ExternalServiceError> {
        let service_ids: Vec<i32> = external_services::Entity::find()
            .select_only()
            .column(external_services::Column::Id)
            .filter(external_services::Column::NodeId.is_null())
            .filter(external_services::Column::ContainerName.is_null())
            .filter(external_services::Column::Config.is_not_null())
            .into_tuple()
            .all(self.db.as_ref())
            .await?;
        let out_of_reach: Vec<i32> = self
            .project_scopes_for_services(&service_ids)
            .await?
            .into_iter()
            .filter(|service| !reach.has_service(service))
            .map(|service| service.service_id)
            .collect();
        if out_of_reach.is_empty() {
            return Ok(Vec::new());
        }
        let mut named = Vec::new();
        for service in external_services::Entity::find()
            .filter(external_services::Column::Id.is_in(out_of_reach))
            .all(self.db.as_ref())
            .await?
        {
            if let Some(name) = self.container_in_parameters(&service)? {
                named.push((service.id, name));
            }
        }
        Ok(named)
    }

    /// Parameters that cannot be read are an error: the caller would otherwise
    /// be shown a container that may be somebody else's.
    fn container_in_parameters(
        &self,
        service: &external_services::Model,
    ) -> Result<Option<String>, ExternalServiceError> {
        let unreadable = |error: String| {
            tracing::error!(
                service_id = service.id,
                "Cannot tell which container the service uses: {error}"
            );
            // Seen by a caller who may not know the service: not named here.
            ExternalServiceError::InternalError {
                reason: "Cannot tell which containers are available: the parameters of a \
                         managed service could not be read"
                    .to_string(),
            }
        };
        let Some(config) = service.config.as_deref() else {
            return Ok(None);
        };
        let plaintext = self
            .encryption_service
            .decrypt_string(config)
            .map_err(|error| unreadable(error.to_string()))?;
        let parameters: serde_json::Value =
            serde_json::from_str(&plaintext).map_err(|error| unreadable(error.to_string()))?;
        Ok(parameters
            .get("container_name")
            .and_then(|value| value.as_str())
            .filter(|name| !name.is_empty())
            .map(str::to_string))
    }
}
