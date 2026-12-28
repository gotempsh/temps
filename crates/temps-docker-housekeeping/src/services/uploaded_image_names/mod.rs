// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing names Temps did not give from uploaded images, once per server.
//!
//! An uploaded image has one name, the one Temps gives it. Images that were
//! uploaded to an older version can carry the names of their archive as well.
//! This looks at each server once, this host and every worker, and removes
//! those names. It removes names only, never an image, so nothing has to be
//! fetched again and a server without a registry keeps working.
//!
//! An uploaded image is one a deployment recorded as uploaded, by its image
//! ID, or one with a name Temps gives only to uploads.
//!
//! In older versions the user could also choose the name of an upload, and its
//! deployments refer to it. On the control plane the image first gets Temps'
//! own name for the project and environment of each such deployment, and the
//! deployments refer to that one from then on. The chosen name is then treated
//! like any other, but only by the next attempt: a rollback or a promotion that
//! read the chosen name just before has its own deployment by then. A deployment
//! that has not finished keeps its name, and the servers that have it are looked
//! at again.
//!
//! A name stays when
//!
//! - it is Temps' own, or a deployment still refers to the image by it, for
//!   example one that pulled the same image from a registry;
//! - a plugin handed the same image to Temps, or Temps built an image under
//!   that name;
//! - a managed service is configured with it, or Temps' settings or own images
//!   use it;
//! - a container on that server, running or stopped, was created from it, other
//!   than by the deployments the image was uploaded for.
//!
//! The images Temps pins to a digest are not in that list: they are run by
//! their digest, whatever a local name says.
//!
//! What was removed and kept is logged name by name and kept in
//! `image_name_cleanups` for administrators. A server that could not be
//! reached, or where something failed, is tried again until it is done. What a
//! server is asked to remove is stored first, so a lost answer loses no name.
//! Nothing here delays or stops the start of the server.
//!
//! Two limits, also in the documentation: of an archive with several images
//! only the one that was deployed is recorded, and an operator who loaded the
//! identical image by hand loses that name.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, EntityTrait, FromQueryResult,
    QuerySelect, Statement,
};
use temps_core::{EncryptionService, CONTROL_PLANE_NODE_ID};
use temps_docker_util::image_names::{
    is_own_name, ImageName, NameRemoval, NamedImage, MAX_IMAGE_NAMES_BATCH, OWN_IMAGE_PREFIX,
};
use temps_docker_util::image_reference::canonical_image_reference;
use temps_entities::image_name_cleanups::{
    self, KeptName, KeptNames, KeptReason, RemovedName, RemovedNames,
};
use temps_entities::{external_services, nodes};
use tracing::{info, warn};

use super::image_references::tag_spellings;

/// Time after the start before the first look, so it does not compete with it.
const START_DELAY: Duration = Duration::from_secs(60);
/// Time before the next attempt, doubled up to the maximum.
const FIRST_RETRY: Duration = Duration::from_secs(10 * 60);
const MAX_RETRY: Duration = Duration::from_secs(6 * 60 * 60);

/// Most names of each kind kept for administrators. All are logged.
const MAX_STORED_NAMES: usize = 200;

/// States of a deployment that is still being built or rolled out.
const UNFINISHED_STATES: [&str; 5] = ["pending", "running", "deploying", "built", "ready"];

/// Repositories of images Temps publishes, as Docker resolves them.
const TEMPS_REPOSITORIES: [&str; 2] = ["ghcr.io/gotempsh/", "docker.io/gotempsh/"];

#[derive(Debug, thiserror::Error)]
pub enum UploadedImageNamesError {
    #[error("Failed to {operation} for the names of uploaded images: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: DbErr,
    },
    #[error(
        "Cannot tell which image managed service {service_id} ('{name}') uses, so no name was \
         removed: {reason}"
    )]
    ServiceConfig {
        service_id: i32,
        name: String,
        reason: String,
    },
    #[error("Cannot read which images the settings name, so no name was removed: {reason}")]
    Settings { reason: String },
    #[error("Failed to {operation} on {server}: {source}")]
    Host {
        server: String,
        operation: &'static str,
        #[source]
        source: ImageNameHostError,
    },
    #[error("{count} names could not be removed on {server}; the first, '{name}': {reason}")]
    NotRemoved {
        server: String,
        count: usize,
        name: String,
        reason: String,
    },
}

/// Why a Docker daemon could not be asked about the names of its images.
#[derive(Debug, thiserror::Error)]
pub enum ImageNameHostError {
    #[error("cannot connect to Docker: {source}")]
    Connect {
        #[source]
        source: Box<bollard::errors::Error>,
    },
    #[error("{source}")]
    Docker {
        #[source]
        source: Box<temps_docker_util::DockerUtilError>,
    },
    #[error("{node} is offline")]
    Offline { node: String },
    #[error("the agent of {node} did not do it: {source}")]
    Agent {
        node: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("cannot read the workers: {source}")]
    Workers {
        #[source]
        source: DbErr,
    },
    #[error("only the control plane names uploaded images, so {image_id} got no name")]
    NotControlPlane { image_id: String },
}

