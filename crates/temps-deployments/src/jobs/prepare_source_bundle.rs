// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Prepare an uploaded source archive for the normal preset build pipeline.

use crate::scratch::{DeploymentScratchRoot, ScratchSlot};
use crate::workflow::JobResult;
use crate::workflow::WorkflowContext;
use crate::workflow::WorkflowError;
use crate::workflow::WorkflowTask;
use async_trait::async_trait;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use temps_core::drop_entries::{classify_drop_entry, DropEntryDisposition, DropSkipReport};
use temps_deployment_logs::{LogLevel, LogService};

/// Entry name for diagnostics. This is the decoded name that `enclosed_name`
/// and the classifier operate on (legacy CP437 names included), so an error
/// names the same path the archive actually contains. `ZipFile::name` is
/// fallible since zip 9; only on a real decode error fall back to a lossy
/// rendering of the raw bytes.
fn entry_display_name<R: Read + ?Sized>(entry: &zip::read::ZipFile<'_, R>) -> String {
    match entry.name() {
        Ok(name) => name.into_owned(),
        Err(_) => String::from_utf8_lossy(entry.name_raw()).into_owned(),
    }
}

pub struct PrepareSourceBundleJob {
    job_id: String,
    archive_path: PathBuf,
    project_slug: String,
    scratch_root: DeploymentScratchRoot,
    /// Holds the extracted source until the workflow ends.
    scratch: ScratchSlot,
    log_service: Option<Arc<LogService>>,
    log_id: Option<String>,
}

impl std::fmt::Debug for PrepareSourceBundleJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrepareSourceBundleJob")
            .field("job_id", &self.job_id)
            .field("archive_path", &self.archive_path)
            .field("project_slug", &self.project_slug)
            .field("scratch_root", &self.scratch_root)
            .field("log_id", &self.log_id)
            .finish_non_exhaustive()
    }
}

impl PrepareSourceBundleJob {
    pub fn new(
        job_id: String,
        archive_path: PathBuf,
        project_slug: String,
        scratch_root: DeploymentScratchRoot,
    ) -> Self {
        Self {
            job_id,
            archive_path,
            project_slug,
            scratch_root,
            scratch: ScratchSlot::default(),
            log_service: None,
            log_id: None,
        }
    }

    /// Write this job's lines to its deployment log, as the other jobs do.
    pub fn with_log_service(mut self, log_service: Arc<LogService>, log_id: String) -> Self {
        self.log_service = Some(log_service);
        self.log_id = Some(log_id);
        self
    }

    async fn log(
        &self,
        context: &WorkflowContext,
        level: LogLevel,
        message: String,
    ) -> Result<(), WorkflowError> {
        if let (Some(log_service), Some(log_id)) = (&self.log_service, &self.log_id) {
            log_service
                .append_structured_log(log_id, level, message.clone())
                .await
                .map_err(|e| {
                    WorkflowError::Other(format!(
                        "Failed to write log for job {}: {e}",
                        self.job_id
                    ))
                })?;
        }
        context.log(message).await
    }

