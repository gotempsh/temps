// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What this installation's database says about the deployment a directory
//! belongs to: the positive evidence a directory from `/tmp` needs before it
//! is removed.
//!
//! Compose runs with the checkout as its working directory, so a service with
//! a relative volume (`./data:/var/lib/...`) writes into it. Deployments of
//! every other kind build from the checkout and never mount it.

use super::SweepError;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, FromQueryResult, QueryFilter, QuerySelect};
use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use temps_database::DbConnection;
use temps_entities::types::JobStatus;
use temps_entities::{deployment_jobs, deployments, environments};

/// IDs per query.
const BATCH: usize = 500;

/// A directory is named with whole seconds, by another clock reading than
/// the one the row carries.
const NAME_SLACK: Duration = Duration::from_secs(5);

const COMPOSE_JOB: &str = "DeployComposeJob";
const DOWNLOAD_JOB: &str = "DownloadRepoJob";
const SOURCE_JOB: &str = "PrepareSourceBundleJob";

/// Jobs that never give a container a path in the checkout. A deployment with
/// any other job is treated as one that ran Compose.
const JOBS_WITHOUT_MOUNTS: &[&str] = &[
    "BuildImageJob",
    "CaptureSourceFilesJob",
    "CaptureSourceMapsJob",
    "ConfigureAgentsJob",
    "ConfigureCronsJob",
    "ConfigureMetricAlertsJob",
    "DeployImageJob",
    "DeployStaticBundleJob",
    "DeployStaticFromSourceJob",
    "DeployStaticJob",
    "DeploymentWorkflowsJob",
    DOWNLOAD_JOB,
    "MarkDeploymentCompleteJob",
    "PersistStaticAssetsJob",
    SOURCE_JOB,
    "PullExternalImageJob",
    "ScanVulnerabilitiesJob",
    "TakeScreenshotJob",
    "VerifyLocalImageJob",
];

/// States a deployment's workflow has ended in. Any other counts as running.
const ENDED_STATES: &[&str] = &[
    "completed",
    "deployed",
    "failed",
    "cancelled",
    "stopped",
    "paused",
];

#[derive(Debug, Clone)]
pub struct DeploymentRecord {
    pub deployment_id: i32,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    /// Neither queued nor running.
    pub ended: bool,
    /// It is what an environment serves.
    pub current: bool,
    pub jobs: Vec<JobEvidence>,
}

#[derive(Debug, Clone)]
pub struct JobEvidence {
    pub job_type: String,
    pub succeeded: bool,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    /// Where a download or extraction put the source.
    pub source_dir: Option<PathBuf>,
    /// Compose only, from the job's configuration.
    pub compose_path: Option<String>,
    pub directory: Option<String>,
}

#[async_trait]
pub trait DeploymentRecords: Send + Sync {
    /// The records of these deployments; IDs without one are left out.
    async fn by_id(&self, ids: &[i32]) -> Result<Vec<DeploymentRecord>, SweepError>;

    /// Deployments whose uploaded source was extracted to one of `paths`.
    async fn by_uploaded_source(
        &self,
        paths: &[PathBuf],
    ) -> Result<HashMap<PathBuf, i32>, SweepError>;
}

/// Why the records do not account for a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Unaccounted {
    /// They may once the deployment ends or is replaced.
    Yet(String),
    /// They never will.
    Ever(String),
}

impl Unaccounted {
    fn ever<T>(why: String) -> Result<T, Self> {
        Err(Self::Ever(why))
    }
}

/// Which changes to a directory Temps itself accounts for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Accounted {
    /// When the last file that belongs there was written.
    pub until: SystemTime,
    /// Files Temps wrote after that.
    pub generated: Vec<PathBuf>,
}

impl DeploymentRecord {
    fn compose_jobs(&self) -> impl Iterator<Item = &JobEvidence> {
        self.jobs
            .iter()
            .filter(|job| !JOBS_WITHOUT_MOUNTS.contains(&job.job_type.as_str()))
    }

    /// Whether a container may have been given a path in the checkout.
    pub(super) fn may_have_mounted(&self) -> bool {
        self.jobs.is_empty() || self.compose_jobs().next().is_some()
    }

