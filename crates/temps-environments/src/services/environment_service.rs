// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, Set, Statement, TransactionTrait,
};
use serde::Serialize;
use slug::slugify;
use std::sync::Arc;
use temps_config::deployment_config::DeploymentConfigExt;
use temps_core::problemdetails::Problem;
use temps_core::secret_string::SecretString;
use temps_core::{
    Clearance, ClearanceRefused, EnvironmentCreatedJob, EnvironmentDeletedJob, Job, JobQueue,
    PublicHostnameStrategy,
};
use temps_entities::{
    approval_settings, domain_delivery_bindings, environment_domains, environments, projects,
};
use thiserror::Error;
use tracing::{info, warn};

/// An empty target-node list means "remove this environment override".
/// Persisting `Some([])` would instead create an explicit placement constraint
/// that no node can satisfy, leaving workloads impossible to redeploy or drain.
/// Synthetic `target_nodes` ID of the control plane, which has no `nodes` row.
const CONTROL_PLANE_NODE_ID: i32 = 0;

fn join_node_ids(ids: &[i32]) -> String {
    ids.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// IDs in `requested` that name neither the control plane nor an existing
/// node, in ascending order without duplicates.
fn unknown_target_node_ids(requested: &[i32], existing: &[i32]) -> Vec<i32> {
    requested
        .iter()
        .copied()
        .filter(|id| *id != CONTROL_PLANE_NODE_ID && !existing.contains(id))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn normalize_target_nodes(target_nodes: Vec<i32>) -> Option<Vec<i32>> {
    (!target_nodes.is_empty()).then_some(target_nodes)
}

/// An empty target-label object means "remove this environment override" so
/// the environment inherits any project-level placement constraint.
fn normalize_target_labels(target_labels: serde_json::Value) -> Option<serde_json::Value> {
    (!target_labels
        .as_object()
        .is_some_and(serde_json::Map::is_empty))
    .then_some(target_labels)
}

/// `app.example.com (binding 3), www.example.com (binding 4)` -- names both
/// the hostname a user recognises and the binding id an administrator acts on.
fn describe_delivery_bindings(hostnames: &[String], binding_ids: &[i32]) -> String {
    hostnames
        .iter()
        .zip(binding_ids)
        .map(|(hostname, binding_id)| format!("{hostname} (binding {binding_id})"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Error, Debug)]
pub enum EnvironmentError {
    #[error("Database connection error: {0}")]
    DatabaseConnectionError(String),

    #[error("{0}")]
    NotFound(String),

    #[error("Project {project_id} not found")]
    ProjectNotFound { project_id: i32 },

    #[error("Database error: {reason}")]
    DatabaseError { reason: String },

    #[error("Invalid input: {0}")]
    InvalidInput(String),

    #[error(
        "Environment {environment_id}: target_nodes lists node ID(s) {} that do not exist (removed \
         nodes keep their ID retired; a rejoined machine gets a new one). Existing nodes: {available}",
        join_node_ids(unknown)
    )]
    UnknownTargetNodes {
        environment_id: i32,
        unknown: Vec<i32>,
        /// `0 (control plane), 1 (worker-1), ...`, for the message.
        available: String,
    },

    #[error(
        "Branch '{branch}' is already used by environment '{env_name}' in project {project_id}"
    )]
    BranchAlreadyInUse {
        branch: String,
        env_name: String,
        project_id: i32,
    },

    #[error(
        "Environment {environment_id} in project {project_id} still delivers {} through a CDN; remove CDN/DNS delivery for these domains before deleting the environment, so Temps can clean up their DNS records and CDN hostnames. Delivery is removed from the project's Domains settings and requires DNS management permissions (DNS providers and DNS automation write); ask an administrator with those permissions if you do not have them",
        describe_delivery_bindings(hostnames, binding_ids)
    )]
    DeliveryBindingsExist {
        project_id: i32,
        environment_id: i32,
        /// Hostnames still delivered, in the same order as `binding_ids`.
        hostnames: Vec<String>,
        binding_ids: Vec<i32>,
    },

    #[error("Environment '{name}' already exists in project {project_id}")]
    NameAlreadyExists { project_id: i32, name: String },

    /// The requested name cannot be stored, or cannot form the
    /// `<project>-<environment>` host label the environment is reached at.
    #[error("Invalid environment name in project {project_id}: {reason}")]
    InvalidName { project_id: i32, reason: String },

    /// The environment's settings are no longer those the request was
    /// checked against (ADR-136): another save landed first.
    #[error(
        "The settings of environment {environment_id} in project {project_id} changed while this \
         save was checked; nothing was saved. Reload the environment and save again"
    )]
    SettingsChangedWhileSaving {
        project_id: i32,
        environment_id: i32,
    },

    #[error(
        "Creating environment '{name}' in project {project_id} would restore the deleted \
         environment {environment_id}, with its variables and secrets, on branch '{branch}', \
         and that was not checked: it was deleted or changed while this request was. Nothing \
         was created; send the request again"
    )]
    RestoreNotChecked {
        project_id: i32,
        environment_id: i32,
        name: String,
        branch: String,
    },

    /// What let the request past its approval gate no longer holds where the
    /// change is written (ADR-136 D5).
    #[error(transparent)]
    Clearance(#[from] ClearanceRefused),

    #[error("Other error: {0}")]
    Other(String),
}

/// Which deleted environment a creation may bring back on another branch.
///
/// Creating an environment under the name of a deleted one restores that
/// one, with its variables and secrets. On the branch it had, that is what
/// was there before; on another, it hands those secrets to other code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreOnBranch {
    /// Any: Temps creates the environment itself, with nobody to ask.
    Allowed,
    /// Any, as long as what let the request through still holds: nobody was
    /// asked, because approvals were off.
    Cleared(Clearance),
    /// Only the one in this [`settings_fingerprint`], which was put before a
    /// second person; `None` when there was none to ask about.
    Checked(Option<String>),
}

/// What a settings save overwrites, as it is now: the columns
/// [`EnvironmentService::update_environment_settings`] writes. Not the
/// deployment or activity columns, which change on their own. The approval
/// gate holds a save against it, and the save compares it again under its
/// lock.
pub fn settings_fingerprint(environment: &environments::Model) -> String {
    temps_core::state_fingerprint(&(
        &environment.branch,
        &environment.deployment_config,
        environment.protected,
        environment.attack_mode,
        &environment.shield_mode,
        &environment.shield_exempt_paths,
        environment.force_https,
    ))
}

/// The deleted environment of `project_id` that a creation under `submitted`
/// restores, with the name it is stored under: the exact submitted name
/// first, then `name`, the name as it would be stored.
async fn deleted_environment<C: ConnectionTrait>(
    conn: &C,
    project_id: i32,
    submitted: &str,
    name: Option<String>,
) -> Result<Option<(String, environments::Model)>, EnvironmentError> {
    let names = std::iter::once(submitted.to_string())
        .chain(name.filter(|name| name.as_str() != submitted));
    for name in names {
        let deleted = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::Name.eq(name.as_str()))
            .filter(environments::Column::DeletedAt.is_not_null())
            .one(conn)
            .await
            .map_err(|e| EnvironmentError::Other(e.to_string()))?;
        if let Some(deleted) = deleted {
            return Ok(Some((name, deleted)));
        }
    }
    Ok(None)
}

impl From<DbErr> for EnvironmentError {
    fn from(error: DbErr) -> Self {
        match error {
            DbErr::RecordNotFound(_) => EnvironmentError::NotFound(error.to_string()),
            _ => EnvironmentError::DatabaseError {
                reason: error.to_string(),
            },
        }
    }
}

impl From<EnvironmentError> for Problem {
    fn from(error: EnvironmentError) -> Self {
        match error {
            EnvironmentError::NotFound(msg) => {
                temps_core::error_builder::not_found().detail(msg).build()
            }
            EnvironmentError::ProjectNotFound { project_id } => {
                temps_core::api_problems::project_not_found(project_id)
            }
            EnvironmentError::InvalidInput(msg) => {
                temps_core::error_builder::bad_request().detail(msg).build()
            }
            EnvironmentError::UnknownTargetNodes { ref unknown, .. } => {
                let unknown = unknown.clone();
                temps_core::error_builder::bad_request()
                    .title("Unknown Target Nodes")
                    .detail(error.to_string())
                    .value("unknown_node_ids", unknown)
                    .build()
            }
            EnvironmentError::DatabaseConnectionError(_) => {
                // Log full details server-side, return generic message to client
                warn!("Database connection error: {}", error);
                temps_core::error_builder::internal_server_error()
                    .detail("A database error occurred while processing the request")
                    .build()
            }
            EnvironmentError::DatabaseError { .. } => {
                warn!("Database error: {}", error);
                temps_core::error_builder::internal_server_error()
                    .detail("A database error occurred while processing the request")
                    .build()
            }
            EnvironmentError::InvalidName { .. } => temps_core::error_builder::bad_request()
                .title("Invalid Environment Name")
                .detail(error.to_string())
                .value("field", "name")
                .build(),
            EnvironmentError::BranchAlreadyInUse { .. } => temps_core::error_builder::bad_request()
                .title("Branch Already In Use")
                .detail(error.to_string())
                .build(),
            EnvironmentError::SettingsChangedWhileSaving { .. } => {
                temps_core::error_builder::conflict()
                    .title("Environment Changed While Saving")
                    .detail(error.to_string())
                    .value("error_code", "ENVIRONMENT_SETTINGS_CHANGED")
                    .build()
            }
            EnvironmentError::RestoreNotChecked { .. } => temps_core::error_builder::conflict()
                .title("Environment Changed While Creating")
                .detail(error.to_string())
                .value("error_code", "ENVIRONMENT_RESTORE_NOT_CHECKED")
                .build(),
            EnvironmentError::Clearance(refused) => Problem::from(refused),
            EnvironmentError::NameAlreadyExists { .. } => temps_core::error_builder::conflict()
                .title("Environment Already Exists")
                .detail(error.to_string())
                .build(),
            EnvironmentError::DeliveryBindingsExist { .. } => temps_core::error_builder::conflict()
                .title("Environment Has Active Domain Delivery")
                .detail(error.to_string())
                .build(),
            EnvironmentError::Other(_) => {
                warn!("Environment error: {}", error);
                temps_core::error_builder::internal_server_error()
                    .detail("An internal error occurred while processing the request")
                    .build()
            }
        }
    }
}

#[derive(Debug, Serialize)]
pub struct DomainEnvironment {
    pub id: i32,
    pub name: String,
    pub slug: String,
}

/// Build a browser-reachable URL for a preview-domain hostname.
///
/// `external_url` is the public origin of the Temps instance, so its scheme
/// and explicit port are authoritative. The hostname itself remains the
/// environment/custom-domain hostname supplied by the caller.
fn format_public_url(host: &str, external_url: Option<&str>, proxy_port: u16) -> String {
    let (protocol, port) = match external_url {
        Some(origin) => match origin.parse::<http::Uri>() {
            Ok(uri) => (
                uri.scheme_str().unwrap_or("https").to_owned(),
                uri.authority().and_then(http::uri::Authority::port_u16),
            ),
            Err(_) if origin.starts_with("http://") => ("http".to_owned(), None),
            Err(_) => ("https".to_owned(), None),
        },
        None => ("http".to_owned(), Some(proxy_port)),
    };
    let is_default_port = matches!(
        (protocol.as_str(), port),
        ("http", Some(80)) | ("https", Some(443))
    );
    let port_suffix = match port {
        Some(_) if is_default_port => String::new(),
        Some(port) => format!(":{port}"),
        None => String::new(),
    };
    format!("{protocol}://{host}{port_suffix}")
}

/// Longest legal hostname, per DNS.
const MAX_HOSTNAME_LEN: usize = 253;
/// Longest legal DNS label.
const MAX_LABEL_LEN: usize = 63;

/// Longest environment name. The host label it becomes is bounded separately,
/// by [`environment_host_label_fits`].
const MAX_ENVIRONMENT_NAME_LEN: usize = 100;

/// Refuse a new environment whose `<project>-<environment>` subdomain would
/// be empty on the environment side or longer than one DNS label, either of
/// which leaves the environment with an address nothing can resolve.
fn environment_host_label_fits(
    project_id: i32,
    project_slug: &str,
    name: &str,
    env_slug: &str,
    subdomain: &str,
) -> Result<(), EnvironmentError> {
    if env_slug.is_empty() {
        return Err(EnvironmentError::InvalidName {
            project_id,
            reason: format!(
                "name {name:?} has no letters or digits to build the environment's subdomain from"
            ),
        });
    }
    if subdomain.len() > MAX_LABEL_LEN {
        let room = MAX_LABEL_LEN.saturating_sub(project_slug.len() + 1);
        return Err(EnvironmentError::InvalidName {
            project_id,
            reason: format!(
                "name {name:?} makes the subdomain '{subdomain}' {} characters long; a DNS label \
                 is at most {MAX_LABEL_LEN}, which leaves {room} characters for the environment \
                 after '{project_slug}-'",
                subdomain.len()
            ),
        });
    }
    Ok(())
}

/// Normalize and validate a hostname destined for the proxy route table.
///
/// Route keys are compared against the request `Host` after the proxy
/// lowercases and strips the port, so the stored value has to arrive in that
/// same shape or it silently never matches. Everything outside a strict
/// LDH (letter-digit-hyphen) hostname is rejected rather than coerced: a
/// wildcard, a scheme, a path or a port here would either shadow a broader set
/// of hostnames than the caller owns, or produce a route that can never be hit.
///
/// A single bare label is allowed — that is the shape Temps itself stores for
/// the auto-managed per-environment row.
fn normalize_environment_domain(domain: &str) -> Result<String, EnvironmentError> {
    let normalized = domain.trim().trim_end_matches('.').to_ascii_lowercase();

    if normalized.is_empty() {
        return Err(EnvironmentError::InvalidInput(
            "Domain cannot be empty".to_string(),
        ));
    }
    if normalized.len() > MAX_HOSTNAME_LEN {
        return Err(EnvironmentError::InvalidInput(format!(
            "Domain '{normalized}' is {} characters; hostnames must be {MAX_HOSTNAME_LEN} or fewer",
            normalized.len()
        )));
    }

    for label in normalized.split('.') {
        if label.is_empty() {
            return Err(EnvironmentError::InvalidInput(format!(
                "Domain '{normalized}' has an empty label"
            )));
        }
        if label.len() > MAX_LABEL_LEN {
            return Err(EnvironmentError::InvalidInput(format!(
                "Domain '{normalized}' has a label longer than {MAX_LABEL_LEN} characters"
            )));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(EnvironmentError::InvalidInput(format!(
                "Domain '{normalized}' has a label starting or ending with a hyphen"
            )));
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(EnvironmentError::InvalidInput(format!(
                "Domain '{normalized}' may only contain letters, digits, hyphens and dots \
                 (no wildcards, schemes, ports or paths)"
            )));
        }
    }

    Ok(normalized)
}

/// True when `host` is the zone apex or sits anywhere beneath it.
///
/// Compared label-wise rather than with a plain `ends_with`, so
/// `notexample.com` is not treated as being inside `example.com`.
fn hostname_is_inside_zone(host: &str, zone: &str) -> bool {
    let zone = zone
        .trim()
        .trim_start_matches("*.")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if zone.is_empty() {
        return false;
    }
    host == zone || host.ends_with(&format!(".{zone}"))
}

/// The environment a create request ended with: a new one, or the deleted one
/// of that name brought back with its variables and secrets.
#[derive(Debug)]
pub struct CreatedEnvironment {
    pub environment: environments::Model,
    pub restored: Option<RestoredEnvironment>,
}

/// What a restored environment was before it was deleted.
#[derive(Debug)]
pub struct RestoredEnvironment {
    pub previous_branch: Option<String>,
}

/// The hostname an add request asked for, and whether that request attached it
/// or found it already there.
#[derive(Debug)]
pub struct AttachedDomain {
    pub domain: environment_domains::Model,
    pub newly_attached: bool,
}

#[derive(Clone)]
pub struct EnvironmentService {
    db: Arc<temps_database::DbConnection>,
    config_service: Arc<temps_config::ConfigService>,
    queue_service: Option<Arc<dyn JobQueue>>,
    /// Whether the control plane itself runs workloads.
    local_workloads_enabled: bool,
}

impl EnvironmentService {
    pub fn new(
        db: Arc<temps_database::DbConnection>,
        config_service: Arc<temps_config::ConfigService>,
    ) -> Self {
        EnvironmentService {
            db,
            config_service,
            queue_service: None,
            local_workloads_enabled: true,
        }
    }

    pub fn with_local_workloads(mut self, enabled: bool) -> Self {
        self.local_workloads_enabled = enabled;
        self
    }

    pub fn with_queue_service(mut self, queue_service: Arc<dyn JobQueue>) -> Self {
        self.queue_service = Some(queue_service);
        self
    }

    pub async fn compute_environment_url(&self, environment_slug: &str) -> String {
        let settings = match self.config_service.get_settings().await {
            Ok(s) => s,
            Err(e) => {
                warn!(
                    "Failed to load settings for URL computation, using defaults: {}",
                    e
                );
                Default::default()
            }
        };

        // Environment hostnames are identical across strategies, so no per-domain
        // resolution is needed here.
        let domain = PublicHostnameStrategy::Standard
            .environment_hostname(&settings.preview_domain, environment_slug);

        format_public_url(
            &domain,
            settings.external_url.as_deref(),
            self.config_service.proxy_port(),
        )
    }

    /// Compute the full FQDN for an environment (without protocol)
    pub async fn compute_environment_fqdn(&self, environment_slug: &str) -> String {
        let settings = self.config_service.get_settings().await.unwrap_or_default();
        PublicHostnameStrategy::Standard
            .environment_hostname(&settings.preview_domain, environment_slug)
    }

    /// Compute the URL for a user-supplied custom domain (verbatim host).
    /// Unlike `compute_environment_url`, this never appends `preview_domain` —
    /// the input is expected to already be a fully-qualified hostname.
    pub async fn compute_custom_domain_url(&self, domain: &str) -> String {
        let settings = self.config_service.get_settings().await.unwrap_or_default();
        format_public_url(
            domain,
            settings.external_url.as_deref(),
            self.config_service.proxy_port(),
        )
    }

    /// Serialize every activation of a preview hostname and reject an active
    /// owner. This must be called inside the transaction that creates,
    /// restores, or renames the environment.
    async fn claim_environment_subdomain(
        &self,
        txn: &DatabaseTransaction,
        subdomain: &str,
        excluding_environment_id: Option<i32>,
    ) -> Result<(), EnvironmentError> {
        let excluded = excluding_environment_id.into_iter().collect::<Vec<_>>();
        if environments::claim_subdomain(txn, subdomain, &excluded)
            .await?
            .is_some()
        {
            return Err(EnvironmentError::InvalidInput(format!(
                "Subdomain '{}' is already in use",
                subdomain
            )));
        }
        Ok(())
    }

    /// Read hosting state under the same project lock used by source changes.
    /// Otherwise an environment created during activation could miss its domain.
    async fn lock_project(
        &self,
        txn: &DatabaseTransaction,
        project_id: i32,
    ) -> Result<projects::Model, EnvironmentError> {
        // A soft-deleted project is as gone as a missing one: no environment
        // may be created, restored or changed under it.
        projects::Entity::find_by_id(project_id)
            .filter(projects::Column::IsDeleted.eq(false))
            .lock_exclusive()
            .one(txn)
            .await
            .map_err(|error| EnvironmentError::DatabaseError {
                reason: format!(
                    "Could not lock project {project_id} for environment mutation: {error}"
                ),
            })?
            .ok_or(EnvironmentError::ProjectNotFound { project_id })
    }

