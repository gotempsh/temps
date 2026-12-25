// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Importing without starting, for every source, against a real database and
//! the real project service: what must not happen (a deployment row, a queued
//! deployment) is only observable there.

use super::*;
use sea_orm::{ActiveModelTrait, ColumnTrait, ConnectionTrait, PaginatorTrait, QueryFilter, Set};
use std::sync::Mutex;
use temps_core::{async_trait::async_trait, Job, JobQueue, QueueError};
use temps_entities::{deployments, env_vars, environments, external_services, projects};
use temps_import_types::plan::*;
use temps_import_types::validation::{ValidationStatus, ValidationSummary};
use temps_import_types::{ImportContext, ImportServiceProvider};
use temps_test_utils::TestDatabase;

const USER: i32 = 7;

#[derive(Default)]
struct RecordingQueue {
    jobs: Mutex<Vec<Job>>,
}

impl RecordingQueue {
    /// Queued jobs that would deploy something.
    fn deployments(&self) -> usize {
        self.jobs
            .lock()
            .unwrap()
            .iter()
            .filter(|job| matches!(job, Job::GitPushEvent(_)))
            .count()
    }

    /// Names of every queued job, so an unexpected one is visible.
    fn names(&self) -> Vec<String> {
        self.jobs
            .lock()
            .unwrap()
            .iter()
            .map(|job| {
                let debug = format!("{job:?}");
                debug.split('(').next().unwrap_or(&debug).to_string()
            })
            .collect()
    }
}

#[async_trait]
impl JobQueue for RecordingQueue {
    async fn send(&self, job: Job) -> Result<(), QueueError> {
        self.jobs.lock().unwrap().push(job);
        Ok(())
    }

    fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
        unimplemented!("these tests run no worker")
    }
}

struct Harness {
    test_db: TestDatabase,
    queue: Arc<RecordingQueue>,
    orchestrator: ImportOrchestrator,
    _logs: tempfile::TempDir,
}

