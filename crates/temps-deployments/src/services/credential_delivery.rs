// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How an environment's deployments receive credentials (ADR-137): the
//! environment side.
//!
//! The decision of what is a credential and what a container's configured
//! environment may hold is written once, for every `Baked` workload, in
//! `temps_workload_env::deliver_credentials`. This module is what is
//! particular to an environment's deployments:
//!
//! - **the setting** is a column on the environment's own row
//!   (`environments.credential_delivery`), read when a deployment's job is
//!   built, so it applies to containers created after it changes;
//! - **the platform's own public variables** ([`PUBLIC_PLATFORM_VARIABLES`])
//!   stay in the environment although their name matches the credential
//!   rule, because the planner sets them and knows what they hold;
//! - **who may see and change it** ([`EnvironmentCredentialDeliveryService`]):
//!   whoever may read or write the project's environments, which the
//!   handlers check.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, DbErr, EntityTrait,
    QueryFilter, QuerySelect, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;
use temps_entities::environment_workload_isolation::{self, EnvironmentWorkloadIsolation};
use temps_entities::preset::Preset;
use temps_entities::{environments, projects};
use temps_workload_env::{CredentialDelivery, Delivered, EnvError};
use utoipa::ToSchema;

/// Variables the planner sets itself, that a user value never replaces and
/// that hold nothing secret, although their name matches the credential
/// rule (`URL`). They stay in the container's environment under `file`
/// delivery; anything whose *value* carries a credential still moves.
pub const PUBLIC_PLATFORM_VARIABLES: &[&str] = &["TEMPS_API_URL"];

fn is_public_platform_variable(name: &str) -> bool {
    PUBLIC_PLATFORM_VARIABLES.contains(&name)
}

/// The workload-level mode an environment's column selects.
pub fn workload_delivery(mode: EnvironmentCredentialDelivery) -> CredentialDelivery {
    match mode {
        EnvironmentCredentialDelivery::Env => CredentialDelivery::Env,
        EnvironmentCredentialDelivery::File => CredentialDelivery::File,
    }
}

/// The variables somebody marked as secret: the project's and its group's
/// secret variables, and everything a secrets manager supplied. Kept while a
/// deployment's variables are resolved, with the value that was marked, so a
/// name a later layer replaced with something else is not taken for a secret.
#[derive(Clone, Default)]
pub struct SecretVariables(HashMap<String, String>);

impl std::fmt::Debug for SecretVariables {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

impl SecretVariables {
    pub fn mark(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.0.insert(name.into(), value.into());
    }

    /// Whether `value` is the one marked secret under `name`. A step that
    /// builds a new value out of a marked one marks the new value too.
    pub fn is_marked(&self, name: &str, value: &str) -> bool {
        self.0.get(name).is_some_and(|marked| marked == value)
    }

    /// Mark the secret ones among the group's variables that will apply:
    /// those the project does not define itself.
    pub fn mark_inherited(
        &mut self,
        project_variables: &HashMap<String, String>,
        inherited: &HashMap<String, super::group_env::InheritedGroupVariable>,
    ) {
        for (name, variable) in inherited {
            if variable.is_secret && !project_variables.contains_key(name) {
                self.mark(name.clone(), variable.value.clone());
            }
        }
    }

