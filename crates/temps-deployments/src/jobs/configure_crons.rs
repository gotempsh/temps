// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Configure Crons Job
//!
//! Configures cron jobs from .temps.yaml configuration file after deployment

use crate::workflow::JobResult;
use crate::workflow::WorkflowContext;
use crate::workflow::WorkflowError;
use crate::workflow::WorkflowTask;
use async_trait::async_trait;
use sea_orm::EntityTrait;
use std::path::Path;
use std::sync::Arc;
use temps_core::TempsConfig;
use temps_database::DbConnection;
use temps_deployment_logs::{LogLevel, LogService};
use temps_entities::projects;
use tracing::warn;

use crate::jobs::temps_yaml::{read_temps_yaml, TempsYamlLookup};
use crate::jobs::RepositoryOutput;

/// Service interface for cron configuration
#[async_trait]
pub trait CronConfigService: Send + Sync {
    async fn configure_crons(
        &self,
        project_id: i32,
        environment_id: i32,
        cron_configs: Vec<CronConfig>,
    ) -> Result<(), CronConfigError>;
}

/// Cron configuration for service layer
#[derive(Debug, Clone)]
pub struct CronConfig {
    /// The cron's identity in its environment. For an `http` cron, the path
    /// it calls; for a `job` cron, [`JOB_KEY_PREFIX`] plus its name (or its
    /// command, when it has no name).
    pub path: String,
    pub schedule: String,
    /// Set for a `job` cron (ADR-055 §14); `None` for `http`.
    pub job: Option<JobCronConfig>,
    /// Set for a `workflow` cron (ADR-106 §9); `None` otherwise.
    pub workflow: Option<WorkflowCronConfig>,
}

/// Prefix of a `workflow` cron's key in `crons.path`.
pub const WORKFLOW_KEY_PREFIX: &str = "workflow:";

/// Longest workflow name, as the workflows engine accepts it.
pub const MAX_WORKFLOW_NAME_LEN: usize = 128;

/// A `workflow` cron's settings, as written in `.temps.yaml`.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowCronConfig {
    pub workflow: String,
    pub input: Option<serde_json::Value>,
    pub concurrency_policy: temps_core::CronConcurrencyPolicy,
    pub starting_deadline_seconds: Option<u32>,
}

/// Prefix of a `job` cron's key in `crons.path`. An `http` path cannot
/// start with it, so the two kinds never collide.
pub const JOB_KEY_PREFIX: &str = "job:";

/// Longest `job` cron key stored in `crons.path`.
pub const MAX_JOB_KEY_LEN: usize = 200;

/// A `job` cron's run settings, as written in `.temps.yaml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobCronConfig {
    pub command: Vec<String>,
    pub concurrency_policy: temps_core::CronConcurrencyPolicy,
    pub starting_deadline_seconds: Option<u32>,
    pub retry_limit: u32,
    pub timeout_seconds: Option<u32>,
    pub ttl_seconds_after_finished: Option<u32>,
}