impl Harness {
    async fn new() -> Option<Self> {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            // Only a missing container runtime is a reason to skip. With a
            // configured database, or a broken migration, the test must fail.
            Err(e)
                if !temps_test_utils::external_database_configured()
                    && temps_test_utils::is_container_runtime_unavailable(&format!("{e:#}")) =>
            {
                eprintln!("Test database unavailable, skipping: {e:#}");
                return None;
            }
            Err(e) => panic!("the test database could not be prepared: {e:#}"),
        };
        let db = test_db.db.clone();
        let logs = tempfile::tempdir().unwrap();
        let queue = Arc::new(RecordingQueue::default());
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(
                temps_config::ServerConfig::new(
                    "127.0.0.1:3000".to_string(),
                    "postgresql://test".to_string(),
                    None,
                    None,
                )
                .unwrap(),
            ),
            db.clone(),
        ));
        let encryption = Arc::new(
            temps_core::EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .unwrap(),
        );
        // A client descriptor; only the tests that create a managed service
        // talk to Docker, and they check for it first.
        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults()
                .or_else(|_| bollard::Docker::connect_with_http_defaults())
                .unwrap(),
        );
        let docker_handle = Arc::new(temps_core::DockerHandle::available(docker.clone()));
        let external_services = Arc::new(temps_providers::ExternalServiceManager::new(
            db.clone(),
            encryption.clone(),
            docker.clone(),
            Arc::new(temps_providers::DnsRegistry::new(db.clone())),
        ));
        let git_providers = Arc::new(temps_git::GitProviderManager::new(
            db.clone(),
            encryption.clone(),
            queue.clone() as Arc<dyn JobQueue>,
            config_service.clone(),
            Arc::new(temps_core::NoopAuditLogger),
        ));
        let project_service = Arc::new(temps_projects::ProjectService::new(
            db.clone(),
            queue.clone(),
            config_service.clone(),
            external_services.clone(),
            git_providers.clone(),
            Arc::new(temps_environments::EnvironmentService::new(
                db.clone(),
                config_service.clone(),
            )),
            encryption.clone(),
        ));
        let runtime = Arc::new(temps_deployer::docker::DockerRuntime::new(
            docker,
            false,
            "temps-import-test".to_string(),
        ));
        let deployment_service = Arc::new(temps_deployments::DeploymentService::new(
            db.clone(),
            Arc::new(temps_deployment_logs::LogService::new(
                logs.path().to_path_buf(),
            )),
            config_service.clone(),
            queue.clone(),
            Arc::new(temps_deployment_logs::DockerLogService::new(
                docker_handle.clone(),
            )),
            docker_handle.clone(),
            runtime.clone(),
            runtime,
            encryption,
            temps_host_policy::LocalHostPolicy::unrestricted(),
            temps_registry_logins::NoRegistryLogins::source(),
        ));
        let resource_executor = Arc::new(super::super::ResourceExecutor::new(
            external_services,
            Arc::new(
                temps_projects::services::custom_domains::CustomDomainService::new(db.clone()),
            ),
            docker_handle.clone(),
        ));
        let mut orchestrator = ImportOrchestrator::new(
            db,
            git_providers,
            project_service,
            deployment_service,
            resource_executor,
            config_service,
        );
        orchestrator.register_importer(Arc::new(temps_import_coolify::CoolifyImporter::new()));
        orchestrator.register_importer(Arc::new(temps_import_dokploy::DokployImporter::new()));
        orchestrator.register_importer(Arc::new(temps_import_caprover::CaproverImporter::new()));
        orchestrator.register_importer(Arc::new(temps_import_portainer::PortainerImporter::new()));
        orchestrator.register_importer(Arc::new(temps_import_kamal::KamalImporter::new()));
        orchestrator
            .register_importer(Arc::new(temps_import_kubernetes::KubernetesImporter::new()));
        orchestrator.register_importer(Arc::new(
            temps_import_docker::DockerImporter::new(docker_handle).unwrap(),
        ));
        Some(Self {
            test_db,
            queue,
            orchestrator,
            _logs: logs,
        })
    }

    fn plan_session(&self, plan: ImportPlan) -> String {
        let session_id = Uuid::new_v4().to_string();
        let session = ImportSession {
            user_id: USER,
            plan,
            validation: ValidationReport {
                results: vec![],
                overall_status: ValidationStatus::Passed,
                summary: ValidationSummary {
                    total_count: 0,
                    passed_count: 0,
                    failed_count: 0,
                    error_count: 0,
                    info_count: 0,
                    warning_count: 0,
                    critical_count: 0,
                },
            },
            git_provider_connection_id: None,
            repo_owner: None,
            repo_name: None,
            credentials: ImportCredentials::default(),
            created_at: chrono::Utc::now(),
        };
        self.orchestrator
            .sessions_write()
            .unwrap()
            .insert(session_id.clone(), session);
        session_id
    }

    async fn execute(
        &self,
        session_id: &str,
        project_name: &str,
        dry_run: bool,
        start: bool,
    ) -> ImportServiceResult<ExecuteImportResponse> {
        self.orchestrator
            .execute_import(
                &temps_git::ConnectionCaller::with_checked_permission(
                    USER,
                    temps_git::ConnectionAccess::Read,
                ),
                session_id.to_string(),
                project_name.to_string(),
                "nixpacks".to_string(),
                ".".to_string(),
                "main".to_string(),
                dry_run,
                start,
            )
            .await
    }

    async fn deployment_rows(&self, project_id: i32) -> u64 {
        deployments::Entity::find()
            .filter(deployments::Column::ProjectId.eq(project_id))
            .count(self.test_db.db.as_ref())
            .await
            .unwrap()
    }
}