    fn validate_path(path: &Path) -> Result<(), WorkflowError> {
        if path.is_absolute()
            || path.components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err(WorkflowError::InvalidArchiveEntry {
                path: path.display().to_string(),
                reason: "its path resolves outside the archive root; use paths relative to the archive root".to_string(),
            });
        }
        Ok(())
    }

    /// Extract the kept entries of a Drop archive into `target`.
    ///
    /// Applies the same rule as the upload inspection
    /// ([`temps_core::drop_entries`]): version control, installed
    /// dependencies, environment files and OS metadata are left out and
    /// reported; private keys and credentials refuse the archive. Returns the
    /// number of files written and what was left out.
    fn extract_archive(
        archive_path: &Path,
        target: &Path,
    ) -> Result<(u32, DropSkipReport), WorkflowError> {
        const MAX_ENTRIES: u32 = 20_000;
        const MAX_ENTRY_BYTES: u64 = 500 * 1024 * 1024;
        const MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

        let mut file = fs::File::open(archive_path).map_err(WorkflowError::IoError)?;
        temps_core::archive_security::validate_zip_metadata(&mut file).map_err(|error| {
            WorkflowError::JobExecutionFailed(format!("Unsafe source ZIP metadata: {error}"))
        })?;
        let mut archive = zip::ZipArchive::new(file).map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to open source archive '{}': {error}",
                archive_path.display()
            ))
        })?;
        let mut entry_count = 0u32;
        let mut file_count = 0u32;
        let mut total = 0u64;
        let mut written_total = 0u64;
        let mut skipped = DropSkipReport::default();
        for index in 0..archive.len() {
            entry_count = entry_count.saturating_add(1);
            if entry_count > MAX_ENTRIES {
                return Err(WorkflowError::JobExecutionFailed(
                    "Source archive exceeds the 20,000 entry extraction limit".to_string(),
                ));
            }
            let mut entry = archive.by_index(index).map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to read ZIP entry {index}: {error}"
                ))
            })?;
            let enclosed =
                entry
                    .enclosed_name()
                    .ok_or_else(|| WorkflowError::InvalidArchiveEntry {
                        path: entry_display_name(&entry),
                        reason: "its path resolves outside the archive root; use paths relative to the archive root".to_string(),
                    })?;
            Self::validate_path(&enclosed)?;
            match classify_drop_entry(&enclosed) {
                DropEntryDisposition::Keep => {}
                DropEntryDisposition::Skip {
                    reason,
                    reported_path,
                } => {
                    if !entry.is_dir() {
                        skipped.record(reason, reported_path);
                    }
                    continue;
                }
                DropEntryDisposition::Refuse { reason } => {
                    return Err(WorkflowError::InvalidArchiveEntry {
                        path: entry_display_name(&entry),
                        reason: format!(
                            "{reason}; Drop never accepts private keys or credentials, remove \
                             it from the archive"
                        ),
                    });
                }
            }
            if entry
                .unix_mode()
                .is_some_and(|mode| mode & 0o170000 == 0o120000)
            {
                return Err(WorkflowError::InvalidArchiveEntry {
                    path: entry_display_name(&entry),
                    reason: "symbolic links are not allowed; replace the link with the file or directory it points to".to_string(),
                });
            }
            if entry.is_dir() {
                fs::create_dir_all(target.join(&enclosed)).map_err(WorkflowError::IoError)?;
                continue;
            }
            file_count = file_count.saturating_add(1);
            total = total.saturating_add(entry.size());
            if entry.size() > MAX_ENTRY_BYTES || total > MAX_TOTAL_BYTES {
                return Err(WorkflowError::JobExecutionFailed(
                    "Source archive exceeds extraction safety limits".to_string(),
                ));
            }
            let destination = target.join(&enclosed);
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent).map_err(WorkflowError::IoError)?;
            }
            let mut output = fs::File::create(&destination).map_err(WorkflowError::IoError)?;
            let written = io::copy(&mut entry.by_ref().take(MAX_ENTRY_BYTES + 1), &mut output)
                .map_err(WorkflowError::IoError)?;
            if written > MAX_ENTRY_BYTES {
                return Err(WorkflowError::JobExecutionFailed(format!(
                    "ZIP entry '{}' exceeds the 500 MiB extraction limit",
                    enclosed.display()
                )));
            }
            written_total = written_total.saturating_add(written);
            if written_total > MAX_TOTAL_BYTES {
                return Err(WorkflowError::JobExecutionFailed(
                    "Source archive exceeds the 2 GiB extraction limit".to_string(),
                ));
            }
        }
        Ok((file_count, skipped))
    }
}

#[async_trait]
impl WorkflowTask for PrepareSourceBundleJob {
    fn job_id(&self) -> &str {
        &self.job_id
    }
    fn name(&self) -> &str {
        "Prepare Uploaded Source"
    }
    fn description(&self) -> &str {
        "Securely extracts uploaded source code for the preset builder"
    }

    async fn execute(&self, mut context: WorkflowContext) -> Result<JobResult, WorkflowError> {
        let scratch = self.scratch_root.create(context.deployment_id).await?;
        let target = scratch.path().join("repository");
        self.scratch.set(scratch);
        let archive_path = self.archive_path.clone();
        let extraction_target = target.clone();
        let extraction_permit = super::acquire_archive_extraction_permit().await?;
        let (file_count, skipped) = tokio::task::spawn_blocking(move || {
            let _extraction_permit = extraction_permit;
            fs::create_dir_all(&extraction_target).map_err(WorkflowError::IoError)?;
            Self::extract_archive(&archive_path, &extraction_target)
        })
        .await
        .map_err(|error| {
            WorkflowError::JobExecutionFailed(format!("Source extraction task failed: {error}"))
        })??;
        if !skipped.is_empty() {
            self.log(
                &context,
                LogLevel::Warning,
                format!(
                    "Left out of the uploaded source ({} file(s)): {}. Version control, \
                     installed dependencies, environment files and OS metadata are never \
                     deployed; set environment variables in the environment's settings",
                    skipped.total_files(),
                    skipped.summary()
                ),
            )
            .await?;
        }
        if file_count == 0 {
            return Err(WorkflowError::JobExecutionFailed(
                "Uploaded source archive is empty".to_string(),
            ));
        }

        context.set_output(
            &self.job_id,
            "repo_dir",
            target.to_string_lossy().to_string(),
        )?;
        context.set_output(&self.job_id, "checkout_ref", "uploaded-source")?;
        context.set_output(&self.job_id, "repo_owner", "drop")?;
        context.set_output(&self.job_id, "repo_name", &self.project_slug)?;
        context.set_artifact(&self.job_id, "source_code", target.clone());
        Ok(JobResult::success(context))
    }

