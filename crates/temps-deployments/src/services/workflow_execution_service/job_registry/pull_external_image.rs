// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Build a [`PullExternalImageJob`] from its `deployment_jobs` row.

use super::{required_string, FromJobRecord, JobRecord, WorkflowExecutionError};
use crate::jobs::PullExternalImageJob;
use async_trait::async_trait;

#[async_trait]
impl FromJobRecord for PullExternalImageJob {
    const JOB_TYPES: &'static [&'static str] = &["PullExternalImageJob"];

    /// Requires `image_ref`. The pull uses the project's login for the
    /// registry the image names, if there is one.
    async fn from_record(record: &JobRecord<'_>) -> Result<Self, WorkflowExecutionError> {
        let JobRecord {
            service, db_job, ..
        } = *record;

        let config = record.config()?;

        let image_ref = required_string(config, "image_ref")?;

        let external_image_id = config
            .get("external_image_id")
            .and_then(|v| v.as_i64())
            .map(|id| id as i32);

        let credentials = service
            .registry_logins
            .credentials(record.project.id, &image_ref)
            .await;

        let mut job = PullExternalImageJob::new(
            db_job.job_id.clone(),
            image_ref,
            external_image_id,
            service.docker_handle.clone(),
        )
        .with_recorded_image(
            config
                .get("recorded_image")
                .and_then(|v| v.as_str())
                .map(String::from),
        )
        .with_log_service(service.log_service.clone(), db_job.log_id.clone());

        if let Some(credentials) = credentials {
            job = job.with_registry_credentials(bollard::auth::DockerCredentials {
                username: Some(credentials.username),
                password: Some(credentials.password.expose().to_string()),
                serveraddress: Some(credentials.server_address),
                ..Default::default()
            });
        }

        Ok(job)
    }
}