/// A plan with one plain variable, one secret one and a domain. Platforms
/// that build from Git get a public repository, which is what makes project
/// creation queue a deployment of its own.
fn plan(source: ImportSource, git: bool) -> ImportPlan {
    let name = format!("shop-{}", source.as_str());
    let resources = ResourceLimits {
        cpu_limit: None,
        memory_limit: None,
        cpu_request: None,
        memory_request: None,
    };
    let variable = |key: &str, is_secret: bool| EnvironmentVariable {
        key: key.to_string(),
        value: "value".to_string(),
        is_secret,
        source_description: None,
    };
    ImportPlan {
        version: "1.0".to_string(),
        source: source.to_string(),
        source_id: "app-1".to_string(),
        project: ProjectConfiguration {
            name: name.clone(),
            slug: name.clone(),
            project_type: ProjectType::Docker,
            is_web_app: true,
        },
        environment: EnvironmentConfiguration {
            name: "production".to_string(),
            subdomain: name.clone(),
            resources: resources.clone(),
        },
        deployment: DeploymentConfiguration {
            image: "docker.io/library/nginx:1".to_string(),
            build: None,
            strategy: DeploymentStrategy::Replace,
            env_vars: vec![variable("PLAN", false), variable("BOT_TOKEN", true)],
            ports: vec![PortMapping {
                container_port: 8080,
                host_port: None,
                protocol: Protocol::Tcp,
                is_primary: true,
            }],
            volumes: vec![],
            network: NetworkConfiguration {
                mode: NetworkMode::Bridge,
                hostname: None,
                dns_servers: vec![],
            },
            resources,
            command: None,
            entrypoint: None,
            working_dir: None,
            health_check: None,
            git: git.then(|| GitSourcePlan {
                owner: "acme".to_string(),
                repo: "shop".to_string(),
                branch: "main".to_string(),
                clone_url: Some("https://github.com/acme/shop.git".to_string()),
                is_public: true,
            }),
        },
        services: vec![],
        domains: vec![temps_import_types::DomainPlan {
            domain: format!("{name}.example.com"),
            environment: "production".to_string(),
            redirect_to: None,
            status_code: None,
            action: temps_import_types::DomainAction::Import,
            action_description: String::new(),
            replacement: None,
        }],
        additional_deployments: vec![],
        not_imported: vec![],
        excluded_domains: vec![],
        start_notice: None,
        steps: vec![],
        summary: temps_import_types::MigrationSummary {
            headline: String::new(),
            overall_risk: temps_import_types::RiskLevel::None,
            resource_counts: temps_import_types::ResourceCounts::default(),
            critical_warnings: vec![],
            manual_actions_required: vec![],
            unsupported_features: vec![],
        },
        metadata: PlanMetadata {
            generated_at: chrono::Utc::now(),
            generator_version: "test".to_string(),
            complexity: PlanComplexity::Low,
            warnings: vec![],
        },
        cost_analysis: None,
    }
}

const SOURCES: [(ImportSource, bool); 8] = [
    (ImportSource::Coolify, true),
    (ImportSource::Coolify, false),
    (ImportSource::Dokploy, true),
    (ImportSource::Caprover, true),
    (ImportSource::Portainer, false),
    (ImportSource::Kamal, false),
    (ImportSource::Kubernetes, false),
    (ImportSource::Docker, false),
];