    /// Reconcile only the generated hostname row; custom domain rows survive.
    /// The caller holds the project lock until committing its environment/source change.
    pub async fn reconcile_managed_domain(
        &self,
        txn: &DatabaseTransaction,
        environment: &environments::Model,
        source_type: temps_entities::source_type::SourceType,
        previous_subdomain: Option<&str>,
    ) -> Result<(), EnvironmentError> {
        let mut names = vec![environment.subdomain.clone()];
        if let Some(previous) = previous_subdomain {
            names.push(previous.to_owned());
        }
        let domain_error = |error: DbErr| EnvironmentError::DatabaseError {
            reason: format!(
                "Could not reconcile managed domain '{}' for environment {} in project {}: {error}",
                environment.subdomain, environment.id, environment.project_id
            ),
        };
        let mut domains = environment_domains::Entity::find()
            .filter(environment_domains::Column::EnvironmentId.eq(environment.id))
            .filter(environment_domains::Column::Domain.is_in(names))
            .order_by_asc(environment_domains::Column::Id)
            .all(txn)
            .await
            .map_err(domain_error)?;
        // Prefer the current row before replacing an old hostname on rename.
        domains.sort_by_key(|domain| domain.domain != environment.subdomain);
        let hosted = source_type != temps_entities::source_type::SourceType::External;
        let mut retained = false;
        for domain in domains {
            if hosted && !retained {
                retained = true;
                if domain.domain != environment.subdomain {
                    let mut active: environment_domains::ActiveModel = domain.into();
                    active.domain = Set(environment.subdomain.clone());
                    active.update(txn).await.map_err(domain_error)?;
                }
            } else {
                environment_domains::Entity::delete_by_id(domain.id)
                    .exec(txn)
                    .await
                    .map_err(domain_error)?;
            }
        }
        if hosted && !retained {
            environment_domains::ActiveModel {
                environment_id: Set(environment.id),
                domain: Set(environment.subdomain.clone()),
                created_at: Set(chrono::Utc::now()),
                ..Default::default()
            }
            .insert(txn)
            .await
            .map_err(|error| EnvironmentError::DatabaseError {
                reason: format!("Could not register managed domain '{}' for environment {} in project {}: {error}", environment.subdomain, environment.id, environment.project_id),
            })?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_environment(
        &self,
        project_id: i32,
        name: String,
        cpu_request: Option<i32>,
        cpu_limit: Option<i32>,
        memory_request: Option<i32>,
        memory_limit: Option<i32>,
        branch: String,
    ) -> Result<environments::Model, EnvironmentError> {
        // Get the project slug
        let txn = self.db.begin().await?;
        let project = self.lock_project(&txn, project_id).await?;

        // Check if a soft-deleted environment with this branch exists — restore it
        if let Some(deleted_env) = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::Branch.eq(&branch))
            .filter(environments::Column::DeletedAt.is_not_null())
            .one(&txn)
            .await?
        {
            info!(
                "Restoring soft-deleted environment {} for branch '{}' in project {}",
                deleted_env.id, branch, project_id
            );
            let deleted_env_id = deleted_env.id;
            let subdomain = deleted_env.subdomain.clone();
            self.claim_environment_subdomain(&txn, &subdomain, Some(deleted_env_id))
                .await?;
            // A restored environment starts without an image source, also
            // when it was deleted before deleting removed one.
            Self::forget_image_source(&txn, project_id, deleted_env_id).await?;
            let mut active_env: environments::ActiveModel = deleted_env.into();
            active_env.deleted_at = Set(None);
            active_env.updated_at = Set(chrono::Utc::now());
            active_env.current_deployment_id = Set(None);
            let restored = active_env.update(&txn).await?;
            self.reconcile_managed_domain(&txn, &restored, project.source_type, None)
                .await?;
            txn.commit().await?;
            return Ok(restored);
        }

        let name = name.to_lowercase();
        let env_slug = slugify(&name);

        // Create main_url using project_slug-env_slug format
        let main_url = format!("{}-{}", project.slug, env_slug).to_ascii_lowercase();

        // Start a transaction for insert + domain creation
        self.claim_environment_subdomain(&txn, &main_url, None)
            .await?;

        // Create the new environment
        let new_environment = environments::ActiveModel {
            project_id: Set(project_id),
            name: Set(name),
            slug: Set(env_slug.clone()),
            subdomain: Set(main_url.clone()),
            host: Set("".to_string()),
            upstreams: Set(temps_entities::upstream_config::UpstreamList::new()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            current_deployment_id: Set(None),
            deployment_config: Set(Some(temps_entities::deployment_config::DeploymentConfig {
                cpu_request,
                cpu_limit,
                memory_request,
                memory_limit,
                ..Default::default()
            })),
            branch: Set(Some(branch)),
            ..Default::default()
        };

        let environment = new_environment.insert(&txn).await?;

        // Create the environment domain with the stored identifier from main_url
        let new_domain = environment_domains::ActiveModel {
            environment_id: Set(environment.id),
            domain: Set(environment.subdomain.clone()),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        };

        if project.source_type != temps_entities::source_type::SourceType::External {
            new_domain.insert(&txn).await?;
        }

        txn.commit().await?;

        // Telemetry environments have no managed endpoint to health-check.
        if project.source_type == temps_entities::source_type::SourceType::External {
            return Ok(environment);
        }

        // Emit EnvironmentCreated job
        if let Some(queue_service) = &self.queue_service {
            let env_created_job = Job::EnvironmentCreated(EnvironmentCreatedJob {
                environment_id: environment.id,
                environment_name: environment.name.clone(),
                project_id: environment.project_id,
                subdomain: environment.subdomain.clone(),
            });

            if let Err(e) = queue_service.send(env_created_job).await {
                warn!(
                    "Failed to emit EnvironmentCreated job for environment {}: {}",
                    environment.id, e
                );
            } else {
                info!(
                    "Emitted EnvironmentCreated job for environment {}",
                    environment.id
                );
            }
        }

        Ok(environment)
    }

    /// Fails with [`EnvironmentError::ProjectNotFound`] unless the project
    /// exists and is not deleted. API listings call it first, so a missing
    /// project is a 404 instead of an empty list.
    pub async fn require_project(&self, project_id: i32) -> Result<(), EnvironmentError> {
        if projects::live_project_exists(self.db.as_ref(), project_id).await? {
            Ok(())
        } else {
            Err(EnvironmentError::ProjectNotFound { project_id })
        }
    }

    pub async fn get_environments(
        &self,
        project_id_p: i32,
    ) -> Result<Vec<environments::Model>, EnvironmentError> {
        let envs = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id_p))
            .filter(environments::Column::DeletedAt.is_null())
            .order_by_asc(environments::Column::CreatedAt)
            .all(self.db.as_ref())
            .await?;

        Ok(envs)
    }
    pub async fn get_project(
        &self,
        project_id_p: i32,
    ) -> Result<projects::Model, EnvironmentError> {
        let project = projects::Entity::find_by_id(project_id_p)
            .one(self.db.as_ref())
            .await?;

        project.ok_or(EnvironmentError::NotFound(format!(
            "Project {} not found",
            project_id_p
        )))
    }