impl From<temps_docker_util::DockerUtilError> for ImageNameHostError {
    fn from(source: temps_docker_util::DockerUtilError) -> Self {
        Self::Docker {
            source: Box::new(source),
        }
    }
}

fn database(operation: &'static str) -> impl Fn(DbErr) -> UploadedImageNamesError {
    move |source| UploadedImageNamesError::Database { operation, source }
}

/// A Docker daemon whose uploaded images are looked at: this host's, or a
/// worker's through its agent.
#[async_trait::async_trait]
pub trait ImageNameHost: Send + Sync {
    /// See [`temps_docker_util::image_names::names_of_uploads`].
    async fn names_of_uploads(
        &self,
        image_ids: &[String],
    ) -> Result<Vec<NamedImage>, ImageNameHostError>;
    /// See [`temps_docker_util::image_names::give_upload_name`]. Only the
    /// control plane is asked: its daemon has the images under the names the
    /// deployments refer to, and a worker receives them from there.
    async fn give_upload_name(
        &self,
        image_id: &str,
        _project_id: i32,
        _environment_id: i32,
    ) -> Result<String, ImageNameHostError> {
        Err(ImageNameHostError::NotControlPlane {
            image_id: image_id.to_string(),
        })
    }
    /// See [`temps_docker_util::image_names::remove_names`].
    async fn remove_names(
        &self,
        names: &[ImageName],
    ) -> Result<Vec<NameRemoval>, ImageNameHostError>;
}

/// One server to look at.
pub struct ImageNameServer {
    pub node_id: i32,
    pub name: String,
    /// Or why it cannot be asked now.
    pub host: Result<Arc<dyn ImageNameHost>, ImageNameHostError>,
}

/// The workers, implemented where they are known (`temps-deployments`).
#[async_trait::async_trait]
pub trait WorkerImageNameHosts: Send + Sync {
    async fn worker_image_name_hosts(&self) -> Result<Vec<ImageNameServer>, ImageNameHostError>;
}

fn local_docker() -> Result<bollard::Docker, ImageNameHostError> {
    bollard::Docker::connect_with_unix_defaults().map_err(|source| ImageNameHostError::Connect {
        source: Box::new(source),
    })
}

#[async_trait::async_trait]
impl ImageNameHost for super::DefaultDockerClient {
    async fn names_of_uploads(
        &self,
        image_ids: &[String],
    ) -> Result<Vec<NamedImage>, ImageNameHostError> {
        let docker = local_docker()?;
        temps_docker_util::image_names::names_of_uploads(&docker, image_ids)
            .await
            .map_err(Into::into)
    }

    async fn give_upload_name(
        &self,
        image_id: &str,
        project_id: i32,
        environment_id: i32,
    ) -> Result<String, ImageNameHostError> {
        let docker = local_docker()?;
        temps_docker_util::image_names::give_upload_name(
            &docker,
            image_id,
            project_id,
            environment_id,
        )
        .await
        .map_err(Into::into)
    }

    async fn remove_names(
        &self,
        names: &[ImageName],
    ) -> Result<Vec<NameRemoval>, ImageNameHostError> {
        let docker = local_docker()?;
        temps_docker_util::image_names::remove_names(&docker, names)
            .await
            .map_err(Into::into)
    }
}

/// What one attempt did on one server.
#[derive(Debug, Default)]
struct Outcome {
    removed: Vec<RemovedName>,
    kept: Vec<KeptName>,
    /// Names to try again, with the reason.
    left: Vec<(String, String)>,
    /// Names the server was asked to remove and did not answer for. `None`
    /// leaves what is stored.
    pending: Option<Vec<RemovedName>>,
}

/// A deployment that refers to an image by a name.
#[derive(Debug, Clone, FromQueryResult)]
struct Reference {
    deployment_id: i32,
    project_id: i32,
    environment_id: i32,
    name: String,
    /// As the deployment recorded it.
    image_id: String,
    /// The image was uploaded, not pulled.
    uploaded: bool,
    has_container: bool,
    /// Still being built or rolled out.
    unfinished: bool,
}

/// The deployments that refer to one image.
#[derive(Debug, Default)]
struct Recorded(Vec<Reference>);

impl Recorded {
    /// A plugin handed this image to Temps.
    fn has_plugin_claim(&self) -> bool {
        self.0
            .iter()
            .any(|reference| is_claimed_name(&reference.name))
    }