#[tokio::test]
async fn importing_without_starting_deploys_nothing_for_any_source() {
    let Some(harness) = Harness::new().await else {
        return;
    };
    let db = harness.test_db.db.as_ref();

    for (index, (source, git)) in SOURCES.into_iter().enumerate() {
        let label = format!("{source} (git: {git})");
        let project_name = format!("Imported {index}");
        let mut plan = plan(source, git);
        plan.domains[0].domain = format!("shop-{index}.example.com");
        let session_id = harness.plan_session(plan);

        let response = harness
            .execute(&session_id, &project_name, false, false)
            .await
            .unwrap_or_else(|e| panic!("{label}: {e}"));

        assert_eq!(
            response.status,
            ImportExecutionStatus::ImportedNotStarted,
            "{label}: {:?}",
            response.step_results
        );
        assert_eq!(response.deployment_id, None, "{label}");
        let last = response.step_results.last().unwrap();
        assert_eq!(last.step_id, "start-application", "{label}");
        assert!(last.skipped && last.success, "{label}");
        assert!(
            !response
                .step_results
                .iter()
                .any(|step| step.step_id == "verify-application"),
            "{label}: nothing runs, so nothing can be verified"
        );

        // Everything else was created.
        let project_id = response.project_id.unwrap();
        let environment_id = response.environment_id.unwrap();
        let project = projects::Entity::find_by_id(project_id)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let environment = environments::Entity::find_by_id(environment_id)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let variables = env_vars::Entity::find()
            .filter(env_vars::Column::ProjectId.eq(project_id))
            .count(db)
            .await
            .unwrap();
        assert!(variables >= 1, "{label}");
        assert!(
            response
                .step_results
                .iter()
                .any(|step| step.step_id.contains("domain") && step.success && !step.skipped),
            "{label}: {:?}",
            response.step_results
        );

        // Nothing was deployed, and a Git push will not deploy it either.
        assert_eq!(harness.deployment_rows(project_id).await, 0, "{label}");
        assert_eq!(environment.current_deployment_id, None, "{label}");
        assert_eq!(project.last_deployment, None, "{label}");
        assert_eq!(
            project.deployment_config.and_then(|c| c.automatic_deploy),
            Some(false),
            "{label}"
        );
        assert_eq!(
            harness.queue.deployments(),
            0,
            "{label}: {:?}",
            harness.queue.names()
        );

        // Done with the source credentials.
        assert!(matches!(
            harness.orchestrator.get_status(USER, &session_id).await,
            Err(ImportServiceError::SessionNotFound(_))
        ));
    }
    assert!(
        harness
            .queue
            .names()
            .iter()
            .all(|name| name == "ProjectCreated" || name == "EnvironmentCreated"),
        "unexpected job queued: {:?}",
        harness.queue.names()
    );
}

/// The control: the same request with `start_application` records a deployment
/// and, with a repository, queues one at project creation.
#[tokio::test]
async fn starting_still_records_and_queues_a_deployment() {
    let Some(harness) = Harness::new().await else {
        return;
    };
    for (index, (source, git)) in SOURCES.into_iter().enumerate() {
        let label = format!("{source} (git: {git})");
        let queued_before = harness.queue.deployments();
        let importer = harness.orchestrator.get_importer(source).unwrap();
        let context = ImportContext {
            session_id: "session".to_string(),
            user_id: USER,
            dry_run: false,
            start_application: true,
            project_name: format!("Started {index}"),
            preset: "nixpacks".to_string(),
            directory: ".".to_string(),
            main_branch: "main".to_string(),
            git_provider_connection_id: None,
            repo_owner: None,
            repo_name: None,
            credentials: ImportCredentials::default(),
            metadata: HashMap::new(),
        };
        let outcome = importer
            .execute(
                context,
                plan(source, git),
                &harness.orchestrator as &dyn ImportServiceProvider,
            )
            .await
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        let project_id = outcome.project_id.unwrap();
        assert!(outcome.deployment_id.is_some(), "{label}");
        assert_eq!(harness.deployment_rows(project_id).await, 1, "{label}");
        let project = projects::Entity::find_by_id(project_id)
            .one(harness.test_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            project.deployment_config.and_then(|c| c.automatic_deploy),
            Some(true),
            "{label}"
        );
        assert_eq!(
            harness.queue.deployments() - queued_before,
            usize::from(git),
            "{label}"
        );
    }
}