impl CronConfig {
    /// The service-layer form of one `.temps.yaml` cron entry. Refuses an
    /// entry that sets neither (or both) of `path` and `command`, an empty
    /// or NUL-carrying command, job-only fields on an `http` entry, and an
    /// `http` path that looks like a job key.
    pub fn from_repo(entry: &temps_core::CronJobConfig) -> Result<Self, CronConfigError> {
        let describe = || match (&entry.name, entry.path.is_empty()) {
            (Some(name), _) => format!("cron '{name}' (schedule '{}')", entry.schedule),
            (None, false) => format!("cron '{}' (schedule '{}')", entry.path, entry.schedule),
            (None, true) => format!("cron with schedule '{}'", entry.schedule),
        };
        if let Some(workflow) = &entry.workflow {
            return Self::workflow_from_repo(entry, workflow, describe());
        }
        if entry.input.is_some() {
            return Err(CronConfigError::ConfigError(format!(
                "{} sets `input`, which only applies to a workflow cron (one with `workflow`)",
                describe()
            )));
        }
        let Some(command) = &entry.command else {
            if entry.path.is_empty() {
                return Err(CronConfigError::ConfigError(format!(
                    "{} sets none of `path` (an HTTP cron), `command` (a job cron) or \
                     `workflow` (a workflow cron)",
                    describe()
                )));
            }
            let job_fields = entry.job_only_fields();
            if !job_fields.is_empty() {
                return Err(CronConfigError::ConfigError(format!(
                    "{} is an HTTP cron but sets {}, which only apply to a job cron \
                     (one with `command`)",
                    describe(),
                    job_fields.join(", ")
                )));
            }
            if let Some(prefix) = [JOB_KEY_PREFIX, WORKFLOW_KEY_PREFIX]
                .into_iter()
                .find(|prefix| entry.path.starts_with(prefix))
            {
                return Err(CronConfigError::ConfigError(format!(
                    "{}: an HTTP cron path cannot start with '{prefix}'",
                    describe()
                )));
            }
            // The path is appended to the address of the app's container on
            // every run, so a repository must not be able to make it name
            // another host.
            if let Err(error) = temps_core::request_path::validate_request_path(&entry.path) {
                return Err(CronConfigError::ConfigError(format!(
                    "{}: invalid HTTP cron path '{}': path {error}",
                    describe(),
                    entry.path.escape_debug()
                )));
            }
            return Ok(Self {
                path: entry.path.clone(),
                schedule: entry.schedule.clone(),
                job: None,
                workflow: None,
            });
        };
        if !entry.path.is_empty() {
            return Err(CronConfigError::ConfigError(format!(
                "{} sets both `path` and `command`; a cron is either an HTTP call or a job",
                describe()
            )));
        }
        if command.is_empty() || command.iter().all(|arg| arg.trim().is_empty()) {
            return Err(CronConfigError::ConfigError(format!(
                "{} has an empty `command`",
                describe()
            )));
        }
        if command.iter().any(|arg| arg.contains('\0')) {
            return Err(CronConfigError::ConfigError(format!(
                "{} has a `command` argument containing a NUL byte",
                describe()
            )));
        }
        let identity = match entry.name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => command.join(" "),
        };
        let mut key = format!("{JOB_KEY_PREFIX}{identity}");
        if key.len() > MAX_JOB_KEY_LEN {
            let mut end = MAX_JOB_KEY_LEN;
            while !key.is_char_boundary(end) {
                end -= 1;
            }
            key.truncate(end);
        }
        Ok(Self {
            path: key,
            schedule: entry.schedule.clone(),
            job: Some(JobCronConfig {
                command: command.clone(),
                concurrency_policy: entry.concurrency_policy.unwrap_or_default(),
                starting_deadline_seconds: entry.starting_deadline_seconds,
                retry_limit: entry.retry_limit.unwrap_or(0),
                timeout_seconds: entry.timeout_seconds,
                ttl_seconds_after_finished: entry.ttl_seconds_after_finished,
            }),
            workflow: None,
        })
    }

    fn workflow_from_repo(
        entry: &temps_core::CronJobConfig,
        workflow: &str,
        describe: String,
    ) -> Result<Self, CronConfigError> {
        let refuse =
            |reason: String| Err(CronConfigError::ConfigError(format!("{describe} {reason}")));
        if !entry.path.is_empty() || entry.command.is_some() {
            return refuse(
                "sets `workflow` with `path` or `command`; a cron is an HTTP call, a job or \
                 a workflow"
                    .into(),
            );
        }
        let run_fields = entry.run_only_fields();
        if !run_fields.is_empty() {
            return refuse(format!(
                "is a workflow cron but sets {}, which only apply to a job cron; a workflow \
                 retries its own steps",
                run_fields.join(", ")
            ));
        }
        let valid_name = !workflow.is_empty()
            && workflow.chars().count() <= MAX_WORKFLOW_NAME_LEN
            && workflow
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '/'));
        if !valid_name {
            return refuse(format!(
                "names workflow '{workflow}', which is not a valid workflow name: use 1-\
                 {MAX_WORKFLOW_NAME_LEN} letters, digits, '.', '_', '-', ':' or '/'"
            ));
        }
        let identity = match entry.name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => workflow.to_string(),
        };
        let mut key = format!("{WORKFLOW_KEY_PREFIX}{identity}");
        if key.len() > MAX_JOB_KEY_LEN {
            let mut end = MAX_JOB_KEY_LEN;
            while !key.is_char_boundary(end) {
                end -= 1;
            }
            key.truncate(end);
        }
        Ok(Self {
            path: key,
            schedule: entry.schedule.clone(),
            job: None,
            workflow: Some(WorkflowCronConfig {
                workflow: workflow.to_string(),
                input: entry.input.clone(),
                concurrency_policy: entry.concurrency_policy.unwrap_or_default(),
                starting_deadline_seconds: entry.starting_deadline_seconds,
            }),
        })
    }
}

/// Errors that can occur during cron configuration
#[derive(Debug, thiserror::Error)]
pub enum CronConfigError {
    #[error("Database error: {0}")]
    DatabaseError(String),

    #[error("Invalid cron schedule: {0}")]
    InvalidSchedule(String),

    #[error("Configuration error: {0}")]
    ConfigError(String),
}

/// No-op implementation of CronConfigService for when cron service is not available
pub struct NoOpCronConfigService;

#[async_trait]
impl CronConfigService for NoOpCronConfigService {
    async fn configure_crons(
        &self,
        _project_id: i32,
        _environment_id: i32,
        _cron_configs: Vec<CronConfig>,
    ) -> Result<(), CronConfigError> {
        // No-op: cron service not available
        warn!("Cron configuration skipped - no cron service available");
        Ok(())
    }
}

/// Job for configuring cron jobs from repository configuration
pub struct ConfigureCronsJob {
    job_id: String,
    download_job_id: String,
    deploy_container_job_id: String,
    project_id: i32,
    environment_id: i32,
    db: Arc<DbConnection>,
    cron_service: Arc<dyn CronConfigService>,
    log_id: Option<String>,
    log_service: Option<Arc<LogService>>,
}

impl std::fmt::Debug for ConfigureCronsJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigureCronsJob")
            .field("job_id", &self.job_id)
            .field("download_job_id", &self.download_job_id)
            .field("deploy_container_job_id", &self.deploy_container_job_id)
            .field("project_id", &self.project_id)
            .field("environment_id", &self.environment_id)
            .finish()
    }
}

impl ConfigureCronsJob {
    pub fn new(
        job_id: String,
        download_job_id: String,
        deploy_container_job_id: String,
        project_id: i32,
        environment_id: i32,
        db: Arc<DbConnection>,
        cron_service: Arc<dyn CronConfigService>,
    ) -> Self {
        Self {
            job_id,
            download_job_id,
            deploy_container_job_id,
            project_id,
            environment_id,
            db,
            cron_service,
            log_id: None,
            log_service: None,
        }
    }

    pub fn with_log_id(mut self, log_id: String) -> Self {
        self.log_id = Some(log_id);
        self
    }

    pub fn with_log_service(mut self, log_service: Arc<LogService>) -> Self {
        self.log_service = Some(log_service);
        self
    }

    /// Write log message to job-specific log file
    async fn log(&self, message: String) -> Result<(), WorkflowError> {
        // Detect log level from message content/emojis
        let level = Self::detect_log_level(&message);
        self.log_at(level, message).await
    }