    /// The deployments that refer to the image by `name`.
    fn by_name<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a Reference> {
        let name = canonical_image_reference(name);
        self.0
            .iter()
            .filter(move |reference| canonical_image_reference(&reference.name) == name)
    }

    /// The deployments the image was uploaded for that have a container.
    fn uploads_with_containers(&self) -> Vec<i32> {
        self.0
            .iter()
            .filter(|reference| reference.uploaded && reference.has_container)
            .map(|reference| reference.deployment_id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

/// One server's result, for an administrator.
#[derive(Debug, Clone)]
pub struct ServerImageNames {
    /// `None` for the control plane.
    pub node_name: Option<String>,
    pub cleanup: image_name_cleanups::Model,
}

pub struct UploadedImageNamesService {
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
    config: Arc<temps_config::ConfigService>,
    local: Option<Arc<dyn ImageNameHost>>,
    workers: Arc<dyn WorkerImageNameHosts>,
}

impl UploadedImageNamesService {
    /// `local` is `None` when this process runs no workloads on its host.
    pub fn new(
        db: Arc<DatabaseConnection>,
        encryption: Arc<EncryptionService>,
        config: Arc<temps_config::ConfigService>,
        local: Option<Arc<dyn ImageNameHost>>,
        workers: Arc<dyn WorkerImageNameHosts>,
    ) -> Self {
        Self {
            db,
            encryption,
            config,
            local,
            workers,
        }
    }

    /// Look at every server once. Returns when all are done.
    pub async fn run(&self) {
        let mut wait = START_DELAY;
        let mut retry = FIRST_RETRY;
        loop {
            tokio::time::sleep(wait).await;
            match self.look_at_servers().await {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => warn!(
                    %error,
                    "Could not look for names of uploaded images; it is tried again"
                ),
            }
            wait = retry;
            retry = (retry * 2).min(MAX_RETRY);
        }
    }

    /// One attempt at each server that is not done. Whether all are done now.
    pub async fn look_at_servers(&self) -> Result<bool, UploadedImageNamesError> {
        let mut servers = Vec::new();
        if let Some(local) = &self.local {
            servers.push(ImageNameServer {
                node_id: CONTROL_PLANE_NODE_ID,
                name: "this server".to_string(),
                host: Ok(local.clone()),
            });
        }
        servers.extend(
            self.workers
                .worker_image_name_hosts()
                .await
                .map_err(|source| UploadedImageNamesError::Host {
                    server: "the workers".to_string(),
                    operation: "read the servers to look at",
                    source,
                })?,
        );
        let done: HashSet<i32> = image_name_cleanups::Entity::find()
            .all(self.db.as_ref())
            .await
            .map_err(database("read which servers are done"))?
            .into_iter()
            .filter(|row| row.completed_at.is_some())
            .map(|row| row.node_id)
            .collect();
        servers.retain(|server| !done.contains(&server.node_id));
        if servers.is_empty() {
            return Ok(true);
        }

        // Read before anything is removed. Without it a needed name could go.
        let in_use = match self.names_temps_uses().await {
            Ok(in_use) => in_use,
            Err(error) => {
                for server in &servers {
                    self.record(
                        server.node_id,
                        &Outcome::default(),
                        Some(&error.to_string()),
                    )
                    .await?;
                }
                return Err(error);
            }
        };
        let mut all_done = true;
        let mut freed = HashSet::new();
        // It comes first, and until it is done it can still give an image its
        // own name and with that free a chosen one on the workers.
        let mut control_plane_open = servers
            .iter()
            .any(|server| server.node_id == CONTROL_PLANE_NODE_ID);
        for server in servers {
            let mut outcome = Outcome::default();
            let failure = match &server.host {
                Ok(host) => self
                    .look_at(
                        &server,
                        host.as_ref(),
                        &in_use,
                        control_plane_open,
                        &mut freed,
                        &mut outcome,
                    )
                    .await
                    .err()
                    .map(|error| error.to_string()),
                Err(error) => Some(error.to_string()),
            };
            if server.node_id == CONTROL_PLANE_NODE_ID {
                control_plane_open = failure.is_some();
            }
            for name in &outcome.removed {
                info!(
                    node_id = server.node_id,
                    server = %server.name,
                    image = %name.name,
                    image_id = %name.image_id,
                    "Removed a name Temps did not give from an uploaded image"
                );
            }
            for name in &outcome.kept {
                warn!(
                    node_id = server.node_id,
                    server = %server.name,
                    image = %name.name,
                    image_id = %name.image_id,
                    reason = ?name.reason,
                    container = name.container.as_deref().unwrap_or("-"),
                    "Kept a name Temps did not give on an uploaded image, because it may be in use"
                );
            }
            match &failure {
                None => info!(
                    node_id = server.node_id,
                    server = %server.name,
                    removed = outcome.removed.len(),
                    kept = outcome.kept.len(),
                    "Looked at the names of uploaded images; this server is done"
                ),
                Some(error) => {
                    all_done = false;
                    warn!(
                        node_id = server.node_id,
                        server = %server.name,
                        %error,
                        "Could not finish with the names of uploaded images; it is tried again"
                    );
                }
            }
            self.record(server.node_id, &outcome, failure.as_deref())
                .await?;
        }
        Ok(all_done)
    }

    /// What was done on every server that is still there, or on one.
    pub async fn results(
        &self,
        node_id: Option<i32>,
    ) -> Result<Vec<ServerImageNames>, UploadedImageNamesError> {
        let names: HashMap<i32, String> = nodes::Entity::find()
            .select_only()
            .columns([nodes::Column::Id, nodes::Column::Name])
            .into_tuple::<(i32, String)>()
            .all(self.db.as_ref())
            .await
            .map_err(database("read the workers"))?
            .into_iter()
            .collect();
        let mut rows = image_name_cleanups::Entity::find()
            .all(self.db.as_ref())
            .await
            .map_err(database("read what was done"))?;
        rows.sort_by_key(|row| row.node_id);
        Ok(rows
            .into_iter()
            .filter(|row| node_id.is_none_or(|node_id| row.node_id == node_id))
            .filter(|row| row.node_id == CONTROL_PLANE_NODE_ID || names.contains_key(&row.node_id))
            .map(|cleanup| ServerImageNames {
                node_name: names.get(&cleanup.node_id).cloned(),
                cleanup,
            })
            .collect())
    }

    /// `freed` has the names deployments were moved away from in this attempt.
    async fn look_at(
        &self,
        server: &ImageNameServer,
        host: &dyn ImageNameHost,
        in_use: &HashMap<String, KeptReason>,
        control_plane_open: bool,
        freed: &mut HashSet<String>,
        outcome: &mut Outcome,
    ) -> Result<(), UploadedImageNamesError> {
        let failed = |operation| {
            move |source| UploadedImageNamesError::Host {
                server: server.name.clone(),
                operation,
                source,
            }
        };
        self.settle_pending(server, host, outcome).await?;
        let mut seen: HashSet<String> = HashSet::new();
        let mut after = String::new();
        loop {
            let ids = self.uploaded_image_ids(&after).await?;
            let mut images = host
                .names_of_uploads(&ids)
                .await
                .map_err(failed("list the names of uploaded images"))?;
            images.retain(|image| seen.insert(image.image_id.clone()));
            let mut recorded = self.recorded(&images).await?;
            if server.node_id == CONTROL_PLANE_NODE_ID
                && self
                    .use_own_names(&server.name, host, &recorded, freed)
                    .await?
            {
                recorded = self.recorded(&images).await?;
            }
            let candidates = self
                .decide(
                    images,
                    &recorded,
                    in_use,
                    control_plane_open,
                    freed,
                    outcome,
                )
                .await?;
            for batch in candidates.chunks(MAX_IMAGE_NAMES_BATCH) {
                self.ask(server.node_id, batch, outcome).await?;
                let answers = host
                    .remove_names(batch)
                    .await
                    .map_err(failed("remove names of uploaded images"))?;
                outcome.pending = Some(Vec::new());
                for (name, answer) in batch.iter().zip(answers) {
                    let ImageName { name, image_id, .. } = name.clone();
                    match answer {
                        NameRemoval::Removed => {
                            outcome.removed.push(RemovedName { name, image_id });
                        }
                        NameRemoval::InUse { container } => outcome.kept.push(KeptName {
                            name,
                            image_id,
                            reason: KeptReason::Container,
                            container: Some(container),
                        }),
                        // Not a name of the uploaded image any more.
                        NameRemoval::Absent | NameRemoval::Moved => {}
                        NameRemoval::Failed { reason } => outcome.left.push((name, reason)),
                    }
                }
            }
            match ids.last() {
                Some(last) if ids.len() == MAX_IMAGE_NAMES_BATCH => after = last.clone(),
                _ => break,
            }
        }
        match outcome.left.first() {
            None => Ok(()),
            Some((name, reason)) => Err(UploadedImageNamesError::NotRemoved {
                server: server.name.clone(),
                count: outcome.left.len(),
                name: name.clone(),
                reason: reason.clone(),
            }),
        }
    }

    /// Store the names a server is asked to remove, before it is. With them the
    /// names this attempt removed already: they are recorded when it ends, which
    /// a stopped server never gets to.
    async fn ask(
        &self,
        node_id: i32,
        batch: &[ImageName],
        outcome: &mut Outcome,
    ) -> Result<(), UploadedImageNamesError> {
        let operation = "record what is about to be removed";
        let batch: Vec<RemovedName> = batch
            .iter()
            .map(|name| RemovedName {
                name: name.name.clone(),
                image_id: name.image_id.clone(),
            })
            .collect();
        let pending: Vec<&RemovedName> = outcome.removed.iter().chain(&batch).collect();
        let pending = serde_json::to_value(pending)
            .map_err(|error| database(operation)(DbErr::Json(error.to_string())))?;
        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"
                INSERT INTO image_name_cleanups (node_id, pending)
                VALUES ($1, $2)
                ON CONFLICT (node_id) DO UPDATE SET
                    pending = EXCLUDED.pending,
                    updated_at = now()
                "#,
                [node_id.into(), pending.into()],
            ))
            .await
            .map_err(database(operation))?;
        outcome.pending = Some(batch);
        Ok(())
    }

    /// Note as removed what an earlier attempt asked for and did not hear about,
    /// as far as it is gone. What is still there is looked at like any other.
    async fn settle_pending(
        &self,
        server: &ImageNameServer,
        host: &dyn ImageNameHost,
        outcome: &mut Outcome,
    ) -> Result<(), UploadedImageNamesError> {
        let pending = image_name_cleanups::Entity::find_by_id(server.node_id)
            .one(self.db.as_ref())
            .await
            .map_err(database("read what was about to be removed"))?
            .map(|row| row.pending.0)
            .unwrap_or_default();
        if pending.is_empty() {
            return Ok(());
        }
        let ids: Vec<String> = pending
            .iter()
            .map(|name| name.image_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut there: HashSet<(String, String)> = HashSet::new();
        for ids in ids.chunks(MAX_IMAGE_NAMES_BATCH) {
            let images = host.names_of_uploads(ids).await.map_err(|source| {
                UploadedImageNamesError::Host {
                    server: server.name.clone(),
                    operation: "list the names of uploaded images",
                    source,
                }
            })?;
            for image in images {
                for name in image.names {
                    there.insert((image.image_id.clone(), name));
                }
            }
        }
        outcome.removed.extend(
            pending
                .into_iter()
                .filter(|name| !there.contains(&(name.image_id.clone(), name.name.clone()))),
        );
        outcome.pending = Some(Vec::new());
        Ok(())
    }

    /// Give each uploaded image Temps' own name for the deployments that refer
    /// to it by another, and let them refer to that one. Whether any did; the
    /// names they had are added to `freed`.
    ///
    /// The image has its new name before a deployment refers to it, so both
    /// work at any moment. A deployment that has not finished still works with
    /// the name it started with and is left alone.
    async fn use_own_names(
        &self,
        server: &str,
        host: &dyn ImageNameHost,
        recorded: &HashMap<String, Recorded>,
        freed: &mut HashSet<String>,
    ) -> Result<bool, UploadedImageNamesError> {
        let mut changed = false;
        for (image_id, record) in recorded {
            if record.has_plugin_claim() {
                continue;
            }
            let chosen: BTreeSet<(i32, i32, &str, &str)> = record
                .0
                .iter()
                .filter(|reference| reference.uploaded && !is_own_name(&reference.name))
                .map(|reference| {
                    (
                        reference.project_id,
                        reference.environment_id,
                        reference.name.as_str(),
                        reference.image_id.as_str(),
                    )
                })
                .collect();
            for (project_id, environment_id, name, recorded_id) in chosen {
                let own = host
                    .give_upload_name(image_id, project_id, environment_id)
                    .await
                    .map_err(|source| UploadedImageNamesError::Host {
                        server: server.to_string(),
                        operation: "name an uploaded image",
                        source,
                    })?;
                let deployments = self
                    .db
                    .execute(Statement::from_sql_and_values(
                        DatabaseBackend::Postgres,
                        r#"
                        UPDATE deployments
                        SET image_name = CASE WHEN image_name = $1 THEN $2 ELSE image_name END,
                            metadata = jsonb_set(
                                metadata::jsonb, '{externalImageRef}', to_jsonb($2::text)
                            )::json
                        WHERE project_id = $3
                          AND environment_id = $4
                          AND metadata ->> 'externalImageRef' = $1
                          AND metadata ->> 'uploadedImageId' = $5
                          AND state <> ALL($6::text[])
                        "#,
                        [
                            name.into(),
                            own.clone().into(),
                            project_id.into(),
                            environment_id.into(),
                            recorded_id.into(),
                            UNFINISHED_STATES.map(String::from).to_vec().into(),
                        ],
                    ))
                    .await
                    .map_err(database("change the image name of deployments"))?
                    .rows_affected();
                if deployments > 0 {
                    changed = true;
                    freed.insert(canonical_image_reference(name));
                    info!(
                        project_id,
                        environment_id,
                        image_id = %image_id,
                        image = %name,
                        own_name = %own,
                        deployments,
                        "Deployments of an uploaded image refer to it by Temps' own name now"
                    );
                }
            }
        }
        Ok(changed)
    }

    /// The names that can go. The ones that stay are noted in `outcome`,
    /// except Temps' own. A name an upload was deployed by is noted to be
    /// looked at again as long as its deployments can still get Temps' own
    /// name: they have not finished, or the control plane is not done. So is one
    /// in `freed`: a rollback that read it before can still be about to use it.
    async fn decide(
        &self,
        images: Vec<NamedImage>,
        recorded: &HashMap<String, Recorded>,
        in_use: &HashMap<String, KeptReason>,
        control_plane_open: bool,
        freed: &HashSet<String>,
        outcome: &mut Outcome,
    ) -> Result<Vec<ImageName>, UploadedImageNamesError> {
        let nothing = Recorded::default();
        let mut open = Vec::new();
        for image in images {
            let record = recorded.get(&image.image_id).unwrap_or(&nothing);
            let deployments = record.uploads_with_containers();
            for name in image.names {
                if is_own_name(&name) {
                    continue;
                }
                let canonical = canonical_image_reference(&name);
                let references: Vec<&Reference> = record.by_name(&name).collect();
                let reason = if !references.is_empty() {
                    let mut uploads = references.iter().filter(|reference| reference.uploaded);
                    let waits_for = if record.has_plugin_claim() {
                        None
                    } else if uploads.clone().any(|reference| reference.unfinished) {
                        Some("a deployment that uses it has not finished")
                    } else if control_plane_open && uploads.next().is_some() {
                        Some("a deployment uses it, and the control plane is not done")
                    } else {
                        None
                    };
                    if let Some(reason) = waits_for {
                        outcome.left.push((name.clone(), reason.to_string()));
                    }
                    Some(KeptReason::Deployment)
                } else if freed.contains(&canonical) {
                    let reason = "its deployments were given Temps' own name just now";
                    outcome.left.push((name.clone(), reason.to_string()));
                    Some(KeptReason::Deployment)
                } else if record.has_plugin_claim() {
                    Some(KeptReason::Plugin)
                } else if TEMPS_REPOSITORIES
                    .iter()
                    .any(|repository| canonical.starts_with(repository))
                {
                    Some(KeptReason::Temps)
                } else {
                    in_use.get(&canonical).copied()
                };
                let image_id = image.image_id.clone();
                match reason {
                    Some(reason) => outcome.kept.push(KeptName {
                        name,
                        image_id,
                        reason,
                        container: None,
                    }),
                    None => open.push(ImageName {
                        name,
                        image_id,
                        deployments: deployments.clone(),
                    }),
                }
            }
        }
        let built = self.names_of_builds(&open).await?;
        let (keep, remove): (Vec<_>, Vec<_>) = open.into_iter().partition(|name| {
            build_names(&name.name)
                .iter()
                .any(|build| built.contains(build))
        });
        outcome.kept.extend(keep.into_iter().map(|name| KeptName {
            name: name.name,
            image_id: name.image_id,
            reason: KeptReason::Build,
            container: None,
        }));
        Ok(remove)
    }

    /// Image IDs recorded for uploads, after `after`, in order. An image a
    /// plugin handed over was not uploaded.
    async fn uploaded_image_ids(
        &self,
        after: &str,
    ) -> Result<Vec<String>, UploadedImageNamesError> {
        self.strings(
            "read the uploaded images",
            r#"
            SELECT DISTINCT d.metadata ->> 'uploadedImageId' AS value
            FROM deployments d
            WHERE d.metadata ->> 'uploadedImageId' > $1
              AND COALESCE(d.metadata ->> 'externalImageRef', '') NOT LIKE $2
            ORDER BY value
            LIMIT $3
            "#,
            vec![
                after.into(),
                claimed_names().into(),
                (MAX_IMAGE_NAMES_BATCH as i64).into(),
            ],
        )
        .await
    }

    /// What the deployments say about each of `images`, by the ID the server
    /// has for it. A worker can have another ID than the one recorded: Temps'
    /// own name, which nobody else can give, then says which image it is.
    async fn recorded(
        &self,
        images: &[NamedImage],
    ) -> Result<HashMap<String, Recorded>, UploadedImageNamesError> {
        if images.is_empty() {
            return Ok(HashMap::new());
        }
        let own_names: Vec<String> = images
            .iter()
            .flat_map(|image| &image.names)
            .filter(|name| is_own_name(name))
            .cloned()
            .collect();
        let mut ids_by_name: HashMap<String, Vec<String>> = HashMap::new();
        for (name, image_id) in self
            .pairs(
                "read which images Temps' names stand for",
                r#"
                SELECT DISTINCT d.metadata ->> 'externalImageRef' AS name,
                       d.metadata ->> 'uploadedImageId' AS image_id
                FROM deployments d
                WHERE d.metadata ->> 'externalImageRef' = ANY($1::text[])
                  AND d.metadata ->> 'uploadedImageId' IS NOT NULL
                "#,
                vec![own_names.into()],
            )
            .await?
        {
            ids_by_name.entry(name).or_default().push(image_id);
        }
        // The IDs the deployments use for each image.
        let known: BTreeMap<&str, HashSet<&str>> = images
            .iter()
            .map(|image| {
                let by_name = image
                    .names
                    .iter()
                    .filter_map(|name| ids_by_name.get(name))
                    .flatten()
                    .map(String::as_str);
                (
                    image.image_id.as_str(),
                    std::iter::once(image.image_id.as_str())
                        .chain(by_name)
                        .collect(),
                )
            })
            .collect();
        let ids: Vec<String> = known
            .values()
            .flatten()
            .map(ToString::to_string)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let mut images_by_id: HashMap<&str, Vec<&str>> = HashMap::new();
        for (image_id, ids) in &known {
            for id in ids {
                images_by_id.entry(id).or_default().push(image_id);
            }
        }
        let mut references: HashMap<String, Vec<Reference>> = HashMap::new();
        for reference in Reference::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"
            SELECT d.id AS deployment_id, d.project_id, d.environment_id,
                   d.metadata ->> 'externalImageRef' AS name, ids.image_id, ids.uploaded,
                   EXISTS (
                       SELECT 1 FROM deployment_containers c
                       WHERE c.deployment_id = d.id AND c.deleted_at IS NULL
                   ) AS has_container,
                   d.state = ANY($2::text[]) AS unfinished
            FROM deployments d
            CROSS JOIN LATERAL (VALUES
                (d.metadata ->> 'uploadedImageId', true),
                (d.metadata ->> 'pulledImageId', false)
            ) AS ids (image_id, uploaded)
            WHERE ids.image_id = ANY($1::text[])
              AND d.metadata ->> 'externalImageRef' IS NOT NULL
            "#,
            [
                ids.into(),
                UNFINISHED_STATES.map(String::from).to_vec().into(),
            ],
        ))
        .all(self.db.as_ref())
        .await
        .map_err(database("read the names deployments recorded"))?
        {
            for image_id in images_by_id
                .get(reference.image_id.as_str())
                .into_iter()
                .flatten()
            {
                references
                    .entry(image_id.to_string())
                    .or_default()
                    .push(reference.clone());
            }
        }
        Ok(references
            .into_iter()
            .map(|(image_id, references)| (image_id, Recorded(references)))
            .collect())
    }

