// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What this installation's database says about the deployment a directory
//! belongs to: the positive evidence a directory from `/tmp` needs before it
//! is removed.
//!
//! Compose runs with the checkout as its working directory, so a service with
//! a relative volume (`./data:/var/lib/...`) writes into it, and what it wrote
//! may be nowhere else. Deployments of every other kind build from the
//! checkout and never mount it.

use super::SweepError;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, FromQueryResult, QueryFilter, QuerySelect};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use temps_database::DbConnection;
use temps_entities::{deployment_jobs, deployments};

/// IDs per query.
const BATCH: usize = 500;

/// A directory is named with whole seconds, by another clock reading than
/// the one the row carries.
const NAME_SLACK: Duration = Duration::from_secs(5);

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
    pub jobs: Vec<JobEvidence>,
}

#[derive(Debug, Clone)]
pub struct JobEvidence {
    pub job_type: String,
    /// Where a download or extraction put the source.
    pub source_dir: Option<PathBuf>,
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
    /// They may once the deployment ends.
    Yet(String),
    /// They never will.
    Ever(String),
}

impl DeploymentRecord {
    /// Until when Temps itself accounts for what changed in `directory`, or
    /// why it does not.
    pub(super) fn account_for(
        &self,
        directory: &Path,
        created_at: Option<SystemTime>,
    ) -> Result<SystemTime, Unaccounted> {
        let id = self.deployment_id;
        let ever = |why: String| Err(Unaccounted::Ever(why));
        let finished_at = match (self.ended, self.finished_at) {
            (true, Some(finished_at)) => finished_at,
            (false, _) => return Err(Unaccounted::Yet(format!("deployment {id} has not ended"))),
            // Stopping a deployment does not record when it ended, so nothing
            // tells until when it may have written to the directory.
            (true, None) => {
                return ever(format!("deployment {id} ended without a recorded end time"))
            }
        };
        if self.jobs.is_empty() {
            return ever(format!("no record of what deployment {id} ran"));
        }
        if let Some(job) = self
            .jobs
            .iter()
            .find(|job| !JOBS_WITHOUT_MOUNTS.contains(&job.job_type.as_str()))
        {
            return ever(format!(
                "deployment {id} ran or may have run '{}', whose containers may keep data in it",
                job.job_type
            ));
        }
        // Another installation sharing `/tmp`, or this one before it was set
        // up again, may have used the same deployment ID.
        if let Some(created_at) = created_at {
            let earliest = SystemTime::from(self.created_at)
                .checked_sub(NAME_SLACK)
                .unwrap_or(SystemTime::UNIX_EPOCH);
            if created_at < earliest || created_at > SystemTime::from(finished_at) + NAME_SLACK {
                return ever(format!(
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
            return ever(format!(
                "deployment {id} has no single job that fetched its source"
            ));
        };
        // A job that failed or was killed recorded no directory. The name and
        // the time alone do not tie it to this one: another installation that
        // shares `/tmp` may have created it.
        let used = download
            .source_dir
            .as_deref()
            .is_some_and(|source| source == directory || source == directory.join("repository"));
        if !used {
            return ever(format!(
                "deployment {id} of this installation did not use it"
            ));
        }
        Ok(finished_at.into())
    }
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
    source_dir: Option<String>,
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
            let mut jobs: HashMap<i32, Vec<JobEvidence>> = HashMap::new();
            for job in deployment_jobs::Entity::find()
                .select_only()
                .column(deployment_jobs::Column::DeploymentId)
                .column(deployment_jobs::Column::JobType)
                .column_as(Expr::cust(SOURCE_DIR), "source_dir")
                .filter(deployment_jobs::Column::DeploymentId.is_in(ids.iter().copied()))
                .into_model::<JobRow>()
                .all(self.db.as_ref())
                .await?
            {
                jobs.entry(job.deployment_id)
                    .or_default()
                    .push(JobEvidence {
                        job_type: job.job_type,
                        source_dir: job.source_dir.map(PathBuf::from),
                    });
            }
            records.extend(rows.into_iter().map(|row| DeploymentRecord {
                deployment_id: row.id,
                created_at: row.created_at,
                finished_at: row.finished_at,
                ended: ENDED_STATES.contains(&row.state.as_str()),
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