    pub async fn get_environment(
        &self,
        project_id_p: i32,
        env_id: i32,
    ) -> Result<environments::Model, EnvironmentError> {
        let environment = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id_p))
            .filter(environments::Column::Id.eq(env_id))
            .filter(environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await?;

        environment.ok_or(EnvironmentError::NotFound(format!(
            "Environment {:?} not found",
            env_id
        )))
    }

    /// Load an environment for an idempotent deletion retry, including rows
    /// whose deletion fence (`deleted_at`) is already set.
    pub async fn get_environment_for_deletion(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<environments::Model, EnvironmentError> {
        environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::Id.eq(environment_id))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                EnvironmentError::NotFound(format!(
                    "Environment {} not found in project {}",
                    environment_id, project_id
                ))
            })
    }

    pub async fn get_default_environment(
        &self,
        project_id_p: i32,
    ) -> Result<environments::Model, EnvironmentError> {
        let default_environment = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id_p))
            .filter(environments::Column::DeletedAt.is_null())
            .order_by_asc(environments::Column::CreatedAt)
            .one(self.db.as_ref())
            .await?;

        match default_environment {
            Some(env) => Ok(env),
            None => Err(EnvironmentError::NotFound(format!(
                "No environment found for project {}",
                project_id_p
            ))),
        }
    }

    pub async fn get_or_create_environment_for_branch(
        &self,
        project_id: i32,
        branch: &str,
    ) -> Result<environments::Model, EnvironmentError> {
        // First, get the project to check if this is the main branch
        let project = projects::Entity::find_by_id(project_id)
            .one(self.db.as_ref())
            .await
            .map_err(|e| EnvironmentError::Other(e.to_string()))?
            .ok_or_else(|| EnvironmentError::Other("Project not found".to_string()))?;

        if project.main_branch == branch {
            // If it's the main branch, return the default (first) environment
            info!("Using default environment for main branch: {}", branch);
            return self.get_default_environment(project_id).await.map_err(|e| {
                EnvironmentError::Other(format!("Failed to get default environment: {}", e))
            });
        }

        // For non-main branches, find active environment for this branch
        let existing_env = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::Branch.eq(branch))
            .filter(environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(|e| EnvironmentError::Other(e.to_string()))?;

        if let Some(env) = existing_env {
            info!(
                "Found existing preview environment for branch {}: {}",
                branch, env.id
            );
            return Ok(env);
        }

        // Check for a soft-deleted environment with this branch and restore it
        if let Some(deleted_env) = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::Branch.eq(branch))
            .filter(environments::Column::DeletedAt.is_not_null())
            .one(self.db.as_ref())
            .await
            .map_err(|e| EnvironmentError::Other(e.to_string()))?
        {
            info!(
                "Restoring soft-deleted environment {} for branch '{}'",
                deleted_env.id, branch
            );
            let deleted_env_id = deleted_env.id;
            let txn = self
                .db
                .begin()
                .await
                .map_err(|error| EnvironmentError::Other(error.to_string()))?;
            let project = self.lock_project(&txn, project_id).await?;
            let deleted_env = environments::Entity::find_by_id(deleted_env_id)
                .filter(environments::Column::ProjectId.eq(project_id))
                .filter(environments::Column::Branch.eq(branch))
                .lock_exclusive()
                .one(&txn)
                .await?
                .ok_or_else(|| EnvironmentError::NotFound(format!(
                    "Environment {deleted_env_id} for branch '{branch}' not found in project {project_id} during restoration"
                )))?;
            // Another caller restored it while this one waited for the
            // project. It is in use again, and what was configured on it
            // since (an image source, for one) is not this call's to remove.
            if deleted_env.deleted_at.is_none() {
                return Ok(deleted_env);
            }
            let subdomain = deleted_env.subdomain.clone();
            self.claim_environment_subdomain(&txn, &subdomain, Some(deleted_env_id))
                .await?;
            // A restored environment starts without an image source, also
            // when it was deleted before deleting removed one.
            Self::forget_image_source(&txn, project_id, deleted_env_id).await?;
            let mut active_env: environments::ActiveModel = deleted_env.into();
            active_env.deleted_at = Set(None);
            active_env.updated_at = Set(chrono::Utc::now());
            let restored = active_env
                .update(&txn)
                .await
                .map_err(|e| EnvironmentError::Other(e.to_string()))?;
            self.reconcile_managed_domain(&txn, &restored, project.source_type, None)
                .await?;
            txn.commit()
                .await
                .map_err(|error| EnvironmentError::Other(error.to_string()))?;
            return Ok(restored);
        }

        let env_name = "preview";
        info!("Creating new preview environment for branch: {}", branch);
        self.create_environment(
            project_id,
            env_name.to_string(),
            None,
            None,
            None,
            None,
            branch.to_string(),
        )
        .await
        .map_err(|e| EnvironmentError::Other(e.to_string()))
    }

    pub async fn create_new_environment(
        &self,
        project_id: i32,
        name: String,
        branch: String,
        replicas: Option<i32>,
    ) -> Result<environments::Model, EnvironmentError> {
        self.create_new_environment_checked(
            project_id,
            name,
            branch,
            replicas,
            RestoreOnBranch::Allowed,
        )
        .await
        .map(|created| created.environment)
    }

    /// The deleted environment that creating one called `name` would bring
    /// back on another branch than it had, if any.
    pub async fn restored_on_another_branch(
        &self,
        project_id: i32,
        name: &str,
        branch: &str,
    ) -> Result<Option<environments::Model>, EnvironmentError> {
        let name_as_stored =
            temps_core::names::display_name("name", name, MAX_ENVIRONMENT_NAME_LEN).ok();
        let deleted = deleted_environment(self.db.as_ref(), project_id, name, name_as_stored)
            .await?
            .map(|(_, deleted)| deleted);
        Ok(deleted.filter(|deleted| deleted.branch.as_deref() != Some(branch)))
    }

    /// [`Self::create_new_environment`], refusing under the project's lock to
    /// restore a deleted environment on another branch unless `restore`
    /// covers it.
    pub async fn create_new_environment_checked(
        &self,
        project_id: i32,
        name: String,
        branch: String,
        replicas: Option<i32>,
        restore: RestoreOnBranch,
    ) -> Result<CreatedEnvironment, EnvironmentError> {
        let submitted = name;
        // The rules for a new environment name. They are applied only once no
        // deleted environment stored under exactly the submitted name is found
        // below, so one saved before names were checked can still be restored.
        let checked = temps_core::names::display_name("name", &submitted, MAX_ENVIRONMENT_NAME_LEN)
            .map_err(|error| EnvironmentError::InvalidName {
                project_id,
                reason: error.to_string(),
            });
        if let Some(replicas) = replicas {
            temps_config::deployment_config::validate_replicas(replicas).map_err(|e| {
                EnvironmentError::InvalidInput(format!(
                    "Invalid replicas for a new environment in project {project_id}: {e}"
                ))
            })?;
        }

        // Verify project exists
        let txn = self.db.begin().await?;
        let project = self.lock_project(&txn, project_id).await?;

        // The active-name conflict check below compares both the name as it
        // would be stored and the name as submitted, so an environment stored
        // before names were trimmed (`" staging "`) still conflicts. An
        // unusable name is refused after the restore lookup.
        let name = match &checked {
            Ok(name) => name.clone(),
            Err(_) => submitted.clone(),
        };
        let mut conflicting_names = vec![name.to_lowercase()];
        if submitted.to_lowercase() != conflicting_names[0] {
            conflicting_names.push(submitted.to_lowercase());
        }

        // Check if an active environment with same name already exists. The
        // read-then-insert cannot race: `lock_project` above holds the project
        // row `FOR UPDATE` until this transaction ends, so every concurrent
        // create/restore/rename in the project waits. No unique index is added:
        // existing projects may already hold names differing only by case, and
        // a migration would fail on them.
        let existing_env = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(
                sea_orm::sea_query::Expr::expr(sea_orm::sea_query::Func::lower(
                    sea_orm::sea_query::Expr::col(environments::Column::Name),
                ))
                .is_in(conflicting_names),
            )
            .filter(environments::Column::DeletedAt.is_null())
            .one(&txn)
            .await
            .map_err(|e| EnvironmentError::Other(e.to_string()))?;

        if existing_env.is_some() {
            return Err(EnvironmentError::NameAlreadyExists { project_id, name });
        }

        // Multiple environments can track the same branch (Vercel-like model:
        // e.g. "main" can deploy to both production and staging environments).

        // A soft-deleted environment with this name is restored rather than
        // recreated. The exact submitted name is tried first, so one stored
        // before names were trimmed and checked is still found.
        let deleted =
            deleted_environment(&txn, project_id, &submitted, checked.as_ref().ok().cloned())
                .await?;
        let (name, deleted) = match (deleted, checked) {
            (Some((name, deleted_env)), _) => (name, Some(deleted_env)),
            (None, Ok(name)) => (name, None),
            (None, Err(error)) => return Err(error),
        };

        // Restore the soft-deleted environment found above, if any.
        if let Some(deleted_env) = deleted {
            let same_branch = deleted_env.branch.as_deref() == Some(branch.as_str());
            match &restore {
                RestoreOnBranch::Checked(state)
                    if !same_branch
                        && state.as_deref() != Some(&settings_fingerprint(&deleted_env)) =>
                {
                    return Err(EnvironmentError::RestoreNotChecked {
                        project_id,
                        environment_id: deleted_env.id,
                        name,
                        branch,
                    });
                }
                RestoreOnBranch::Cleared(clearance) if !same_branch => {
                    approval_settings::confirm::<_, EnvironmentError>(clearance, &txn, || {
                        settings_fingerprint(&deleted_env)
                    })
                    .await?;
                }
                RestoreOnBranch::Allowed
                | RestoreOnBranch::Cleared(_)
                | RestoreOnBranch::Checked(_) => {}
            }
            info!(
                "Restoring soft-deleted environment {} ({:?}) in project {}",
                deleted_env.id, name, project_id
            );
            let deleted_env_id = deleted_env.id;
            let previous_branch = deleted_env.branch.clone();
            let subdomain = deleted_env.subdomain.clone();
            self.claim_environment_subdomain(&txn, &subdomain, Some(deleted_env_id))
                .await?;
            // A restored environment starts without an image source, also
            // when it was deleted before deleting removed one.
            Self::forget_image_source(&txn, project_id, deleted_env_id).await?;
            let mut active_env: environments::ActiveModel = deleted_env.into();
            active_env.deleted_at = Set(None);
            active_env.branch = Set(Some(branch));
            active_env.updated_at = Set(chrono::Utc::now());
            active_env.current_deployment_id = Set(None);
            if let Some(r) = replicas {
                active_env.deployment_config =
                    Set(Some(temps_entities::deployment_config::DeploymentConfig {
                        replicas: r,
                        ..Default::default()
                    }));
            }
            let restored = active_env
                .update(&txn)
                .await
                .map_err(|e| EnvironmentError::Other(e.to_string()))?;
            self.reconcile_managed_domain(&txn, &restored, project.source_type, None)
                .await?;
            txn.commit()
                .await
                .map_err(|error| EnvironmentError::Other(error.to_string()))?;
            return Ok(CreatedEnvironment {
                environment: restored,
                restored: Some(RestoredEnvironment { previous_branch }),
            });
        }

        // Generate the environment identifier
        let name = name.to_lowercase();
        let env_slug = slugify(&name);

        // Create main_url using project_slug-env_slug format
        let main_url = format!("{}-{}", project.slug, env_slug).to_ascii_lowercase();
        environment_host_label_fits(project_id, &project.slug, &name, &env_slug, &main_url)?;

        // Create the new environment
        let new_environment = environments::ActiveModel {
            project_id: Set(project_id),
            name: Set(name),
            slug: Set(env_slug.clone()),
            subdomain: Set(main_url.clone()),
            host: Set("".to_string()),
            upstreams: Set(temps_entities::upstream_config::UpstreamList::new()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            current_deployment_id: Set(None),
            deployment_config: Set(replicas.map(|r| {
                temps_entities::deployment_config::DeploymentConfig {
                    replicas: r,
                    ..Default::default()
                }
            })),
            branch: Set(Some(branch)),
            ..Default::default()
        };

        self.claim_environment_subdomain(&txn, &main_url, None)
            .await?;

        // Insert the environment
        let environment = new_environment
            .insert(&txn)
            .await
            .map_err(|e| EnvironmentError::Other(e.to_string()))?;

        // Create the environment domain with the stored identifier from main_url
        let new_domain = environment_domains::ActiveModel {
            environment_id: Set(environment.id),
            domain: Set(environment.subdomain.clone()),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        };

        if project.source_type != temps_entities::source_type::SourceType::External {
            new_domain
                .insert(&txn)
                .await
                .map_err(|e| EnvironmentError::Other(e.to_string()))?;
        }

        txn.commit()
            .await
            .map_err(|e| EnvironmentError::Other(e.to_string()))?;

        Ok(CreatedEnvironment {
            environment,
            restored: None,
        })
    }

    /// Refuse a placement that names nodes which do not exist.
    ///
    /// A stored unknown ID silently stops targeting anything: a removed node's
    /// ID is never reused, and the same machine rejoining gets a new one, so
    /// the scheduler would quietly place replicas on fewer nodes than asked.
    ///
    /// Must run inside the transaction that writes the config, after
    /// [`temps_entities::deployment_config::lock_node_placements`]: node
    /// removal takes the same lock, so no node can disappear between this
    /// check and the commit.
    async fn ensure_target_nodes_exist<C: ConnectionTrait>(
        conn: &C,
        environment_id: i32,
        requested: &[i32],
    ) -> Result<(), EnvironmentError> {
        let candidates: Vec<i32> = requested
            .iter()
            .copied()
            .filter(|id| *id != CONTROL_PLANE_NODE_ID)
            .collect();
        if candidates.is_empty() {
            return Ok(());
        }
        let existing: Vec<i32> = temps_entities::nodes::Entity::find()
            .select_only()
            .column(temps_entities::nodes::Column::Id)
            .filter(temps_entities::nodes::Column::Id.is_in(candidates))
            .into_tuple()
            .all(conn)
            .await
            .map_err(|e| EnvironmentError::DatabaseError {
                reason: format!(
                    "Failed to look up target nodes for environment {environment_id}: {e}"
                ),
            })?;
        let unknown = unknown_target_node_ids(requested, &existing);
        if unknown.is_empty() {
            return Ok(());
        }
        // Bounded: clusters have a handful of nodes, and the message only
        // needs enough to pick the right IDs.
        let nodes: Vec<(i32, String)> = temps_entities::nodes::Entity::find()
            .select_only()
            .column(temps_entities::nodes::Column::Id)
            .column(temps_entities::nodes::Column::Name)
            .order_by_asc(temps_entities::nodes::Column::Id)
            .limit(50)
            .into_tuple()
            .all(conn)
            .await
            .map_err(|e| EnvironmentError::DatabaseError {
                reason: format!(
                    "Failed to list nodes for environment {environment_id}'s placement error: {e}"
                ),
            })?;
        let available = std::iter::once(format!("{CONTROL_PLANE_NODE_ID} (control plane)"))
            .chain(nodes.into_iter().map(|(id, name)| format!("{id} ({name})")))
            .collect::<Vec<_>>()
            .join(", ");
        Err(EnvironmentError::UnknownTargetNodes {
            environment_id,
            unknown,
            available,
        })
    }

    /// Update an environment's settings.
    ///
    /// `ceiling_enforcement` reflects the caller's `SettingsWrite` permission:
    /// whoever can raise the instance-wide ceilings is by definition allowed to
    /// exceed them, so the check would be theatre for them. Everyone else is
    /// held to `AppSettings.tenant_resource_ceilings`, which is unenforced
    /// until an operator configures it.
    /// What to tell the operator when this environment's replicas can't all get a
    /// node of their own. Advisory, so a failed lookup means no warning, not a
    /// failed request. Settings resolve the way a deployment resolves them, and the
    /// count applies the scheduler's node filters, except architecture, which depends
    /// on the image and only the deploy log can report.
    pub async fn placement_warning(
        &self,
        environment: &temps_entities::environments::Model,
    ) -> Option<String> {
        let environment_config = environment.deployment_config.as_ref();
        if environment_config.is_some_and(|config| !spreads_replicas(config)) {
            return None;
        }
        let project = projects::Entity::find_by_id(environment.project_id)
            .one(self.db.as_ref())
            .await
            .inspect_err(|error| {
                warn!(
                    environment_id = environment.id,
                    project_id = environment.project_id,
                    "Could not read the project for the placement warning: {}",
                    error
                );
            })
            .ok()?;
        let project_config = project
            .as_ref()
            .and_then(|project| project.deployment_config.as_ref());
        let config = environment_config.or(project_config)?;
        if !spreads_replicas(config) {
            return None;
        }

        let targets = environment_config
            .and_then(|config| config.configured_target_nodes())
            .or_else(|| project_config.and_then(|config| config.configured_target_nodes()));
        let labels = environment_config
            .and_then(|config| config.configured_target_labels())
            .or_else(|| project_config.and_then(|config| config.configured_target_labels()));

        let heartbeat_cutoff = chrono::Utc::now()
            - chrono::Duration::seconds(temps_entities::nodes::PLACEMENT_HEARTBEAT_THRESHOLD_SECS);
        let mut query = temps_entities::nodes::Entity::find()
            .filter(temps_entities::nodes::Column::Status.eq("active"))
            .filter(temps_entities::nodes::Column::LastHeartbeat.gte(heartbeat_cutoff));
        if let Some(targets) = targets {
            query = query.filter(temps_entities::nodes::Column::Id.is_in(targets.iter().copied()));
        }
        let nodes = query
            .all(self.db.as_ref())
            .await
            .inspect_err(|error| {
                warn!(
                    environment_id = environment.id,
                    "Could not count eligible nodes for the placement warning: {}", error
                );
            })
            .ok()?;
        let eligible = eligible_placement_nodes(
            nodes.iter().map(|node| &node.labels),
            targets,
            labels,
            self.local_workloads_enabled,
        );
        anti_affinity_shortfall(config.replicas, eligible)
    }

    pub async fn update_environment_settings(
        &self,
        project_id_param: i32,
        env_id: i32,
        settings: crate::handlers::UpdateEnvironmentSettingsRequest,
        ceiling_enforcement: temps_config::CeilingEnforcement,
    ) -> Result<environments::Model, EnvironmentError> {
        self.save_environment_settings(
            project_id_param,
            env_id,
            settings,
            ceiling_enforcement,
            None,
            &Clearance::Settled,
        )
        .await
    }

    /// [`Self::update_environment_settings`] over the environment as the
    /// caller read it: `checked_state` is its [`settings_fingerprint`] when
    /// the caller decided whether the save needed a second person's
    /// approval (ADR-136). The save is refused when the environment no
    /// longer has those settings once it holds the lock, so a save that
    /// needed no approval against them cannot write over an approved change
    /// that landed in between, nor an approved save over a newer edit.
    /// `clearance` is what the gate answered: when nobody was asked because
    /// approvals were off, the save is refused once they are on.
    pub async fn update_environment_settings_checked(
        &self,
        project_id_param: i32,
        env_id: i32,
        settings: crate::handlers::UpdateEnvironmentSettingsRequest,
        ceiling_enforcement: temps_config::CeilingEnforcement,
        checked_state: &str,
        clearance: &Clearance,
    ) -> Result<environments::Model, EnvironmentError> {
        self.save_environment_settings(
            project_id_param,
            env_id,
            settings,
            ceiling_enforcement,
            Some(checked_state),
            clearance,
        )
        .await
    }

    async fn save_environment_settings(
        &self,
        project_id_param: i32,
        env_id: i32,
        settings: crate::handlers::UpdateEnvironmentSettingsRequest,
        ceiling_enforcement: temps_config::CeilingEnforcement,
        checked_state: Option<&str>,
        clearance: &Clearance,
    ) -> Result<environments::Model, EnvironmentError> {
        // Everything that does not need the environment row happens before
        // the transaction below, so it never holds the placement lock (and
        // its pooled connection) while waiting on other work: the instance
        // settings read can need a second connection from the same pool, and
        // concurrent saves queued on the lock would otherwise hold every
        // connection it could use. Hashing is CPU-bound and gains nothing
        // from the lock either.
        let tenant_ceilings = if ceiling_enforcement == temps_config::CeilingEnforcement::Enforce {
            let app_settings = self.config_service.get_settings().await.map_err(|e| {
                EnvironmentError::Other(format!(
                    "Failed to read instance settings to check resource ceilings for environment {env_id}: {e}"
                ))
            })?;
            Some(app_settings.tenant_resource_ceilings)
        } else {
            None
        };
        // ADR 066 D7: refuse a pattern the proxy would not read the way it
        // is written, with the parser's own explanation.
        if let Some(paths) = &settings.shield_exempt_paths {
            temps_shield::ExemptPaths::parse(paths).map_err(|e| {
                EnvironmentError::InvalidInput(format!(
                    "Invalid shield_exempt_paths for environment {env_id}: {e}"
                ))
            })?;
        }
        let password_hash = match settings.password.as_ref().map(SecretString::expose) {
            Some(password) if !password.is_empty() => {
                use argon2::{Argon2, PasswordHasher};
                let hash = Argon2::default()
                    .hash_password(password.as_bytes())
                    .map_err(|e| {
                        EnvironmentError::InvalidInput(format!(
                            "Failed to hash password for environment {}: {}",
                            env_id, e
                        ))
                    })?
                    .to_string();
                Some(hash)
            }
            _ => None,
        };

        // One transaction under the node placement lock, which node removal
        // also takes: the environment is read, its target nodes validated and
        // its config written while no node can be removed. A save can then
        // neither commit a removed node's ID nor write back a copy of the
        // config read before a removal rewrote it. Rolled back on any error.
        let txn = self.db.begin().await?;
        temps_entities::deployment_config::lock_node_placements(&txn).await?;
        if settings.protected == Some(true) {
            // ADR-136: from here on a change of the project's build needs a
            // second person, so one under way finishes first.
            environments::lock_project_protection(&txn, project_id_param).await?;
        }
        let environment = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id_param))
            .filter(environments::Column::Id.eq(env_id))
            .filter(environments::Column::DeletedAt.is_null())
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or_else(|| {
                EnvironmentError::NotFound(format!(
                    "Environment {env_id} not found in project {project_id_param}"
                ))
            })?;
        if let Some(checked) = checked_state {
            if settings_fingerprint(&environment) != checked {
                return Err(EnvironmentError::SettingsChangedWhileSaving {
                    project_id: project_id_param,
                    environment_id: env_id,
                });
            }
        }
        approval_settings::confirm::<_, EnvironmentError>(clearance, &txn, || {
            settings_fingerprint(&environment)
        })
        .await?;

        // Update the environment with new settings
        let mut active_model: environments::ActiveModel = environment.clone().into();

        // Update deployment config with new resource settings
        let mut deployment_config = environment.deployment_config.clone().unwrap_or_default();
        let changes_where_it_runs = settings.replicas.is_some()
            || settings.on_demand.is_some()
            || settings.target_nodes.is_some()
            || settings.target_labels.is_some();

        // Update only the fields that are provided. These four use double-Option
        // semantics: `Some(inner)` means "apply" (inner `None` clears the column →
        // "no limit", inner `Some(n)` sets it); outer `None` means "leave unchanged".
        if let Some(cpu_request) = settings.cpu_request {
            deployment_config.cpu_request = cpu_request;
        }
        if let Some(cpu_limit) = settings.cpu_limit {
            deployment_config.cpu_limit = cpu_limit;
        }
        if let Some(memory_request) = settings.memory_request {
            deployment_config.memory_request = memory_request;
        }
        if let Some(memory_limit) = settings.memory_limit {
            deployment_config.memory_limit = memory_limit;
        }
        if let Some(exposed_port) = settings.exposed_port {
            deployment_config.exposed_port = exposed_port;
        }
        if let Some(replicas) = settings.replicas {
            deployment_config.replicas = replicas;
        }
        if let Some(automatic_deploy) = settings.automatic_deploy {
            deployment_config.automatic_deploy = Some(automatic_deploy);
        }
        if let Some(performance_metrics_enabled) = settings.performance_metrics_enabled {
            deployment_config.performance_metrics_enabled = performance_metrics_enabled;
        }
        if let Some(session_recording_enabled) = settings.session_recording_enabled {
            deployment_config.session_recording_enabled = session_recording_enabled;
        }
        // `Some(None)` is an explicit `null`: authorized by the handler like a
        // value, and a no-op here.
        if let Some(Some(container_exec_enabled)) = settings.container_exec_enabled {
            deployment_config.container_exec_enabled = container_exec_enabled;
        }
        if let Some(mut security) = settings.security {
            // Preserve existing password_protection — it's managed separately via the `password` field
            if security.password_protection.is_none() {
                security.password_protection = deployment_config
                    .security
                    .as_ref()
                    .and_then(|s| s.password_protection.clone());
            }
            deployment_config.security = Some(security);
        }
        // Handle password protection: hash plaintext password with argon2
        // (hashed above, before the transaction)
        if settings.password.is_some() {
            let mut security = deployment_config.security.clone().unwrap_or_default();
            security.password_protection = password_hash.map(|password_hash| {
                // A non-empty password sets protection; an empty one removes it.
                temps_entities::deployment_config::PasswordProtectionConfig {
                    enabled: true,
                    password_hash,
                }
            });
            deployment_config.security = Some(security);
        }
        if let Some(policy) = settings.load_balancing {
            deployment_config.load_balancing = policy;
        }
        if let Some(target_nodes) = settings.target_nodes {
            Self::ensure_target_nodes_exist(&txn, env_id, &target_nodes).await?;
            deployment_config.target_nodes = normalize_target_nodes(target_nodes);
        }
        if let Some(target_labels) = settings.target_labels {
            deployment_config.target_labels = normalize_target_labels(target_labels);
        }
        if let Some(anti_affinity) = settings.anti_affinity {
            deployment_config.anti_affinity = anti_affinity;
        }
        // Absent leaves the environment inheriting the project's setting; an
        // explicit value (including `false`) pins it for this environment.
        if let Some(cross_architecture_builds) = settings.cross_architecture_builds {
            deployment_config.cross_architecture_builds = Some(cross_architecture_builds);
        }
        // `null` clears the override so the project's build location applies.
        if let Some(build_location) = settings.build_location {
            deployment_config.build_location = build_location;
        }
        if let Some(on_demand) = settings.on_demand {
            deployment_config.on_demand = on_demand;
        }
        if let Some(idle_timeout_seconds) = settings.idle_timeout_seconds {
            deployment_config.idle_timeout_seconds = idle_timeout_seconds;
        }
        if let Some(wake_timeout_seconds) = settings.wake_timeout_seconds {
            deployment_config.wake_timeout_seconds = wake_timeout_seconds;
        }
        // Double-Option semantics, like cpu_request/cpu_limit above: outer
        // `Some` applies the change (inner `None` clears the override so the
        // environment inherits the project/global value again, inner
        // `Some(n)` sets it); outer `None` leaves the current value unchanged.
        if let Some(request_timeout_seconds) = settings.request_timeout_seconds {
            deployment_config.request_timeout_seconds = request_timeout_seconds;
        }
        if let Some(sse_idle_timeout_seconds) = settings.sse_idle_timeout_seconds {
            deployment_config.sse_idle_timeout_seconds = sse_idle_timeout_seconds;
        }
        if let Some(websocket_idle_timeout_seconds) = settings.websocket_idle_timeout_seconds {
            deployment_config.websocket_idle_timeout_seconds = websocket_idle_timeout_seconds;
        }
        if let Some(max_concurrent_connections) = settings.max_concurrent_connections {
            deployment_config.max_concurrent_connections = max_concurrent_connections;
        }

        if let Some(health) = settings.health {
            deployment_config.health = health;
        }
        if let Some(timeout) = settings.health_check_timeout_seconds {
            deployment_config.health_check_timeout_seconds = Some(timeout);
        }
        if let Some(stop_timeout_seconds) = settings.stop_timeout_seconds {
            deployment_config.stop_timeout_seconds = stop_timeout_seconds;
        }
        // ADR-143: a public port holds the environment to one replica on one
        // server. Read under the lock a claim also takes, so neither misses
        // the other.
        let claimed = if changes_where_it_runs {
            temps_entities::workload_public_ports::environment_claim_node(&txn, env_id).await?
        } else {
            None
        };
        if let Some(node) = claimed {
            let refused = temps_entities::workload_public_ports::refuses_deployment_config(
                &deployment_config,
                node,
            );
            let refused = match refused {
                None => {
                    Self::refuses_target_labels(&txn, project_id_param, &deployment_config, node)
                        .await?
                }
                refused => refused,
            };
            if let Some(reason) = refused {
                return Err(EnvironmentError::InvalidInput(reason));
            }
        }
        // Validate the deployment config
        deployment_config.validate().map_err(|e| {
            EnvironmentError::InvalidInput(format!("Invalid deployment config: {}", e))
        })?;

        // Checked on the environment's stored config with the request applied,
        // not on the request alone, so a partial update is judged against the
        // values it leaves in place rather than only the ones it names.
        //
        // Not merged with the *project's* config: an environment that clears an
        // override back to `None` inherits the project value, and the project
        // write path enforces the same ceiling, so the inherited value is
        // already bounded — except for configs written before the operator set
        // the ceiling, which no write path revisits (see the PR discussion on
        // retroactive enforcement).
        if let Some(tenant_ceilings) = &tenant_ceilings {
            if let Err(violations) =
                deployment_config.check_against_tenant_ceilings(tenant_ceilings)
            {
                return Err(EnvironmentError::InvalidInput(violations.join("; ")));
            }
        }

        // Multiple environments can track the same branch (Vercel-like model).

        active_model.deployment_config = Set(Some(deployment_config));
        if let Some(branch) = settings.branch {
            active_model.branch = Set(branch);
        }
        if let Some(protected) = settings.protected {
            active_model.protected = Set(protected);
        }
        // attack_mode is a tri-state Option<Option<bool>> on the entity (not in
        // deployment_config). `Some(inner)` applies the change: inner `None`
        // clears the override (NULL → inherit project), inner `Some(b)` sets it.
        // Outer `None` leaves the column unchanged.
        //
        // ADR 066: `shield_mode` replaces it, and both are written together
        // for one release (see `shield_mode::environment_shield_write`).
        let project_mode = if settings.shield_mode.is_none()
            && settings.attack_mode == Some(Some(false))
            && environment.shield_mode.is_none()
        {
            // Only a legacy "attack off" on an inheriting environment needs
            // to know whether the project is in attack mode.
            let project = projects::Entity::find_by_id(project_id_param)
                .one(&txn)
                .await?
                .ok_or_else(|| {
                    EnvironmentError::NotFound(format!("Project {project_id_param} not found"))
                })?;
            temps_shield::ShieldMode::effective(
                None,
                &project.shield_mode,
                None,
                project.attack_mode,
            )
        } else {
            temps_shield::ShieldMode::default()
        };
        if let Some((shield_mode, attack_mode)) = super::shield_mode::environment_shield_write(
            settings.shield_mode,
            settings.attack_mode,
            crate::handlers::stored_shield_mode(environment.shield_mode.as_deref()),
            || project_mode,
        ) {
            active_model.shield_mode = Set(shield_mode.map(|mode| mode.as_str().to_string()));
            active_model.attack_mode = Set(attack_mode);
        }
        if let Some(paths) = &settings.shield_exempt_paths {
            let paths = paths.iter().map(|path| path.trim().to_string()).collect();
            active_model.shield_exempt_paths =
                Set(temps_entities::environments::ShieldExemptPaths(paths));
        }
        // force_https follows the same tri-state contract as attack_mode.
        if let Some(force_https) = settings.force_https {
            active_model.force_https = Set(force_https);
        }
        active_model.updated_at = Set(chrono::Utc::now());

        let updated_environment = active_model
            .update(&txn)
            .await
            .map_err(|e| EnvironmentError::DatabaseConnectionError(e.to_string()))?;
        txn.commit()
            .await
            .map_err(|e| EnvironmentError::DatabaseConnectionError(e.to_string()))?;

        // Notify the proxy to reload routes so it picks up the change immediately.
        //
        // This is NOT optional for the fields below. The proxy answers requests
        // from `CachedPeerTable`, which holds a cloned `environments::Model` and
        // reloads *only* on PG NOTIFY — there is no periodic timer ("a quiet
        // system stays quiet"). The `environments_route_change_trigger` covers
        // just `current_deployment_id` and `deployment_config`, so a change to a
        // top-level column like `force_https` or `attack_mode` reaches Postgres
        // and then stops: the proxy keeps serving the stale model until some
        // unrelated event (a deploy, a subdomain rename) happens to fire a
        // NOTIFY. The setting looks silently broken, which is the worst possible
        // outcome for a self-hosted operator with no support channel to ask.
        //
        // `attack_mode` is included for the same reason — it is read off the same
        // cached model on the request path and has the same staleness window.
        let routing_relevant_changed = settings.on_demand.is_some()
            || settings.idle_timeout_seconds.is_some()
            || settings.wake_timeout_seconds.is_some()
            || settings.force_https.is_some()
            || settings.attack_mode.is_some()
            || settings.shield_mode.is_some()
            || settings.shield_exempt_paths.is_some();
        if routing_relevant_changed {
            // "NOTIFY route_table_changes" is a fully hardcoded string — no
            // user-controlled data is interpolated. Statement::from_string is
            // safe here; PostgreSQL does not support parameterised NOTIFY.
            if let Err(e) = self
                .db
                .execute(sea_orm::Statement::from_string(
                    sea_orm::DatabaseBackend::Postgres,
                    "NOTIFY route_table_changes".to_string(),
                ))
                .await
            {
                tracing::error!(
                    error = %e,
                    environment_id = env_id,
                    "Failed to send route_table_changes NOTIFY after environment settings update - the proxy will keep serving the previous settings until the next reload"
                );
            }
        }

        Ok(updated_environment)
    }

    /// Rename the environment's auto-managed subdomain.
    ///
    /// Replaces both `environments.subdomain` and the matching row in
    /// `environment_domains` (the one created at environment-creation time)
    /// inside a single transaction. The old hostname stops resolving once
    /// the proxy reloads its route table.
    ///
    /// Returns `InvalidInput` if the slugified value is empty, exceeds the
    /// DNS label length limit, or collides with another active environment
    /// globally because preview hostnames are keyed by subdomain.
    pub async fn update_environment_subdomain(
        &self,
        project_id: i32,
        env_id: i32,
        new_subdomain: String,
    ) -> Result<environments::Model, EnvironmentError> {
        let environment = self.get_environment(project_id, env_id).await?;

        let normalized = slugify(&new_subdomain);
        if normalized.is_empty() {
            return Err(EnvironmentError::InvalidInput(format!(
                "Subdomain '{}' is empty after normalization; use lowercase letters, digits, or hyphens",
                new_subdomain
            )));
        }
        if normalized.len() > 63 {
            return Err(EnvironmentError::InvalidInput(format!(
                "Subdomain '{}' is {} characters; DNS labels must be 63 characters or fewer",
                normalized,
                normalized.len()
            )));
        }

        if normalized == environment.subdomain {
            return Ok(environment);
        }

        let txn = self
            .db
            .begin()
            .await
            .map_err(|e| EnvironmentError::DatabaseConnectionError(e.to_string()))?;

        let project = self.lock_project(&txn, project_id).await?;

        // The first read preceded the project lock; another rename may have
        // committed while this request waited. Reconcile against the locked row.
        let environment = environments::Entity::find_by_id(env_id)
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or_else(|| {
                EnvironmentError::NotFound(format!(
                    "Environment {env_id} not found in project {project_id}"
                ))
            })?;

        // A row lock cannot protect the "no conflict exists" case, and a new
        // unique index would fail upgrades that already contain duplicates.
        self.claim_environment_subdomain(&txn, &normalized, Some(env_id))
            .await?;

        let previous_subdomain = environment.subdomain.clone();

        let mut active_model: environments::ActiveModel = environment.clone().into();
        active_model.subdomain = Set(normalized.clone());
        active_model.updated_at = Set(chrono::Utc::now());
        let updated = active_model
            .update(&txn)
            .await
            .map_err(|e| EnvironmentError::DatabaseConnectionError(e.to_string()))?;

        // Replace the auto-managed environment_domains row (the one whose
        // value matched the previous subdomain). Custom domains stay intact.
        self.reconcile_managed_domain(
            &txn,
            &updated,
            project.source_type,
            Some(&previous_subdomain),
        )
        .await?;

        txn.commit()
            .await
            .map_err(|e| EnvironmentError::DatabaseConnectionError(e.to_string()))?;

        if let Err(e) = self
            .db
            .execute(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "NOTIFY route_table_changes".to_string(),
            ))
            .await
        {
            tracing::error!(
                error = %e,
                environment_id = env_id,
                "Failed to send route_table_changes NOTIFY after subdomain rename"
            );
        }

        Ok(updated)
    }

    /// Set the sleeping state of an environment (for on-demand scale-to-zero).
    /// Uses atomic CAS (UPDATE WHERE) to prevent race conditions between
    /// concurrent API calls and proxy-initiated state transitions.
    /// Returns the updated environment model.
    pub async fn set_sleeping(
        &self,
        project_id: i32,
        env_id: i32,
        sleeping: bool,
    ) -> Result<environments::Model, EnvironmentError> {
        // First verify the environment exists, belongs to the project, and has on-demand enabled
        let environment = self.get_environment(project_id, env_id).await?;

        let on_demand = environment
            .deployment_config
            .as_ref()
            .map(|c| c.on_demand)
            .unwrap_or(false);

        if !on_demand {
            return Err(EnvironmentError::InvalidInput(format!(
                "Environment {} does not have on-demand mode enabled",
                env_id
            )));
        }

        // Already in the desired state
        if environment.sleeping == sleeping {
            return Ok(environment);
        }

        // Atomic CAS: only succeeds if state hasn't changed since we read it
        let result = self
            .db
            .execute(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "UPDATE environments SET sleeping = $1, updated_at = NOW() WHERE id = $2 AND project_id = $3 AND sleeping = $4",
                [sleeping.into(), env_id.into(), project_id.into(), (!sleeping).into()],
            ))
            .await
            .map_err(|e| EnvironmentError::DatabaseConnectionError(e.to_string()))?;

        if result.rows_affected() == 0 {
            // Another caller already changed the state — re-read and return current
            return self.get_environment(project_id, env_id).await;
        }

        // Re-read the updated environment
        self.get_environment(project_id, env_id).await
    }

    pub async fn get_environment_domains(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<Vec<environment_domains::Model>, EnvironmentError> {
        // First verify that the environment belongs to the project and get it
        let environment = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::Id.eq(environment_id))
            .one(self.db.as_ref())
            .await?;

        let env = environment.ok_or_else(|| {
            EnvironmentError::NotFound(format!(">>> Environment {} not found", environment_id))
        })?;

        // Get all domains for this environment
        let all_domains = environment_domains::Entity::find()
            .filter(environment_domains::Column::EnvironmentId.eq(environment_id))
            .all(self.db.as_ref())
            .await?;

        // Filter out the default environment subdomain (which is auto-created and can't be removed)
        let custom_domains: Vec<environment_domains::Model> = all_domains
            .into_iter()
            .filter(|d| d.domain != env.subdomain)
            .collect();

        Ok(custom_domains)
    }

    /// Attach a hostname to an environment.
    ///
    /// The value goes straight into the proxy route table as a key, with
    /// `cert_eligible = true`, and `environment_domains` rows are loaded
    /// *before* the platform's own generated preview routes — a hostname
    /// already present wins. Unvalidated, that made this endpoint a
    /// takeover primitive: claim `victim-env.<preview-zone>` and you shadow
    /// the legitimate environment's route *and* satisfy the on-demand TLS gate,
    /// which then issues a real ACME certificate for a name you do not own.
    ///
    /// So the value must be a well-formed hostname, must not name anything the
    /// platform mints for itself, and must be globally unique.
    pub async fn add_environment_domain(
        &self,
        project_id_p: i32,
        env_id: i32,
        domain: String,
    ) -> Result<AttachedDomain, EnvironmentError> {
        let environment = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id_p))
            .filter(environments::Column::Id.eq(env_id))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                EnvironmentError::NotFound(format!("Environment {} not found", env_id))
            })?;

        let normalized = normalize_environment_domain(&domain)?;

        // Reject the platform's own namespaces. `is_reserved_hostname` covers
        // the console hostname and the preview apex; the zone checks below
        // cover every generated name under the preview / on-demand zones,
        // which is where both the route shadowing and the certificate
        // issuance would otherwise happen.
        let settings = self
            .config_service
            .get_settings()
            .await
            .map_err(|e| EnvironmentError::DatabaseConnectionError(e.to_string()))?;
        let reserved = || {
            EnvironmentError::InvalidInput(format!(
                "'{normalized}' is reserved by this Temps instance and cannot be attached to an environment"
            ))
        };
        if settings.is_reserved_hostname(&normalized) {
            return Err(reserved());
        }
        for zone in [
            Some(settings.preview_domain.as_str()),
            settings.on_demand_tls.zone.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if hostname_is_inside_zone(&normalized, zone) {
                return Err(EnvironmentError::InvalidInput(format!(
                    "'{normalized}' is inside the platform-managed zone '{zone}'; \
                     those hostnames are generated by Temps and cannot be claimed manually"
                )));
            }
        }

        // Globally unique, not per-project: the route table is keyed by
        // hostname alone, so a duplicate in *any* project is precisely the
        // collision being prevented.
        if let Some(existing) = environment_domains::Entity::find()
            .filter(environment_domains::Column::Domain.eq(&normalized))
            .one(self.db.as_ref())
            .await?
        {
            if existing.environment_id != env_id {
                return Err(EnvironmentError::InvalidInput(format!(
                    "Domain '{normalized}' is already attached to another environment"
                )));
            }
            // ADR 068 D3: a tunnel's environment host is Temps's, and goes
            // when the tunnel stops publishing environment hosts. Handing it
            // back as the user's own domain would let that delete it.
            if let Some(connector_id) = existing.generated_by_connector_id {
                return Err(EnvironmentError::InvalidInput(format!(
                    "Domain '{normalized}' is environment {env_id}'s tunnel host, published by \
                     tunnel {connector_id} and removed when it stops publishing environment \
                     hosts; it cannot also be added as the environment's own domain"
                )));
            }
            return Ok(AttachedDomain {
                domain: existing,
                newly_attached: false,
            });
        }

        let new_domain = environment_domains::ActiveModel {
            environment_id: Set(environment.id),
            domain: Set(normalized.clone()),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        };

        // A hostname attached to a status page (#1412) is reserved for it;
        // checked and claimed under the shared hostname lock.
        let txn = self.db.begin().await?;
        let inserted = async {
            temps_entities::status_page_domains::lock_hostname_claim(&txn, &normalized).await?;
            // Again now the lock is held: the console or the ingress may have
            // taken the name since the check above, which reads a cache.
            if temps_config::ConfigService::settings_on(&txn)
                .await?
                .is_reserved_hostname(&normalized)
            {
                return Err(reserved());
            }
            if temps_entities::status_page_domains::attached_hostname_conflict(&txn, &normalized)
                .await?
            {
                return Err(EnvironmentError::InvalidInput(format!(
                    "Domain '{normalized}' is attached to a status page; remove it there first"
                )));
            }
            Ok(new_domain.insert(&txn).await?)
        }
        .await;
        match inserted {
            Ok(domain) => {
                txn.commit().await?;
                Ok(AttachedDomain {
                    domain,
                    newly_attached: true,
                })
            }
            Err(e) => {
                let _ = txn.rollback().await;
                Err(e)
            }
        }
    }

    /// Remove a domain of an environment, returning the row as it was when it
    /// was removed. The lock waits for a rename of the same row, which would
    /// otherwise leave the caller with the name it had before.
    pub async fn delete_environment_domain(
        &self,
        project_id_p: i32,
        env_id: i32,
        domain_id: i32,
    ) -> Result<environment_domains::Model, EnvironmentError> {
        let txn = self.db.begin().await?;
        environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id_p))
            .filter(environments::Column::Id.eq(env_id))
            .one(&txn)
            .await?
            .ok_or_else(|| {
                EnvironmentError::NotFound(format!(
                    "Environment {env_id} not found in project {project_id_p}"
                ))
            })?;
        let domain = environment_domains::Entity::find()
            .filter(environment_domains::Column::EnvironmentId.eq(env_id))
            .filter(environment_domains::Column::Id.eq(domain_id))
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or_else(|| {
                EnvironmentError::NotFound(format!(
                    "Domain {domain_id} not found in environment {env_id}"
                ))
            })?;
        environment_domains::Entity::delete_by_id(domain.id)
            .exec(&txn)
            .await?;
        txn.commit().await?;
        Ok(domain)
    }

    /// The project's live preview environments that track `branch`.
    pub async fn branch_previews(
        &self,
        project_id: i32,
        branch: &str,
    ) -> Result<Vec<environments::Model>, EnvironmentError> {
        Ok(environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::IsPreview.eq(true))
            .filter(environments::Column::Branch.eq(branch))
            .filter(environments::Column::DeletedAt.is_null())
            .order_by_asc(environments::Column::Id)
            .all(self.db.as_ref())
            .await?)
    }

    /// Soft-delete an environment by setting its `deleted_at` timestamp.
    ///
    /// The environment row is preserved for historical data (deployments, analytics)
    /// and can be restored if a new environment with the same name/branch is created.
    ///
    /// Prevents deletion of:
    /// - Production environments (name = "Production" case-insensitive)
    /// - Environments that still have CDN/DNS delivery bindings
    ///
    /// The environment row is locked `FOR UPDATE`, delivery bindings are
    /// counted and the soft delete is written in one transaction. A domain
    /// delivery reservation share-locks the same row and refuses a deleted
    /// environment, so either it commits first and its binding is seen here,
    /// or it waits for this soft delete and refuses. The `EnvironmentDeleted`
    /// job is only emitted once the soft delete has committed.
    ///
    /// Note: Active deployments should be cancelled before calling this method
    pub async fn delete_environment(
        &self,
        project_id: i32,
        env_id: i32,
    ) -> Result<(), EnvironmentError> {
        let txn = self.db.begin().await?;
        let outcome = Self::soft_delete_locked_environment(&txn, project_id, env_id).await;
        // End the transaction before returning, refusal included, so the row
        // lock is released when the caller sees the result rather than when
        // the pool gets round to rolling back a dropped transaction.
        let deleted = match outcome {
            Ok(deleted) => {
                txn.commit().await?;
                deleted
            }
            Err(error) => {
                if let Err(rollback_error) = txn.rollback().await {
                    tracing::error!(
                        "Failed to roll back deletion of environment {} in project {} after it failed with '{}': {}",
                        env_id, project_id, error, rollback_error
                    );
                }
                return Err(error);
            }
        };
        // Already soft-deleted: a retry that changed nothing.
        let Some(environment_name) = deleted else {
            return Ok(());
        };

        info!(
            "Soft-deleted environment {} in project {}",
            env_id, project_id
        );

        // Only now that the soft delete is committed: subscribers clean up
        // an environment that is really gone, never one a failed delete kept.
        if let Some(queue_service) = &self.queue_service {
            let env_deleted_job = Job::EnvironmentDeleted(EnvironmentDeletedJob {
                environment_id: env_id,
                environment_name,
                project_id,
            });

            if let Err(e) = queue_service.send(env_deleted_job).await {
                warn!(
                    "Failed to emit EnvironmentDeleted job for environment {} in project {}: {}",
                    env_id, project_id, e
                );
            }
        }

        Ok(())
    }

    /// Remove the image source of an environment that is being deleted or
    /// brought back (ADR-140). By the environment's key, within the project
    /// the caller was authorized for.
    async fn forget_image_source(
        txn: &DatabaseTransaction,
        project_id: i32,
        environment_id: i32,
    ) -> Result<(), EnvironmentError> {
        temps_entities::environment_image_sources::Entity::delete_many()
            .filter(
                temps_entities::environment_image_sources::Column::EnvironmentId.eq(environment_id),
            )
            .filter(temps_entities::environment_image_sources::Column::ProjectId.eq(project_id))
            .exec(txn)
            .await?;
        Ok(())
    }

    /// The checks and the soft delete of [`Self::delete_environment`], on
    /// `txn`. Returns the environment's name when this call deleted it, and
    /// `None` when it was already deleted.
    async fn soft_delete_locked_environment(
        txn: &DatabaseTransaction,
        project_id: i32,
        env_id: i32,
    ) -> Result<Option<String>, EnvironmentError> {
        // Include an already-fenced row so deletion retries are idempotent.
        let environment = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::Id.eq(env_id))
            .lock_exclusive()
            .one(txn)
            .await?
            .ok_or_else(|| {
                EnvironmentError::NotFound(format!("Environment {} not found", env_id))
            })?;

        // Prevent deletion of production environments
        if environment.name.to_lowercase() == "production" {
            return Err(EnvironmentError::InvalidInput(
                "Cannot delete production environment".to_string(),
            ));
        }

        if environment.deleted_at.is_some() {
            return Ok(None);
        }

        // A delivery binding owns DNS records and CDN hostnames that only the
        // delivery service can clean up; soft-deleting the environment would
        // leave them serving traffic for an environment that no longer exists.
        let bindings: Vec<(i32, String)> = domain_delivery_bindings::Entity::find()
            .filter(domain_delivery_bindings::Column::EnvironmentId.eq(env_id))
            .select_only()
            .column(domain_delivery_bindings::Column::Id)
            .column(domain_delivery_bindings::Column::Hostname)
            .order_by_asc(domain_delivery_bindings::Column::Hostname)
            .into_tuple()
            .all(txn)
            .await?;
        if !bindings.is_empty() {
            let (binding_ids, hostnames): (Vec<i32>, Vec<String>) = bindings.into_iter().unzip();
            return Err(EnvironmentError::DeliveryBindingsExist {
                project_id,
                environment_id: env_id,
                hostnames,
                binding_ids,
            });
        }

        // Recreating this environment must not resurrect its old credentials.
        // Creation takes a shared environment lock, so it cannot race past this
        // transaction's exclusive lock and escape revocation.
        temps_entities::api_keys::Entity::update_many()
            .col_expr(
                temps_entities::api_keys::Column::IsActive,
                sea_orm::sea_query::Expr::value(false),
            )
            .filter(temps_entities::api_keys::Column::EnvironmentId.eq(env_id))
            .exec(txn)
            .await?;

        // The image the environment follows in a registry goes with it. The
        // row itself stays, soft-deleted, and is reused when an environment
        // with its name or branch is created again: a source left on it
        // would start scanning and deploying the old image there. Saving a
        // source locks this row too, so none is written behind this delete.
        Self::forget_image_source(txn, project_id, env_id).await?;

        temps_entities::workload_public_ports::release_deleted_environment(txn, env_id).await?;

        // Soft-delete: set deleted_at and clear current_deployment_id
        let environment_name = environment.name.clone();
        let mut active_env: environments::ActiveModel = environment.into();
        active_env.deleted_at = Set(Some(chrono::Utc::now()));
        active_env.current_deployment_id = Set(None);
        active_env.update(txn).await?;
        Ok(Some(environment_name))
    }
}