    /// Which of `names` Temps gave to an image it built. Such a name is Temps'
    /// choice; the image of a registry deployment is the project's, and is
    /// always fetched, so it does not count.
    async fn names_of_builds(
        &self,
        names: &[ImageName],
    ) -> Result<HashSet<String>, UploadedImageNamesError> {
        if names.is_empty() {
            return Ok(HashSet::new());
        }
        let spellings: Vec<String> = names
            .iter()
            .flat_map(|name| build_names(&name.name))
            .collect();
        Ok(self
            .strings(
                "read which names builds have",
                r#"
                SELECT DISTINCT d.image_name AS value
                FROM deployments d
                WHERE d.image_name = ANY($1::text[])
                  AND d.metadata ->> 'externalImageRef' IS NULL
                "#,
                vec![spellings.into()],
            )
            .await?
            .into_iter()
            .collect())
    }

    /// The image names managed services and the settings are configured with,
    /// as Docker resolves them.
    async fn names_temps_uses(
        &self,
    ) -> Result<HashMap<String, KeptReason>, UploadedImageNamesError> {
        let mut names = HashMap::new();
        let services = external_services::Entity::find()
            .all(self.db.as_ref())
            .await
            .map_err(database("read the managed services"))?;
        for service in services {
            let Some(config) = service.config else {
                continue;
            };
            let unreadable = |reason: String| UploadedImageNamesError::ServiceConfig {
                service_id: service.id,
                name: service.name.clone(),
                reason,
            };
            let config = self
                .encryption
                .decrypt_string(&config)
                .map_err(|error| unreadable(error.to_string()))?;
            // The error of the parser can quote the configuration.
            let config: serde_json::Value = serde_json::from_str(&config)
                .map_err(|_| unreadable("its configuration is not JSON".to_string()))?;
            configured_images(&config, &mut |image| {
                names.insert(without_digest(image), KeptReason::Service);
            });
        }
        let settings = self.config.get_settings().await.map_err(|error| {
            UploadedImageNamesError::Settings {
                reason: error.to_string(),
            }
        })?;
        for image in [
            &settings.agent_sandbox.custom_image,
            &settings.preview_gateway.image,
        ] {
            if !image.trim().is_empty() {
                names.insert(without_digest(image.trim()), KeptReason::Temps);
            }
        }
        Ok(names)
    }