#[tokio::test]
async fn a_dry_run_without_starting_creates_nothing_and_keeps_the_session() {
    let Some(harness) = Harness::new().await else {
        return;
    };
    let session_id = harness.plan_session(plan(ImportSource::Coolify, true));
    let response = harness
        .execute(&session_id, "Dry", true, false)
        .await
        .unwrap();
    assert_eq!(response.status, ImportExecutionStatus::Completed);
    assert_eq!(response.project_id, None);
    assert_eq!(harness.queue.deployments(), 0);
    assert!(harness
        .orchestrator
        .get_status(USER, &session_id)
        .await
        .is_ok());
}

/// A failed import is a failure however it was asked to run, and the session
/// stays for a retry.
/// The plan was made while the connection was shared, and its owner took it
/// back before the plan ran.
#[tokio::test]
async fn a_plan_cannot_run_through_a_connection_no_longer_shared() {
    let Some(harness) = Harness::new().await else {
        return;
    };
    let db = harness.test_db.db.as_ref();
    db.execute_unprepared(
        "INSERT INTO users (id, name, email, created_at, updated_at) \
         VALUES (9701, 'Owner', 'owner-9701@example.com', now(), now()); \
         INSERT INTO git_providers (id, name, provider_type, auth_method, auth_config, is_active, is_default, created_at, updated_at) \
         VALUES (9701, 'Example', 'github', 'pat', '{}', true, false, now(), now()); \
         INSERT INTO git_provider_connections (id, provider_id, user_id, account_name, account_type, scope, is_active, created_at, updated_at) \
         VALUES (9701, 9701, 9701, 'acme', 'User', 'personal', true, now(), now())",
    )
    .await
    .unwrap();
    let session_id = harness.plan_session(plan(ImportSource::Vercel, true));
    {
        let mut sessions = harness.orchestrator.sessions_write().unwrap();
        let session = sessions.get_mut(&session_id).unwrap();
        session.git_provider_connection_id = Some(9701);
        session.repo_owner = Some("acme".to_string());
        session.repo_name = Some("private".to_string());
    }

    let refused = harness
        .execute(&session_id, "taken-back", false, false)
        .await;
    assert!(
        matches!(
            refused,
            Err(ImportServiceError::ConnectionAccess(
                temps_git::ConnectionAccessError::NotShared {
                    connection_id: 9701,
                    ..
                }
            ))
        ),
        "the connection is checked when the plan runs"
    );
    let created = projects::Entity::find()
        .filter(projects::Column::Name.eq("taken-back"))
        .count(db)
        .await
        .unwrap();
    assert_eq!(created, 0, "nothing was created");
}

#[tokio::test]
async fn a_failed_import_without_starting_is_an_error() {
    let Some(harness) = Harness::new().await else {
        return;
    };
    let mut broken = plan(ImportSource::Coolify, false);
    broken.environment.name = "no-such-environment".to_string();
    let session_id = harness.plan_session(broken);
    let error = harness
        .execute(&session_id, "Broken", false, false)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no-such-environment"), "{error}");
    assert_eq!(harness.queue.deployments(), 0);
    assert!(harness
        .orchestrator
        .get_status(USER, &session_id)
        .await
        .is_ok());
}

/// `plan` with one managed cache to create, named so that its container and
/// volume are recognizable on a shared Docker.
fn plan_with_cache(source: ImportSource) -> ImportPlan {
    let mut plan = plan(source, true);
    plan.services = vec![ServicePlan {
        name: "cache".to_string(),
        service_type: "redis".to_string(),
        version: None,
        parameters: HashMap::new(),
        env_var_mappings: HashMap::new(),
        action: ServiceAction::Create,
        action_description: String::new(),
        data_implications: vec![],
    }];
    plan
}

/// A name no other run on this Docker uses.
fn unique_project_name(prefix: &str) -> String {
    format!("{prefix}-{}", &Uuid::new_v4().simple().to_string()[..10])
}