impl EnvironmentService {
    /// Why the labels that apply to an environment with `config` cannot be
    /// its own while its public ports are on `node` (ADR-143): a deployment
    /// would find no server.
    async fn refuses_target_labels<C: sea_orm::ConnectionTrait>(
        conn: &C,
        project_id: i32,
        config: &temps_entities::deployment_config::DeploymentConfig,
        node: Option<i32>,
    ) -> Result<Option<String>, EnvironmentError> {
        let selector = match config.configured_target_labels() {
            Some(selector) => Some(selector.clone()),
            None => projects::Entity::find_by_id(project_id)
                .one(conn)
                .await?
                .and_then(|project| project.deployment_config)
                .and_then(|config| config.configured_target_labels().cloned()),
        };
        let Some(selector) = selector else {
            return Ok(None);
        };
        // The control plane has no labels, so no selector matches it.
        let matches = match node {
            None => false,
            Some(node_id) => temps_entities::nodes::Entity::find_by_id(node_id)
                .one(conn)
                .await?
                .is_some_and(|row| {
                    temps_entities::nodes::node_matches_labels(&row.labels, &selector)
                }),
        };
        Ok((!matches).then(|| {
            format!(
                "This environment has a public port on server {}, which these target labels do \
                 not match. Remove its public ports first",
                node.unwrap_or(CONTROL_PLANE_NODE_ID)
            )
        }))
    }
}

/// Whether this configuration asks for replicas on separate nodes.
fn spreads_replicas(config: &temps_entities::deployment_config::DeploymentConfig) -> bool {
    config.anti_affinity && config.replicas > 1
}

/// Whether placement would consider a node with these labels. Build-only nodes never
/// run workloads, and dedicated ones only for environments that pin them by ID.
fn takes_replicas(labels: &serde_json::Value, pinned_by_id: bool) -> bool {
    match labels.get("temps.sh/role").and_then(|role| role.as_str()) {
        Some("builder") => false,
        Some("dedicated") => pinned_by_id,
        _ => true,
    }
}

/// How many nodes replicas can spread over, given the labels of the nodes that are
/// active, recently heard from and allowed by `targets`. The control plane counts when
/// it runs workloads, isn't excluded by `targets`, and no label selector is set: it
/// has no operator labels, so a selector never matches it.
fn eligible_placement_nodes<'a>(
    node_labels: impl Iterator<Item = &'a serde_json::Value>,
    targets: Option<&[i32]>,
    selector: Option<&serde_json::Value>,
    local_workloads_enabled: bool,
) -> u64 {
    let workers = node_labels
        .filter(|labels| takes_replicas(labels, targets.is_some()))
        .filter(|labels| {
            selector
                .is_none_or(|selector| temps_entities::nodes::node_matches_labels(labels, selector))
        })
        .count() as u64;
    let control_plane = local_workloads_enabled
        && selector.is_none()
        && targets.is_none_or(|targets| targets.contains(&CONTROL_PLANE_NODE_ID));
    workers.saturating_add(u64::from(control_plane))
}

/// Warning for `replicas` under anti-affinity with `eligible_nodes` to spread over.
fn anti_affinity_shortfall(replicas: i32, eligible_nodes: u64) -> Option<String> {
    let requested = u64::try_from(replicas).ok()?;
    if requested <= 1 {
        return None;
    }
    if eligible_nodes == 0 {
        return Some(format!(
            "No eligible node can run these {requested} replicas, so a deployment will fail. \
             Add or bring back a node, or change the target nodes or labels."
        ));
    }
    (requested > eligible_nodes).then(|| {
        format!(
            "Anti-affinity is on, but {requested} replicas can only spread over \
             {eligible_nodes} eligible node(s), so some will share a node and a single node \
             failure takes out more than one. Add a node or target, or lower the replicas."
        )
    })
}

#[cfg(test)]
pub(crate) mod tests {

    #[test]
    fn more_replicas_than_eligible_nodes_warns_with_both_numbers() {
        use super::anti_affinity_shortfall;
        let warning = anti_affinity_shortfall(5, 3).expect("5 replicas don't fit on 3 nodes");
        assert!(warning.contains("5 replicas"), "{warning}");
        assert!(warning.contains("3 eligible"), "{warning}");
        assert!(anti_affinity_shortfall(3, 3).is_none());
        assert!(anti_affinity_shortfall(1, 0).is_none());
    }

    #[test]
    fn no_eligible_node_says_a_deployment_will_fail_not_that_replicas_share() {
        let warning = super::anti_affinity_shortfall(2, 0).expect("nowhere to run");
        assert!(warning.contains("will fail"), "{warning}");
        assert!(!warning.contains("share"), "{warning}");
    }

    #[test]
    fn eligible_nodes_follow_the_schedulers_filters() {
        use super::eligible_placement_nodes;
        use serde_json::json;

        let gpu = json!({"gpu": "true"});
        let plain = json!({});
        let builder = json!({"temps.sh/role": "builder"});
        let dedicated = json!({"temps.sh/role": "dedicated"});
        let selector = json!({"gpu": "true"});
        let count = |nodes: &[&serde_json::Value], targets, selector, local| {
            eligible_placement_nodes(nodes.iter().copied(), targets, selector, local)
        };

        // Two workers, one matching the selector: replicas would stack on it.
        assert_eq!(count(&[&gpu, &plain], None, Some(&selector), false), 1);
        // A selector also keeps the control plane out.
        assert_eq!(count(&[&gpu], None, Some(&selector), true), 1);
        // Without one it counts, unless targets leave it out.
        assert_eq!(count(&[&plain], None, None, true), 2);
        assert_eq!(count(&[&plain], Some(&[4]), None, true), 1);
        assert_eq!(count(&[&plain], Some(&[0, 4]), None, true), 2);
        assert_eq!(count(&[&plain], None, None, false), 1);
        // Build-only never counts; dedicated only when pinned by ID.
        assert_eq!(count(&[&builder, &dedicated], None, None, false), 0);
        assert_eq!(count(&[&dedicated], Some(&[4]), None, false), 1);
    }

    fn environment_inheriting_placement() -> environments::Model {
        let mut environment = make_env_model(false, false);
        environment.deployment_config = None;
        environment
    }

    fn project_with(
        config: temps_entities::deployment_config::DeploymentConfig,
    ) -> projects::Model {
        let mut project = hosting_project(temps_entities::source_type::SourceType::Git);
        project.deployment_config = Some(config);
        project
    }

