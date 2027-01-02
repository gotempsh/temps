// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Asking whether a sandbox may run the image somebody chose for it. The
//! images Temps ships for sandboxes are not asked about.

use super::*;

impl SandboxService {
    /// Asks about the image of the sandbox of agent run `config.run_id`, which
    /// belongs to the project the run is for, and names in `config` the one
    /// that was asked about.
    pub(super) async fn check_agent_run_image(
        &self,
        config: &mut SandboxCreateConfig,
    ) -> Result<(), SandboxError> {
        if !self.workload_sources.has_gate() {
            return Ok(());
        }
        let project_id = temps_entities::agent_runs::Entity::find_by_id(config.run_id)
            .select_only()
            .column(temps_entities::agent_runs::Column::ProjectId)
            .into_tuple::<i32>()
            .one(self.db.as_ref())
            .await?;
        match named_image(config.image.as_deref()) {
            Some(image) => self.check_named_image(project_id, image).await?,
            None => config.image = self.check_default_image(project_id, config).await?,
        }
        Ok(())
    }

    /// Asks about what a request says a new sandbox is made of. `false` when
    /// it names nothing, which leaves [`Self::check_default_image`] to ask
    /// once it is known where the sandbox goes.
    pub(super) async fn check_requested_source(
        &self,
        request: &CreateSandboxRequest,
    ) -> Result<bool, SandboxError> {
        if request.from_snapshot_artifact.is_some() {
            self.check_source(
                request.project_id,
                temps_core::WorkloadSource::SandboxSnapshot,
            )
            .await?;
            return Ok(true);
        }
        match named_image(request.image.as_deref()) {
            Some(image) => {
                self.check_named_image(request.project_id, image).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// May a new sandbox, of `project_id` if it has one, run the image that
    /// `config` gets when it names none? Returns that image, to be named when
    /// the sandbox is created, so that a change of the settings meanwhile
    /// cannot start another one. `None` when nobody asks, or no image is run.
    pub(super) async fn check_default_image(
        &self,
        project_id: Option<i32>,
        config: &SandboxCreateConfig,
    ) -> Result<Option<String>, SandboxError> {
        if !self.workload_sources.has_gate() {
            return Ok(None);
        }
        let default = self
            .registry
            .provider()
            .default_image(config)
            .await
            .map_err(|error| {
                let sandbox = config
                    .container_name_override
                    .clone()
                    .unwrap_or_else(|| config.run_id.to_string());
                from_agent_error(&sandbox, error)
            })?;
        let Some(default) = default else {
            return Ok(None);
        };
        if default.chosen_by_operator {
            self.check_named_image(project_id, &default.reference)
                .await?;
        }
        Ok(Some(default.reference))
    }

    async fn check_named_image(
        &self,
        project_id: Option<i32>,
        image: &str,
    ) -> Result<(), SandboxError> {
        if is_managed_application_workspace_image(image)
            || temps_sandbox_providers::docker::is_release_image(image)
        {
            return Ok(());
        }
        self.check_source(
            project_id,
            temps_core::WorkloadSource::Image {
                reference: image.to_string(),
                role: temps_core::ImageRole::Sandbox,
            },
        )
        .await
    }

    async fn check_source(
        &self,
        project_id: Option<i32>,
        source: temps_core::WorkloadSource,
    ) -> Result<(), SandboxError> {
        let scope = temps_core::WorkloadSourceScope {
            project_id,
            environment_id: None,
        };
        Ok(self.workload_sources.check(scope, &[source]).await?)
    }
}

/// The image a request names. Providers read an empty name as none.
fn named_image(image: Option<&str>) -> Option<&str> {
    image.filter(|image| !image.is_empty())
}

#[cfg(test)]
mod tests {
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_core::{GateDecision, WorkloadSource, WorkloadSourceScope, WorkloadSources};

    use super::super::storage_cleanup_tests::{
        build_service, row, shared_drive, unique_data_root, FakeProvider,
    };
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

    const OPERATORS: &str = "registry.example.com/team/sandbox:1";

    fn default_image(chosen_by_operator: bool) -> temps_sandbox_providers::DefaultImage {
        temps_sandbox_providers::DefaultImage {
            reference: OPERATORS.to_string(),
            chosen_by_operator,
        }
    }

    fn provider_with_default(chosen_by_operator: bool) -> FakeProvider {
        let mut provider = FakeProvider::new();
        provider.default_image = Some(default_image(chosen_by_operator));
        provider
    }

    /// What `create_sandbox` answers to `request` on a host whose provider is
    /// `provider`, while `gate` decides.
    async fn create_on(
        provider: FakeProvider,
        gate: impl Fn(&[WorkloadSource]) -> GateDecision + Send + Sync + 'static,
        request: CreateSandboxRequest,
    ) -> Result<sandboxes::Model, SandboxError> {
        let data_root = unique_data_root("image-source");
        std::fs::create_dir_all(&data_root).expect("data root");
        let created = row("sbx_image_source", None);
        let mut db = MockDatabase::new(DatabaseBackend::Postgres)
            // No placement settings: every node is allowed.
            .append_query_results([Vec::<temps_entities::settings::Model>::new()]);
        for _ in 0..4 {
            db = db.append_query_results([vec![created.clone()]]);
        }
        let (service, _) = build_service(db.into_connection(), provider, data_root.clone());
        let service = Arc::try_unwrap(service)
            .unwrap_or_else(|_| panic!("the service is not shared yet"))
            .with_workload_sources(WorkloadSources::gated_by(Arc::new(
                move |_: WorkloadSourceScope, sources: &[WorkloadSource]| gate(sources),
            )));
        let drives = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![shared_drive()]])
            .into_connection();
        service.set_drives(Arc::new(temps_workload_drives::DriveService::new(
            Arc::new(drives),
            Arc::new(temps_core::EncryptionService::new_from_password("drives")),
        )));
        let outcome = service.create_sandbox(1, request).await;
        let _ = std::fs::remove_dir_all(&data_root);
        outcome
    }

    fn block(sources: &[WorkloadSource]) -> GateDecision {
        GateDecision::Block {
            reason: format!("{sources:?}"),
        }
    }

    /// The provider knows which image it runs; the settings can have changed
    /// since it started. An empty name is no name, to every provider.
    #[tokio::test]
    async fn the_default_image_the_operator_chose_is_asked_about() {
        for image in [None, Some(String::new())] {
            let provider = provider_with_default(true);
            let created = provider.created_images.clone();
            let error = create_on(
                provider,
                block,
                CreateSandboxRequest {
                    image,
                    ..CreateSandboxRequest::default()
                },
            )
            .await
            .expect_err("must be refused");
            assert!(
                matches!(&error, SandboxError::SourceRefused(refusal)
                    if refusal.to_string().contains(OPERATORS)),
                "{error:?}"
            );
            assert!(created.lock().expect("created images").is_empty());
        }
    }

    /// The image that was asked about is the one that is started.
    #[tokio::test]
    async fn the_default_image_is_named_when_the_sandbox_is_created() {
        for (chosen_by_operator, asked) in [(true, 1), (false, 0)] {
            let provider = provider_with_default(chosen_by_operator);
            let created = provider.created_images.clone();
            let questions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = questions.clone();
            let _ = create_on(
                provider,
                move |_| {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    GateDecision::Allow
                },
                CreateSandboxRequest::default(),
            )
            .await;
            assert_eq!(
                *created.lock().expect("created images"),
                [Some(OPERATORS.to_string())]
            );
            assert_eq!(
                questions.load(std::sync::atomic::Ordering::SeqCst),
                asked,
                "chosen by the operator: {chosen_by_operator}"
            );
        }
    }

    /// Only Docker mounts drives, and each backend has its own default image
    /// and limits: a sandbox with drives is a Docker one from the start, not
    /// only once the facade places it.
    #[tokio::test]
    async fn the_default_image_is_asked_for_with_the_drives_of_the_sandbox() {
        let provider = provider_with_default(false);
        let asked = provider.default_image_drives.clone();
        let _ = create_on(
            provider,
            |_| GateDecision::Allow,
            CreateSandboxRequest {
                drives: vec![temps_workload_drives::RequestedAttachment {
                    drive: "shared".to_string(),
                    mount_path: None,
                    read_only: false,
                }],
                ..CreateSandboxRequest::default()
            },
        )
        .await;
        assert_eq!(
            *asked.lock().expect("default image drives"),
            [(
                Some(temps_sandbox_providers::SandboxBackend::Docker),
                vec!["shared".to_string()]
            )]
        );
    }

    /// Not knowing which image would run is not permission to run it.
    #[tokio::test]
    async fn a_provider_that_does_not_name_its_default_image_creates_nothing() {
        let provider = FakeProvider::new();
        let created = provider.created_images.clone();
        let error = create_on(
            provider,
            |_| GateDecision::Allow,
            CreateSandboxRequest::default(),
        )
        .await
        .expect_err("must be refused");
        assert!(error.to_string().contains("does not say"), "{error:?}");
        assert!(created.lock().expect("created images").is_empty());
    }

    /// A snapshot brings its own content, so the default image, which it does
    /// not run, is not asked about.
    #[tokio::test]
    async fn a_snapshot_is_asked_about_as_a_snapshot() {
        let restore = |gate: fn(&[WorkloadSource]) -> GateDecision| {
            let provider = provider_with_default(true);
            let artifact = temps_sandbox_providers::SnapshotArtifact {
                content_path: "example.tar".into(),
                content_digest: "sha256fake".to_string(),
                primary_digest: "sha256fake".to_string(),
                size_bytes: 1024,
                backend: temps_sandbox_providers::SandboxBackend::Docker,
                image_ref: Some("temps-snapshot/example:latest".to_string()),
                image_id: Some("sha256:fake".to_string()),
                workspace: None,
            };
            create_on(
                provider,
                gate,
                CreateSandboxRequest {
                    from_snapshot_artifact: Some(artifact),
                    ..CreateSandboxRequest::default()
                },
            )
        };
        let error = restore(block).await.expect_err("must be refused");
        assert!(
            matches!(&error, SandboxError::SourceRefused(refusal)
                if refusal.to_string() == "[SandboxSnapshot]"),
            "{error:?}"
        );
        // Accepted, it is restored; the provider of this test cannot.
        let error = restore(|sources| match sources {
            [WorkloadSource::SandboxSnapshot] => GateDecision::Allow,
            other => block(other),
        })
        .await
        .expect_err("not supported here");
        assert!(
            !matches!(error, SandboxError::SourceRefused(_)),
            "{error:?}"
        );
    }

    fn run_config(run_id: i32, image: Option<&str>) -> SandboxCreateConfig {
        SandboxCreateConfig {
            drives: Vec::new(),
            node_id: None,
            owner_user_id: None,
            run_id,
            container_name_override: None,
            host_work_dir: std::path::PathBuf::new(),
            workspace_volume: None,
            image: image.map(str::to_string),
            cpu_limit: None,
            memory_limit_mb: None,
            pids_limit: None,
            disk_size_mb: None,
            allow_docker: false,
            egress_policy: Default::default(),
            network_mode: None,
            env_vars: HashMap::new(),
            idle_timeout: Duration::from_secs(60),
            backend: None,
        }
    }

    #[tokio::test]
    async fn an_image_a_caller_names_is_asked_about() {
        let service = service(MockDatabase::new(DatabaseBackend::Postgres));
        for shipped in [
            managed_application_workspace_image("node")
                .expect("an image")
                .to_string(),
            temps_sandbox_providers::docker::image_name_for_runtime("python"),
        ] {
            service
                .check_named_image(None, &shipped)
                .await
                .expect("an image Temps ships");
        }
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
            service
                .check_agent_run_image(&mut run_config(12, Some(&image)))
                .await
                .err(),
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