    async fn record(
        &self,
        node_id: i32,
        outcome: &Outcome,
        error: Option<&str>,
    ) -> Result<(), UploadedImageNamesError> {
        let operation = "record what was done";
        let removed: Vec<_> = outcome
            .removed
            .iter()
            .take(MAX_STORED_NAMES)
            .cloned()
            .collect();
        let kept: Vec<_> = outcome
            .kept
            .iter()
            .take(MAX_STORED_NAMES)
            .cloned()
            .collect();
        let json = |value: Result<serde_json::Value, serde_json::Error>| {
            value.map_err(|error| database(operation)(DbErr::Json(error.to_string())))
        };
        let pending = outcome
            .pending
            .as_ref()
            .map(|names| json(serde_json::to_value(names)))
            .transpose()?;
        let count = |names: usize| i32::try_from(names).unwrap_or(i32::MAX);
        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"
                INSERT INTO image_name_cleanups AS done
                    (node_id, completed_at, last_error, removed, removed_count, kept, kept_count,
                     pending)
                VALUES ($1, CASE WHEN $2::text IS NULL THEN now() END, $2, $3, $4, $5, $6,
                        COALESCE($8::jsonb, '[]'::jsonb))
                ON CONFLICT (node_id) DO UPDATE SET
                    completed_at = EXCLUDED.completed_at,
                    last_error = EXCLUDED.last_error,
                    removed = jsonb_path_query_array(
                        done.removed || EXCLUDED.removed, $7::text::jsonpath
                    ),
                    removed_count = done.removed_count + EXCLUDED.removed_count,
                    kept = EXCLUDED.kept,
                    kept_count = EXCLUDED.kept_count,
                    pending = COALESCE($8::jsonb, done.pending),
                    updated_at = now()
                "#,
                [
                    node_id.into(),
                    error.map(str::to_string).into(),
                    json(serde_json::to_value(RemovedNames(removed)))?.into(),
                    count(outcome.removed.len()).into(),
                    json(serde_json::to_value(KeptNames(kept)))?.into(),
                    count(outcome.kept.len()).into(),
                    format!("$[0 to {}]", MAX_STORED_NAMES - 1).into(),
                    pending.into(),
                ],
            ))
            .await
            .map_err(database(operation))?;
        Ok(())
    }

    async fn strings(
        &self,
        operation: &'static str,
        sql: &str,
        values: Vec<sea_orm::Value>,
    ) -> Result<Vec<String>, UploadedImageNamesError> {
        self.db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                values,
            ))
            .await
            .and_then(|rows| rows.iter().map(|row| row.try_get("", "value")).collect())
            .map_err(database(operation))
    }

    /// Rows of a name and an image ID.
    async fn pairs(
        &self,
        operation: &'static str,
        sql: &str,
        values: Vec<sea_orm::Value>,
    ) -> Result<Vec<(String, String)>, UploadedImageNamesError> {
        self.db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                values,
            ))
            .await
            .and_then(|rows| {
                rows.iter()
                    .map(|row| Ok((row.try_get("", "name")?, row.try_get("", "image_id")?)))
                    .collect()
            })
            .map_err(database(operation))
    }
}