    async fn log_at(&self, level: LogLevel, message: String) -> Result<(), WorkflowError> {
        if let (Some(ref log_id), Some(ref log_service)) = (&self.log_id, &self.log_service) {
            log_service
                .append_structured_log(log_id, level, message.clone())
                .await
                .map_err(|e| WorkflowError::Other(format!("Failed to write log: {}", e)))?;
        }
        Ok(())
    }

    /// Detect log level from message content
    fn detect_log_level(message: &str) -> LogLevel {
        if message.contains("✅") || message.contains("Complete") || message.contains("success") {
            LogLevel::Success
        } else if message.contains("❌")
            || message.contains("Failed")
            || message.contains("Error")
            || message.contains("error")
        {
            LogLevel::Error
        } else {
            LogLevel::Info
        }
    }

    /// Load and parse .temps.yaml configuration.
    ///
    /// A missing file is normal (nothing to configure). A file that exists but
    /// cannot be read or parsed is written to the deployment log as a warning
    /// naming the file and the cause, so the user learns that the configuration
    /// they wrote was not applied, and then fails this (non-required) job.
    async fn load_temps_config(
        &self,
        repo_dir: &Path,
        project: &projects::Model,
    ) -> Result<Option<TempsConfig>, WorkflowError> {
        match read_temps_yaml(repo_dir, &project.directory) {
            Ok(TempsYamlLookup::Missing { path }) => {
                self.log(format!(
                    "No .temps.yaml found at {:?}, skipping cron configuration",
                    path
                ))
                .await?;
                Ok(None)
            }
            Ok(TempsYamlLookup::Found {
                path,
                config,
                unknown_keys,
            }) => {
                self.log(format!("Found .temps.yaml at {:?}", path)).await?;
                // Reported here only, the one job that reads the file on
                // every deployment with a source tree. Never fails the job,
                // not even when the warning cannot be written: the parsed
                // configuration is still applied.
                for unknown in &unknown_keys {
                    if let Err(error) = self
                        .log_at(LogLevel::Warning, unknown_key_warning(unknown))
                        .await
                    {
                        tracing::warn!(
                            key = %unknown.key,
                            %error,
                            "could not write the .temps.yaml unknown-key warning to the \
                             deployment log"
                        );
                    }
                }
                Ok(Some(*config))
            }
            Err(error) => {
                self.log_at(
                    LogLevel::Warning,
                    format!(
                        "⚠ {error}. The cron configuration from .temps.yaml was NOT applied \
                         to this deployment; fix the file and deploy again"
                    ),
                )
                .await?;
                Err(WorkflowError::JobExecutionFailed(error.to_string()))
            }
        }
    }

    /// Configure cron jobs based on repository configuration
    async fn configure_crons(&self, repo_output: &RepositoryOutput) -> Result<(), WorkflowError> {
        self.log("Starting cron configuration".to_string()).await?;

        // Load project to get directory
        let project = projects::Entity::find_by_id(self.project_id)
            .one(self.db.as_ref())
            .await
            .map_err(|e| WorkflowError::Other(format!("Failed to load project: {}", e)))?
            .ok_or_else(|| {
                WorkflowError::Other(format!("Project {} not found", self.project_id))
            })?;

        // Load .temps.yaml configuration
        let config = match self
            .load_temps_config(&repo_output.repo_dir, &project)
            .await?
        {
            Some(config) => config,
            None => {
                self.log("No cron configuration needed".to_string()).await?;
                return Ok(());
            }
        };

        // Check if config has cron jobs
        if !config.has_crons() {
            self.log("No cron jobs defined in .temps.yaml".to_string())
                .await?;
            return Ok(());
        }

        let cron_jobs = config.cron_jobs();
        self.log(format!(
            "Found {} cron job(s) to configure",
            cron_jobs.len()
        ))
        .await?;

        // Convert to service layer format. One invalid entry fails the
        // whole step, as an invalid schedule already does, so the crons
        // never end up half-configured.
        let cron_configs = match cron_jobs
            .iter()
            .map(|job| CronConfig::from_repo(job))
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(configs) => configs,
            Err(e) => {
                let error_msg = format!("❌ Failed to configure cron jobs: {}", e);
                self.log(error_msg.clone()).await?;
                return Err(WorkflowError::JobExecutionFailed(error_msg));
            }
        };

        // Configure crons via service
        match self
            .cron_service
            .configure_crons(self.project_id, self.environment_id, cron_configs)
            .await
        {
            Ok(()) => {
                self.log("✅ Cron configuration completed successfully".to_string())
                    .await?;
            }
            Err(e) => {
                let error_msg = format!("❌ Failed to configure cron jobs: {}", e);
                self.log(error_msg.clone()).await?;
                return Err(WorkflowError::JobExecutionFailed(error_msg));
            }
        }

        Ok(())
    }
}

#[async_trait]
impl WorkflowTask for ConfigureCronsJob {
    fn job_id(&self) -> &str {
        &self.job_id
    }

    fn name(&self) -> &str {
        "Configure Crons"
    }

    fn description(&self) -> &str {
        "Configures scheduled cron jobs from repository configuration"
    }

    fn depends_on(&self) -> Vec<String> {
        // Depend on deploy_container to ensure deployment is complete before configuring crons
        // We still need download_job_id to access repository outputs in execute()
        vec![self.deploy_container_job_id.clone()]
    }

    async fn execute(&self, context: WorkflowContext) -> Result<JobResult, WorkflowError> {
        // Get typed output from the download job
        let repo_output = RepositoryOutput::from_context(&context, &self.download_job_id)?;

        // Configure cron jobs
        self.configure_crons(&repo_output).await?;

        Ok(JobResult::success(context))
    }