    /// The names in `variables` that still hold the value that was marked.
    /// `PORT` never is one: the platform sets it to the port it publishes,
    /// and a container that is not told its port does not start.
    pub fn names_in(&self, variables: &HashMap<String, String>) -> BTreeSet<String> {
        self.0
            .iter()
            .filter(|(name, value)| *name != "PORT" && variables.get(*name) == Some(*value))
            .map(|(name, _)| name.clone())
            .collect()
    }
}

/// What a container that no job was planned for receives: a job run beside a
/// deployment's container, or a promoted or rolled-back image. Carries secret
/// values: never log them.
#[derive(Default)]
pub(crate) struct RuntimeVariables {
    pub(crate) values: HashMap<String, String>,
    /// The ones marked secret.
    pub(crate) secret_names: BTreeSet<String>,
}

/// Secrets resolved for one deployment: plaintext values, plus which Compose
/// services each one may be read by.
///
/// The scope sits beside the values rather than inside them because service
/// names are not sensitive. Only `values` is sealed into `job_config`, so the
/// scope stays readable for debugging without widening what the encrypted
/// envelope has to carry.
///
/// A key absent from `compose_services` is delivered to every service. Only
/// the Compose preset consults this map; every other preset deploys a single
/// container, which receives all of `values`.
#[derive(Debug, Default, Clone)]
pub struct GatheredSecrets {
    pub values: HashMap<String, String>,
    pub compose_services: HashMap<String, Vec<String>>,
}

/// Why `WorkflowPlanner::gather_secrets` could not read the declared
/// secrets of a project. Never carries a secret's value: a decryption
/// failure names the secret by key and id only.
#[derive(Debug, thiserror::Error)]
pub enum GatherSecretsError {
    #[error(
        "Failed to read the declared secrets of project {project_id} for environment \
         {environment_id} from the database: {source}"
    )]
    Database {
        project_id: i32,
        environment_id: i32,
        #[source]
        source: sea_orm::DbErr,
    },

    #[error("Failed to decrypt secret '{key}' (id={secret_id}) of project {project_id}: {source}")]
    Decrypt {
        project_id: i32,
        secret_id: i32,
        key: String,
        #[source]
        source: temps_core::EncryptionError,
    },
}

/// Job-config key naming the variables whose owner marked them secret. Names
/// only, like the `*_keys` lists beside it.
const SECRET_VARIABLES_KEY: &str = "secret_variables";

/// Record which variables were marked secret, for the deploy job to deliver
/// as files under `credential_delivery: file`. Omitted when there are none.
pub(crate) fn insert_secret_variables(
    config: &mut serde_json::Map<String, serde_json::Value>,
    names: &BTreeSet<String>,
) {
    if !names.is_empty() {
        config.insert(
            SECRET_VARIABLES_KEY.to_string(),
            names.iter().cloned().collect(),
        );
    }
}

/// Read them back out of a deploy job's config. A job planned before the key
/// existed names none.
pub fn read_secret_variables(config: &serde_json::Value) -> BTreeSet<String> {
    config
        .get(SECRET_VARIABLES_KEY)
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_string))
        .collect()
}

/// Label on a container created under `file` delivery. Its configured
/// environment names its credentials without holding them, so whoever copies
/// it (a job run beside the container) recomputes them instead. Absent under
/// `env`, whose create request is what it was before.
pub const CREDENTIAL_DELIVERY_LABEL: &str = "sh.temps.credential_delivery";

/// Mark a container about to be created with how it gets its credentials.
pub(crate) fn label_delivery(labels: &mut HashMap<String, String>, mode: CredentialDelivery) {
    if mode == CredentialDelivery::File {
        labels.insert(CREDENTIAL_DELIVERY_LABEL.to_string(), "file".to_string());
    }
}

/// Whether a container with these labels was created under `file` delivery.
pub(crate) fn delivered_as_files(labels: &HashMap<String, String>) -> bool {
    labels
        .get(CREDENTIAL_DELIVERY_LABEL)
        .is_some_and(|mode| mode == "file")
}

/// How a job run beside a container gets its credentials: the way that
/// container, whose image it starts, was created with. `setting`, the
/// environment's own, applies to the next deployment, so it decides only
/// when the container's labels could not be read.
pub(crate) fn delivery_beside(
    labels: Option<&HashMap<String, String>>,
    setting: EnvironmentCredentialDelivery,
) -> EnvironmentCredentialDelivery {
    match labels {
        Some(labels) if delivered_as_files(labels) => EnvironmentCredentialDelivery::File,
        Some(_) => EnvironmentCredentialDelivery::Env,
        None => setting,
    }
}