    /// Why nothing in `directory` can be anything but what Temps put there,
    /// or what stands against that.
    pub(super) fn account_for(
        &self,
        directory: &Path,
        created_at: Option<SystemTime>,
    ) -> Result<Accounted, Unaccounted> {
        let id = self.deployment_id;
        let finished_at = match (self.ended, self.finished_at) {
            (true, Some(finished_at)) => finished_at,
            _ => return Err(Unaccounted::Yet(format!("deployment {id} has not ended"))),
        };
        if self.jobs.is_empty() {
            return Unaccounted::ever(format!("no record of what deployment {id} ran"));
        }
        // Another installation sharing `/tmp`, or this one before it was set
        // up again, may have used the same deployment ID.
        if let Some(created_at) = created_at {
            let earliest = SystemTime::from(self.created_at)
                .checked_sub(NAME_SLACK)
                .unwrap_or(SystemTime::UNIX_EPOCH);
            if created_at < earliest || created_at > SystemTime::from(finished_at) + NAME_SLACK {
                return Unaccounted::ever(format!(
                    "it was not created while deployment {id} of this installation ran"
                ));
            }
        }
        let downloads: Vec<_> = self
            .jobs
            .iter()
            .filter(|job| [DOWNLOAD_JOB, SOURCE_JOB].contains(&job.job_type.as_str()))
            .collect();
        let [download] = downloads.as_slice() else {
            return Unaccounted::ever(format!(
                "deployment {id} has no single job that fetched its source"
            ));
        };
        // A job that failed or was killed recorded no directory, so only the
        // name and the time tie it to this one. Without a source, no later
        // job can have used it.
        let recorded = download.source_dir.as_deref();
        let inner = directory.join("repository");
        let repository = match recorded {
            Some(source) if same_path(source, &inner) => inner,
            Some(source) if same_path(source, directory) => directory.to_path_buf(),
            None if created_at.is_some() && !download.succeeded => inner,
            Some(_) | None => {
                return Unaccounted::ever(format!(
                    "deployment {id} of this installation did not use it"
                ))
            }
        };
        if !self.may_have_mounted() {
            return Ok(Accounted {
                until: finished_at.into(),
                generated: Vec::new(),
            });
        }
        if self.current {
            return Err(Unaccounted::Yet(format!(
                "Docker Compose deployment {id} is what its environment serves"
            )));
        }
        let Some(downloaded_at) = download.finished_at else {
            return Unaccounted::ever(format!(
                "it is not recorded when Docker Compose deployment {id} got its source"
            ));
        };
        let mut generated = Vec::new();
        for job in self.compose_jobs() {
            if job.started_at.is_none() {
                continue;
            }
            if recorded.is_none() || job.job_type != COMPOSE_JOB {
                return Unaccounted::ever(format!(
                    "deployment {id} ran '{}', which may have used it",
                    job.job_type
                ));
            }
            generated.extend(compose_files(&repository, job));
        }
        Ok(Accounted {
            until: downloaded_at.into(),
            generated,
        })
    }
}

/// The files Temps writes to a checkout before it runs Compose in it. `.env`
/// and other `env_file`s are not among them: applications write to those too.
fn compose_files(repository: &Path, job: &JobEvidence) -> Vec<PathBuf> {
    let Some(base) = confined_join(repository, job.directory.as_deref().unwrap_or(".")) else {
        return Vec::new();
    };
    let compose_path = job.compose_path.as_deref().unwrap_or("docker-compose.yml");
    temps_deployer::compose::RESERVED_GENERATED_COMPOSE_FILES
        .iter()
        .chain([&".env.temps"])
        .filter_map(|name| confined_join(&base, name))
        .chain(confined_join(&base, compose_path))
        .collect()
}

/// `base/relative`, or nothing when that would leave `base`.
fn confined_join(base: &Path, relative: &str) -> Option<PathBuf> {
    let mut joined = base.to_path_buf();
    for component in Path::new(relative).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => joined.push(name),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(joined)
}

/// The recorded path may be spelled through a link (`/tmp` on macOS).
fn same_path(recorded: &Path, path: &Path) -> bool {
    recorded == path || super::canonicalize_existing_prefix(recorded) == path
}

/// The records in this installation's database.
pub struct DatabaseRecords {
    db: Arc<DbConnection>,
}

impl DatabaseRecords {
    pub fn new(db: Arc<DbConnection>) -> Self {
        Self { db }
    }
}