    async fn validate_prerequisites(&self, context: &WorkflowContext) -> Result<(), WorkflowError> {
        // Verify that the download job output is available
        RepositoryOutput::from_context(context, &self.download_job_id)?;

        Ok(())
    }

    async fn cleanup(&self, _context: &WorkflowContext) -> Result<(), WorkflowError> {
        // No cleanup needed for cron configuration
        Ok(())
    }
}

/// Builder for ConfigureCronsJob
pub struct ConfigureCronsJobBuilder {
    job_id: Option<String>,
    download_job_id: Option<String>,
    deploy_container_job_id: Option<String>,
    project_id: Option<i32>,
    environment_id: Option<i32>,
    log_id: Option<String>,
    log_service: Option<Arc<LogService>>,
}

impl ConfigureCronsJobBuilder {
    pub fn new() -> Self {
        Self {
            job_id: None,
            download_job_id: None,
            deploy_container_job_id: None,
            project_id: None,
            environment_id: None,
            log_id: None,
            log_service: None,
        }
    }

    pub fn job_id(mut self, job_id: String) -> Self {
        self.job_id = Some(job_id);
        self
    }

    pub fn download_job_id(mut self, download_job_id: String) -> Self {
        self.download_job_id = Some(download_job_id);
        self
    }

    pub fn deploy_container_job_id(mut self, deploy_container_job_id: String) -> Self {
        self.deploy_container_job_id = Some(deploy_container_job_id);
        self
    }

    pub fn project_id(mut self, project_id: i32) -> Self {
        self.project_id = Some(project_id);
        self
    }

    pub fn environment_id(mut self, environment_id: i32) -> Self {
        self.environment_id = Some(environment_id);
        self
    }

    pub fn log_id(mut self, log_id: String) -> Self {
        self.log_id = Some(log_id);
        self
    }

    pub fn log_service(mut self, log_service: Arc<LogService>) -> Self {
        self.log_service = Some(log_service);
        self
    }

    pub fn build(
        self,
        db: Arc<DbConnection>,
        cron_service: Arc<dyn CronConfigService>,
    ) -> Result<ConfigureCronsJob, WorkflowError> {
        let job_id = self.job_id.unwrap_or_else(|| "configure_crons".to_string());
        let download_job_id = self.download_job_id.ok_or_else(|| {
            WorkflowError::JobValidationFailed("download_job_id is required".to_string())
        })?;
        let deploy_container_job_id = self.deploy_container_job_id.ok_or_else(|| {
            WorkflowError::JobValidationFailed("deploy_container_job_id is required".to_string())
        })?;
        let project_id = self.project_id.ok_or_else(|| {
            WorkflowError::JobValidationFailed("project_id is required".to_string())
        })?;
        let environment_id = self.environment_id.ok_or_else(|| {
            WorkflowError::JobValidationFailed("environment_id is required".to_string())
        })?;

        let mut job = ConfigureCronsJob::new(
            job_id,
            download_job_id,
            deploy_container_job_id,
            project_id,
            environment_id,
            db,
            cron_service,
        );

        if let Some(log_id) = self.log_id {
            job = job.with_log_id(log_id);
        }
        if let Some(log_service) = self.log_service {
            job = job.with_log_service(log_service);
        }

        Ok(job)
    }
}