/// Split a deployment container's variables and declared secrets into its
/// configured environment and its secret files. `marked_secret` names the
/// variables their owner marked as secret, which always move, whatever they
/// are called ([`SecretVariables::names_in`]). Carries secret values:
/// never log the result (its `Debug` prints names only).
pub fn deliver(
    mode: CredentialDelivery,
    variables: HashMap<String, String>,
    declared_secrets: HashMap<String, String>,
    marked_secret: &BTreeSet<String>,
) -> Result<Delivered, EnvError> {
    temps_workload_env::deliver_credentials(
        mode,
        variables,
        declared_secrets,
        &is_public_platform_variable,
        marked_secret,
    )
}

/// Why `file` delivery cannot be selected for an environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CredentialDeliveryUnsupported {
    /// A Docker Compose stack decides in its own compose file which variable
    /// reaches which service; Temps does not rewrite that.
    ComposeStack,
    /// The environment's deployments run in microVMs, whose runtime cannot
    /// mount `/run/secrets` yet.
    MicroVm,
}

impl CredentialDeliveryUnsupported {
    pub fn message(self) -> &'static str {
        match self {
            Self::ComposeStack => {
                "this is a Docker Compose environment: its compose file decides which variable \
                 reaches which service, so Temps cannot move them into files. Mark the values \
                 as secrets instead: a secret is mounted as a file under /run/secrets in the \
                 services it is scoped to"
            }
            Self::MicroVm => {
                "this environment's deployments run in microVMs (workload isolation micro_vm), \
                 whose runtime cannot mount files under /run/secrets yet. Set its workload \
                 isolation back to process to deliver credentials as files"
            }
        }
    }
}

/// An environment's credential delivery, and whether `file` can be selected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CredentialDeliveryStatus {
    pub project_id: i32,
    pub environment_id: i32,
    /// `env`: every variable is in the container's configured environment.
    /// `file`: variables that hold a credential are only files under
    /// `/run/secrets`.
    pub mode: EnvironmentCredentialDelivery,
    /// Whether `file` can be selected for this environment.
    pub file_supported: bool,
    /// Why `file` cannot be selected, when it cannot.
    pub unsupported_reason_code: Option<CredentialDeliveryUnsupported>,
    /// The same, as a sentence for the operator.
    pub unsupported_reason: Option<String>,
    /// Where the files are mounted in the container.
    #[schema(example = "/run/secrets")]
    pub secrets_dir: String,
}

#[derive(Debug, thiserror::Error)]
pub enum CredentialDeliveryError {
    #[error("Environment {environment_id} was not found in project {project_id}")]
    EnvironmentNotFound {
        project_id: i32,
        environment_id: i32,
    },
    #[error("Project {project_id} of environment {environment_id} was not found")]
    ProjectNotFound {
        project_id: i32,
        environment_id: i32,
    },
    #[error(
        "Environment {environment_id} of project {project_id} cannot deliver credentials as \
         files: {}", reason.message()
    )]
    Unsupported {
        project_id: i32,
        environment_id: i32,
        reason: CredentialDeliveryUnsupported,
    },
    #[error(
        "Failed to {operation} the credential delivery of environment {environment_id} in \
         project {project_id}: {source}"
    )]
    Database {
        operation: &'static str,
        project_id: i32,
        environment_id: i32,
        #[source]
        source: DbErr,
    },
}

/// Why `file` cannot be selected for an environment of `project` whose
/// deployments request `isolation`, if so.
pub fn file_unsupported(
    project: &projects::Model,
    isolation: EnvironmentWorkloadIsolation,
) -> Option<CredentialDeliveryUnsupported> {
    if project.preset == Preset::DockerCompose {
        return Some(CredentialDeliveryUnsupported::ComposeStack);
    }
    // Refused whatever the workload mode: only `enforce` honours the
    // isolation today, but a later switch to `enforce` must not turn a
    // stored `file` into deploys that fail.
    (isolation == EnvironmentWorkloadIsolation::MicroVm)
        .then_some(CredentialDeliveryUnsupported::MicroVm)
}