/// Names of the containers and volumes whose name contains `part`.
async fn docker_resources_named(part: &str) -> Vec<String> {
    let docker = bollard::Docker::connect_with_local_defaults().unwrap();
    let filters = HashMap::from([("name".to_string(), vec![part.to_string()])]);
    let containers = docker
        .list_containers(Some(
            bollard::query_parameters::ListContainersOptionsBuilder::new()
                .all(true)
                .filters(&filters)
                .build(),
        ))
        .await
        .unwrap();
    let volumes = docker
        .list_volumes(Some(
            bollard::query_parameters::ListVolumesOptionsBuilder::new()
                .filters(&filters)
                .build(),
        ))
        .await
        .unwrap();
    containers
        .into_iter()
        .flat_map(|container| container.names.unwrap_or_default())
        .chain(
            volumes
                .volumes
                .unwrap_or_default()
                .into_iter()
                .map(|volume| volume.name),
        )
        .collect()
}

/// A service row with no container behind it.
async fn insert_service(db: &DatabaseConnection, name: &str) -> external_services::Model {
    let now = chrono::Utc::now();
    external_services::ActiveModel {
        name: Set(name.to_string()),
        service_type: Set("redis".to_string()),
        status: Set("running".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
}

async fn service_names(db: &DatabaseConnection) -> Vec<String> {
    let mut names: Vec<_> = external_services::Entity::find()
        .all(db)
        .await
        .unwrap()
        .into_iter()
        .map(|service| service.name)
        .collect();
    names.sort();
    names
}

/// The connection is shared when the import starts and taken back while its
/// services are created, so creating the project is what is refused. The
/// services had no other purpose: none is left, nor anything they ran in.
#[tokio::test]
async fn a_refused_import_leaves_no_service_behind() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let Some(harness) = Harness::new().await else {
        return;
    };
    let db = harness.test_db.db.as_ref();
    db.execute_unprepared(
        "INSERT INTO users (id, name, email, created_at, updated_at) \
         VALUES (9702, 'Owner', 'owner-9702@example.com', now(), now()); \
         INSERT INTO git_providers (id, name, provider_type, auth_method, auth_config, is_active, is_default, created_at, updated_at) \
         VALUES (9702, 'Example', 'github', 'pat', '{}', true, false, now(), now()); \
         INSERT INTO git_provider_connections (id, provider_id, user_id, account_name, account_type, scope, is_active, created_at, updated_at) \
         VALUES (9702, 9702, 9702, 'acme', 'User', 'team', true, now(), now())",
    )
    .await
    .unwrap();
    insert_service(db, "already-here").await;
    db.execute_unprepared(
        "CREATE FUNCTION take_connection_back() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN \
           UPDATE git_provider_connections SET scope = 'personal' WHERE id = 9702; \
           RETURN NEW; \
         END $$; \
         CREATE TRIGGER take_connection_back AFTER INSERT ON external_services \
         FOR EACH ROW EXECUTE FUNCTION take_connection_back()",
    )
    .await
    .unwrap();
    let project_name = unique_project_name("refused");
    let session_id = harness.plan_session(plan_with_cache(ImportSource::Caprover));
    harness
        .orchestrator
        .sessions_write()
        .unwrap()
        .get_mut(&session_id)
        .unwrap()
        .git_provider_connection_id = Some(9702);

    let error = harness
        .execute(&session_id, &project_name, false, false)
        .await
        .expect_err("the connection was taken back before the project was created");

    let resources = docker_resources_named(&project_name).await;
    assert!(
        matches!(&error, ImportServiceError::ExecutionFailed(cause)
            if cause.contains("Failed to create project") && cause.contains("9702")),
        "{error}"
    );
    assert_eq!(
        service_names(db).await,
        ["already-here"],
        "only the service that existed before remains"
    );
    assert!(
        resources.is_empty(),
        "no container or volume is left: {resources:?}"
    );
    assert_eq!(
        projects::Entity::find().count(db).await.unwrap(),
        0,
        "no project was created"
    );
    // The trigger only fires on a creation, so the import did create one.
    let scope: String = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT scope FROM git_provider_connections WHERE id = 9702",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "scope")
        .unwrap();
    assert_eq!(scope, "personal");
}

/// Once the project exists its variables point at the services, so a later
/// failure keeps them and says which they are.
#[tokio::test]
async fn an_import_failing_after_its_project_exists_names_the_services_it_keeps() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let Some(harness) = Harness::new().await else {
        return;
    };
    let db = harness.test_db.db.as_ref();
    let project_name = unique_project_name("halfway");
    let mut broken = plan_with_cache(ImportSource::Caprover);
    broken.environment.name = "no-such-environment".to_string();
    let session_id = harness.plan_session(broken);

    let error = harness
        .execute(&session_id, &project_name, false, false)
        .await
        .unwrap_err();

    let kept = external_services::Entity::find().all(db).await.unwrap();
    // Before asserting, so a failure leaves nothing running.
    for service in &kept {
        harness
            .orchestrator
            .resource_executor
            .external_services()
            .delete_service(service.id)
            .await
            .unwrap();
    }
    assert_eq!(kept.len(), 1, "{kept:?}");
    let ImportServiceError::ExecutionFailedLeavingServices {
        cause, services, ..
    } = &error
    else {
        panic!("the kept service must be reported: {error}");
    };
    assert!(cause.contains("no-such-environment"), "{cause}");
    assert!(
        services.contains(&format!("'{project_name}-cache' (id {};", kept[0].id)),
        "{services}"
    );
}