impl Default for ConfigureCronsJobBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// The deployment-log warning for a top-level `.temps.yaml` key that no
/// setting reads.
fn unknown_key_warning(unknown: &temps_core::UnknownConfigKey) -> String {
    format!(
        "⚠ .temps.yaml: {unknown}. Nothing under it was applied; the deployment \
         continues"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    // Mock CronConfigService for testing
    struct MockCronConfigService {
        should_fail: bool,
        captured_configs: Arc<std::sync::Mutex<Vec<CronConfig>>>,
    }

    impl MockCronConfigService {
        fn new() -> Self {
            Self {
                should_fail: false,
                captured_configs: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }

        fn with_failure() -> Self {
            Self {
                should_fail: true,
                captured_configs: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }

        fn get_captured_configs(&self) -> Vec<CronConfig> {
            self.captured_configs.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl CronConfigService for MockCronConfigService {
        async fn configure_crons(
            &self,
            _project_id: i32,
            _environment_id: i32,
            cron_configs: Vec<CronConfig>,
        ) -> Result<(), CronConfigError> {
            if self.should_fail {
                return Err(CronConfigError::ConfigError("Mock failure".to_string()));
            }
            self.captured_configs.lock().unwrap().extend(cron_configs);
            Ok(())
        }
    }

    // ── Uploaded (Drop) bundle: the tree has no git checkout ──────────────

    use crate::jobs::temps_yaml::test_support::uploaded_source_project;
    use sea_orm::{DatabaseBackend, MockDatabase};

    /// A job wired like the planner wires it for an uploaded source, over a
    /// mock database that knows only the Drop project.
    fn drop_job(
        cron_service: Arc<dyn CronConfigService>,
        log_service: Arc<LogService>,
    ) -> ConfigureCronsJob {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![uploaded_source_project(7)]])
            .into_connection();
        ConfigureCronsJob::new(
            "configure_crons".to_string(),
            "prepare_source_bundle".to_string(),
            "mark_deployment_complete".to_string(),
            7,
            3,
            Arc::new(db),
            cron_service,
        )
        .with_log_id("deployment-9-job-configure_crons.log".to_string())
        .with_log_service(log_service)
    }

    fn bundle_output(dir: &std::path::Path) -> RepositoryOutput {
        RepositoryOutput {
            repo_dir: dir.to_path_buf(),
            checkout_ref: "uploaded-source".to_string(),
            repo_owner: "drop".to_string(),
            repo_name: "drop-app".to_string(),
        }
    }

    async fn job_log(log_service: &LogService) -> Vec<temps_deployment_logs::LogEntry> {
        log_service
            .get_structured_logs("deployment-9-job-configure_crons.log")
            .await
            .expect("the job wrote its log")
    }

    #[tokio::test]
    async fn a_temps_yaml_in_an_uploaded_bundle_configures_its_crons() {
        let bundle = tempfile::tempdir().expect("bundle");
        std::fs::write(bundle.path().join("index.html"), "<!doctype html>").unwrap();
        std::fs::write(
            bundle.path().join(".temps.yaml"),
            "cron:\n  - path: /api/tick\n    schedule: \"*/10 * * * *\"\n",
        )
        .unwrap();
        let logs = tempfile::tempdir().expect("logs");
        let log_service = Arc::new(LogService::new(logs.path().to_path_buf()));
        let cron_service = Arc::new(MockCronConfigService::new());
        let job = drop_job(cron_service.clone(), log_service.clone());

        job.configure_crons(&bundle_output(bundle.path()))
            .await
            .expect("crons are configured from the bundle");

        let configured = cron_service.get_captured_configs();
        assert_eq!(configured.len(), 1);
        assert_eq!(configured[0].path, "/api/tick");
        assert_eq!(configured[0].schedule, "*/10 * * * *");
        let entries = job_log(&log_service).await;
        assert!(entries
            .iter()
            .any(|e| e.message.starts_with("Found .temps.yaml")));
        assert!(entries.iter().all(|e| e.level != LogLevel::Warning));
    }

    /// The reported failure: `crons:` instead of `cron:` deployed without a
    /// word and no cron ever ran. The deploy still succeeds, and its log
    /// says which key was ignored and what it probably meant.
    #[tokio::test]
    async fn a_misspelt_cron_key_is_a_warning_naming_the_key_it_meant() {
        let bundle = tempfile::tempdir().expect("bundle");
        std::fs::write(
            bundle.path().join(".temps.yaml"),
            "crons:\n  - path: /api/tick\n    schedule: \"*/10 * * * *\"\n",
        )
        .unwrap();
        let logs = tempfile::tempdir().expect("logs");
        let log_service = Arc::new(LogService::new(logs.path().to_path_buf()));
        let cron_service = Arc::new(MockCronConfigService::new());
        let job = drop_job(cron_service.clone(), log_service.clone());

        job.configure_crons(&bundle_output(bundle.path()))
            .await
            .expect("an unknown key never fails the deploy");

        assert!(cron_service.get_captured_configs().is_empty());
        let entries = job_log(&log_service).await;
        let warning = entries
            .iter()
            .find(|e| e.level == LogLevel::Warning)
            .expect("the deployment log carries a warning");
        assert!(
            warning.message.contains("`crons`")
                && warning.message.contains("(did you mean `cron`?)"),
            "{}",
            warning.message
        );
    }

    #[tokio::test]
    async fn a_bundle_without_temps_yaml_is_not_an_error_or_a_warning() {
        let bundle = tempfile::tempdir().expect("bundle");
        std::fs::write(bundle.path().join("index.html"), "<!doctype html>").unwrap();
        let logs = tempfile::tempdir().expect("logs");
        let log_service = Arc::new(LogService::new(logs.path().to_path_buf()));
        let cron_service = Arc::new(MockCronConfigService::new());
        let job = drop_job(cron_service.clone(), log_service.clone());

        job.configure_crons(&bundle_output(bundle.path()))
            .await
            .expect("an absent file is normal");

        assert!(cron_service.get_captured_configs().is_empty());
        let entries = job_log(&log_service).await;
        assert!(entries
            .iter()
            .any(|e| e.message.starts_with("No .temps.yaml found")));
        assert!(entries.iter().all(|e| e.level != LogLevel::Warning));
    }

    #[tokio::test]
    async fn an_unparsable_temps_yaml_in_a_bundle_is_a_logged_warning() {
        let bundle = tempfile::tempdir().expect("bundle");
        std::fs::write(
            bundle.path().join(".temps.yaml"),
            "cron:\n  - path: /api/tick\n    schedule: [unclosed\n",
        )
        .unwrap();
        let logs = tempfile::tempdir().expect("logs");
        let log_service = Arc::new(LogService::new(logs.path().to_path_buf()));
        let cron_service = Arc::new(MockCronConfigService::new());
        let job = drop_job(cron_service.clone(), log_service.clone());

        let error = job
            .configure_crons(&bundle_output(bundle.path()))
            .await
            .expect_err("a broken file must not be silently ignored");

        assert!(
            error.to_string().contains("Cannot parse .temps.yaml"),
            "{error}"
        );
        assert!(cron_service.get_captured_configs().is_empty());
        let entries = job_log(&log_service).await;
        let warning = entries
            .iter()
            .find(|e| e.level == LogLevel::Warning)
            .expect("the deployment log carries a warning");
        assert!(
            warning.message.contains(".temps.yaml"),
            "{}",
            warning.message
        );
        assert!(
            warning.message.contains("NOT applied"),
            "{}",
            warning.message
        );
    }

    #[tokio::test]
    async fn an_unreadable_temps_yaml_in_a_bundle_is_a_logged_warning() {
        let bundle = tempfile::tempdir().expect("bundle");
        // A directory where the file should be: present, but not readable.
        std::fs::create_dir(bundle.path().join(".temps.yaml")).unwrap();
        let logs = tempfile::tempdir().expect("logs");
        let log_service = Arc::new(LogService::new(logs.path().to_path_buf()));
        let job = drop_job(Arc::new(MockCronConfigService::new()), log_service.clone());

        assert!(job
            .configure_crons(&bundle_output(bundle.path()))
            .await
            .is_err());

        let entries = job_log(&log_service).await;
        assert!(
            entries
                .iter()
                .any(|e| e.level == LogLevel::Warning
                    && e.message.contains("Cannot read .temps.yaml"))
        );
    }

    #[test]
    fn test_parse_temps_config() {
        let yaml = r#"
cron:
  - path: /api/cron/cleanup
    schedule: "0 0 * * *"
  - path: /api/cron/reports
    schedule: "0 9 * * 1"
"#;

        let config = TempsConfig::from_yaml(yaml).unwrap();
        assert!(config.has_crons());

        let crons = config.cron_jobs();
        assert_eq!(crons.len(), 2);
        assert_eq!(crons[0].path, "/api/cron/cleanup");
        assert_eq!(crons[0].schedule, "0 0 * * *");
        assert_eq!(crons[1].path, "/api/cron/reports");
        assert_eq!(crons[1].schedule, "0 9 * * 1");
    }

    #[test]
    fn test_parse_temps_config_no_crons() {
        let yaml = r#"
# No cron configuration
"#;

        let config = TempsConfig::from_yaml(yaml).unwrap();
        assert!(!config.has_crons());
    }

    #[test]
    fn test_parse_temps_config_empty_crons() {
        let yaml = r#"
cron: []
"#;

        let config = TempsConfig::from_yaml(yaml).unwrap();
        assert!(!config.has_crons());
        assert_eq!(config.cron_jobs().len(), 0);
    }

    #[test]
    fn test_parse_temps_config_with_names() {
        let yaml = r#"
cron:
  - path: /api/cron/cleanup
    schedule: "0 0 * * *"
    name: "Daily Cleanup"
  - path: /api/cron/backup
    schedule: "0 2 * * *"
    name: "Nightly Backup"
"#;

        let config = TempsConfig::from_yaml(yaml).unwrap();
        assert!(config.has_crons());

        let crons = config.cron_jobs();
        assert_eq!(crons.len(), 2);
        assert_eq!(crons[0].name.as_deref(), Some("Daily Cleanup"));
        assert_eq!(crons[1].name.as_deref(), Some("Nightly Backup"));
    }

    #[test]
    fn test_parse_temps_config_mixed_with_other_sections() {
        let yaml = r#"
cron:
  - path: /api/cron/task
    schedule: "*/5 * * * *"

build:
  dockerfile: Dockerfile
  context: .

env:
  NODE_ENV: production
"#;

        let config = TempsConfig::from_yaml(yaml).unwrap();
        assert!(config.has_crons());
        assert!(config.has_build_config());
        assert!(config.env.is_some());

        let crons = config.cron_jobs();
        assert_eq!(crons.len(), 1);
        assert_eq!(crons[0].path, "/api/cron/task");
    }

    #[test]
    fn test_cron_config_conversion() {
        let yaml = r#"
cron:
  - path: /api/health
    schedule: "*/1 * * * *"
  - path: /api/cleanup
    schedule: "0 0 * * *"
  - path: /api/reports
    schedule: "0 9 * * 1"
"#;

        let config = TempsConfig::from_yaml(yaml).unwrap();
        let cron_jobs = config.cron_jobs();

        // Convert to CronConfig format
        let cron_configs: Vec<CronConfig> = cron_jobs
            .iter()
            .map(|job| CronConfig {
                workflow: None,
                path: job.path.clone(),
                schedule: job.schedule.clone(),
                job: None,
            })
            .collect();

        assert_eq!(cron_configs.len(), 3);
        assert_eq!(cron_configs[0].path, "/api/health");
        assert_eq!(cron_configs[0].schedule, "*/1 * * * *");
        assert_eq!(cron_configs[1].path, "/api/cleanup");
        assert_eq!(cron_configs[1].schedule, "0 0 * * *");
        assert_eq!(cron_configs[2].path, "/api/reports");
        assert_eq!(cron_configs[2].schedule, "0 9 * * 1");
    }

    fn repo_entries(yaml: &str) -> Vec<temps_core::CronJobConfig> {
        TempsConfig::from_yaml(yaml)
            .unwrap()
            .cron_jobs()
            .into_iter()
            .cloned()
            .collect()
    }

    #[test]
    fn from_repo_keeps_http_entries_as_they_were() {
        let entries = repo_entries(
            r#"
cron:
  - path: /api/cleanup
    schedule: "0 0 * * *"
    name: Cleanup
"#,
        );
        let config = CronConfig::from_repo(&entries[0]).unwrap();
        assert_eq!(config.path, "/api/cleanup");
        assert_eq!(config.schedule, "0 0 * * *");
        assert!(config.job.is_none());
    }

    #[test]
    fn from_repo_keys_a_job_by_name_and_applies_cronjob_defaults() {
        let entries = repo_entries(
            r#"
cron:
  - name: nightly-report
    command: ["bin/report", "--yesterday"]
    schedule: "0 3 * * *"
  - command: ["bin/sweep"]
    schedule: "0 4 * * *"
    concurrency_policy: allow
    retry_limit: 3
"#,
        );
        let named = CronConfig::from_repo(&entries[0]).unwrap();
        assert_eq!(named.path, "job:nightly-report");
        let job = named.job.unwrap();
        assert_eq!(job.command, vec!["bin/report", "--yesterday"]);
        assert_eq!(
            job.concurrency_policy,
            temps_core::CronConcurrencyPolicy::Forbid
        );
        assert_eq!(job.retry_limit, 0);
        assert_eq!(job.starting_deadline_seconds, None);
        assert_eq!(job.timeout_seconds, None);

        let unnamed = CronConfig::from_repo(&entries[1]).unwrap();
        assert_eq!(unnamed.path, "job:bin/sweep");
        let job = unnamed.job.unwrap();
        assert_eq!(
            job.concurrency_policy,
            temps_core::CronConcurrencyPolicy::Allow
        );
        assert_eq!(job.retry_limit, 3);
    }

    #[test]
    fn from_repo_bounds_a_long_job_key() {
        let entry = temps_core::CronJobConfig {
            schedule: "0 3 * * *".into(),
            command: Some(vec!["é".repeat(300)]),
            ..Default::default()
        };
        let config = CronConfig::from_repo(&entry).unwrap();
        assert!(config.path.len() <= MAX_JOB_KEY_LEN);
        assert!(config.path.starts_with(JOB_KEY_PREFIX));
    }

    #[test]
    fn from_repo_keys_a_workflow_cron_and_keeps_its_input() {
        let entry = temps_core::CronJobConfig {
            schedule: "0 8 * * 1".into(),
            workflow: Some("send-digest".into()),
            input: Some(serde_json::json!({ "period": "weekly" })),
            starting_deadline_seconds: Some(600),
            ..Default::default()
        };
        let config = CronConfig::from_repo(&entry).unwrap();
        assert_eq!(config.path, "workflow:send-digest");
        assert!(config.job.is_none());
        assert_eq!(
            config.workflow,
            Some(WorkflowCronConfig {
                workflow: "send-digest".into(),
                input: Some(serde_json::json!({ "period": "weekly" })),
                concurrency_policy: temps_core::CronConcurrencyPolicy::Forbid,
                starting_deadline_seconds: Some(600),
            })
        );
        // A name keys it, so one workflow can have several schedules.
        let named = CronConfig::from_repo(&temps_core::CronJobConfig {
            name: Some("digest-daily".into()),
            ..entry.clone()
        })
        .unwrap();
        assert_eq!(named.path, "workflow:digest-daily");

        let refused = |entry: temps_core::CronJobConfig, expected: &str| {
            let error = CronConfig::from_repo(&entry).unwrap_err().to_string();
            assert!(
                error.contains(expected),
                "expected '{expected}' in '{error}'"
            );
        };
        refused(
            temps_core::CronJobConfig {
                path: "/api/x".into(),
                ..entry.clone()
            },
            "with `path` or `command`",
        );
        refused(
            temps_core::CronJobConfig {
                retry_limit: Some(2),
                timeout_seconds: Some(5),
                ..entry.clone()
            },
            "retry_limit, timeout_seconds",
        );
        refused(
            temps_core::CronJobConfig {
                workflow: Some("bad name".into()),
                ..entry.clone()
            },
            "not a valid workflow name",
        );
        refused(
            temps_core::CronJobConfig {
                workflow: None,
                path: "/api/x".into(),
                ..entry.clone()
            },
            "only applies to a workflow cron",
        );
        refused(
            temps_core::CronJobConfig {
                path: "workflow:send-digest".into(),
                schedule: "0 8 * * 1".into(),
                ..Default::default()
            },
            "cannot start with 'workflow:'",
        );
    }

    #[test]
    fn from_repo_refuses_an_http_path_that_names_another_host() {
        let http = |path: &str| temps_core::CronJobConfig {
            path: path.to_string(),
            schedule: "0 3 * * *".into(),
            ..Default::default()
        };
        for path in [
            "@10.0.0.5:8500/v1/agent/self",
            "//10.0.0.5:8500/x",
            "x",
            "api/cron",
            "/x@10.0.0.5",
            "/go?to=http://10.0.0.5/",
            "/a\nb",
            "/a\0b",
            "/a\\b",
        ] {
            let error = CronConfig::from_repo(&http(path))
                .expect_err(path)
                .to_string();
            assert!(error.contains("invalid HTTP cron path"), "{path}: {error}");
        }
        // Ordinary paths, with a query string, still pass.
        for path in ["/", "/api/cron/report", "/api/run?job=nightly"] {
            assert_eq!(CronConfig::from_repo(&http(path)).unwrap().path, path);
        }
    }

    #[test]
    fn from_repo_refuses_ambiguous_or_misplaced_fields() {
        let refused = |entry: temps_core::CronJobConfig, expected: &str| {
            let error = CronConfig::from_repo(&entry).unwrap_err().to_string();
            assert!(
                error.contains(expected),
                "expected '{expected}' in '{error}'"
            );
        };
        refused(
            temps_core::CronJobConfig {
                schedule: "0 3 * * *".into(),
                ..Default::default()
            },
            "sets none of `path`",
        );
        refused(
            temps_core::CronJobConfig {
                path: "/api/x".into(),
                schedule: "0 3 * * *".into(),
                command: Some(vec!["true".into()]),
                ..Default::default()
            },
            "both `path` and `command`",
        );
        refused(
            temps_core::CronJobConfig {
                path: "/api/x".into(),
                schedule: "0 3 * * *".into(),
                retry_limit: Some(2),
                timeout_seconds: Some(5),
                ..Default::default()
            },
            "retry_limit, timeout_seconds, which only apply to a job cron",
        );
        refused(
            temps_core::CronJobConfig {
                path: "job:x".into(),
                schedule: "0 3 * * *".into(),
                ..Default::default()
            },
            "cannot start with 'job:'",
        );
        refused(
            temps_core::CronJobConfig {
                schedule: "0 3 * * *".into(),
                command: Some(vec![" ".into()]),
                ..Default::default()
            },
            "empty `command`",
        );
        refused(
            temps_core::CronJobConfig {
                schedule: "0 3 * * *".into(),
                command: Some(vec!["a\0b".into()]),
                ..Default::default()
            },
            "NUL byte",
        );
    }

    #[test]
    fn test_noop_cron_service() {
        let service = NoOpCronConfigService;
        let configs = vec![CronConfig {
            workflow: None,
            path: "/test".to_string(),
            schedule: "* * * * *".to_string(),
            job: None,
        }];

        // Should succeed without doing anything
        let result = tokio_test::block_on(service.configure_crons(1, 1, configs));
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_mock_cron_service_success() {
        let service = MockCronConfigService::new();
        let configs = vec![
            CronConfig {
                workflow: None,
                path: "/api/cron/task1".to_string(),
                schedule: "0 0 * * *".to_string(),
                job: None,
            },
            CronConfig {
                workflow: None,
                path: "/api/cron/task2".to_string(),
                schedule: "0 12 * * *".to_string(),
                job: None,
            },
        ];

        let result = service.configure_crons(1, 1, configs).await;
        assert!(result.is_ok());

        let captured = service.get_captured_configs();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0].path, "/api/cron/task1");
        assert_eq!(captured[1].path, "/api/cron/task2");
    }

    #[tokio::test]
    async fn test_mock_cron_service_failure() {
        let service = MockCronConfigService::with_failure();
        let configs = vec![CronConfig {
            workflow: None,
            path: "/api/cron/task".to_string(),
            schedule: "0 0 * * *".to_string(),
            job: None,
        }];

        let result = service.configure_crons(1, 1, configs).await;
        assert!(result.is_err());

        match result {
            Err(CronConfigError::ConfigError(msg)) => {
                assert_eq!(msg, "Mock failure");
            }
            _ => panic!("Expected ConfigError"),
        }
    }

    #[test]
    fn test_cron_config_builder() {
        let builder = ConfigureCronsJobBuilder::new()
            .job_id("test_job".to_string())
            .download_job_id("download".to_string())
            .project_id(1)
            .environment_id(2)
            .log_id("test_log".to_string());

        // Verify builder fields are set (can't access private fields, but can verify build works)
        // This would require a mock DB and service to fully test
        assert_eq!(builder.job_id, Some("test_job".to_string()));
        assert_eq!(builder.download_job_id, Some("download".to_string()));
        assert_eq!(builder.project_id, Some(1));
        assert_eq!(builder.environment_id, Some(2));
        assert_eq!(builder.log_id, Some("test_log".to_string()));
    }

    #[test]
    fn test_cron_config_builder_defaults() {
        let builder = ConfigureCronsJobBuilder::default();
        assert!(builder.job_id.is_none());
        assert!(builder.download_job_id.is_none());
        assert!(builder.project_id.is_none());
        assert!(builder.environment_id.is_none());
    }

    #[test]
    fn test_cron_config_error_display() {
        let err = CronConfigError::DatabaseError("Connection failed".to_string());
        assert_eq!(err.to_string(), "Database error: Connection failed");

        let err = CronConfigError::InvalidSchedule("Bad format".to_string());
        assert_eq!(err.to_string(), "Invalid cron schedule: Bad format");

        let err = CronConfigError::ConfigError("Missing field".to_string());
        assert_eq!(err.to_string(), "Configuration error: Missing field");
    }

    #[test]
    fn test_parse_invalid_yaml() {
        let yaml = r#"
cron:
  - path: /test
    schedule: "0 0 * * *"
    invalid_field_that_breaks_parsing: [[[
"#;

        let result = TempsConfig::from_yaml(yaml);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_malformed_yaml() {
        let yaml = r#"
cron:
  - path
    schedule
"#;

        let result = TempsConfig::from_yaml(yaml);
        assert!(result.is_err());
    }

    #[test]
    fn test_empty_cron_config_vec() {
        let yaml = r#"
cron: []
"#;
        let config = TempsConfig::from_yaml(yaml).unwrap();

        // Should handle empty cron array gracefully
        let cron_jobs = config.cron_jobs();
        assert_eq!(cron_jobs.len(), 0);

        let cron_configs: Vec<CronConfig> = cron_jobs
            .iter()
            .map(|job| CronConfig {
                workflow: None,
                path: job.path.clone(),
                schedule: job.schedule.clone(),
                job: None,
            })
            .collect();

        assert_eq!(cron_configs.len(), 0);
    }

    #[test]
    fn test_single_cron_job() {
        let yaml = r#"
cron:
  - path: /api/single
    schedule: "0 0 * * *"
"#;

        let config = TempsConfig::from_yaml(yaml).unwrap();
        assert!(config.has_crons());

        let crons = config.cron_jobs();
        assert_eq!(crons.len(), 1);
        assert_eq!(crons[0].path, "/api/single");
        assert_eq!(crons[0].schedule, "0 0 * * *");
    }

    #[test]
    fn test_complex_cron_schedules() {
        let yaml = r#"
cron:
  - path: /api/every-minute
    schedule: "* * * * *"
  - path: /api/every-hour
    schedule: "0 * * * *"
  - path: /api/daily-midnight
    schedule: "0 0 * * *"
  - path: /api/weekly-monday
    schedule: "0 0 * * 1"
  - path: /api/monthly-first
    schedule: "0 0 1 * *"
  - path: /api/complex
    schedule: "*/15 9-17 * * 1-5"
"#;

        let config = TempsConfig::from_yaml(yaml).unwrap();
        let crons = config.cron_jobs();

        assert_eq!(crons.len(), 6);
        assert_eq!(crons[0].schedule, "* * * * *");
        assert_eq!(crons[1].schedule, "0 * * * *");
        assert_eq!(crons[2].schedule, "0 0 * * *");
        assert_eq!(crons[3].schedule, "0 0 * * 1");
        assert_eq!(crons[4].schedule, "0 0 1 * *");
        assert_eq!(crons[5].schedule, "*/15 9-17 * * 1-5");
    }
}