/// The names of builds that `name` can belong to: its own spellings, and what
/// comes before each `-` in its tag. A build for several platforms records the
/// first one's tag, and the others are `<tag>-<architecture>`.
fn build_names(name: &str) -> Vec<String> {
    let mut names = tag_spellings(name);
    let tag = name.rfind(':').map_or(name.len(), |colon| colon + 1);
    names.extend(
        name[tag..]
            .match_indices('-')
            .filter(|(dash, _)| *dash > 0)
            .map(|(dash, _)| name[..tag + dash].to_string()),
    );
    names
}

/// SQL pattern of the names given to images a plugin handed over.
fn claimed_names() -> String {
    format!("{OWN_IMAGE_PREFIX}%/claim-%")
}

fn is_claimed_name(name: &str) -> bool {
    name.starts_with(OWN_IMAGE_PREFIX) && name.contains("/claim-")
}

/// `reference` as Docker resolves it, without a digest: the name that has to
/// stay for it.
fn without_digest(reference: &str) -> String {
    canonical_image_reference(
        reference
            .split_once('@')
            .map_or(reference, |(name, _)| name),
    )
}

/// Every text in `config` whose key says it is an image.
fn configured_images(config: &serde_json::Value, found: &mut impl FnMut(&str)) {
    match config {
        serde_json::Value::Object(fields) => {
            for (key, value) in fields {
                match value.as_str() {
                    Some(text) if key.to_ascii_lowercase().contains("image") => {
                        if !text.trim().is_empty() {
                            found(text.trim());
                        }
                    }
                    _ => configured_images(value, found),
                }
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                configured_images(value, found);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
pub(crate) use tests::server_config as test_server_config;
#[cfg(test)]
mod tests;