#[derive(FromQueryResult)]
struct DeploymentRow {
    id: i32,
    state: String,
    created_at: DateTime<Utc>,
    finished_at: Option<DateTime<Utc>>,
}

/// Never the whole row: the configuration holds sealed values and the outputs
/// can be large.
#[derive(FromQueryResult)]
struct JobRow {
    deployment_id: i32,
    job_type: String,
    status: JobStatus,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    source_dir: Option<String>,
    compose_path: Option<String>,
    directory: Option<String>,
}

#[derive(FromQueryResult)]
struct SourceRow {
    deployment_id: i32,
    source_dir: Option<String>,
}

const SOURCE_DIR: &str = "outputs->>'repo_dir'";

#[async_trait]
impl DeploymentRecords for DatabaseRecords {
    async fn by_id(&self, ids: &[i32]) -> Result<Vec<DeploymentRecord>, SweepError> {
        let ids: BTreeSet<i32> = ids.iter().copied().collect();
        let ids: Vec<i32> = ids.into_iter().collect();
        let mut records = Vec::new();
        for ids in ids.chunks(BATCH) {
            let rows = deployments::Entity::find()
                .select_only()
                .column(deployments::Column::Id)
                .column(deployments::Column::State)
                .column(deployments::Column::CreatedAt)
                .column(deployments::Column::FinishedAt)
                .filter(deployments::Column::Id.is_in(ids.iter().copied()))
                .into_model::<DeploymentRow>()
                .all(self.db.as_ref())
                .await?;
            let current: BTreeSet<i32> = environments::Entity::find()
                .select_only()
                .column(environments::Column::CurrentDeploymentId)
                .filter(environments::Column::CurrentDeploymentId.is_in(ids.iter().copied()))
                .into_tuple::<Option<i32>>()
                .all(self.db.as_ref())
                .await?
                .into_iter()
                .flatten()
                .collect();
            let mut jobs: HashMap<i32, Vec<JobEvidence>> = HashMap::new();
            for job in deployment_jobs::Entity::find()
                .select_only()
                .column(deployment_jobs::Column::DeploymentId)
                .column(deployment_jobs::Column::JobType)
                .column(deployment_jobs::Column::Status)
                .column(deployment_jobs::Column::StartedAt)
                .column(deployment_jobs::Column::FinishedAt)
                .column_as(Expr::cust(SOURCE_DIR), "source_dir")
                .column_as(Expr::cust("job_config->>'compose_path'"), "compose_path")
                .column_as(Expr::cust("job_config->>'directory'"), "directory")
                .filter(deployment_jobs::Column::DeploymentId.is_in(ids.iter().copied()))
                .into_model::<JobRow>()
                .all(self.db.as_ref())
                .await?
            {
                jobs.entry(job.deployment_id)
                    .or_default()
                    .push(JobEvidence {
                        job_type: job.job_type,
                        succeeded: job.status == JobStatus::Success,
                        started_at: job.started_at,
                        finished_at: job.finished_at,
                        source_dir: job.source_dir.map(PathBuf::from),
                        compose_path: job.compose_path,
                        directory: job.directory,
                    });
            }
            records.extend(rows.into_iter().map(|row| DeploymentRecord {
                deployment_id: row.id,
                created_at: row.created_at,
                finished_at: row.finished_at,
                ended: ENDED_STATES.contains(&row.state.as_str()),
                current: current.contains(&row.id),
                jobs: jobs.remove(&row.id).unwrap_or_default(),
            }));
        }
        Ok(records)
    }

    async fn by_uploaded_source(
        &self,
        paths: &[PathBuf],
    ) -> Result<HashMap<PathBuf, i32>, SweepError> {
        let mut found = HashMap::new();
        for paths in paths.chunks(BATCH) {
            let names = paths.iter().filter_map(|path| path.to_str());
            for row in deployment_jobs::Entity::find()
                .select_only()
                .column(deployment_jobs::Column::DeploymentId)
                .column_as(Expr::cust(SOURCE_DIR), "source_dir")
                .filter(deployment_jobs::Column::JobType.eq(SOURCE_JOB))
                .filter(Expr::expr(Expr::cust(SOURCE_DIR)).is_in(names))
                .into_model::<SourceRow>()
                .all(self.db.as_ref())
                .await?
            {
                if let Some(path) = row.source_dir {
                    found.insert(PathBuf::from(path), row.deployment_id);
                }
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests;