/// The isolation the environment's deployments request.
async fn isolation_of<C: sea_orm::ConnectionTrait>(
    db: &C,
    environment_id: i32,
) -> Result<EnvironmentWorkloadIsolation, DbErr> {
    Ok(
        environment_workload_isolation::Entity::find_by_id(environment_id)
            .one(db)
            .await?
            .map(|row| row.workload_isolation)
            .unwrap_or_default(),
    )
}

fn status_of(
    project: &projects::Model,
    environment: &environments::Model,
    isolation: EnvironmentWorkloadIsolation,
) -> CredentialDeliveryStatus {
    let unsupported = file_unsupported(project, isolation);
    CredentialDeliveryStatus {
        project_id: project.id,
        environment_id: environment.id,
        mode: environment.credential_delivery,
        file_supported: unsupported.is_none(),
        unsupported_reason_code: unsupported,
        unsupported_reason: unsupported.map(|reason| reason.message().to_string()),
        secrets_dir: temps_workload_env::SECRETS_DIR.to_string(),
    }
}

/// Reads and changes `environments.credential_delivery`.
pub struct EnvironmentCredentialDeliveryService {
    db: Arc<DatabaseConnection>,
}

impl EnvironmentCredentialDeliveryService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// The environment's delivery, scoped to the project the caller was
    /// authorized for.
    pub async fn status(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<CredentialDeliveryStatus, CredentialDeliveryError> {
        let database = |operation| {
            move |source| CredentialDeliveryError::Database {
                operation,
                project_id,
                environment_id,
                source,
            }
        };
        let environment = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(database("read"))?
            .ok_or(CredentialDeliveryError::EnvironmentNotFound {
                project_id,
                environment_id,
            })?;
        let project = projects::Entity::find_by_id(project_id)
            .one(self.db.as_ref())
            .await
            .map_err(database("read the project for"))?
            .ok_or(CredentialDeliveryError::ProjectNotFound {
                project_id,
                environment_id,
            })?;
        let isolation = isolation_of(self.db.as_ref(), environment_id)
            .await
            .map_err(database("read the workload isolation for"))?;
        Ok(status_of(&project, &environment, isolation))
    }

    /// Select `mode` for the environment. Returns the mode before and the
    /// status after, for the audit log. Applies to containers created
    /// afterwards: the running ones keep what they were created with.
    pub async fn set_mode(
        &self,
        project_id: i32,
        environment_id: i32,
        mode: EnvironmentCredentialDelivery,
    ) -> Result<(EnvironmentCredentialDelivery, CredentialDeliveryStatus), CredentialDeliveryError>
    {
        let database = |operation| {
            move |source| CredentialDeliveryError::Database {
                operation,
                project_id,
                environment_id,
                source,
            }
        };
        let txn = self.db.begin().await.map_err(database("start changing"))?;
        // Locked, so the previous value the audit log records is the one
        // this write replaced.
        let environment = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(database("read"))?
            .ok_or(CredentialDeliveryError::EnvironmentNotFound {
                project_id,
                environment_id,
            })?;
        let project = projects::Entity::find_by_id(project_id)
            .one(&txn)
            .await
            .map_err(database("read the project for"))?
            .ok_or(CredentialDeliveryError::ProjectNotFound {
                project_id,
                environment_id,
            })?;
        let isolation = isolation_of(&txn, environment_id)
            .await
            .map_err(database("read the workload isolation for"))?;
        if mode == EnvironmentCredentialDelivery::File {
            if let Some(reason) = file_unsupported(&project, isolation) {
                return Err(CredentialDeliveryError::Unsupported {
                    project_id,
                    environment_id,
                    reason,
                });
            }
        }
        let previous = environment.credential_delivery;
        let environment = if previous == mode {
            environment
        } else {
            let mut active: environments::ActiveModel = environment.into();
            active.credential_delivery = Set(mode);
            active.update(&txn).await.map_err(database("store"))?
        };
        txn.commit().await.map_err(database("commit"))?;
        Ok((previous, status_of(&project, &environment, isolation)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::egress_recording::tests::{
        fixture, Fixture, DELETED, ELSEWHERE, OTHER_PROJECT, PRODUCTION, PROJECT, STAGING,
    };
    use crate::services::managed_environment_variables::managed_environment_variables;
    use sea_orm::ConnectionTrait;

    fn service(f: &Fixture) -> EnvironmentCredentialDeliveryService {
        EnvironmentCredentialDeliveryService::new(f.db.connection_arc())
    }

    async fn stored_mode(f: &Fixture, environment_id: i32) -> EnvironmentCredentialDelivery {
        environments::Entity::find_by_id(environment_id)
            .one(f.db.connection())
            .await
            .expect("read")
            .expect("the environment")
            .credential_delivery
    }

    #[test]
    fn a_job_run_follows_the_container_beside_it_and_not_a_setting_changed_since() {
        let mut as_files = HashMap::new();
        label_delivery(&mut as_files, CredentialDelivery::File);
        let mut in_environment = HashMap::new();
        label_delivery(&mut in_environment, CredentialDelivery::Env);
        for setting in [
            EnvironmentCredentialDelivery::Env,
            EnvironmentCredentialDelivery::File,
        ] {
            assert_eq!(
                delivery_beside(Some(&as_files), setting),
                EnvironmentCredentialDelivery::File
            );
            assert_eq!(
                delivery_beside(Some(&in_environment), setting),
                EnvironmentCredentialDelivery::Env
            );
            // Nobody can say how the container was created.
            assert_eq!(delivery_beside(None, setting), setting);
        }
    }

    #[test]
    fn a_row_from_before_the_column_reads_as_env() {
        let environment: environments::Model = serde_json::from_value(serde_json::json!({
            "id": 5,
            "name": "production",
            "slug": "production",
            "subdomain": "app-production",
            "host": "app.example.com",
            "upstreams": [],
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "project_id": 3,
            "is_preview": false,
            "protected": false,
            "sleeping": false,
            "shield_exempt_paths": [],
        }))
        .expect("an environment row");
        assert_eq!(
            environment.credential_delivery,
            EnvironmentCredentialDelivery::Env
        );
        assert_eq!(
            workload_delivery(environment.credential_delivery),
            CredentialDelivery::Env
        );
        assert_eq!(
            workload_delivery(EnvironmentCredentialDelivery::File),
            CredentialDelivery::File
        );
    }

    #[test]
    fn the_public_platform_list_matches_the_planner_catalog() {
        for preset in [Preset::NextJs, Preset::Dockerfile, Preset::DockerCompose] {
            let catalog = managed_environment_variables(preset);
            // Every variable the planner alone sets, that holds nothing
            // secret and whose name the credential rule matches, is listed.
            for variable in &catalog {
                let platform_public = !variable.is_secret && !variable.is_user_overridable;
                if platform_public && temps_workload_env::is_credential_variable(&variable.name) {
                    assert!(
                        is_public_platform_variable(&variable.name),
                        "{} is set by the planner, public and credential-named, but file \
                         delivery would move it",
                        variable.name
                    );
                }
            }
            // And nothing is listed that a user value could replace or that
            // the catalog calls secret.
            for name in PUBLIC_PLATFORM_VARIABLES {
                let variable = catalog
                    .iter()
                    .find(|variable| variable.name == *name)
                    .unwrap_or_else(|| panic!("{name} is not a planner variable"));
                assert!(!variable.is_secret, "{name}");
                assert!(!variable.is_user_overridable, "{name}");
            }
        }
    }

    #[test]
    fn every_secret_planner_variable_leaves_the_environment_under_file_delivery() {
        // The deployment token as the planner hands it out: under its own
        // name, as the cron secret, and inside the exporter's headers.
        let token = "dt_0123456789abcdef0123456789abcdef";
        let catalog = managed_environment_variables(Preset::NextJs);
        let variables: HashMap<String, String> = catalog
            .iter()
            .map(|variable| {
                let value = match variable.name.as_str() {
                    "OTEL_EXPORTER_OTLP_HEADERS" => {
                        format!("x-temps-project=app,authorization=Bearer {token}")
                    }
                    "TEMPS_API_URL" => "https://temps.internal/api".to_string(),
                    // Moves for its name; the addresses beside it do not.
                    "SENTRY_URL" => "https://temps.internal".to_string(),
                    "OTEL_EXPORTER_OTLP_ENDPOINT" => "https://temps.internal/api/otel".to_string(),
                    _ if variable.is_secret => token.to_string(),
                    name => format!("value-of-{name}"),
                };
                (variable.name.clone(), value)
            })
            .collect();
        let secret_names: Vec<&str> = catalog
            .iter()
            .filter(|variable| variable.is_secret)
            .map(|variable| variable.name.as_str())
            .collect();
        assert!(secret_names.contains(&"TEMPS_API_TOKEN"));
        assert!(secret_names.contains(&"OTEL_EXPORTER_OTLP_HEADERS"));

        let unchanged = deliver(
            CredentialDelivery::Env,
            variables.clone(),
            HashMap::new(),
            &BTreeSet::new(),
        )
        .expect("env delivery");
        assert_eq!(
            unchanged.env,
            variables.clone().into_iter().collect(),
            "env delivery is the request as before"
        );
        assert!(unchanged.secret_files.is_empty());

        let delivered = deliver(
            CredentialDelivery::File,
            variables,
            HashMap::new(),
            &BTreeSet::new(),
        )
        .expect("file delivery");
        for name in &secret_names {
            assert!(
                !delivered.env.contains_key(*name),
                "{name} is still a variable"
            );
            assert!(
                delivered.secret_files.contains_key(*name),
                "{name} has no file"
            );
        }
        for (name, value) in &delivered.env {
            assert!(!value.contains(token), "{name} still carries the token");
        }
        assert_eq!(
            delivered.env["TEMPS_API_TOKEN_FILE"],
            "/run/secrets/TEMPS_API_TOKEN"
        );
        assert_eq!(delivered.env["TEMPS_API_URL"], "https://temps.internal/api");
        assert_eq!(
            delivered.env["OTEL_EXPORTER_OTLP_ENDPOINT"],
            "https://temps.internal/api/otel"
        );
    }

    #[tokio::test]
    async fn every_environment_starts_on_env_and_file_is_stored_for_one_only() {
        let Some(f) = fixture().await else { return };
        let service = service(&f);

        let status = service.status(PROJECT, PRODUCTION).await.expect("status");
        assert_eq!(status.mode, EnvironmentCredentialDelivery::Env);
        assert!(status.file_supported);
        assert_eq!(status.unsupported_reason, None);
        assert_eq!(status.secrets_dir, "/run/secrets");

        let (previous, status) = service
            .set_mode(PROJECT, PRODUCTION, EnvironmentCredentialDelivery::File)
            .await
            .expect("stored");
        assert_eq!(previous, EnvironmentCredentialDelivery::Env);
        assert_eq!(status.mode, EnvironmentCredentialDelivery::File);
        assert_eq!(
            stored_mode(&f, PRODUCTION).await,
            EnvironmentCredentialDelivery::File
        );
        // The neighbours, in the same project and in another, are untouched.
        assert_eq!(
            stored_mode(&f, STAGING).await,
            EnvironmentCredentialDelivery::Env
        );
        assert_eq!(
            stored_mode(&f, ELSEWHERE).await,
            EnvironmentCredentialDelivery::Env
        );

        // Selecting it again reports the stored value as the previous one.
        let (previous, _) = service
            .set_mode(PROJECT, PRODUCTION, EnvironmentCredentialDelivery::File)
            .await
            .expect("unchanged");
        assert_eq!(previous, EnvironmentCredentialDelivery::File);

        let (previous, status) = service
            .set_mode(PROJECT, PRODUCTION, EnvironmentCredentialDelivery::Env)
            .await
            .expect("back");
        assert_eq!(previous, EnvironmentCredentialDelivery::File);
        assert_eq!(status.mode, EnvironmentCredentialDelivery::Env);
    }

    #[tokio::test]
    async fn an_environment_is_found_only_through_its_own_project_and_while_it_exists() {
        let Some(f) = fixture().await else { return };
        let service = service(&f);
        for (project, environment) in [
            (PROJECT, ELSEWHERE),
            (OTHER_PROJECT, PRODUCTION),
            (PROJECT, DELETED),
            (PROJECT, 999_999),
        ] {
            let error = service
                .status(project, environment)
                .await
                .expect_err("not found");
            assert!(
                matches!(
                    error,
                    CredentialDeliveryError::EnvironmentNotFound { project_id, environment_id }
                        if project_id == project && environment_id == environment
                ),
                "{error}"
            );
            assert_eq!(
                error.to_string(),
                format!("Environment {environment} was not found in project {project}")
            );
            let error = service
                .set_mode(project, environment, EnvironmentCredentialDelivery::File)
                .await
                .expect_err("not found");
            assert!(
                matches!(error, CredentialDeliveryError::EnvironmentNotFound { .. }),
                "{error}"
            );
        }
        // Nothing was written through the wrong project.
        assert_eq!(
            stored_mode(&f, ELSEWHERE).await,
            EnvironmentCredentialDelivery::Env
        );
        assert_eq!(
            stored_mode(&f, PRODUCTION).await,
            EnvironmentCredentialDelivery::Env
        );
    }

    #[tokio::test]
    async fn a_compose_environment_refuses_file_and_says_why() {
        let Some(f) = fixture().await else { return };
        f.db.connection()
            .execute_unprepared(&format!(
                "UPDATE projects SET preset = 'docker-compose' WHERE id = {OTHER_PROJECT}"
            ))
            .await
            .expect("make it a compose project");
        let service = service(&f);

        let status = service
            .status(OTHER_PROJECT, ELSEWHERE)
            .await
            .expect("status");
        assert!(!status.file_supported);
        assert_eq!(
            status.unsupported_reason_code,
            Some(CredentialDeliveryUnsupported::ComposeStack)
        );
        assert!(status
            .unsupported_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("Docker Compose")));

        let error = service
            .set_mode(
                OTHER_PROJECT,
                ELSEWHERE,
                EnvironmentCredentialDelivery::File,
            )
            .await
            .expect_err("refused");
        assert!(
            matches!(
                error,
                CredentialDeliveryError::Unsupported {
                    project_id: OTHER_PROJECT,
                    environment_id: ELSEWHERE,
                    reason: CredentialDeliveryUnsupported::ComposeStack
                }
            ),
            "{error}"
        );
        assert_eq!(
            stored_mode(&f, ELSEWHERE).await,
            EnvironmentCredentialDelivery::Env,
            "the refused write stored nothing"
        );
        // `env` is always accepted.
        service
            .set_mode(OTHER_PROJECT, ELSEWHERE, EnvironmentCredentialDelivery::Env)
            .await
            .expect("env is always available");
    }

    #[tokio::test]
    async fn a_micro_vm_environment_refuses_file_and_says_why() {
        let Some(f) = fixture().await else { return };
        f.db.connection()
            .execute_unprepared(&format!(
                "UPDATE environments SET workload_isolation = 'micro_vm' WHERE id = {STAGING}"
            ))
            .await
            .expect("run the environment in microVMs");
        let service = service(&f);

        let status = service.status(PROJECT, STAGING).await.expect("status");
        assert!(!status.file_supported);
        assert_eq!(
            status.unsupported_reason_code,
            Some(CredentialDeliveryUnsupported::MicroVm)
        );
        assert!(status
            .unsupported_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("micro_vm")));

        let error = service
            .set_mode(PROJECT, STAGING, EnvironmentCredentialDelivery::File)
            .await
            .expect_err("refused");
        assert!(
            matches!(
                error,
                CredentialDeliveryError::Unsupported {
                    project_id: PROJECT,
                    environment_id: STAGING,
                    reason: CredentialDeliveryUnsupported::MicroVm
                }
            ),
            "{error}"
        );
        assert_eq!(
            stored_mode(&f, STAGING).await,
            EnvironmentCredentialDelivery::Env,
            "the refused write stored nothing"
        );
        // Its neighbour in the same project still runs as processes.
        assert!(
            service
                .status(PROJECT, PRODUCTION)
                .await
                .expect("status")
                .file_supported
        );
    }

    /// A marked name counts only while it holds the marked value: a later
    /// layer that replaced it set something else. The group's secrets are
    /// marked where the project does not define the name itself.
    #[test]
    fn only_values_that_were_marked_secret_are_named() {
        let variables = |entries: &[(&str, &str)]| -> HashMap<String, String> {
            entries
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect()
        };
        let inherited =
            |value: &str, is_secret| crate::services::group_env::InheritedGroupVariable {
                value: value.to_string(),
                is_secret,
            };
        let mut secrets = SecretVariables::default();
        secrets.mark("SMTP_PASS", "hunter2-smtp");
        secrets.mark("REPLACED", "old");
        secrets.mark("PORT", "3000");
        secrets.mark_inherited(
            &variables(&[("OVERRIDDEN", "project")]),
            &HashMap::from([
                ("GROUP_PIN".to_string(), inherited("42", true)),
                ("GROUP_NAME".to_string(), inherited("shop", false)),
                ("OVERRIDDEN".to_string(), inherited("project", true)),
            ]),
        );
        let resolved = variables(&[
            ("SMTP_PASS", "hunter2-smtp"),
            ("REPLACED", "platform"),
            ("PORT", "3000"),
            ("GROUP_PIN", "42"),
            ("GROUP_NAME", "shop"),
            ("OVERRIDDEN", "project"),
        ]);
        assert_eq!(
            secrets.names_in(&resolved),
            ["GROUP_PIN".to_string(), "SMTP_PASS".to_string()].into()
        );
        let printed = format!("{secrets:?}");
        assert!(
            printed.contains("SMTP_PASS") && !printed.contains("hunter2"),
            "{printed}"
        );
    }

    #[test]
    fn file_is_unsupported_for_a_compose_stack_or_a_micro_vm_environment() {
        let mut project = crate::jobs::temps_yaml::test_support::uploaded_source_project(3);
        project.preset = Preset::Dockerfile;
        assert_eq!(
            file_unsupported(&project, EnvironmentWorkloadIsolation::Process),
            None
        );
        assert_eq!(
            file_unsupported(&project, EnvironmentWorkloadIsolation::MicroVm),
            Some(CredentialDeliveryUnsupported::MicroVm)
        );
        project.preset = Preset::DockerCompose;
        assert_eq!(
            file_unsupported(&project, EnvironmentWorkloadIsolation::Process),
            Some(CredentialDeliveryUnsupported::ComposeStack)
        );
    }

    #[tokio::test]
    async fn a_database_failure_names_the_environment_and_the_operation() {
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("connection reset".into())]);
        let service = EnvironmentCredentialDeliveryService::new(Arc::new(db.into_connection()));
        let error = service.status(3, 5).await.expect_err("database");
        assert_eq!(
            error.to_string(),
            "Failed to read the credential delivery of environment 5 in project 3: Custom \
             Error: connection reset"
        );
    }

    /// The deploy job names the secret variables; a job planned before the
    /// key existed names none.
    #[test]
    fn secret_variable_names_round_trip_through_the_job_config() {
        let names = BTreeSet::from(["SMTP_PASS".to_string()]);
        let mut config = serde_json::Map::new();
        insert_secret_variables(&mut config, &BTreeSet::new());
        assert!(config.is_empty(), "an unmarked plan is as it was before");
        assert!(read_secret_variables(&serde_json::json!({ "port": 3000 })).is_empty());
        insert_secret_variables(&mut config, &names);
        assert_eq!(
            read_secret_variables(&serde_json::Value::Object(config)),
            names
        );
    }
}