    async fn validate_prerequisites(
        &self,
        _context: &WorkflowContext,
    ) -> Result<(), WorkflowError> {
        if !self.archive_path.is_file() {
            return Err(WorkflowError::JobValidationFailed(format!(
                "Uploaded source archive '{}' does not exist",
                self.archive_path.display()
            )));
        }
        Ok(())
    }

    async fn cleanup(&self, _context: &WorkflowContext) -> Result<(), WorkflowError> {
        Ok(self.scratch.remove().await?)
    }

    fn cleanup_after_workflow(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn rejects_parent_directory_entries() {
        let error = PrepareSourceBundleJob::validate_path(Path::new("../secret"));
        assert!(matches!(
            error,
            Err(WorkflowError::InvalidArchiveEntry { .. })
        ));
    }

    fn zip_with(temporary: &Path, files: &[(&str, &str)]) -> PathBuf {
        let archive_path = temporary.join("source.zip");
        let file = fs::File::create(&archive_path).expect("archive file");
        let mut archive = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        for (name, contents) in files {
            archive.start_file(*name, options).expect("file entry");
            archive
                .write_all(contents.as_bytes())
                .expect("file content");
        }
        archive.finish().expect("complete archive");
        archive_path
    }

    /// A legacy archive stores names in CP437 with no UTF-8 flag; zip decodes
    /// them, and diagnostics must show the decoded name rather than the
    /// replacement-character rendering of the raw bytes.
    #[test]
    fn entry_display_name_uses_the_decoded_cp437_name() {
        let temporary = tempfile::tempdir().expect("tempdir");
        // `X` is patched to 0x82 (e-acute in CP437); same length, so offsets
        // and CRCs are untouched, and an ASCII name carries no UTF-8 flag.
        let path = zip_with(temporary.path(), &[("cafX/server.key", "fixture-only")]);
        let mut bytes = fs::read(&path).expect("read archive");
        let mut patched = 0;
        while let Some(at) = bytes.windows(4).position(|window| window == b"cafX") {
            bytes[at + 3] = 0x82;
            patched += 1;
        }
        assert_eq!(patched, 2, "local header and central directory");
        fs::write(&path, &bytes).expect("write archive");

        let mut archive =
            zip::ZipArchive::new(fs::File::open(&path).expect("open archive")).expect("zip");
        let entry = archive.by_index(0).expect("entry");
        assert_eq!(entry_display_name(&entry), "caf\u{e9}/server.key");
    }

    /// The build must see exactly what the upload inspection kept: templates
    /// in, secrets and generated directories out (and reported), keys refused.
    #[test]
    fn extraction_keeps_templates_and_leaves_out_secrets_and_generated_directories() {
        let temporary = tempfile::tempdir().expect("tempdir");
        let archive_path = zip_with(
            temporary.path(),
            &[
                ("src/main.rs", "fn main() {}"),
                (".env.example", "PORT=8080"),
                (".env", "fixture-only"),
                ("app/.env.local", "fixture-only"),
                (".git/config", "[core]"),
                ("node_modules/a/index.js", "1"),
                ("node_modules/a/test/cert.pem", "fixture-only"),
            ],
        );
        let target = temporary.path().join("extracted");
        fs::create_dir_all(&target).expect("target");

        let (count, skipped) = PrepareSourceBundleJob::extract_archive(&archive_path, &target)
            .expect("archive should extract");

        assert_eq!(count, 2);
        assert!(target.join("src/main.rs").is_file());
        assert!(target.join(".env.example").is_file());
        for left_out in [".env", "app/.env.local", ".git", "node_modules"] {
            assert!(!target.join(left_out).exists(), "{left_out} was extracted");
        }
        assert_eq!(skipped.total_files(), 5);
        assert_eq!(
            skipped.summary(),
            ".env, .git/, app/.env.local, node_modules/ (2 files)"
        );
    }

    struct DiscardingLogWriter;

    #[async_trait]
    impl crate::workflow::LogWriter for DiscardingLogWriter {
        async fn write_log(&self, _message: String) -> Result<(), WorkflowError> {
            Ok(())
        }
        fn stage_id(&self) -> i32 {
            0
        }
    }

    /// The deployment log is the only place the user sees what was left out
    /// of the build, so the line must reach the job's own log.
    #[tokio::test]
    #[serial_test::serial(deployment_temp_dir_env_var)]
    async fn the_deployment_log_says_what_was_left_out() {
        let temporary = tempfile::tempdir().expect("tempdir");
        let archive_path = zip_with(
            temporary.path(),
            &[
                ("index.html", "<!doctype html>"),
                (".env", "fixture-only"),
                ("node_modules/a/index.js", "1"),
            ],
        );
        let log_service = Arc::new(LogService::new(temporary.path().join("logs")));
        let job = PrepareSourceBundleJob::new(
            "prepare_source_bundle".to_string(),
            archive_path,
            "app".to_string(),
            DeploymentScratchRoot::new(temporary.path()),
        )
        .with_log_service(
            log_service.clone(),
            "deployment-1-job-prepare.log".to_string(),
        );
        let context =
            WorkflowContext::new("run-1".to_string(), 1, 1, 1, Arc::new(DiscardingLogWriter));

        let result = job.execute(context).await.expect("extraction succeeds");

        let logs = log_service
            .get_structured_logs("deployment-1-job-prepare.log")
            .await
            .expect("the job wrote its log");
        let line = logs
            .iter()
            .find(|entry| entry.message.starts_with("Left out of the uploaded source"))
            .expect("the left-out line is in the job log");
        assert!(
            line.message.contains("(2 file(s)): .env, node_modules/"),
            "{}",
            line.message
        );
        assert_eq!(line.level, LogLevel::Warning);
        job.cleanup(&result.context).await.expect("cleanup");
    }

    /// Up to 2 GiB, so it belongs on disk with the checkouts, and it must go
    /// however the extraction ended.
    #[tokio::test]
    #[serial_test::serial(deployment_temp_dir_env_var)]
    async fn the_source_is_extracted_to_scratch_space_and_removed() {
        let temporary = tempfile::tempdir().expect("tempdir");
        let scratch_root = DeploymentScratchRoot::new(temporary.path());
        let scratch = temporary
            .path()
            .canonicalize()
            .expect("data directory")
            .join(crate::scratch::SCRATCH_DIR_NAME);
        let entries = || fs::read_dir(&scratch).expect("scratch root").count();
        for (files, extracts) in [
            (&[("src/main.rs", "fn main() {}")][..], true),
            (
                &[("src/main.rs", "fn main() {}"), ("server.key", "x")],
                false,
            ),
        ] {
            let job = PrepareSourceBundleJob::new(
                "prepare_source_bundle".to_string(),
                zip_with(temporary.path(), files),
                "app".to_string(),
                scratch_root.clone(),
            );
            let context =
                WorkflowContext::new("run-1".to_string(), 7, 1, 1, Arc::new(DiscardingLogWriter));

            let result = job.execute(context.clone()).await;

            assert_eq!(result.is_ok(), extracts);
            assert_eq!(entries(), 1);
            if let Ok(result) = result {
                let repo_dir: String = result
                    .context
                    .get_output("prepare_source_bundle", "repo_dir")
                    .expect("output")
                    .expect("repo_dir");
                assert!(Path::new(&repo_dir).starts_with(&scratch), "{repo_dir}");
                assert!(Path::new(&repo_dir).join("src/main.rs").is_file());
            }
            job.cleanup(&context).await.expect("cleanup");
            assert_eq!(entries(), 0);
        }
    }

    #[test]
    fn extraction_refuses_private_keys_by_name() {
        let temporary = tempfile::tempdir().expect("tempdir");
        let archive_path = zip_with(
            temporary.path(),
            &[("src/main.rs", "fn main() {}"), ("deploy/server.key", "x")],
        );
        let target = temporary.path().join("extracted");
        fs::create_dir_all(&target).expect("target");

        match PrepareSourceBundleJob::extract_archive(&archive_path, &target) {
            Err(WorkflowError::InvalidArchiveEntry { path, reason }) => {
                assert_eq!(path, "deploy/server.key");
                assert!(reason.contains("private key"), "{reason}");
            }
            other => panic!("expected InvalidArchiveEntry, got {other:?}"),
        }
    }

    #[test]
    fn extracts_regular_files_and_rejects_directory_only_archives_as_empty() {
        let temporary = tempfile::tempdir().expect("tempdir");
        let archive_path = temporary.path().join("source.zip");
        let file = fs::File::create(&archive_path).expect("archive file");
        let mut archive = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        archive
            .add_directory("empty/", options)
            .expect("directory entry");
        archive
            .start_file("src/main.rs", options)
            .expect("file entry");
        archive.write_all(b"fn main() {}").expect("file content");
        archive.finish().expect("complete archive");

        let target = temporary.path().join("extracted");
        fs::create_dir_all(&target).expect("target");
        let (count, skipped) = PrepareSourceBundleJob::extract_archive(&archive_path, &target)
            .expect("archive should extract");

        assert_eq!(count, 1);
        assert!(skipped.is_empty());
        assert_eq!(
            fs::read_to_string(target.join("src/main.rs")).expect("extracted file"),
            "fn main() {}"
        );
    }
}