    async fn inherited_placement_warning(
        config: temps_entities::deployment_config::DeploymentConfig,
        local_workloads: bool,
    ) -> (Option<String>, String) {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![project_with(config)]])
                .append_query_results([Vec::<temps_entities::nodes::Model>::new()])
                .into_connection(),
        );
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
        ));
        let service = EnvironmentService::new(db.clone(), config_service)
            .with_local_workloads(local_workloads);
        let warning = service
            .placement_warning(&environment_inheriting_placement())
            .await;
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        (warning, format!("{log:?}"))
    }

    /// With no settings of its own an environment deploys with the project's, so its
    /// warning has to come from them too.
    #[tokio::test]
    async fn placement_warning_uses_the_projects_settings_when_the_environment_has_none() {
        let (warning, sql) = inherited_placement_warning(
            temps_entities::deployment_config::DeploymentConfig {
                replicas: 3,
                target_nodes: Some(vec![42]),
                ..Default::default()
            },
            false,
        )
        .await;
        let warning = warning.expect("the project asks for 3 replicas");
        assert!(warning.contains('3'), "{warning}");
        assert!(sql.contains("42"), "the project's targets apply: {sql}");
        assert!(
            sql.contains("last_heartbeat"),
            "stale nodes don't count: {sql}"
        );
    }

    /// The control plane has no labels, so a project's selector rules it out.
    #[tokio::test]
    async fn placement_warning_applies_the_projects_label_selector() {
        let (warning, _) = inherited_placement_warning(
            temps_entities::deployment_config::DeploymentConfig {
                replicas: 2,
                target_labels: Some(serde_json::json!({"gpu": "true"})),
                ..Default::default()
            },
            true,
        )
        .await;
        assert!(warning.expect("nothing matches").contains("will fail"));
    }

    #[tokio::test]
    async fn placement_warning_stays_quiet_when_the_project_asks_for_one_replica() {
        let (warning, _) = inherited_placement_warning(
            temps_entities::deployment_config::DeploymentConfig {
                replicas: 1,
                ..Default::default()
            },
            false,
        )
        .await;
        assert_eq!(warning, None);
    }

    /// The 409 must name both what a user recognises (hostname) and what an
    /// administrator removes (binding id), and say who can remove it.
    #[test]
    fn delivery_bindings_conflict_names_bindings_and_required_permissions() {
        let error = super::EnvironmentError::DeliveryBindingsExist {
            project_id: 3,
            environment_id: 5,
            hostnames: vec!["app.example.com".into(), "www.example.com".into()],
            binding_ids: vec![7, 8],
        };
        let message = error.to_string();
        assert!(
            message.contains("app.example.com (binding 7), www.example.com (binding 8)"),
            "{message}"
        );
        assert!(message.contains("DNS management permissions"), "{message}");
        let problem = temps_core::problemdetails::Problem::from(error);
        assert_eq!(problem.status_code, axum::http::StatusCode::CONFLICT);
    }

    /// The value becomes a proxy route key compared against a lowercased,
    /// port-stripped Host, so it has to be stored in that shape.
    #[test]
    fn environment_domain_is_normalized() {
        assert_eq!(
            super::normalize_environment_domain("  App.Example.COM.  ").unwrap(),
            "app.example.com"
        );
        // A bare label is legal — it is what the auto-managed row stores.
        assert_eq!(
            super::normalize_environment_domain("myproj-prod").unwrap(),
            "myproj-prod"
        );
    }

    /// Anything that could shadow more than the caller owns, or produce a route
    /// that can never match, is refused rather than coerced.
    #[test]
    fn environment_domain_rejects_malformed_values() {
        for bad in [
            "",
            "   ",
            "*.example.com",
            "https://example.com",
            "example.com/path",
            "example.com:8080",
            "-leading.example.com",
            "trailing-.example.com",
            "double..dot.com",
            "under_score.example.com",
        ] {
            assert!(
                super::normalize_environment_domain(bad).is_err(),
                "{bad:?} must be rejected"
            );
        }
    }

    /// Zone membership is label-wise: `notexample.com` is not inside
    /// `example.com`, but `a.b.example.com` is.
    #[test]
    fn zone_membership_is_label_wise() {
        assert!(super::hostname_is_inside_zone("example.com", "example.com"));
        assert!(super::hostname_is_inside_zone(
            "victim-env.preview.example.com",
            "preview.example.com"
        ));
        assert!(super::hostname_is_inside_zone(
            "a.b.example.com",
            "*.example.com"
        ));
        assert!(!super::hostname_is_inside_zone(
            "notexample.com",
            "example.com"
        ));
        assert!(!super::hostname_is_inside_zone("example.com", ""));
    }
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};

    #[test]
    fn unknown_target_nodes_ignore_the_control_plane_and_existing_nodes() {
        assert_eq!(
            unknown_target_node_ids(&[0, 1, 3], &[1, 3]),
            Vec::<i32>::new()
        );
        assert_eq!(
            unknown_target_node_ids(&[0, 1, 2, 2, 7], &[1, 3]),
            vec![2, 7]
        );
        assert_eq!(unknown_target_node_ids(&[], &[1]), Vec::<i32>::new());
    }

    #[test]
    fn unknown_target_nodes_are_a_400_that_names_them() {
        let error = EnvironmentError::UnknownTargetNodes {
            environment_id: 4,
            unknown: vec![2],
            available: "0 (control plane), 1 (worker-1), 3 (worker-2)".to_string(),
        };
        let message = error.to_string();
        assert!(
            message.contains("node ID(s) 2 that do not exist"),
            "{message}"
        );
        assert!(message.contains("3 (worker-2)"), "{message}");

        let problem = Problem::from(error);
        assert_eq!(problem.status_code, axum::http::StatusCode::BAD_REQUEST);
        let body = serde_json::to_value(&problem.body).unwrap();
        assert_eq!(body["title"], "Unknown Target Nodes");
        assert_eq!(body["unknown_node_ids"], serde_json::json!([2]));
    }

    #[test]
    fn empty_target_nodes_clears_environment_placement_override() {
        assert_eq!(normalize_target_nodes(Vec::new()), None);
        assert_eq!(normalize_target_nodes(vec![1, 3]), Some(vec![1, 3]));
    }

    #[test]
    fn empty_target_labels_clear_environment_placement_override() {
        assert_eq!(normalize_target_labels(serde_json::json!({})), None);
        assert_eq!(
            normalize_target_labels(serde_json::json!({"region": "eu"})),
            Some(serde_json::json!({"region": "eu"}))
        );
    }

    #[test]
    fn public_url_preserves_external_http_scheme_and_non_default_port() {
        assert_eq!(
            format_public_url(
                "app-production.example.test",
                Some("http://example.test:8240"),
                8240,
            ),
            "http://app-production.example.test:8240"
        );
    }

    #[test]
    fn public_url_preserves_external_https_custom_port() {
        assert_eq!(
            format_public_url(
                "app-production.example.test",
                Some("https://temps.example.test:8443"),
                8080,
            ),
            "https://app-production.example.test:8443"
        );
    }

    #[test]
    fn public_url_uses_proxy_port_without_external_origin() {
        assert_eq!(
            format_public_url("app-production.localho.st", None, 8240),
            "http://app-production.localho.st:8240"
        );
    }

    pub(crate) fn make_service(db: sea_orm::DatabaseConnection) -> EnvironmentService {
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
        ));
        EnvironmentService::new(Arc::new(db), config_service)
    }

    /// #2097: a missing (or deleted) project is `ProjectNotFound` naming it, so
    /// listing its environments is a 404 instead of an empty 200.
    #[tokio::test]
    async fn require_project_names_a_missing_project() {
        let missing = make_service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([
                    Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new(),
                ])
                .into_connection(),
        );
        assert!(matches!(
            missing.require_project(42).await,
            Err(EnvironmentError::ProjectNotFound { project_id: 42 })
        ));
        let problem =
            temps_core::problemdetails::Problem::from(EnvironmentError::ProjectNotFound {
                project_id: 42,
            });
        assert_eq!(problem.status_code, axum::http::StatusCode::NOT_FOUND);

        let present = make_service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![std::collections::BTreeMap::from([(
                    "id".to_string(),
                    sea_orm::Value::from(42),
                )])]])
                .into_connection(),
        );
        present
            .require_project(42)
            .await
            .expect("the project exists");
    }

    /// #2432: a duplicate environment name (any letter case) is a typed
    /// conflict naming the project and name, mapped to 409, not a 500. The
    /// stored name is `staging` and the request says `Staging`: the query
    /// must compare lower-cased on both sides, which the logged SQL proves
    /// (a case-sensitive `name = $2` would not carry `LOWER(` nor the
    /// lower-cased parameter).
    #[tokio::test]
    async fn create_new_environment_rejects_a_duplicate_name_with_a_conflict() {
        let project = hosting_project(temps_entities::source_type::SourceType::Git);
        let mut existing = make_env_model(false, false);
        existing.name = "staging".to_string();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![project]])
                .append_query_results(vec![vec![existing]])
                .into_connection(),
        );
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
        ));
        let service = EnvironmentService::new(db.clone(), config_service);

        let error = service
            .create_new_environment(10, "Staging".to_string(), "main".to_string(), None)
            .await
            .expect_err("the name is taken");
        assert!(
            matches!(
                &error,
                EnvironmentError::NameAlreadyExists { project_id: 10, name } if name == "Staging"
            ),
            "unexpected error: {error:?}"
        );
        assert_eq!(
            error.to_string(),
            "Environment 'Staging' already exists in project 10"
        );
        let problem = temps_core::problemdetails::Problem::from(error);
        assert_eq!(problem.status_code, axum::http::StatusCode::CONFLICT);

        drop(service);
        let Ok(db) = Arc::try_unwrap(db) else {
            panic!("the service dropped its handle");
        };
        let log = db.into_transaction_log();
        let sql = format!("{log:?}");
        assert!(
            sql.contains("LOWER(") && sql.contains("\"staging\""),
            "the name match must be case-insensitive, got: {sql}"
        );
        assert!(
            !sql.contains("\"Staging\""),
            "the requested name must be lower-cased before binding: {sql}"
        );
    }

    /// ADR-143: a public port reaches one awake replica on one server. The
    /// settings that would break that are refused until the port is given up,
    /// and deleting the environment frees only its own ports.
    #[tokio::test]
    async fn a_public_port_holds_the_environment_where_it_is() {
        use temps_entities::workload_public_ports::{self, PublicPortTransport};
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable, skipping public port settings test: {error:#}");
                return;
            }
            Err(error) => panic!("public port settings database setup failed: {error:#}"),
        };
        let db = test_db.connection_arc();
        let project = projects::ActiveModel {
            name: Set("Game".to_string()),
            slug: Set("game".to_string()),
            repo_name: Set("game".to_string()),
            repo_owner: Set("example".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Dockerfile),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let mut environments = Vec::new();
        for (name, port) in [("arena", 7777), ("staging", 7778)] {
            let environment = environments::ActiveModel {
                project_id: Set(project.id),
                name: Set(name.to_string()),
                slug: Set(name.to_string()),
                subdomain: Set(format!("game-{name}")),
                host: Set(String::new()),
                upstreams: Set(Default::default()),
                deployment_config: Set(Some(temps_entities::deployment_config::DeploymentConfig {
                    target_nodes: Some(vec![0]),
                    ..Default::default()
                })),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            workload_public_ports::ActiveModel {
                workload_kind: Set("deployment".to_string()),
                workload_id: Set(environment.id.into()),
                project_id: Set(project.id),
                environment_id: Set(Some(environment.id)),
                node_id: Set(None),
                transport: Set(PublicPortTransport::Udp),
                public_port: Set(port),
                container_port: Set(7777),
                name: Set("game".to_string()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            environments.push(environment.id);
        }
        let (arena, staging) = (environments[0], environments[1]);
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let service = EnvironmentService::new(
            db.clone(),
            Arc::new(temps_config::ConfigService::new(
                Arc::new(server_config),
                db.clone(),
            )),
        );
        let save = |settings: serde_json::Value| {
            service.update_environment_settings(
                project.id,
                arena,
                serde_json::from_value(settings).unwrap(),
                temps_config::CeilingEnforcement::Bypass,
            )
        };

        for (settings, says) in [
            (serde_json::json!({ "replicas": 2 }), "2 replicas"),
            (serde_json::json!({ "on_demand": true }), "scale to zero"),
            (serde_json::json!({ "target_nodes": [] }), "another server"),
            (
                serde_json::json!({ "target_labels": { "region": "eu" } }),
                "target labels",
            ),
        ] {
            match save(settings).await {
                Err(EnvironmentError::InvalidInput(reason)) => {
                    assert!(reason.contains(says), "{reason}")
                }
                other => panic!("expected a refusal that says {says}, got {other:?}"),
            }
        }
        // What does not change where it runs is still saved.
        save(serde_json::json!({ "stop_timeout_seconds": 90 }))
            .await
            .unwrap();

        // One more, which a container publishes: until that is gone nobody
        // else may be given the port.
        let open = workload_public_ports::ActiveModel {
            workload_kind: Set("deployment".to_string()),
            workload_id: Set(arena.into()),
            project_id: Set(project.id),
            environment_id: Set(Some(arena)),
            transport: Set(PublicPortTransport::Tcp),
            public_port: Set(7777),
            container_port: Set(7777),
            name: Set("query".to_string()),
            state: Set(workload_public_ports::PublicPortState::Active),
            deployment_id: Set(Some(41)),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        service.delete_environment(project.id, arena).await.unwrap();
        let left: Vec<_> = workload_public_ports::Entity::find()
            .order_by_asc(workload_public_ports::Column::Id)
            .all(db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|claim| (claim.environment_id, claim.id == open.id, claim.state))
            .collect();
        assert_eq!(
            left,
            [
                (
                    Some(staging),
                    false,
                    workload_public_ports::PublicPortState::Pending
                ),
                (
                    Some(arena),
                    true,
                    workload_public_ports::PublicPortState::Releasing
                ),
            ]
        );
    }

    #[tokio::test]
    async fn delete_environment_persists_idempotent_deployment_fence() {
        let environment = environments::Model {
            id: 7,
            project_id: 3,
            name: "Preview".to_string(),
            slug: "preview".to_string(),
            subdomain: "project-preview".to_string(),
            branch: Some("feature".to_string()),
            host: String::new(),
            upstreams: temps_entities::upstream_config::UpstreamList::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            last_deployment: None,
            current_deployment_id: Some(11),
            deleted_at: None,
            deployment_config: None,
            is_preview: true,
            protected: false,
            sleeping: false,
            attack_mode: None,
            shield_mode: None,
            shield_exempt_paths: Default::default(),
            force_https: None,
            last_activity_at: None,
            ingress_mode: Default::default(),
            egress_recording: false,
            credential_delivery: Default::default(),
            workload_mode: Default::default(),
        };
        let mut fenced = environment.clone();
        fenced.deleted_at = Some(chrono::Utc::now());
        fenced.current_deployment_id = None;
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![environment]])
            // No delivery bindings for this environment.
            .append_query_results(vec![
                Vec::<temps_entities::domain_delivery_bindings::Model>::new(),
            ])
            // Scoped API keys deactivated, then the image source removed, then
            // the public ports given up: freed, or held until their
            // containers are gone.
            .append_exec_results([
                MockExecResult {
                    rows_affected: 0,
                    last_insert_id: 0,
                },
                MockExecResult {
                    rows_affected: 0,
                    last_insert_id: 0,
                },
                MockExecResult {
                    rows_affected: 0,
                    last_insert_id: 0,
                },
                MockExecResult {
                    rows_affected: 0,
                    last_insert_id: 0,
                },
            ])
            .append_query_results(vec![vec![fenced.clone()]])
            .append_query_results(vec![vec![fenced]])
            .into_connection();
        let service = make_service(db);

        service.delete_environment(3, 7).await.unwrap();
        service.delete_environment(3, 7).await.unwrap();
    }

    /// Only live previews of the branch are ever torn down: a staging or
    /// production environment tracking the same branch must not match.
    #[tokio::test]
    async fn branch_previews_selects_only_live_previews_of_the_branch() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<environments::Model>::new()])
                .into_connection(),
        );
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
        ));
        let service = EnvironmentService::new(db.clone(), config_service);

        assert!(service
            .branch_previews(3, "feature/login")
            .await
            .unwrap()
            .is_empty());

        drop(service);
        let db = Arc::try_unwrap(db).expect("the service held the only other handle");
        let columns = [
            "id",
            "name",
            "slug",
            "subdomain",
            "last_deployment",
            "host",
            "upstreams",
            "created_at",
            "updated_at",
            "project_id",
            "current_deployment_id",
            "branch",
            "deleted_at",
            "deployment_config",
            "is_preview",
            "protected",
            "sleeping",
            "attack_mode",
            "shield_mode",
            "shield_exempt_paths",
            "force_https",
            "last_activity_at",
            "ingress_mode",
            "workload_mode",
            "egress_recording",
            "credential_delivery",
        ]
        .map(|column| format!(r#""environments"."{column}""#))
        .join(", ");
        assert_eq!(
            db.into_transaction_log(),
            vec![sea_orm::Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!(
                    r#"SELECT {columns} FROM "environments" WHERE "environments"."project_id" = $1 AND "environments"."is_preview" = $2 AND "environments"."branch" = $3 AND "environments"."deleted_at" IS NULL ORDER BY "environments"."id" ASC"#
                ),
                [3.into(), true.into(), "feature/login".into()],
            )]
        );
    }

    #[test]
    fn test_environment_error_display() {
        let error = EnvironmentError::NotFound("Environment 7 not found in project 3".to_string());
        assert_eq!(error.to_string(), "Environment 7 not found in project 3");

        let error = EnvironmentError::InvalidInput("invalid input".to_string());
        assert_eq!(error.to_string(), "Invalid input: invalid input");

        let error = EnvironmentError::Other("some error".to_string());
        assert_eq!(error.to_string(), "Other error: some error");
    }

    #[test]
    fn test_branch_already_in_use_error_display() {
        let error = EnvironmentError::BranchAlreadyInUse {
            branch: "main".to_string(),
            env_name: "production".to_string(),
            project_id: 42,
        };
        assert_eq!(
            error.to_string(),
            "Branch 'main' is already used by environment 'production' in project 42"
        );
    }

    #[test]
    fn test_branch_already_in_use_maps_to_bad_request() {
        let error = EnvironmentError::BranchAlreadyInUse {
            branch: "main".to_string(),
            env_name: "production".to_string(),
            project_id: 1,
        };
        let problem = Problem::from(error);
        assert_eq!(problem.status_code, axum::http::StatusCode::BAD_REQUEST);
    }

    #[test]
    fn test_domain_environment_struct() {
        let domain_env = DomainEnvironment {
            id: 1,
            name: "production".to_string(),
            slug: "prod".to_string(),
        };

        assert_eq!(domain_env.id, 1);
        assert_eq!(domain_env.name, "production");
        assert_eq!(domain_env.slug, "prod");
    }

    #[test]
    fn test_environment_error_from_db_err() {
        let db_error = DbErr::RecordNotFound("test".to_string());
        let env_error = EnvironmentError::from(db_error);

        match env_error {
            EnvironmentError::NotFound(_) => {}
            _ => panic!("Expected NotFound error"),
        }
    }

    /// Multiple environments can track the same branch (Vercel-like model).
    /// create_new_environment should allow duplicate branches.
    #[tokio::test]
    async fn test_create_environment_allows_duplicate_branch() {
        // BranchAlreadyInUse check was removed to support multiple environments
        // tracking the same branch. This test verifies the error variant still
        // exists for backwards compatibility but is no longer triggered.
        let error = EnvironmentError::BranchAlreadyInUse {
            branch: "main".to_string(),
            env_name: "production".to_string(),
            project_id: 10,
        };
        assert!(error.to_string().contains("main"));
        assert!(error.to_string().contains("production"));
    }

    /// update_environment_settings allows updating other settings while keeping
    /// the same branch (self-reference must not trigger the conflict check).
    #[tokio::test]
    async fn test_update_settings_allows_same_branch_on_same_env() {
        let current_env = environments::Model {
            id: 1,
            name: "production".to_string(),
            slug: "production".to_string(),
            subdomain: "my-project-production".to_string(),
            branch: Some("main".to_string()),
            project_id: 10,
            host: "".to_string(),
            upstreams: temps_entities::upstream_config::UpstreamList::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            last_deployment: None,
            current_deployment_id: None,
            deleted_at: None,
            deployment_config: None,
            is_preview: false,
            protected: false,
            sleeping: false,
            attack_mode: None,
            shield_mode: None,
            shield_exempt_paths: Default::default(),
            force_https: None,
            last_activity_at: None,
            ingress_mode: Default::default(),
            egress_recording: false,
            credential_delivery: Default::default(),
            workload_mode: Default::default(),
        };

        // Query sequence:
        //   1. get_environment                  → returns current_env
        //   2. branch conflict check (id != 1)  → returns empty (no other env uses "main")
        //   3. update                            → returns updated env
        let updated_env = environments::Model {
            branch: Some("main".to_string()),
            ..current_env.clone()
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // 1. get_environment query
            .append_query_results(vec![vec![current_env]])
            // 2. update returns the updated model
            .append_query_results(vec![vec![updated_env]])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();

        let svc = make_service(db);
        let result = svc
            .update_environment_settings(
                10,
                1,
                crate::handlers::UpdateEnvironmentSettingsRequest {
                    load_balancing: None,

                    branch: Some(Some("main".to_string())),
                    health: None,
                    health_check_timeout_seconds: None,
                    stop_timeout_seconds: None,
                    cpu_request: None,
                    cpu_limit: None,
                    memory_request: None,
                    memory_limit: None,
                    replicas: None,
                    exposed_port: None,
                    automatic_deploy: None,
                    performance_metrics_enabled: None,
                    session_recording_enabled: None,
                    container_exec_enabled: None,
                    security: None,
                    target_nodes: None,
                    target_labels: None,
                    anti_affinity: None,
                    cross_architecture_builds: None,
                    build_location: None,
                    protected: None,
                    attack_mode: None,
                    shield_mode: None,
                    shield_exempt_paths: None,
                    force_https: None,
                    on_demand: None,
                    idle_timeout_seconds: None,
                    wake_timeout_seconds: None,
                    request_timeout_seconds: None,
                    sse_idle_timeout_seconds: None,
                    websocket_idle_timeout_seconds: None,
                    max_concurrent_connections: None,
                    password: None,
                },
                // These fixtures assert merge/persistence behaviour, not policy;
                // bypassing the ceiling check keeps their mock query sequence intact.
                temps_config::CeilingEnforcement::Bypass,
            )
            .await;

        assert!(
            result.is_ok(),
            "Should allow keeping the same branch: {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn routing_only_update_preserves_branch_and_explicit_null_clears_it() {
        for (json, writes_branch) in [
            (
                r#"{"load_balancing":{"strategy":"preferred_nodes"}}"#,
                false,
            ),
            (r#"{"load_balancing":null,"branch":null}"#, true),
        ] {
            let environment = make_env_model(false, false);
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![environment.clone()]])
                .append_query_results(vec![vec![environment]])
                .append_exec_results(vec![MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection();
            let svc = make_service(db);
            let db = svc.db.clone();
            let settings = serde_json::from_str(json).unwrap();
            svc.update_environment_settings(
                10,
                1,
                settings,
                temps_config::CeilingEnforcement::Bypass,
            )
            .await
            .unwrap();
            drop(svc);
            let statements: Vec<_> = Arc::try_unwrap(db)
                .unwrap()
                .into_transaction_log()
                .into_iter()
                .flat_map(|transaction| transaction.statements().to_vec())
                .collect();
            let update = statements
                .iter()
                .find(|s| s.sql.starts_with("UPDATE"))
                .unwrap();
            // Only inspect SET: RETURNING legitimately includes the branch column.
            let set = update.sql.split(" RETURNING ").next().unwrap();
            assert_eq!(set.contains("\"branch\" ="), writes_branch, "{update:?}");
            if writes_branch {
                assert!(
                    update
                        .values
                        .as_ref()
                        .unwrap()
                        .0
                        .contains(&sea_orm::Value::String(None)),
                    "{update:?}"
                );
            }
        }
    }

    /// Double-Option clearing (`Some(None)`) must actually remove the override
    /// from the persisted `deployment_config`, not just leave it unchanged —
    /// this project has shipped a bug before where a double-Option "clear"
    /// silently no-opped instead of nulling the column.
    #[tokio::test]
    async fn test_update_settings_clears_request_timeout_override() {
        let current_env = environments::Model {
            id: 1,
            name: "production".to_string(),
            slug: "production".to_string(),
            subdomain: "my-project-production".to_string(),
            branch: Some("main".to_string()),
            project_id: 10,
            host: "".to_string(),
            upstreams: temps_entities::upstream_config::UpstreamList::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            last_deployment: None,
            current_deployment_id: None,
            deleted_at: None,
            deployment_config: Some(temps_entities::deployment_config::DeploymentConfig {
                request_timeout_seconds: Some(120),
                ..Default::default()
            }),
            is_preview: false,
            protected: false,
            sleeping: false,
            attack_mode: None,
            shield_mode: None,
            shield_exempt_paths: Default::default(),
            force_https: None,
            last_activity_at: None,
            ingress_mode: Default::default(),
            egress_recording: false,
            credential_delivery: Default::default(),
            workload_mode: Default::default(),
        };
        let updated_env = environments::Model {
            deployment_config: Some(temps_entities::deployment_config::DeploymentConfig {
                request_timeout_seconds: None,
                ..Default::default()
            }),
            ..current_env.clone()
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![current_env]])
            .append_query_results(vec![vec![updated_env]])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let db = Arc::new(db);
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
        ));
        let svc = EnvironmentService::new(db.clone(), config_service);

        let result = svc
            .update_environment_settings(
                10,
                1,
                crate::handlers::UpdateEnvironmentSettingsRequest {
                    load_balancing: None,

                    health: None,
                    health_check_timeout_seconds: None,
                    stop_timeout_seconds: None,
                    branch: None,
                    cpu_request: None,
                    cpu_limit: None,
                    memory_request: None,
                    memory_limit: None,
                    replicas: None,
                    exposed_port: None,
                    automatic_deploy: None,
                    performance_metrics_enabled: None,
                    session_recording_enabled: None,
                    container_exec_enabled: None,
                    security: None,
                    target_nodes: None,
                    target_labels: None,
                    anti_affinity: None,
                    cross_architecture_builds: None,
                    build_location: None,
                    protected: None,
                    attack_mode: None,
                    shield_mode: None,
                    shield_exempt_paths: None,
                    force_https: None,
                    on_demand: None,
                    idle_timeout_seconds: None,
                    wake_timeout_seconds: None,
                    // Outer Some, inner None: explicitly clear the override
                    // so the environment reverts to inheriting the
                    // project/global request timeout.
                    request_timeout_seconds: Some(None),
                    sse_idle_timeout_seconds: None,
                    websocket_idle_timeout_seconds: None,
                    max_concurrent_connections: None,
                    password: None,
                },
                // These fixtures assert merge/persistence behaviour, not policy;
                // bypassing the ceiling check keeps their mock query sequence intact.
                temps_config::CeilingEnforcement::Bypass,
            )
            .await;
        assert!(
            result.is_ok(),
            "clearing an override should succeed: {:?}",
            result.err()
        );

        // Inspect the actual UPDATE statement rather than trusting the mock's
        // canned response — it must not still carry the cleared field.
        drop(svc);
        let db = Arc::try_unwrap(db).expect("service dropped, so this is the only handle");
        let log = format!("{:?}", db.into_transaction_log());
        assert!(
            !log.contains("requestTimeoutSeconds"),
            "cleared field must be omitted from the persisted deployment_config JSON, got: {log}"
        );
    }

    /// An `UpdateEnvironmentSettingsRequest` that changes nothing, so a test
    /// can set exactly the one field it is about.
    fn empty_settings_request() -> crate::handlers::UpdateEnvironmentSettingsRequest {
        crate::handlers::UpdateEnvironmentSettingsRequest {
            load_balancing: None,
            health: None,
            health_check_timeout_seconds: None,
            stop_timeout_seconds: None,
            branch: None,
            cpu_request: None,
            cpu_limit: None,
            memory_request: None,
            memory_limit: None,
            replicas: None,
            exposed_port: None,
            automatic_deploy: None,
            performance_metrics_enabled: None,
            session_recording_enabled: None,
            container_exec_enabled: None,
            security: None,
            target_nodes: None,
            target_labels: None,
            anti_affinity: None,
            cross_architecture_builds: None,
            build_location: None,
            protected: None,
            attack_mode: None,
            shield_mode: None,
            shield_exempt_paths: None,
            force_https: None,
            on_demand: None,
            idle_timeout_seconds: None,
            wake_timeout_seconds: None,
            request_timeout_seconds: None,
            sse_idle_timeout_seconds: None,
            websocket_idle_timeout_seconds: None,
            max_concurrent_connections: None,
            password: None,
        }
    }

    #[tokio::test]
    async fn a_checked_save_is_refused_when_the_environment_changed_before_it_took_the_lock() {
        // Checked while unprotected; protection was turned on before this
        // save locked the row. Writing it would remove protection without the
        // approval that needs.
        let checked = environments::Model {
            protected: false,
            ..env_for_ceiling_test()
        };
        let now = environments::Model {
            protected: true,
            ..checked.clone()
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![now]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = service_with_ceilings(db.clone(), Default::default());

        let error = service
            .update_environment_settings_checked(
                10,
                1,
                crate::handlers::UpdateEnvironmentSettingsRequest {
                    protected: Some(false),
                    branch: Some(Some("release".to_string())),
                    ..empty_settings_request()
                },
                temps_config::CeilingEnforcement::Bypass,
                &settings_fingerprint(&checked),
                &Clearance::Settled,
            )
            .await
            .expect_err("the environment changed since it was checked");

        assert!(
            matches!(
                error,
                EnvironmentError::SettingsChangedWhileSaving {
                    project_id: 10,
                    environment_id: 1
                }
            ),
            "{error:?}"
        );
        drop(service);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("the service held the only other handle")
                .into_transaction_log()
        );
        assert!(log.contains("FOR UPDATE"), "{log}");
        // Read under the lock, and nothing written.
        assert!(!log.contains(" SET "), "{log}");
    }

    fn approvals_on() -> approval_settings::Model {
        let now = chrono::Utc::now();
        approval_settings::Model {
            id: approval_settings::SETTINGS_ROW_ID,
            enabled: true,
            approver_mfa_min_age_hours: 24,
            request_ttl_hours: 24,
            updated_by: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// ADR-136: the environment is as it was checked, but approvals were off
    /// then and are on by the time the save holds the row.
    #[tokio::test]
    async fn a_save_nobody_was_asked_about_is_refused_once_approvals_are_on() {
        let current = env_for_ceiling_test();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![current.clone()]])
                .append_query_results([vec![approvals_on()]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = service_with_ceilings(db.clone(), Default::default());

        let error = service
            .update_environment_settings_checked(
                10,
                1,
                crate::handlers::UpdateEnvironmentSettingsRequest {
                    branch: Some(Some("release".to_string())),
                    ..empty_settings_request()
                },
                temps_config::CeilingEnforcement::Bypass,
                &settings_fingerprint(&current),
                &Clearance::NotAsked {
                    action: "change_project_source",
                },
            )
            .await
            .expect_err("it needs a second person by now");

        let problem = temps_core::problemdetails::Problem::from(error);
        assert_eq!(problem.status_code, axum::http::StatusCode::CONFLICT);
        assert_eq!(problem.body["error_code"], "APPROVAL_NOW_REQUIRED");
        drop(service);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("the service held the only other handle")
                .into_transaction_log()
        );
        assert!(!log.contains(" SET "), "{log}");
    }

    #[tokio::test]
    async fn a_checked_save_over_the_environment_as_it_was_checked_is_written() {
        let current = env_for_ceiling_test();
        let updated = environments::Model {
            branch: Some("release".to_string()),
            ..current.clone()
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![current.clone()]])
                .append_query_results([vec![updated]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = service_with_ceilings(db, Default::default());

        let saved = service
            .update_environment_settings_checked(
                10,
                1,
                crate::handlers::UpdateEnvironmentSettingsRequest {
                    branch: Some(Some("release".to_string())),
                    ..empty_settings_request()
                },
                temps_config::CeilingEnforcement::Bypass,
                &settings_fingerprint(&current),
                &Clearance::Settled,
            )
            .await
            .expect("saved");
        assert_eq!(saved.branch.as_deref(), Some("release"));
    }

    #[tokio::test]
    async fn health_probe_environment_override_can_be_preserved_replaced_and_cleared() {
        use temps_core::repo_config::HealthCheckConfig;
        use temps_entities::deployment_config::DeploymentConfig;
        let original = HealthCheckConfig {
            probe_type: Some("exec".into()),
            command: vec!["check-worker".into()],
            ..Default::default()
        };
        let replacement = HealthCheckConfig {
            probe_type: Some("process".into()),
            ..Default::default()
        };
        for (change, expected) in [
            (None, Some(original.clone())),
            (Some(Some(replacement.clone())), Some(replacement)),
            (Some(None), None),
        ] {
            let current = environments::Model {
                deployment_config: Some(DeploymentConfig {
                    health: Some(original.clone()),
                    ..Default::default()
                }),
                ..env_for_ceiling_test()
            };
            let updated = environments::Model {
                deployment_config: Some(DeploymentConfig {
                    health: expected.clone(),
                    ..Default::default()
                }),
                ..current.clone()
            };
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![current]])
                    .append_query_results([vec![updated]])
                    .append_exec_results([MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    }])
                    .into_connection(),
            );
            let service = service_with_ceilings(db.clone(), Default::default());
            let result = service
                .update_environment_settings(
                    10,
                    1,
                    crate::handlers::UpdateEnvironmentSettingsRequest {
                        health: change,
                        ..empty_settings_request()
                    },
                    temps_config::CeilingEnforcement::Bypass,
                )
                .await
                .unwrap();
            assert_eq!(result.deployment_config.unwrap().health, expected);
            drop(service);
            let log = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
            // Check the UPDATE payload rather than only the canned mock reply.
            match expected {
                Some(health) => {
                    assert!(log.contains(health.probe_type.as_deref().unwrap()), "{log}")
                }
                None => assert!(
                    !log.contains("check-worker") && !log.contains("stable_for"),
                    "{log}"
                ),
            }
        }
    }

    /// #1806: an environment sets, keeps or clears (back to the project's
    /// value) its stop timeout, and an out-of-range one is refused.
    #[tokio::test]
    async fn stop_timeout_override_is_set_kept_cleared_and_validated() {
        use temps_entities::deployment_config::DeploymentConfig;
        for (change, expected) in [
            (None, Some(60)),
            (Some(Some(45)), Some(45)),
            (Some(None), None),
        ] {
            let current = environments::Model {
                deployment_config: Some(DeploymentConfig {
                    stop_timeout_seconds: Some(60),
                    ..Default::default()
                }),
                ..env_for_ceiling_test()
            };
            let updated = environments::Model {
                deployment_config: Some(DeploymentConfig {
                    stop_timeout_seconds: expected,
                    ..Default::default()
                }),
                ..current.clone()
            };
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![current]])
                    .append_query_results([vec![updated]])
                    .append_exec_results([MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    }])
                    .into_connection(),
            );
            let service = service_with_ceilings(db.clone(), Default::default());
            service
                .update_environment_settings(
                    10,
                    1,
                    crate::handlers::UpdateEnvironmentSettingsRequest {
                        stop_timeout_seconds: change,
                        ..empty_settings_request()
                    },
                    temps_config::CeilingEnforcement::Bypass,
                )
                .await
                .unwrap();
            drop(service);
            let log = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
            // Check the UPDATE payload rather than only the canned mock reply.
            match expected {
                Some(seconds) => assert!(
                    log.contains("stopTimeoutSeconds") && log.contains(&seconds.to_string()),
                    "{log}"
                ),
                None => assert!(!log.contains("stopTimeoutSeconds"), "{log}"),
            }
        }

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![env_for_ceiling_test()]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = service_with_ceilings(db, Default::default());
        let error = service
            .update_environment_settings(
                10,
                1,
                crate::handlers::UpdateEnvironmentSettingsRequest {
                    stop_timeout_seconds: Some(Some(0)),
                    ..empty_settings_request()
                },
                temps_config::CeilingEnforcement::Bypass,
            )
            .await
            .expect_err("a zero stop timeout is refused");
        assert!(error.to_string().contains("Stop timeout 0"), "{error}");
    }

    /// ADR 066 I10: a Shield mode is stored with the attack-mode column the
    /// older consoles read, and the exempt paths as sent.
    #[tokio::test]
    async fn a_shield_mode_is_written_with_attack_mode_and_exempt_paths() {
        let current = env_for_ceiling_test();
        let updated = environments::Model {
            shield_mode: Some("attack".into()),
            attack_mode: Some(true),
            shield_exempt_paths: temps_entities::environments::ShieldExemptPaths(vec![
                "/api/*".into()
            ]),
            ..current.clone()
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_results([vec![current]])
                .append_query_results([vec![updated]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = service_with_ceilings(db.clone(), Default::default());
        let result = service
            .update_environment_settings(
                10,
                1,
                crate::handlers::UpdateEnvironmentSettingsRequest {
                    shield_mode: Some(Some(temps_shield::ShieldMode::Attack)),
                    shield_exempt_paths: Some(vec![" /api/* ".into()]),
                    ..empty_settings_request()
                },
                temps_config::CeilingEnforcement::Bypass,
            )
            .await
            .unwrap();
        assert_eq!(result.shield_mode.as_deref(), Some("attack"));
        drop(service);
        let log = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
        // The UPDATE carries the mode, attack mode and the trimmed paths,
        // and the proxy is told to reload.
        assert!(log.contains(r#"String(Some("attack"))"#), "{log}");
        assert!(log.contains("Bool(Some(true))"), "{log}");
        assert!(log.contains(r#"String("/api/*")"#), "{log}");
        assert!(log.contains("NOTIFY route_table_changes"), "{log}");
    }

    /// An older console that turns attack mode off on an environment that
    /// inherits a project in attack mode must take it out of attack, so the
    /// environment stops inheriting and runs in `log`.
    #[tokio::test]
    async fn a_legacy_attack_mode_off_takes_an_inheriting_environment_out_of_attack() {
        let current = env_for_ceiling_test();
        let mut project = hosting_project(temps_entities::source_type::SourceType::Git);
        project.shield_mode = "attack".into();
        project.attack_mode = true;
        let updated = environments::Model {
            shield_mode: Some("log".into()),
            attack_mode: Some(false),
            ..current.clone()
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_results([vec![current]])
                .append_query_results([vec![project]])
                .append_query_results([vec![updated]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = service_with_ceilings(db.clone(), Default::default());
        service
            .update_environment_settings(
                10,
                1,
                crate::handlers::UpdateEnvironmentSettingsRequest {
                    attack_mode: Some(Some(false)),
                    ..empty_settings_request()
                },
                temps_config::CeilingEnforcement::Bypass,
            )
            .await
            .unwrap();
        drop(service);
        let log = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
        assert!(log.contains(r#"FROM \"projects\""#), "{log}");
        assert!(log.contains(r#"String(Some("log"))"#), "{log}");
        assert!(log.contains("Bool(Some(false))"), "{log}");
    }

    /// A pattern the proxy would read differently from how it is written is
    /// refused with the parser's explanation, before anything is read or
    /// written.
    #[tokio::test]
    async fn invalid_exempt_paths_are_refused_before_any_write() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let service = service_with_ceilings(db.clone(), Default::default());
        let error = service
            .update_environment_settings(
                10,
                1,
                crate::handlers::UpdateEnvironmentSettingsRequest {
                    shield_exempt_paths: Some(vec!["/ok/*".into(), "api/*".into()]),
                    ..empty_settings_request()
                },
                temps_config::CeilingEnforcement::Bypass,
            )
            .await
            .unwrap_err();
        match error {
            EnvironmentError::InvalidInput(message) => {
                assert!(message.contains("environment 1"), "{message}");
                assert!(message.contains("`api/*` is not a path"), "{message}");
            }
            other => panic!("expected InvalidInput, got {other:?}"),
        }
        drop(service);
        assert!(Arc::try_unwrap(db)
            .unwrap()
            .into_transaction_log()
            .is_empty());
    }

    fn service_with_ceilings(
        db: Arc<sea_orm::DatabaseConnection>,
        ceilings: temps_config::TenantResourceCeilings,
    ) -> EnvironmentService {
        let app_settings = temps_config::AppSettings {
            tenant_resource_ceilings: ceilings,
            ..Default::default()
        };
        let settings_row = temps_entities::settings::Model {
            id: 1,
            data: serde_json::to_value(app_settings).expect("AppSettings serializes"),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let settings_db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![settings_row]])
            .into_connection();
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            Arc::new(settings_db),
        ));
        EnvironmentService::new(db, config_service)
    }

    /// ADR 068 D3: a tunnel environment host is not handed back as the
    /// user's own domain, which turning the tunnel's hosts off would delete.
    #[tokio::test]
    async fn a_tunnel_environment_host_cannot_be_added_as_a_domain() {
        let env = env_for_ceiling_test();
        let generated = environment_domains::Model {
            id: 9,
            environment_id: env.id,
            domain: "shop-staging.tunnel.example.com".to_string(),
            created_at: chrono::Utc::now(),
            audience: "public".to_string(),
            private_range: None,
            private_node_id: None,
            private_listener: None,
            generated_by_connector_id: Some(4),
            private_via: None,
            private_service: None,
            gate: None,
            gate_allow: None,
            gate_not_before: None,
            gate_access_provider_id: None,
            gate_access_app_id: None,
            gate_access_aud: None,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![env.clone()]])
            .append_query_results([vec![generated]])
            .into_connection();
        // No settings row: the defaults, whose zones do not cover the host.
        let settings_db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::settings::Model>::new()])
            .into_connection();
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            Arc::new(settings_db),
        ));
        let result = EnvironmentService::new(Arc::new(db), config_service)
            .add_environment_domain(
                env.project_id,
                env.id,
                "shop-staging.tunnel.example.com".to_string(),
            )
            .await;
        match result {
            Err(EnvironmentError::InvalidInput(message)) => {
                assert!(message.contains("tunnel host"), "{message}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    fn env_for_ceiling_test() -> environments::Model {
        environments::Model {
            id: 1,
            name: "production".to_string(),
            slug: "production".to_string(),
            subdomain: "my-project-production".to_string(),
            branch: Some("main".to_string()),
            project_id: 10,
            host: String::new(),
            upstreams: temps_entities::upstream_config::UpstreamList::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            last_deployment: None,
            current_deployment_id: None,
            deleted_at: None,
            deployment_config: None,
            is_preview: false,
            protected: false,
            sleeping: false,
            attack_mode: None,
            shield_mode: None,
            shield_exempt_paths: Default::default(),
            force_https: None,
            last_activity_at: None,
            ingress_mode: Default::default(),
            egress_recording: false,
            credential_delivery: Default::default(),
            workload_mode: Default::default(),
        }
    }

    /// `memory_limit: 0` is the "run me uncapped" sentinel. With an operator
    /// ceiling configured it must be refused, and the message must name the
    /// ceiling so the user can pick a value that works.
    #[tokio::test]
    async fn update_settings_rejects_unlimited_memory_under_an_operator_ceiling() {
        let env = env_for_ceiling_test();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // The node placement lock the save takes first.
                .append_exec_results(vec![MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_results(vec![vec![env]])
                .into_connection(),
        );
        let svc = service_with_ceilings(
            db,
            temps_config::TenantResourceCeilings {
                max_memory_limit_mb: 2048,
                ..Default::default()
            },
        );

        let error = svc
            .update_environment_settings(
                10,
                1,
                crate::handlers::UpdateEnvironmentSettingsRequest {
                    health: None,
                    health_check_timeout_seconds: None,
                    stop_timeout_seconds: None,
                    memory_limit: Some(Some(0)),
                    ..empty_settings_request()
                },
                temps_config::CeilingEnforcement::Enforce,
            )
            .await
            .expect_err("unlimited memory must be refused under a ceiling");

        assert!(
            matches!(&error, EnvironmentError::InvalidInput(msg) if msg.contains("2048")),
            "got: {error}"
        );
    }

    /// The `SettingsWrite` escape hatch: an operator who can raise the ceiling
    /// is not blocked by it.
    #[tokio::test]
    async fn update_settings_lets_settings_writers_past_the_ceiling() {
        let env = env_for_ceiling_test();
        let updated = environments::Model {
            deployment_config: Some(temps_entities::deployment_config::DeploymentConfig {
                memory_limit: Some(0),
                ..Default::default()
            }),
            ..env.clone()
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![env]])
                .append_query_results(vec![vec![updated]])
                .append_exec_results(vec![MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let svc = service_with_ceilings(
            db,
            temps_config::TenantResourceCeilings {
                max_memory_limit_mb: 2048,
                ..Default::default()
            },
        );

        let result = svc
            .update_environment_settings(
                10,
                1,
                crate::handlers::UpdateEnvironmentSettingsRequest {
                    health: None,
                    health_check_timeout_seconds: None,
                    stop_timeout_seconds: None,
                    memory_limit: Some(Some(0)),
                    ..empty_settings_request()
                },
                temps_config::CeilingEnforcement::Bypass,
            )
            .await;

        assert!(result.is_ok(), "got: {:?}", result.err());
    }

    pub(crate) fn make_env_model(on_demand: bool, sleeping: bool) -> environments::Model {
        environments::Model {
            id: 1,
            name: "staging".to_string(),
            slug: "staging".to_string(),
            subdomain: "my-project-staging".to_string(),
            branch: Some("develop".to_string()),
            project_id: 10,
            host: "".to_string(),
            upstreams: temps_entities::upstream_config::UpstreamList::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            last_deployment: None,
            current_deployment_id: Some(100),
            deleted_at: None,
            deployment_config: Some(temps_entities::deployment_config::DeploymentConfig {
                on_demand,
                idle_timeout_seconds: 300,
                wake_timeout_seconds: 30,
                ..Default::default()
            }),
            is_preview: false,
            protected: false,
            sleeping,
            attack_mode: None,
            shield_mode: None,
            shield_exempt_paths: Default::default(),
            force_https: None,
            last_activity_at: None,
            ingress_mode: Default::default(),
            egress_recording: false,
            credential_delivery: Default::default(),
            workload_mode: Default::default(),
        }
    }

    #[tokio::test]
    async fn deleting_environment_deactivates_its_scoped_api_keys_before_fencing() {
        use sea_orm::{MockExecResult, TransactionTrait};
        let env = make_env_model(false, false);
        let mut deleted = env.clone();
        deleted.deleted_at = Some(chrono::Utc::now());
        deleted.current_deployment_id = None;
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![env]])
            .append_query_results([Vec::<temps_entities::domain_delivery_bindings::Model>::new()])
            // Two scoped API keys deactivated, then one image source removed,
            // then one public port freed and one held.
            .append_exec_results([
                MockExecResult {
                    rows_affected: 2,
                    last_insert_id: 0,
                },
                MockExecResult {
                    rows_affected: 1,
                    last_insert_id: 0,
                },
                MockExecResult {
                    rows_affected: 1,
                    last_insert_id: 0,
                },
                MockExecResult {
                    rows_affected: 1,
                    last_insert_id: 0,
                },
            ])
            .append_query_results([vec![deleted]])
            .into_connection();
        let txn = db.begin().await.unwrap();
        assert_eq!(
            EnvironmentService::soft_delete_locked_environment(&txn, 10, 1)
                .await
                .unwrap(),
            Some("staging".into())
        );
        txn.commit().await.unwrap();
        let log = db.into_transaction_log();
        let statements: Vec<_> = log
            .iter()
            .flat_map(|txn| txn.statements())
            .map(|statement| statement.sql.as_str())
            .collect();
        let revoke = statements
            .iter()
            .position(|sql| sql.starts_with("UPDATE \"api_keys\""))
            .unwrap();
        let fence = statements
            .iter()
            .position(|sql| sql.starts_with("UPDATE \"environments\""))
            .unwrap();
        assert!(revoke < fence);
        assert!(statements[revoke].contains("environment_id"));
        let forget = statements
            .iter()
            .position(|sql| sql.starts_with("DELETE FROM \"environment_image_sources\""))
            .expect("the image source is removed");
        assert!(
            forget < fence,
            "removed in the deletion's transaction, before the row is marked deleted"
        );
    }

    #[tokio::test]
    async fn test_set_sleeping_wakes_sleeping_environment() {
        let env = make_env_model(true, true);
        let woken = environments::Model {
            sleeping: false,
            ..env.clone()
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // 1. get_environment (find by project_id + id)
            .append_query_results(vec![vec![env]])
            // 2. update returns the woken model
            .append_query_results(vec![vec![woken.clone()]])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();

        let svc = make_service(db);
        let result = svc.set_sleeping(10, 1, false).await;

        assert!(result.is_ok(), "Expected Ok, got {:?}", result.err());
        assert!(!result.unwrap().sleeping);
    }

    #[tokio::test]
    async fn test_set_sleeping_rejects_non_on_demand_environment() {
        let env = make_env_model(false, false);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![env]])
            .into_connection();

        let svc = make_service(db);
        let result = svc.set_sleeping(10, 1, true).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            EnvironmentError::InvalidInput(msg) => {
                assert!(
                    msg.contains("on-demand"),
                    "Error should mention on-demand: {}",
                    msg
                );
            }
            other => panic!("Expected InvalidInput, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_set_sleeping_noop_when_already_in_desired_state() {
        let env = make_env_model(true, true);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // Only the get_environment query — no update should happen
            .append_query_results(vec![vec![env.clone()]])
            .into_connection();

        let svc = make_service(db);
        let result = svc.set_sleeping(10, 1, true).await;

        assert!(result.is_ok());
        assert!(result.unwrap().sleeping, "Should still be sleeping");
    }

    #[tokio::test]
    async fn test_update_subdomain_rejects_empty_normalized_value() {
        let env = make_env_model(false, false);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![env]])
            .into_connection();
        let svc = make_service(db);

        let result = svc
            .update_environment_subdomain(10, 1, "!!!".to_string())
            .await;

        match result {
            Err(EnvironmentError::InvalidInput(msg)) => {
                assert!(
                    msg.contains("empty"),
                    "Error should mention empty normalization: {}",
                    msg
                );
            }
            other => panic!("Expected InvalidInput, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_update_subdomain_rejects_too_long_label() {
        let env = make_env_model(false, false);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![env]])
            .into_connection();
        let svc = make_service(db);

        // 64 chars after slugify — exceeds DNS label limit.
        let too_long = "a".repeat(64);
        let result = svc.update_environment_subdomain(10, 1, too_long).await;

        match result {
            Err(EnvironmentError::InvalidInput(msg)) => {
                assert!(
                    msg.contains("63"),
                    "Error should mention DNS label limit: {}",
                    msg
                );
            }
            other => panic!("Expected InvalidInput, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_update_subdomain_noop_when_unchanged() {
        let env = make_env_model(false, false);
        // env.subdomain is "my-project-staging" — slugifying that is identical
        let target = env.subdomain.clone();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // Only the get_environment query — no conflict check or update
            .append_query_results(vec![vec![env.clone()]])
            .into_connection();
        let svc = make_service(db);

        let result = svc
            .update_environment_subdomain(10, 1, target.clone())
            .await;

        assert!(result.is_ok(), "Expected Ok, got {:?}", result.err());
        assert_eq!(result.unwrap().subdomain, target);
    }

    pub(crate) fn hosting_project(
        source_type: temps_entities::source_type::SourceType,
    ) -> projects::Model {
        serde_json::from_value(serde_json::json!({
            "id": 10, "name": "My project", "slug": "my-project",
            "repo_name": "", "repo_owner": "", "directory": "/",
            "main_branch": "main", "preset": "nixpacks", "pull_only_root_directory": false,
            "created_at": chrono::Utc::now(), "updated_at": chrono::Utc::now(),
            "is_deleted": false, "is_public_repo": false, "attack_mode": false, "shield_mode": "log", "ai_write_actions_enabled": false,
            "error_source_context_enabled": false, "vulnerability_scanning_enabled": false,
            "enable_preview_environments": false, "preview_envs_on_demand": false,
            "preview_envs_idle_timeout_seconds": 300, "preview_envs_wake_timeout_seconds": 30,
            "source_type": source_type, "project_type": temps_entities::types::ProjectType::Server,
            "hosting": "hosted",
            "cross_project_trace_sharing": true,
            "cloud_telemetry_fidelity": "metered", "cloud_telemetry_attribute_allowlist": [],
            "cloud_telemetry_write_mode": "local", "cloud_analytics_write_mode": "local"
        }))
        .expect("valid project fixture")
    }

    struct RejectManagedMonitor;

    #[temps_core::async_trait::async_trait]
    impl JobQueue for RejectManagedMonitor {
        async fn send(&self, job: Job) -> Result<(), temps_core::QueueError> {
            assert!(
                !matches!(job, Job::EnvironmentCreated(_)),
                "External environments have no managed monitor"
            );
            Ok(())
        }

        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            unimplemented!("creation tests do not subscribe")
        }
    }

    #[tokio::test]
    async fn external_environment_creation_never_registers_a_managed_domain_or_monitor() {
        use temps_entities::source_type::SourceType;
        for initial_creation in [true, false] {
            let env = make_env_model(false, false);
            let mut mock = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![hosting_project(SourceType::External)]])
                .append_query_results(vec![Vec::<environments::Model>::new()]);
            if !initial_creation {
                mock = mock.append_query_results(vec![Vec::<environments::Model>::new()]);
            }
            let db = Arc::new(
                mock.append_query_results(vec![Vec::<environments::Model>::new()])
                    .append_query_results(vec![vec![env.clone()]])
                    .append_exec_results(vec![MockExecResult {
                        rows_affected: 1,
                        last_insert_id: 0,
                    }])
                    .into_connection(),
            );
            let mut service =
                make_service(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
            service.db = db.clone();
            service = service.with_queue_service(Arc::new(RejectManagedMonitor));
            let created = if initial_creation {
                service
                    .create_environment(
                        10,
                        "staging".into(),
                        None,
                        None,
                        None,
                        None,
                        "develop".into(),
                    )
                    .await
            } else {
                service
                    .create_new_environment(10, "staging".into(), "develop".into(), None)
                    .await
            }
            .expect("External environment creation succeeds");
            assert_eq!(created.id, env.id);
            drop(service);
            let log = format!(
                "{:?}",
                Arc::try_unwrap(db)
                    .expect("only test owns db")
                    .into_transaction_log()
            );
            assert!(
                !log.contains("environment_domains"),
                "External creation must not register a domain: {log}"
            );
        }
    }

    #[tokio::test]
    async fn external_environment_rename_removes_legacy_managed_domain() {
        use temps_entities::source_type::SourceType;
        let env = make_env_model(false, false);
        let renamed = environments::Model {
            subdomain: "renamed-stage".into(),
            ..env.clone()
        };
        let legacy = environment_domains::Model {
            id: 7,
            environment_id: env.id,
            domain: env.subdomain.clone(),
            created_at: chrono::Utc::now(),
            audience: "public".to_string(),
            private_range: None,
            private_node_id: None,
            private_listener: None,
            gate: None,
            gate_allow: None,
            gate_not_before: None,
            gate_access_provider_id: None,
            gate_access_app_id: None,
            gate_access_aud: None,
            private_via: None,
            private_service: None,
            generated_by_connector_id: None,
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![env.clone()]])
                .append_query_results(vec![vec![hosting_project(SourceType::External)]])
                .append_query_results(vec![vec![env]])
                .append_query_results(vec![Vec::<environments::Model>::new()])
                .append_query_results(vec![vec![renamed]])
                .append_query_results(vec![vec![legacy]])
                .append_exec_results(vec![
                    MockExecResult {
                        rows_affected: 1,
                        last_insert_id: 0
                    };
                    3
                ])
                .into_connection(),
        );
        let mut service =
            make_service(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        service.db = db.clone();
        service
            .update_environment_subdomain(10, 1, "renamed-stage".into())
            .await
            .expect("rename succeeds");
        drop(service);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("only test owns db")
                .into_transaction_log()
        );
        assert!(
            log.contains("DELETE FROM"),
            "legacy managed row must be removed: {log}"
        );
        assert!(
            !log.contains("INSERT INTO"),
            "External rename must not recreate domain: {log}"
        );
    }

    /// ADR-136: restoring a deleted environment on another branch hands its
    /// secrets to other code. What the gate asked about is checked again
    /// under the project's lock: one deleted, or changed, after that read is
    /// refused instead of being restored unasked.
    #[tokio::test]
    async fn an_environment_deleted_after_the_check_is_not_restored_on_another_branch() {
        let deleted = environments::Model {
            branch: Some("main".into()),
            deleted_at: Some(chrono::Utc::now()),
            ..make_env_model(false, false)
        };
        let earlier = environments::Model {
            protected: !deleted.protected,
            ..deleted.clone()
        };
        for (restore, code) in [
            (
                RestoreOnBranch::Checked(None),
                "ENVIRONMENT_RESTORE_NOT_CHECKED",
            ),
            (
                RestoreOnBranch::Checked(Some(settings_fingerprint(&earlier))),
                "ENVIRONMENT_RESTORE_NOT_CHECKED",
            ),
            // Approved as it was then.
            (
                RestoreOnBranch::Cleared(Clearance::Approved {
                    request_id: 41,
                    action: "change_project_source".to_string(),
                    held_state: Some(settings_fingerprint(&earlier)),
                }),
                "APPROVED_CHANGE_STALE",
            ),
            // Nobody was asked, because approvals were off when the gate looked.
            (
                RestoreOnBranch::Cleared(Clearance::NotAsked {
                    action: "change_project_source",
                }),
                "APPROVAL_NOW_REQUIRED",
            ),
        ] {
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![hosting_project(
                        temps_entities::source_type::SourceType::Git,
                    )]])
                    .append_query_results([Vec::<environments::Model>::new()])
                    .append_query_results([vec![deleted.clone()]])
                    .append_query_results([vec![approvals_on()]])
                    .into_connection(),
            );
            let mut service =
                make_service(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
            service.db = db.clone();
            let error = service
                .create_new_environment_checked(
                    10,
                    "staging".into(),
                    "attacker".into(),
                    None,
                    restore,
                )
                .await
                .expect_err("nobody was asked about this environment");
            let problem = temps_core::problemdetails::Problem::from(error);
            assert_eq!(problem.status_code, axum::http::StatusCode::CONFLICT);
            assert_eq!(problem.body["error_code"], code);
            drop(service);
            let log = format!(
                "{:?}",
                Arc::try_unwrap(db)
                    .expect("only the test owns the database")
                    .into_transaction_log()
            );
            assert!(
                !log.contains("UPDATE ") && !log.contains("INSERT "),
                "nothing is written: {log}"
            );
        }
    }

    #[tokio::test]
    async fn branch_restoration_claims_the_current_subdomain_after_project_lock() {
        use temps_entities::source_type::SourceType;
        let stale = environments::Model {
            subdomain: "old-preview".into(),
            deleted_at: Some(chrono::Utc::now()),
            ..make_env_model(false, false)
        };
        let current = environments::Model {
            subdomain: "taken-preview".into(),
            ..stale.clone()
        };
        let conflict = environments::Model {
            id: 2,
            project_id: 99,
            subdomain: "taken-preview".into(),
            ..make_env_model(false, false)
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![hosting_project(SourceType::External)]])
                .append_query_results(vec![Vec::<environments::Model>::new()])
                .append_query_results(vec![vec![stale]])
                .append_query_results(vec![vec![hosting_project(SourceType::External)]])
                .append_query_results(vec![vec![current]])
                .append_query_results(vec![vec![conflict]])
                .append_exec_results(vec![MockExecResult {
                    rows_affected: 1,
                    last_insert_id: 0,
                }])
                .into_connection(),
        );
        let mut service =
            make_service(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        service.db = db.clone();
        let error = service
            .get_or_create_environment_for_branch(10, "develop")
            .await
            .expect_err("the renamed hostname already has an active owner");
        assert!(
            matches!(error, EnvironmentError::InvalidInput(message) if message.contains("already in use"))
        );
        drop(service);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("only test owns db")
                .into_transaction_log()
        );
        assert!(
            log.contains("taken-preview") && !log.contains("old-preview"),
            "must claim the current hostname: {log}"
        );
        assert!(
            !log.contains("UPDATE ") && !log.contains("environment_domains"),
            "collision cannot restore the environment or its domain: {log}"
        );
    }

    /// Two callers find the same deleted environment of a branch. The first
    /// restores it, and something is configured on it (an image source);
    /// the second, which read it deleted before waiting for the project,
    /// must return it as it is now and remove nothing.
    #[tokio::test]
    async fn a_branch_environment_restored_by_another_caller_is_returned_untouched() {
        use temps_entities::source_type::SourceType;
        let stale = environments::Model {
            deleted_at: Some(chrono::Utc::now()),
            ..make_env_model(false, false)
        };
        let restored_meanwhile = environments::Model {
            deleted_at: None,
            ..stale.clone()
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![hosting_project(SourceType::External)]])
                .append_query_results(vec![Vec::<environments::Model>::new()])
                .append_query_results(vec![vec![stale]])
                .append_query_results(vec![vec![hosting_project(SourceType::External)]])
                .append_query_results(vec![vec![restored_meanwhile.clone()]])
                .into_connection(),
        );
        let mut service =
            make_service(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        service.db = db.clone();

        let environment = service
            .get_or_create_environment_for_branch(10, "develop")
            .await
            .expect("the environment the other caller restored");

        assert_eq!(environment, restored_meanwhile);
        drop(service);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("only test owns db")
                .into_transaction_log()
        );
        assert!(
            !log.contains("DELETE FROM") && !log.contains("UPDATE "),
            "an environment already in use again is not written to: {log}"
        );
    }

    #[tokio::test]
    async fn managed_domain_reconciliation_reports_environment_and_project_on_database_failure() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors(vec![DbErr::Custom("domain lookup failed".into())])
            .into_connection();
        let service = make_service(db);
        let txn = service.db.begin().await.unwrap();
        let error = service
            .reconcile_managed_domain(
                &txn,
                &make_env_model(false, false),
                temps_entities::source_type::SourceType::External,
                None,
            )
            .await
            .expect_err("database error propagates");
        assert!(
            matches!(&error, EnvironmentError::DatabaseError { reason } if reason.contains("environment 1") && reason.contains("project 10") && reason.contains("domain lookup failed"))
        );
    }

    #[tokio::test]
    async fn test_update_subdomain_rejects_conflict_with_sibling() {
        let env = make_env_model(false, false);
        let conflict = environments::Model {
            id: 2,
            name: "production".to_string(),
            slug: "production".to_string(),
            subdomain: "myapp".to_string(),
            ..make_env_model(false, false)
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // 1. get_environment
            .append_query_results(vec![vec![env.clone()]])
            .append_query_results(vec![vec![hosting_project(
                temps_entities::source_type::SourceType::Git,
            )]])
            .append_query_results(vec![vec![env]])
            // 2. conflict check returns the sibling env
            .append_query_results(vec![vec![conflict]])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let svc = make_service(db);

        let result = svc
            .update_environment_subdomain(10, 1, "myapp".to_string())
            .await;

        match result {
            Err(EnvironmentError::InvalidInput(msg)) => {
                assert!(
                    msg.contains("already in use"),
                    "Error should describe conflict: {}",
                    msg
                );
                assert!(
                    !msg.contains("production"),
                    "Error must not disclose the conflicting environment: {}",
                    msg
                );
            }
            other => panic!("Expected InvalidInput, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_update_subdomain_rejects_conflict_across_projects() {
        let env = make_env_model(false, false);
        let conflict = environments::Model {
            id: 2,
            name: "victim-production".to_string(),
            slug: "production".to_string(),
            subdomain: "victim".to_string(),
            project_id: 99,
            ..make_env_model(false, false)
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![env.clone()]])
            .append_query_results(vec![vec![hosting_project(
                temps_entities::source_type::SourceType::Git,
            )]])
            .append_query_results(vec![vec![env]])
            .append_query_results(vec![vec![conflict]])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let svc = make_service(db);

        let result = svc
            .update_environment_subdomain(10, 1, "victim".to_string())
            .await;

        match result {
            Err(EnvironmentError::InvalidInput(msg)) => {
                assert!(msg.contains("already in use"), "got: {msg}");
                assert!(!msg.contains("victim-production"), "got: {msg}");
                assert!(!msg.contains("project 99"), "got: {msg}");
            }
            other => panic!("Expected InvalidInput, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_set_sleeping_puts_environment_to_sleep() {
        let env = make_env_model(true, false);
        let sleeping = environments::Model {
            sleeping: true,
            ..env.clone()
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![env]])
            .append_query_results(vec![vec![sleeping.clone()]])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();

        let svc = make_service(db);
        let result = svc.set_sleeping(10, 1, true).await;

        assert!(result.is_ok());
        assert!(result.unwrap().sleeping);
    }

    fn settings_with_target_nodes(
        target_nodes: Vec<i32>,
    ) -> crate::handlers::UpdateEnvironmentSettingsRequest {
        crate::handlers::UpdateEnvironmentSettingsRequest {
            load_balancing: None,
            health: None,
            health_check_timeout_seconds: None,
            stop_timeout_seconds: None,
            branch: None,
            cpu_request: None,
            cpu_limit: None,
            memory_request: None,
            memory_limit: None,
            replicas: None,
            exposed_port: None,
            automatic_deploy: None,
            performance_metrics_enabled: None,
            session_recording_enabled: None,
            container_exec_enabled: None,
            security: None,
            target_nodes: Some(target_nodes),
            target_labels: None,
            anti_affinity: None,
            cross_architecture_builds: None,
            build_location: None,
            protected: None,
            attack_mode: None,
            shield_mode: None,
            shield_exempt_paths: None,
            force_https: None,
            on_demand: None,
            idle_timeout_seconds: None,
            wake_timeout_seconds: None,
            request_timeout_seconds: None,
            sse_idle_timeout_seconds: None,
            websocket_idle_timeout_seconds: None,
            max_concurrent_connections: None,
            password: None,
        }
    }

    /// The console takes the name after the claim's first check and before it
    /// holds the hostname lock.
    #[tokio::test]
    async fn a_domain_the_console_takes_meanwhile_is_refused() {
        use temps_entities::{preset::Preset, upstream_config::UpstreamList};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker unavailable, skipping domain claim race test: {error:#}");
                return;
            }
            Err(error) => panic!("domain claim race test database setup failed: {error:#}"),
        };
        let db = test_db.connection_arc();
        let project = projects::ActiveModel {
            name: Set("Claim race".to_string()),
            slug: Set("claim-race".to_string()),
            repo_owner: Set("owner".to_string()),
            repo_name: Set("repo".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert project");
        let staging = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("staging".to_string()),
            slug: Set("staging".to_string()),
            host: Set("staging.race.example.test".to_string()),
            subdomain: Set("staging-race".to_string()),
            upstreams: Set(UpstreamList::default()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert environment");
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            db.clone(),
        ));
        let service = EnvironmentService::new(db.clone(), config_service);

        let host = "console.environment-race.example.com";
        let result = temps_test_utils::claim_while_console_moves_to(
            db.as_ref(),
            host,
            service.add_environment_domain(project.id, staging.id, host.to_string()),
        )
        .await
        .expect("drive the race");
        assert!(
            matches!(&result, Err(EnvironmentError::InvalidInput(msg)) if msg.contains("reserved")),
            "{result:?}"
        );
    }

    /// #2097: a deleted project takes no new environment, neither a fresh one
    /// nor the restore of a soft-deleted one with the same name; both are the
    /// project-not-found 404 that listing its environments answers.
    #[tokio::test]
    async fn a_deleted_project_takes_no_new_or_restored_environment() {
        use temps_entities::{preset::Preset, upstream_config::UpstreamList};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker unavailable, skipping deleted project test: {error:#}");
                return;
            }
            Err(error) => panic!("deleted project test database setup failed: {error:#}"),
        };
        let db = test_db.connection_arc();
        let project = projects::ActiveModel {
            name: Set("Deleted project".to_string()),
            slug: Set("deleted-project".to_string()),
            repo_owner: Set("owner".to_string()),
            repo_name: Set("repo".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            is_deleted: Set(true),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert project");
        let staging = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("staging".to_string()),
            slug: Set("staging".to_string()),
            host: Set("staging.deleted.example.test".to_string()),
            subdomain: Set("staging-deleted".to_string()),
            upstreams: Set(UpstreamList::default()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            deleted_at: Set(Some(chrono::Utc::now())),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert soft-deleted environment");

        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            db.clone(),
        ));
        let service = EnvironmentService::new(db.clone(), config_service);

        for name in ["staging", "preview"] {
            let result = service
                .create_new_environment(project.id, name.to_string(), "main".to_string(), None)
                .await;
            assert!(
                matches!(
                    result,
                    Err(EnvironmentError::ProjectNotFound { project_id }) if project_id == project.id
                ),
                "creating {name} under a deleted project must be ProjectNotFound, got {:?}",
                result.map(|e| e.id)
            );
        }
        let rows = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project.id))
            .all(db.as_ref())
            .await
            .expect("read environments");
        assert_eq!(rows.len(), 1, "no environment may be inserted");
        assert_eq!(rows[0].id, staging.id);
        assert!(
            rows[0].deleted_at.is_some(),
            "the soft-deleted environment must stay deleted"
        );
    }

    /// A blank or unusable environment name (#2466) is refused before
    /// anything is written, and so is one whose `<project>-<environment>`
    /// subdomain would not fit in one DNS label.
    #[tokio::test]
    async fn environment_names_that_cannot_form_a_subdomain_are_refused() {
        use sea_orm::PaginatorTrait;
        use temps_entities::preset::Preset;
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker unavailable, skipping environment name test: {error:#}");
                return;
            }
            Err(error) => panic!("environment name test database setup failed: {error:#}"),
        };
        let db = test_db.connection_arc();
        let project = projects::ActiveModel {
            name: Set("Shop".to_string()),
            slug: Set("shop".to_string()),
            repo_owner: Set("owner".to_string()),
            repo_name: Set("repo".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert project");
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            db.clone(),
        ));
        let service = EnvironmentService::new(db.clone(), config_service);

        // "shop-" leaves 58 characters for the environment.
        let longest = "a".repeat(58);
        let too_long = "a".repeat(59);
        for name in [
            "",
            "   ",
            "!!!",
            "qa\nfake",
            "qa\u{202E}",
            too_long.as_str(),
            &"a".repeat(200),
        ] {
            let result = service
                .create_new_environment(project.id, name.to_string(), "main".to_string(), None)
                .await;
            assert!(
                matches!(&result, Err(EnvironmentError::InvalidName { project_id, .. }) if *project_id == project.id),
                "{name:?} must be refused, got {:?}",
                result.map(|environment| environment.subdomain)
            );
            let problem = Problem::from(result.unwrap_err());
            assert_eq!(problem.status_code, axum::http::StatusCode::BAD_REQUEST);
        }
        let stored = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project.id))
            .count(db.as_ref())
            .await
            .expect("count environments");
        assert_eq!(stored, 0, "a refused name must write nothing");

        let created = service
            .create_new_environment(
                project.id,
                format!("  {longest}  "),
                "main".to_string(),
                None,
            )
            .await
            .expect("a name that fits the label is accepted");
        assert_eq!(created.name, longest);
        assert_eq!(created.subdomain, format!("shop-{longest}"));
        assert_eq!(created.subdomain.len(), MAX_LABEL_LEN);
    }

    /// A deleted environment stored before names were trimmed and checked is
    /// restored when it is created again under exactly its stored name, not
    /// replaced by a new environment or refused.
    #[tokio::test]
    async fn a_deleted_environment_with_an_old_name_is_restored_by_that_name() {
        use temps_entities::{preset::Preset, upstream_config::UpstreamList};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker unavailable, skipping environment restore test: {error:#}");
                return;
            }
            Err(error) => panic!("environment restore test database setup failed: {error:#}"),
        };
        let db = test_db.connection_arc();
        let project = projects::ActiveModel {
            name: Set("Shop".to_string()),
            slug: Set("shop".to_string()),
            repo_owner: Set("owner".to_string()),
            repo_name: Set("repo".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert project");
        let mut deleted = Vec::new();
        for (name, subdomain) in [
            (" staging ", "shop-staging-old"),
            ("qa\u{1b}[1m", "shop-qa-old"),
        ] {
            let environment = environments::ActiveModel {
                project_id: Set(project.id),
                name: Set(name.to_string()),
                slug: Set(subdomain.to_string()),
                host: Set(String::new()),
                subdomain: Set(subdomain.to_string()),
                upstreams: Set(UpstreamList::default()),
                created_at: Set(chrono::Utc::now()),
                updated_at: Set(chrono::Utc::now()),
                deleted_at: Set(Some(chrono::Utc::now())),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("insert soft-deleted environment");
            deleted.push(environment);
        }
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            db.clone(),
        ));
        let service = EnvironmentService::new(db.clone(), config_service);

        for old in &deleted {
            let restored = service
                .create_new_environment(project.id, old.name.clone(), "main".to_string(), None)
                .await
                .expect("the deleted environment is restored by its stored name");
            assert_eq!(restored.id, old.id, "{:?}", old.name);
            assert_eq!(restored.name, old.name);
            assert_eq!(restored.subdomain, old.subdomain);
            assert!(restored.deleted_at.is_none());
        }
        let count = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project.id))
            .all(db.as_ref())
            .await
            .expect("read environments")
            .len();
        assert_eq!(count, 2, "nothing new was created by the restores");

        // An active environment stored with surrounding spaces still
        // conflicts with the same name submitted again, in any case.
        environments::ActiveModel {
            project_id: Set(project.id),
            name: Set(" prod ".to_string()),
            slug: Set("shop-prod-old".to_string()),
            host: Set(String::new()),
            subdomain: Set("shop-prod-old".to_string()),
            upstreams: Set(UpstreamList::default()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert active environment");
        for submitted in [" prod ", " PROD "] {
            let error = service
                .create_new_environment(project.id, submitted.to_string(), "main".to_string(), None)
                .await
                .expect_err("the name is taken");
            assert!(
                matches!(error, EnvironmentError::NameAlreadyExists { .. }),
                "{submitted:?}: {error:?}"
            );
        }

        // A new name with a control character is still refused.
        let error = service
            .create_new_environment(
                project.id,
                "qa\u{1b}[2m".to_string(),
                "main".to_string(),
                None,
            )
            .await
            .expect_err("a new name with ESC");
        assert!(
            matches!(error, EnvironmentError::InvalidName { .. }),
            "{error:?}"
        );
    }

    /// Deleting an environment keeps its row, soft-deleted, and creating one
    /// with the same name or branch brings that row back. The image the old
    /// environment followed in a registry (ADR-140) must not come back with
    /// it: the new environment would be scanned and deployed with an image
    /// nobody chose for it.
    #[tokio::test]
    async fn an_environment_created_again_does_not_follow_the_image_its_deleted_row_followed() {
        use temps_entities::{preset::Preset, upstream_config::UpstreamList};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker unavailable, skipping environment image source test: {error:#}");
                return;
            }
            Err(error) => panic!("environment image source test database setup failed: {error:#}"),
        };
        let db = test_db.connection_arc();
        let project = projects::ActiveModel {
            name: Set("Shop".to_string()),
            slug: Set("shop".to_string()),
            repo_owner: Set("owner".to_string()),
            repo_name: Set("repo".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(Preset::Dockerfile),
            directory: Set("/".to_string()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert project");
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            db.clone(),
        ));
        let service = EnvironmentService::new(db.clone(), config_service);
        let follow = |environment_id: i32| {
            let db = db.clone();
            async move {
                db.execute_unprepared(&format!(
                    "INSERT INTO environment_image_sources (project_id, environment_id, \
                         registry_host, repository, policy, tag, last_attempted_digest) \
                     VALUES ({}, {environment_id}, 'ghcr.io', 'org/app', 'tag', 'latest', \
                         'sha256:old')",
                    project.id
                ))
                .await
                .expect("follow an image");
            }
        };
        let followed = |environment_id: i32| {
            let db = db.clone();
            async move {
                temps_entities::environment_image_sources::Entity::find()
                    .filter(
                        temps_entities::environment_image_sources::Column::EnvironmentId
                            .eq(environment_id),
                    )
                    .all(db.as_ref())
                    .await
                    .expect("read image sources")
                    .len()
            }
        };

        // Deleted and created again under its name.
        let staging = service
            .create_new_environment(project.id, "staging".to_string(), "main".to_string(), None)
            .await
            .expect("create staging");
        let neighbour = service
            .create_new_environment(project.id, "qa".to_string(), "main".to_string(), None)
            .await
            .expect("create qa");
        follow(staging.id).await;
        follow(neighbour.id).await;

        service
            .delete_environment(project.id, staging.id)
            .await
            .expect("delete staging");

        assert_eq!(
            followed(staging.id).await,
            0,
            "the image source outlived its environment"
        );
        assert_eq!(
            followed(neighbour.id).await,
            1,
            "another environment's image source was removed"
        );
        let again = service
            .create_new_environment(project.id, "staging".to_string(), "main".to_string(), None)
            .await
            .expect("create staging again");
        assert_eq!(again.id, staging.id, "the deleted row is reused");
        assert!(again.deleted_at.is_none());
        assert_eq!(followed(again.id).await, 0);

        // Rows deleted before a deletion removed the source still carry
        // one. Each way of bringing a row back leaves it behind.
        let deleted_with_a_source = |name: &'static str, branch: &'static str| {
            let db = db.clone();
            async move {
                let environment = environments::ActiveModel {
                    project_id: Set(project.id),
                    name: Set(name.to_string()),
                    slug: Set(format!("shop-{name}")),
                    host: Set(String::new()),
                    subdomain: Set(format!("shop-{name}")),
                    branch: Set(Some(branch.to_string())),
                    upstreams: Set(UpstreamList::default()),
                    created_at: Set(chrono::Utc::now()),
                    updated_at: Set(chrono::Utc::now()),
                    deleted_at: Set(Some(chrono::Utc::now())),
                    ..Default::default()
                }
                .insert(db.as_ref())
                .await
                .expect("insert soft-deleted environment");
                environment
            }
        };
        let by_name = deleted_with_a_source("canary", "release").await;
        let by_branch = deleted_with_a_source("load", "load-tests").await;
        let preview = deleted_with_a_source("feature-x", "feature/x").await;
        for environment in [&by_name, &by_branch, &preview] {
            follow(environment.id).await;
        }

        let restored = service
            .create_new_environment(
                project.id,
                "canary".to_string(),
                "release".to_string(),
                None,
            )
            .await
            .expect("restore by name");
        assert_eq!(restored.id, by_name.id);
        assert_eq!(followed(by_name.id).await, 0, "restored by name");

        let restored = service
            .create_environment(
                project.id,
                "load".to_string(),
                None,
                None,
                None,
                None,
                "load-tests".to_string(),
            )
            .await
            .expect("restore by branch");
        assert_eq!(restored.id, by_branch.id);
        assert_eq!(followed(by_branch.id).await, 0, "restored by branch");

        let restored = service
            .get_or_create_environment_for_branch(project.id, "feature/x")
            .await
            .expect("restore the branch's preview");
        assert_eq!(restored.id, preview.id);
        assert_eq!(followed(preview.id).await, 0, "restored as a preview");

        assert_eq!(followed(neighbour.id).await, 1);
    }

    /// A settings save racing a node removal: the removal holds the node
    /// placement lock and deletes the node; the save must wait for it and
    /// then reject the ID, instead of validating before the removal and
    /// committing a deleted node's ID after it.
    #[tokio::test]
    async fn a_save_racing_a_node_removal_waits_and_then_rejects_the_removed_node() {
        use sea_orm::TransactionTrait;
        use temps_entities::{preset::Preset, upstream_config::UpstreamList};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker unavailable, skipping placement race test: {error:#}");
                return;
            }
            Err(error) => panic!("placement race test database setup failed: {error:#}"),
        };
        let db = test_db.connection_arc();
        let node_id: i32 = db
            .query_one(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
                 labels, capacity, created_at, updated_at) VALUES ('worker-race', 'hash', \
                 'https://10.100.0.9:3100', '10.100.0.9', 'worker', 'active', '{}', '{}', now(), \
                 now()) RETURNING id"
                    .to_string(),
            ))
            .await
            .expect("insert node")
            .expect("returned row")
            .try_get("", "id")
            .expect("node id");
        let project = projects::ActiveModel {
            name: Set("Placement race".to_string()),
            slug: Set("placement-race".to_string()),
            repo_owner: Set("owner".to_string()),
            repo_name: Set("repo".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            is_deleted: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            host: Set("race.example.test".to_string()),
            subdomain: Set("race.example.test".to_string()),
            upstreams: Set(UpstreamList::default()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert environment");

        // The "removal": takes the placement lock, then deletes the node.
        let removal = db.begin().await.expect("begin removal");
        temps_entities::deployment_config::lock_node_placements(&removal)
            .await
            .expect("removal takes the lock");

        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            db.clone(),
        ));
        let service = EnvironmentService::new(db.clone(), config_service);
        let (project_id, environment_id) = (project.id, environment.id);
        let save = tokio::spawn(async move {
            service
                .update_environment_settings(
                    project_id,
                    environment_id,
                    settings_with_target_nodes(vec![0, node_id]),
                    temps_config::CeilingEnforcement::Bypass,
                )
                .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !save.is_finished(),
            "the save must wait while a removal holds the placement lock"
        );

        removal
            .execute(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "DELETE FROM nodes WHERE id = $1",
                [node_id.into()],
            ))
            .await
            .expect("delete node");
        removal.commit().await.expect("commit removal");

        let result = save.await.expect("save task");
        match result {
            Err(EnvironmentError::UnknownTargetNodes { unknown, .. }) => {
                assert_eq!(unknown, vec![node_id]);
            }
            other => panic!("expected UnknownTargetNodes, got {:?}", other.map(|e| e.id)),
        }
        let stored = environments::Entity::find_by_id(environment_id)
            .one(db.as_ref())
            .await
            .expect("read environment")
            .expect("environment exists");
        assert_eq!(
            stored
                .deployment_config
                .and_then(|config| config.target_nodes),
            None,
            "the removed node's ID must not be stored"
        );
    }

    /// The save holds a pooled connection for its transaction. Reading the
    /// instance settings inside it would need a second connection, so on a
    /// busy pool (here: a pool of one) the save could never finish. They are
    /// read before the transaction starts.
    #[tokio::test]
    async fn a_ceiling_checked_save_needs_only_one_pooled_connection() {
        use temps_entities::{preset::Preset, upstream_config::UpstreamList};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker unavailable, skipping single-connection save test: {error:#}");
                return;
            }
            Err(error) => panic!("single-connection save test database setup failed: {error:#}"),
        };
        let setup = test_db.connection_arc();
        let project = projects::ActiveModel {
            name: Set("Single connection".to_string()),
            slug: Set("single-connection".to_string()),
            repo_owner: Set("owner".to_string()),
            repo_name: Set("repo".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            is_deleted: Set(false),
            ..Default::default()
        }
        .insert(setup.as_ref())
        .await
        .expect("insert project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            host: Set("single.example.test".to_string()),
            subdomain: Set("single.example.test".to_string()),
            upstreams: Set(UpstreamList::default()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(setup.as_ref())
        .await
        .expect("insert environment");

        let mut options = temps_database::connect_options(test_db.database_url.clone());
        options
            .max_connections(1)
            .min_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(5));
        let single = Arc::new(
            sea_orm::Database::connect(options)
                .await
                .expect("connect a one-connection pool"),
        );
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        // Same pool, cold cache: the settings read needs a connection.
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            single.clone(),
        ));
        let service = EnvironmentService::new(single, config_service);

        let mut request = settings_with_target_nodes(vec![0]);
        request.replicas = Some(2);
        let saved = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            service.update_environment_settings(
                project.id,
                environment.id,
                request,
                temps_config::CeilingEnforcement::Enforce,
            ),
        )
        .await
        .expect("the save must not wait for a second pooled connection")
        .expect("the save succeeds");
        let config = saved.deployment_config.expect("config stored");
        assert_eq!(config.replicas, 2);
        assert_eq!(config.target_nodes, Some(vec![0]));
    }
}