/// Only what the run created is removed, and not even that once another
/// project uses it: it is reported by name instead.
#[tokio::test]
async fn a_service_another_project_uses_is_reported_and_kept() {
    let Some(harness) = Harness::new().await else {
        return;
    };
    let db = harness.test_db.db.as_ref();
    let service = insert_service(db, "shop-cache").await;
    db.execute_unprepared(&format!(
        "INSERT INTO projects (id, name, slug, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at) \
         VALUES (9703, 'Neighbour', 'neighbour', '', '', '.', 'main', 'nixpacks', now(), now()); \
         INSERT INTO project_services (project_id, service_id, created_at, updated_at) VALUES (9703, {}, now(), now())",
        service.id
    ))
    .await
    .unwrap();
    let last_project_id = harness.orchestrator.last_project_id().await.unwrap();
    assert_eq!(last_project_id, Some(9703));
    let created = [super::super::resource_executor::CreatedServiceRecord {
        plan_name: "cache".to_string(),
        plan_type: "redis".to_string(),
        info: temps_providers::ExternalServiceInfo {
            id: service.id,
            name: service.name.clone(),
            service_type: temps_providers::externalsvc::ServiceType::Redis,
            version: None,
            status: service.status.clone(),
            connection_info: None,
            created_at: service.created_at.to_rfc3339(),
            updated_at: service.updated_at.to_rfc3339(),
            node_id: None,
            topology: "standalone".to_string(),
            members: vec![],
            error_message: None,
            metrics_enabled: false,
            continuous_archive_s3_source_id: None,
            continuous_archive_pinned_at: None,
            readiness: None,
        },
        local_url: None,
        source_url: None,
    }];

    // The neighbour has the name the import asked for, but was there before.
    let error = harness
        .orchestrator
        .roll_back_created_services(
            "Neighbour",
            last_project_id,
            &created,
            "the name is taken".to_string(),
        )
        .await;

    let message = error.to_string();
    assert!(message.contains("the name is taken"), "{message}");
    assert!(
        message.contains(&format!("'shop-cache' (id {};", service.id))
            && message.contains("linked"),
        "{message}"
    );
    assert_eq!(service_names(db).await, ["shop-cache"]);
}
