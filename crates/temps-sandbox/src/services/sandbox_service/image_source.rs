// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Asking whether a sandbox may run the image somebody chose for it. The
//! images Temps ships for sandboxes are not asked about.

use super::*;

impl SandboxService {
    /// [`Self::check_image_source`] for the sandbox of agent run `run_id`,
    /// which belongs to the project the run is for.
    pub(super) async fn check_agent_run_image(
        &self,
        run_id: i32,
        requested: Option<&str>,
    ) -> Result<(), SandboxError> {
        if !self.workload_sources.has_gate() {
            return Ok(());
        }
        let project_id = temps_entities::agent_runs::Entity::find_by_id(run_id)
            .select_only()
            .column(temps_entities::agent_runs::Column::ProjectId)
            .into_tuple::<i32>()
            .one(self.db.as_ref())
            .await?;
        self.check_image_source(project_id, requested).await
    }

    /// May a new sandbox, of `project_id` if it has one, run `requested`, or,
    /// when the request names no image, the custom one the sandbox settings
    /// name?
    pub(super) async fn check_image_source(
        &self,
        project_id: Option<i32>,
        requested: Option<&str>,
    ) -> Result<(), SandboxError> {
        if !self.workload_sources.has_gate() {
            return Ok(());
        }
        let image = match requested {
            Some(image) => image.to_string(),
            None => {
                let settings = self
                    .platform_config
                    .get_agent_sandbox_settings()
                    .await
                    .map_err(|source| SandboxError::ImageSettings { source })?;
                if settings.runtime != "custom" || settings.custom_image.is_empty() {
                    return Ok(());
                }
                settings.custom_image
            }
        };
        if is_managed_application_workspace_image(&image) {
            return Ok(());
        }
        Ok(self
            .workload_sources
            .check(
                temps_core::WorkloadSourceScope {
                    project_id,
                    environment_id: None,
                },
                &[temps_core::WorkloadSource::Image {
                    reference: image,
                    role: temps_core::ImageRole::Sandbox,
                }],
            )
            .await?)
    }
}

#[cfg(test)]
mod tests {
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_core::{GateDecision, WorkloadSource, WorkloadSourceScope, WorkloadSources};

    use super::super::tests::preview_test_service_with_db;
    use super::*;

    fn service(db: MockDatabase) -> SandboxService {
        preview_test_service_with_db(Arc::new(db.into_connection())).with_workload_sources(
            WorkloadSources::gated_by(Arc::new(
                |_: WorkloadSourceScope, sources: &[WorkloadSource]| GateDecision::Block {
                    reason: format!("{sources:?}"),
                },
            )),
        )
    }

    #[tokio::test]
    async fn an_image_a_caller_names_is_asked_about() {
        let service = service(MockDatabase::new(DatabaseBackend::Postgres));
        service
            .check_image_source(None, managed_application_workspace_image("node"))
            .await
            .expect("an image Temps ships");
        let error = service
            .create_sandbox(
                1,
                CreateSandboxRequest {
                    image: Some("docker.io/library/alpine:3".to_string()),
                    ..CreateSandboxRequest::default()
                },
            )
            .await
            .expect_err("an image from elsewhere must be refused");
        assert!(
            matches!(&error, SandboxError::SourceRefused(refusal)
                if refusal.to_string().contains("docker.io/library/alpine:3")),
            "{error:?}"
        );
    }

    /// Not knowing which image would run is not permission to run it.
    #[tokio::test]
    async fn settings_that_cannot_be_read_refuse_the_default_image() {
        let service = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom("connection lost".into())]),
        );
        let error = service
            .check_image_source(None, None)
            .await
            .expect_err("must be refused");
        assert!(
            matches!(error, SandboxError::ImageSettings { .. }),
            "{error:?}"
        );
    }

    /// A sandbox of a project is asked about for that project; the sandbox of
    /// an agent run for the project of the run.
    #[tokio::test]
    async fn the_project_a_sandbox_belongs_to_is_named() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).append_query_results([[
            std::collections::BTreeMap::from([("0", sea_orm::Value::from(7))]),
        ]]);
        let service = preview_test_service_with_db(Arc::new(db.into_connection()))
            .with_workload_sources(WorkloadSources::gated_by(Arc::new(
                |scope: WorkloadSourceScope, _: &[WorkloadSource]| GateDecision::Block {
                    reason: format!("project {:?}", scope.project_id),
                },
            )));
        let image = "docker.io/library/alpine:3".to_string();
        let request = |project_id| CreateSandboxRequest {
            image: Some(image.clone()),
            project_id,
            // Named, so that the project's repository is not looked up.
            source: Some(SandboxSource::Tarball {
                url: "https://example.com/source.tar.gz".to_string(),
            }),
            ..CreateSandboxRequest::default()
        };
        let refusals = [
            service.create_sandbox(1, request(Some(7))).await.err(),
            service.check_agent_run_image(12, Some(&image)).await.err(),
        ];
        for error in refusals {
            assert!(
                matches!(&error, Some(SandboxError::SourceRefused(refusal))
                    if refusal.to_string().contains("project Some(7)")),
                "{error:?}"
            );
        }
        let error = service.create_sandbox(1, request(None)).await.err();
        assert!(
            matches!(&error, Some(SandboxError::SourceRefused(refusal))
                if refusal.to_string().contains("project None")),
            "{error:?}"
        );
    }
}
