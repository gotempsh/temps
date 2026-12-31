// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who autofix acts as: the signed-in user, or the API key they used, checked
//! again each time an incident does something. Over a migrated PostgreSQL;
//! skipped when no container runtime is available.

use std::sync::Mutex as StdMutex;

use axum::extract::{Path, State};
use axum::{Extension, Json};
use sea_orm::sea_query::{LockBehavior, LockType};
use temps_auth::permissions::Role;
use temps_auth::RequireAuth;
use temps_entities::{api_keys, roles, user_roles, users};
use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

use super::*;
use crate::autofix_handlers::{self, AutofixState};
use crate::unattended::UnattendedApiKey;

/// Fails if an agent's turn is ever started: these tests stop before one.
struct NoModel;

#[async_trait::async_trait]
impl temps_ai::AiService for NoModel {
    async fn is_available(&self) -> bool {
        false
    }

    async fn complete(
        &self,
        _request: temps_ai::AiRequest,
    ) -> Result<temps_ai::AiResponse, temps_ai::AiError> {
        Err(temps_ai::AiError::NotAvailable)
    }

    async fn chat_stream(
        &self,
        _request: temps_ai::ChatTurnRequest,
    ) -> Result<temps_ai::TokenStream, temps_ai::AiError> {
        Err(temps_ai::AiError::NotAvailable)
    }

    async fn chat_stream_turn(
        &self,
        _request: temps_ai::ChatTurnRequest,
    ) -> Result<temps_ai::ChatTurnStream, temps_ai::AiError> {
        Err(temps_ai::AiError::NotAvailable)
    }
}

struct NoQueue;

#[async_trait::async_trait]
impl temps_core::JobQueue for NoQueue {
    async fn send(&self, _job: temps_core::Job) -> Result<(), temps_core::QueueError> {
        Ok(())
    }

    fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
        panic!("these tests never subscribe to the job queue")
    }
}

/// Every audit entry written: its type and its serialized form.
#[derive(Default)]
struct RecordedAudit(StdMutex<Vec<(String, String)>>);

#[async_trait::async_trait]
impl AuditLogger for RecordedAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        let entry = (operation.operation_type(), operation.serialize()?);
        self.0.lock().expect("audit log").push(entry);
        Ok(())
    }
}

impl RecordedAudit {
    fn key_id_of(&self, operation: &str) -> Option<serde_json::Value> {
        let entries = self.0.lock().expect("audit log");
        let (_, entry) = entries.iter().rfind(|(kind, _)| kind == operation)?;
        let entry: serde_json::Value = serde_json::from_str(entry).expect("audit JSON");
        Some(entry["api_key_id"].clone())
    }
}

struct Fixture {
    // Dropped last: it removes the schema the rest reads.
    service: Arc<AutofixService>,
    audit: Arc<RecordedAudit>,
    db: Arc<DatabaseConnection>,
    project_id: i32,
    user_id: i32,
    _database: TestDatabase,
}

impl Fixture {
    async fn new(test: &str) -> Option<Self> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                println!("Skipping {test}: {error}");
                return None;
            }
            Err(error) => panic!("{test}: database setup failed: {error}"),
        };
        let db = database.db.clone();
        let user_id = insert_user(&db, "maintainer").await;
        let project_id = projects::ActiveModel {
            name: Set("Storefront".into()),
            slug: Set("storefront".into()),
            repo_name: Set("example-repository".into()),
            repo_owner: Set("example-owner".into()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            main_branch: Set("main".into()),
            directory: Set("/".into()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert project")
        .id;

        let encryption = Arc::new(
            temps_core::EncryptionService::new(&"0".repeat(64)).expect("test encryption key"),
        );
        let config = Arc::new(temps_config::ConfigService::new(
            Arc::new(
                temps_config::ServerConfig::new(
                    "127.0.0.1:3000".to_string(),
                    "postgresql://test".to_string(),
                    None,
                    None,
                )
                .expect("test server config"),
            ),
            db.clone(),
        ));
        let git = Arc::new(GitProviderManager::new(
            db.clone(),
            encryption,
            Arc::new(NoQueue),
            config,
            Arc::new(temps_core::NoopAuditLogger),
        ));
        let audit = Arc::new(RecordedAudit::default());
        let service = Arc::new(AutofixService::new(
            db.clone(),
            Arc::new(ConversationService::new(
                db.clone(),
                Arc::new(NoModel),
                Vec::new(),
            )),
            Arc::new(ApplicationService::new(db.clone())),
            None,
            Some(git),
            None,
            audit.clone(),
            std::env::temp_dir(),
        ));
        Some(Self {
            service,
            audit,
            db,
            project_id,
            user_id,
            _database: database,
        })
    }

    fn signed_in(&self) -> UnattendedPrincipal {
        UnattendedPrincipal {
            user_id: self.user_id,
            api_key: None,
        }
    }

    /// A key of the maintainer holding `permissions`, and the principal of a
    /// request made with it from 203.0.113.7.
    async fn key(&self, permissions: &[Permission]) -> UnattendedPrincipal {
        let names: Vec<String> = permissions.iter().map(ToString::to_string).collect();
        let name = format!("key-{}", uuid::Uuid::new_v4());
        let key = api_keys::ActiveModel {
            name: Set(name.clone()),
            key_hash: Set(name.clone()),
            key_prefix: Set("tk_test_".into()),
            user_id: Set(self.user_id),
            role_type: Set("custom".into()),
            permissions: Set(Some(serde_json::to_string(&names).expect("permissions"))),
            is_active: Set(true),
            expires_at: Set(Some(Utc::now() + chrono::Duration::hours(1))),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .expect("insert API key");
        UnattendedPrincipal {
            user_id: self.user_id,
            api_key: Some(UnattendedApiKey {
                id: key.id,
                source: Some("203.0.113.7".parse().expect("address")),
            }),
        }
    }

    async fn change_key(
        &self,
        principal: &UnattendedPrincipal,
        change: impl FnOnce(&mut api_keys::ActiveModel),
    ) {
        let mut key = api_keys::ActiveModel {
            id: Set(principal.api_key_id().expect("a key")),
            ..Default::default()
        };
        change(&mut key);
        key.update(self.db.as_ref()).await.expect("change API key");
    }

    async fn change_project(&self, change: impl FnOnce(&mut projects::ActiveModel)) {
        let mut project = projects::ActiveModel {
            id: Set(self.project_id),
            ..Default::default()
        };
        change(&mut project);
        project
            .update(self.db.as_ref())
            .await
            .expect("change project");
    }

    /// Put a new deployment in production, built from `commit`, from an
    /// uploaded source bundle, or from neither.
    async fn production_deployment(&self, commit: Option<&str>, bundle_id: Option<i32>) {
        self.deploy_to_production(
            commit,
            deployments::DeploymentMetadata {
                source_bundle_id: bundle_id,
                ..Default::default()
            },
        )
        .await;
    }

    async fn deploy_to_production(
        &self,
        commit: Option<&str>,
        metadata: deployments::DeploymentMetadata,
    ) {
        let existing = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(self.project_id))
            .one(self.db.as_ref())
            .await
            .expect("read environments");
        let environment_id = match existing {
            Some(environment) => environment.id,
            None => {
                environments::ActiveModel {
                    project_id: Set(self.project_id),
                    name: Set("Production".into()),
                    slug: Set("production".into()),
                    subdomain: Set("storefront-production".into()),
                    host: Set("storefront.example.test".into()),
                    upstreams: Set(Default::default()),
                    created_at: Set(Utc::now()),
                    updated_at: Set(Utc::now()),
                    ..Default::default()
                }
                .insert(self.db.as_ref())
                .await
                .expect("insert environment")
                .id
            }
        };
        let deployment = deployments::ActiveModel {
            project_id: Set(self.project_id),
            environment_id: Set(environment_id),
            slug: Set(uuid::Uuid::new_v4().to_string()),
            state: Set("completed".into()),
            commit_sha: Set(commit.map(str::to_string)),
            metadata: Set(Some(metadata)),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .expect("insert deployment");
        environments::ActiveModel {
            id: Set(environment_id),
            current_deployment_id: Set(Some(deployment.id)),
            ..Default::default()
        }
        .update(self.db.as_ref())
        .await
        .expect("deploy to production");
    }

    async fn error_group(&self) -> i32 {
        error_groups::ActiveModel {
            title: Set("TypeError: total is undefined".into()),
            error_type: Set("TypeError".into()),
            first_seen: Set(Utc::now()),
            last_seen: Set(Utc::now()),
            total_count: Set(1),
            status: Set("unresolved".into()),
            ignore_user_count: Set(0),
            ignore_forever: Set(false),
            resolved_in_next_release: Set(false),
            issue_type: Set("error".into()),
            project_id: Set(self.project_id),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .expect("insert error group")
        .id
    }

    /// An open incident for a new error group, started by `owner`.
    async fn incident(&self, owner: UnattendedPrincipal) -> autofix_incidents::Model {
        let group = self.error_group().await;
        let (incident, created) = self
            .service
            .open_incident(self.project_id, group, owner, "manual")
            .await
            .expect("open incident");
        assert!(created);
        incident
    }

    async fn turn_on(&self, owner: UnattendedPrincipal) -> AutofixSettingsResponse {
        self.service
            .update_settings(self.project_id, owner, settings(Some("propose")))
            .await
            .expect("turn autofix on")
    }

    async fn settings_row(&self) -> project_autofix_settings::Model {
        self.service
            .settings_row(self.project_id)
            .await
            .expect("read settings")
            .expect("settings exist")
    }

    /// What a crash in production does: opens an incident, or not.
    async fn incidents_after_a_crash(&self) -> Vec<autofix_incidents::Model> {
        let group = self.error_group().await;
        self.service
            .handle_group_opened(&ErrorGroupOpenedJob {
                project_id: self.project_id,
                error_group_id: group,
                environment_id: None,
                regression: false,
            })
            .await;
        autofix_incidents::Entity::find()
            .filter(autofix_incidents::Column::ErrorGroupId.eq(group))
            .all(self.db.as_ref())
            .await
            .expect("read incidents")
    }

    async fn owner_problem(&self) -> Option<String> {
        self.service
            .capability(self.project_id)
            .await
            .expect("capability")
            .owner_problem
    }

    /// A shared Git connection. Nothing listens at its address, so a request
    /// that is allowed through it fails instead of reaching a provider.
    async fn git_connection(&self) -> i32 {
        let provider = temps_entities::git_providers::ActiveModel {
            name: Set("example-git".into()),
            provider_type: Set("gitlab".into()),
            base_url: Set(Some("http://127.0.0.1:9".into())),
            api_url: Set(Some("http://127.0.0.1:9".into())),
            auth_method: Set("pat".into()),
            auth_config: Set(serde_json::json!({})),
            is_active: Set(true),
            is_default: Set(false),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .expect("insert Git provider");
        temps_entities::git_provider_connections::ActiveModel {
            provider_id: Set(provider.id),
            account_name: Set("example-owner".into()),
            account_type: Set("User".into()),
            scope: Set(temps_entities::git_provider_connections::GitConnectionScope::Team),
            is_active: Set(true),
            is_expired: Set(false),
            syncing: Set(false),
            synced_repository_count: Set(0),
            health_status: Set("unknown".into()),
            consecutive_health_failures: Set(0),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .expect("insert Git connection")
        .id
    }

    /// Deliver a finished fix of `incident` as a pull request.
    async fn deliver(
        &self,
        incident: &autofix_incidents::Model,
        connection_id: i32,
    ) -> Result<&'static str, AutofixError> {
        autofix_incidents::ActiveModel {
            id: Set(incident.id),
            status: Set("working".into()),
            ..Default::default()
        }
        .update(self.db.as_ref())
        .await
        .expect("incident is working");
        let evidence = Evidence::default();
        let assessment = evidence::assess(&evidence);
        self.service
            .deliver_pull_request(
                incident,
                "sbx_example",
                "/workspace",
                &CollectedEvidence {
                    evidence,
                    patch: PatchFile::Complete("diff --git a/a.js b/a.js\n".into()),
                    files: vec![("a.js".into(), b"fixed".to_vec())],
                    deleted: Vec::new(),
                },
                &assessment,
                &AgentReport::default(),
                PullRequestTarget {
                    connection_id,
                    repo_owner: "example-owner",
                    repo_name: "example-repository",
                    main_branch: "main",
                    commit_sha: "0123456789abcdef0123456789abcdef01234567",
                },
            )
            .await
    }

    /// `principal` as the request that carried it.
    async fn request(&self, principal: &UnattendedPrincipal) -> RequireAuth {
        RequireAuth(
            self.service
                .conversations
                .authorization_for_unattended(principal)
                .await
                .expect("the caller may act"),
        )
    }

    fn state(&self) -> State<Arc<AutofixState>> {
        State(Arc::new(AutofixState {
            autofix: self.service.clone(),
            audit_service: self.audit.clone(),
            project_access_checker: None,
        }))
    }
}

async fn insert_user(db: &DatabaseConnection, name: &str) -> i32 {
    users::ActiveModel {
        name: Set(name.into()),
        email: Set(format!("{name}@example.test")),
        email_verified: Set(true),
        must_change_password: Set(false),
        mfa_enabled: Set(false),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert user")
    .id
}

fn settings(mode: Option<&str>) -> UpdateAutofixSettingsRequest {
    UpdateAutofixSettingsRequest {
        mode: mode.map(str::to_string),
        min_confidence: None,
        protected_paths: None,
        test_command: None,
        ai_provider: None,
        ai_model: None,
    }
}

fn metadata() -> Extension<temps_core::RequestMetadata> {
    Extension(temps_core::RequestMetadata {
        ip_address: "203.0.113.7".into(),
        user_agent: "owner-tests".into(),
        headers: axum::http::HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "http://localhost".into(),
        scheme: "http".into(),
        host: "localhost".into(),
        is_secure: false,
    })
}

/// The two permissions an incident needs.
const RUNS_INCIDENTS: [Permission; 2] = [Permission::ProjectsWrite, Permission::SandboxesExec];

fn refusal(result: Result<impl Sized, AutofixError>) -> String {
    match result {
        Ok(_) => panic!("expected a refusal"),
        Err(
            error
            @ (AutofixError::OwnerCannotAct { .. } | AutofixError::NeedsRepositoryRead { .. }),
        ) => error.to_string(),
        Err(error) => panic!("expected a refusal, got {error:?}"),
    }
}

/// The owner a stored row gives is the caller that wrote it, and acts with
/// what that caller holds.
#[tokio::test]
async fn an_incident_acts_with_what_its_key_allows() {
    let Some(fixture) = Fixture::new("an_incident_acts_with_what_its_key_allows").await else {
        return;
    };
    let key = fixture.key(&RUNS_INCIDENTS).await;
    let incident = fixture.incident(key).await;
    assert_eq!(incident_owner(&incident), key);
    let auth = fixture
        .service
        .owner_authorization(fixture.project_id, &incident_owner(&incident))
        .await
        .expect("the key may act");
    assert_eq!(auth.api_key_id(), key.api_key_id());
    for permission in RUNS_INCIDENTS {
        assert!(auth.has_permission(&permission), "{permission}");
    }
    // The user holds these; the key was not given them.
    for permission in [Permission::EnvironmentsRead, Permission::DeploymentsCreate] {
        assert!(!auth.has_permission(&permission), "{permission}");
    }

    let signed_in = fixture.incident(fixture.signed_in()).await;
    assert_eq!(incident_owner(&signed_in), fixture.signed_in());
    let auth = fixture
        .service
        .owner_authorization(fixture.project_id, &incident_owner(&signed_in))
        .await
        .expect("the user may act");
    assert_eq!(auth.effective_role, Role::User);
    assert!(auth.has_permission(&Permission::EnvironmentsRead));
}

#[tokio::test]
async fn a_key_that_cannot_run_an_incident_starts_none() {
    let Some(fixture) = Fixture::new("a_key_that_cannot_run_an_incident_starts_none").await else {
        return;
    };
    for (held, missing) in [
        (Permission::ProjectsWrite, "sandboxes:exec"),
        (Permission::SandboxesExec, "projects:write"),
    ] {
        let key = fixture.key(&[held]).await;
        let group = fixture.error_group().await;
        let error = refusal(
            fixture
                .service
                .open_incident(fixture.project_id, group, key, "manual")
                .await,
        );
        assert!(error.contains(missing), "{error}");
        let error = refusal(
            fixture
                .service
                .update_settings(fixture.project_id, key, settings(Some("propose")))
                .await,
        );
        assert!(error.contains(missing), "{error}");
    }
    assert!(
        fixture
            .service
            .settings_row(fixture.project_id)
            .await
            .expect("read settings")
            .is_none(),
        "a refused change stores nothing"
    );

    // Turning autofix off, or pausing it, starts nothing and stays allowed.
    let key = fixture.key(&[Permission::ProjectsWrite]).await;
    fixture.turn_on(fixture.signed_in()).await;
    let paused = fixture
        .service
        .set_paused(fixture.project_id, key, true)
        .await
        .expect("pause");
    assert!(paused.paused);
    refusal(
        fixture
            .service
            .set_paused(fixture.project_id, key, false)
            .await,
    );
    assert!(
        fixture.settings_row().await.paused,
        "a refused resume stays paused"
    );
    fixture
        .service
        .update_settings(fixture.project_id, key, settings(Some("off")))
        .await
        .expect("turn off");
}

/// A policy that starts incidents needs `git_repositories:read` where the
/// incidents copy the project's repository, and only there.
#[tokio::test]
async fn settings_need_repository_read_where_incidents_copy_the_repository() {
    let Some(fixture) =
        Fixture::new("settings_need_repository_read_where_incidents_copy_the_repository").await
    else {
        return;
    };
    let without_read = fixture.key(&RUNS_INCIDENTS).await;
    let with_read = fixture
        .key(&[
            Permission::ProjectsWrite,
            Permission::SandboxesExec,
            Permission::GitRepositoriesRead,
        ])
        .await;
    let save = |owner| {
        fixture
            .service
            .update_settings(fixture.project_id, owner, settings(Some("propose")))
    };

    // No Git connection: incidents have no repository to copy.
    save(without_read).await.expect("nothing to copy");
    assert_eq!(fixture.owner_problem().await, None);

    let connection_id = fixture.git_connection().await;
    fixture
        .change_project(|project| project.git_provider_connection_id = Set(Some(connection_id)))
        .await;
    // Settings that were fine when they were saved say what they need now.
    let problem = fixture.owner_problem().await.expect("a problem");
    assert!(
        problem.starts_with("API key") && problem.contains("git_repositories:read permission"),
        "{problem}"
    );
    for owner in [with_read, fixture.signed_in()] {
        save(owner).await.expect("may read the repository");
        assert_eq!(fixture.owner_problem().await, None);
        assert_eq!(settings_owner(&fixture.settings_row().await), Some(owner));
    }
    let error = refusal(save(without_read).await);
    assert!(
        error.contains(&format!(
            "API key {} does not hold the git_repositories:read permission",
            without_read.api_key_id().expect("a key")
        )),
        "{error}"
    );
    assert_eq!(
        settings_owner(&fixture.settings_row().await),
        Some(fixture.signed_in()),
        "a refused change keeps the previous owner"
    );

    // The route answers with the reason, as a 403.
    let Err(problem) = autofix_handlers::update_settings(
        fixture.request(&without_read).await,
        fixture.state(),
        metadata(),
        Path(fixture.project_id),
        Json(settings(Some("auto_merge"))),
    )
    .await
    else {
        panic!("the route must refuse the key");
    };
    assert_eq!(problem.status_code, axum::http::StatusCode::FORBIDDEN);
    assert_eq!(fixture.settings_row().await.mode, "propose");

    // Pausing, changing a paused policy and turning it off start nothing.
    // Resuming does.
    let set_paused = |owner, paused| {
        fixture
            .service
            .set_paused(fixture.project_id, owner, paused)
    };
    set_paused(without_read, true).await.expect("pause");
    save(without_read).await.expect("change while paused");
    // Whoever resumes becomes the one automatic incidents act as, so queued
    // incidents of an owner who can read the repository do not change that.
    let error = refusal(set_paused(without_read, false).await);
    assert!(
        error.contains("do that signed in, or with an API key that holds git_repositories:read"),
        "{error}"
    );
    assert!(fixture.settings_row().await.paused);
    set_paused(with_read, false).await.expect("resume");
    assert_eq!(
        settings_owner(&fixture.settings_row().await),
        Some(with_read),
        "automatic incidents act as whoever resumed"
    );
    fixture
        .service
        .update_settings(fixture.project_id, without_read, settings(Some("off")))
        .await
        .expect("turn off");
}

/// Commit `change` once another connection waits for a row it wrote.
async fn commit_once_waited_for(fixture: &Fixture, change: DatabaseTransaction) {
    let backend: i32 = change
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT pg_backend_pid() AS pid",
        ))
        .await
        .expect("read the backend")
        .expect("a backend")
        .try_get("", "pid")
        .expect("its pid");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let waiting = fixture
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT 1 AS waiting FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
                [backend.into()],
            ))
            .await
            .expect("read what waits");
        if waiting.is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "nothing waited for the change");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    change.commit().await.expect("commit the change");
}

/// Two people saving a project's first settings take turns: the second save
/// adds to the first.
#[tokio::test]
async fn two_first_saves_take_turns() {
    let Some(fixture) = Fixture::new("two_first_saves_take_turns").await else {
        return;
    };
    // The first save is written but not committed when the second begins.
    let first = fixture.db.begin().await.expect("begin the first save");
    project_autofix_settings::ActiveModel {
        project_id: Set(fixture.project_id),
        mode: Set("propose".into()),
        min_confidence: Set(2),
        protected_paths: Set(serde_json::json!(["billing/**"])),
        paused: Set(false),
        owner_user_id: Set(Some(fixture.user_id)),
        owner_access_recorded: Set(true),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(&first)
    .await
    .expect("first save");
    let key = fixture.key(&RUNS_INCIDENTS).await;
    let second = tokio::spawn({
        let service = fixture.service.clone();
        let project_id = fixture.project_id;
        let mut request = settings(None);
        request.test_command = Some("npm test".into());
        async move { service.update_settings(project_id, key, request).await }
    });
    commit_once_waited_for(&fixture, first).await;

    let saved = second
        .await
        .expect("the second save ran")
        .expect("the second save succeeds");
    assert_eq!(saved.mode, "propose");
    assert_eq!(saved.min_confidence, 2);
    assert_eq!(saved.protected_paths, ["billing/**"]);
    assert_eq!(saved.test_command.as_deref(), Some("npm test"));
    assert_eq!(settings_owner(&fixture.settings_row().await), Some(key));
}

/// From the moment a save reads the settings until it ends, nobody else can
/// change them: what it decided on is what it writes over.
#[tokio::test]
async fn a_save_holds_the_settings_it_decides_on() {
    let Some(fixture) = Fixture::new("a_save_holds_the_settings_it_decides_on").await else {
        return;
    };
    fixture.turn_on(fixture.signed_in()).await;
    let take_now = || async {
        project_autofix_settings::Entity::find_by_id(fixture.project_id)
            .lock_with_behavior(LockType::Update, LockBehavior::Nowait)
            .one(fixture.db.as_ref())
            .await
    };

    let save = fixture.db.begin().await.expect("begin a save");
    let row = fixture
        .service
        .lock_settings_row(&save, fixture.project_id)
        .await
        .expect("read the settings");
    assert_eq!(row.mode, "propose", "existing settings are kept");
    let error = take_now().await.expect_err("the row is held").to_string();
    assert!(error.contains("could not obtain lock"), "{error}");
    save.rollback().await.expect("end the save");
    take_now().await.expect("the row is free again");
}

/// Counts how often someone's access to the project is looked up.
#[derive(Default)]
struct CountedAccess(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl ProjectAccessChecker for CountedAccess {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(true)
    }
}

/// Whether the owner may start incidents is looked up only for a save that
/// starts them.
#[tokio::test]
async fn only_a_save_that_starts_incidents_looks_up_the_owner() {
    let Some(fixture) = Fixture::new("only_a_save_that_starts_incidents_looks_up_the_owner").await
    else {
        return;
    };
    let access = Arc::new(CountedAccess::default());
    fixture.service.bind_project_access_checker(access.clone());
    let lookups = || access.0.swap(0, std::sync::atomic::Ordering::SeqCst);
    let owner = fixture.signed_in();
    let save = |mode| {
        fixture
            .service
            .update_settings(fixture.project_id, owner, settings(mode))
    };
    let set_paused = |paused| {
        fixture
            .service
            .set_paused(fixture.project_id, owner, paused)
    };

    save(None).await.expect("first save, off");
    set_paused(false).await.expect("resume while off");
    assert_eq!(lookups(), 0, "off");
    save(Some("propose")).await.expect("turn on");
    assert_eq!(lookups(), 1, "turned on");
    save(None).await.expect("change while on");
    assert_eq!(lookups(), 1, "changed while on");
    set_paused(true).await.expect("pause");
    save(Some("auto_merge")).await.expect("change while paused");
    assert_eq!(lookups(), 0, "paused");
    set_paused(false).await.expect("resume");
    assert_eq!(lookups(), 1, "resumed");
    save(Some("off")).await.expect("turn off");
    assert_eq!(lookups(), 0, "turned off");
}

/// A resume that lands while other settings are being saved counts: the save
/// is held to what an active policy needs.
#[tokio::test]
async fn a_save_during_a_resume_is_held_to_what_an_active_policy_needs() {
    let Some(fixture) =
        Fixture::new("a_save_during_a_resume_is_held_to_what_an_active_policy_needs").await
    else {
        return;
    };
    let connection_id = fixture.git_connection().await;
    fixture
        .change_project(|project| project.git_provider_connection_id = Set(Some(connection_id)))
        .await;
    fixture.turn_on(fixture.signed_in()).await;
    fixture
        .service
        .set_paused(fixture.project_id, fixture.signed_in(), true)
        .await
        .expect("pause");
    let key = fixture.key(&RUNS_INCIDENTS).await;

    // The resume is written but not committed when the save begins.
    let resume = fixture.db.begin().await.expect("begin the resume");
    project_autofix_settings::ActiveModel {
        project_id: Set(fixture.project_id),
        paused: Set(false),
        ..Default::default()
    }
    .update(&resume)
    .await
    .expect("resume");
    let save = tokio::spawn({
        let service = fixture.service.clone();
        let project_id = fixture.project_id;
        let mut request = settings(None);
        request.test_command = Some("npm test".into());
        async move { service.update_settings(project_id, key, request).await }
    });
    commit_once_waited_for(&fixture, resume).await;

    let error = refusal(save.await.expect("the save ran"));
    assert!(error.contains("git_repositories:read"), "{error}");
    let row = fixture.settings_row().await;
    assert!(!row.paused, "the resume stands");
    assert_eq!(settings_owner(&row), Some(fixture.signed_in()));
    assert_eq!(row.test_command, None);
}

/// A project that takes any kind of deployment is held to what its latest
/// production deployment came from.
#[tokio::test]
async fn a_flexible_project_needs_repository_read_for_a_repository_deployment() {
    let Some(fixture) =
        Fixture::new("a_flexible_project_needs_repository_read_for_a_repository_deployment").await
    else {
        return;
    };
    let connection_id = fixture.git_connection().await;
    fixture
        .change_project(|project| {
            project.git_provider_connection_id = Set(Some(connection_id));
            project.source_type = Set(SourceType::Manual);
        })
        .await;
    let key = fixture.key(&RUNS_INCIDENTS).await;
    let save = || {
        fixture
            .service
            .update_settings(fixture.project_id, key, settings(Some("propose")))
    };

    save().await.expect("nothing deployed yet");
    fixture.production_deployment(None, None).await;
    save().await.expect("an image has no source to copy");
    fixture.production_deployment(COMMIT, None).await;
    let error = refusal(save().await);
    assert!(error.contains("git_repositories:read"), "{error}");
    fixture.production_deployment(COMMIT, Some(41)).await;
    save().await.expect("an upload is not copied through Git");
}

const COMMIT: Option<&str> = Some("0123456789abcdef0123456789abcdef01234567");

/// A Git project is held to what its latest production deployment came from,
/// and to Git when that is not known. Whether it takes uploads makes no
/// difference: any Git project can run an image or static files.
#[tokio::test]
async fn a_git_project_is_judged_by_its_deployment() {
    let Some(fixture) = Fixture::new("a_git_project_is_judged_by_its_deployment").await else {
        return;
    };
    let connection_id = fixture.git_connection().await;
    let accept_uploads = |accept| {
        fixture.change_project(move |project| {
            project.git_provider_connection_id = Set(Some(connection_id));
            project.source_type = Set(SourceType::Git);
            project.allow_alternate_sources = Set(Some(accept));
        })
    };
    let made_from = |source_type| deployments::DeploymentMetadata {
        deployment_source_type: Some(source_type),
        ..Default::default()
    };
    let key = fixture.key(&RUNS_INCIDENTS).await;
    let save = || {
        fixture
            .service
            .update_settings(fixture.project_id, key, settings(Some("propose")))
    };
    accept_uploads(false).await;

    let error = refusal(save().await);
    assert!(
        error.contains("git_repositories:read"),
        "nothing deployed yet: {error}"
    );
    fixture.production_deployment(None, None).await;
    let error = refusal(save().await);
    assert!(
        error.contains("git_repositories:read"),
        "deployed from an unknown source: {error}"
    );

    // An image, static files or an upload leave no repository to copy.
    for source_type in [SourceType::DockerImage, SourceType::StaticFiles] {
        fixture
            .deploy_to_production(None, made_from(source_type))
            .await;
        for uploads in [false, true] {
            accept_uploads(uploads).await;
            let case = format!("{source_type:?} is running, uploads: {uploads}");
            save()
                .await
                .unwrap_or_else(|error| panic!("{case}: {error}"));
            assert_eq!(fixture.owner_problem().await, None, "{case}");
        }
    }
    fixture
        .deploy_to_production(
            COMMIT,
            deployments::DeploymentMetadata {
                source_bundle_id: Some(41),
                ..made_from(SourceType::UploadedSource)
            },
        )
        .await;
    save().await.expect("an upload is running");
    assert_eq!(fixture.owner_problem().await, None, "an upload is running");
    let set_paused = |paused| fixture.service.set_paused(fixture.project_id, key, paused);
    set_paused(true).await.expect("pause");
    set_paused(false).await.expect("resume");

    // No longer taking uploads does not change what is running.
    accept_uploads(false).await;
    save().await.expect("an upload is still running");
    assert_eq!(fixture.owner_problem().await, None);

    // A later deployment from Git: the settings stand and the page warns.
    fixture.production_deployment(COMMIT, None).await;
    assert_eq!(fixture.settings_row().await.mode, "propose");
    let problem = fixture.owner_problem().await.expect("a problem");
    assert!(problem.contains("git_repositories:read"), "{problem}");
    let error = refusal(save().await);
    assert!(error.contains("git_repositories:read"), "{error}");
    fixture.turn_on(fixture.signed_in()).await;
    assert_eq!(fixture.owner_problem().await, None);
}

/// Whatever the settings were saved with, copying the repository asks for
/// `git_repositories:read` each time.
#[tokio::test]
async fn copying_the_repository_always_needs_repository_read() {
    let Some(fixture) = Fixture::new("copying_the_repository_always_needs_repository_read").await
    else {
        return;
    };
    let connection_id = fixture.git_connection().await;
    fixture
        .change_project(|project| {
            project.git_provider_connection_id = Set(Some(connection_id));
            project.allow_alternate_sources = Set(Some(true));
        })
        .await;
    fixture.production_deployment(None, Some(41)).await;
    let without_read = fixture.key(&RUNS_INCIDENTS).await;
    fixture.turn_on(without_read).await;

    fixture.production_deployment(COMMIT, None).await;
    let incidents = fixture.incidents_after_a_crash().await;
    assert_eq!(incidents.len(), 1, "the settings still start incidents");
    let error = fixture
        .service
        .authorize_repository_copy(&incidents[0], connection_id)
        .await
        .expect_err("the key may not read the repository");
    assert!(
        matches!(error, AutofixError::Step { .. })
            && error.to_string().contains("git_repositories:read"),
        "{error}"
    );

    let with_read = fixture
        .key(&[
            Permission::ProjectsWrite,
            Permission::SandboxesExec,
            Permission::GitRepositoriesRead,
        ])
        .await;
    let incident = fixture.incident(with_read).await;
    fixture
        .service
        .authorize_repository_copy(&incident, connection_id)
        .await
        .expect("the key may read the repository");
}

/// Everything that ends a key, or narrows it past what an incident needs,
/// stops the incidents already queued and the automatic ones.
#[tokio::test]
async fn work_stops_when_its_key_no_longer_allows_it() {
    let Some(fixture) = Fixture::new("work_stops_when_its_key_no_longer_allows_it").await else {
        return;
    };
    type Change = fn(&mut api_keys::ActiveModel);
    let changes: [(&str, Change); 4] = [
        ("revoked", |key| key.is_active = Set(false)),
        ("expired", |key| {
            key.expires_at = Set(Some(Utc::now() - chrono::Duration::minutes(1)))
        }),
        ("used from elsewhere", |key| {
            key.allowed_cidrs = Set(Some(vec!["198.51.100.0/24".into()]))
        }),
        ("narrowed", |key| {
            key.permissions = Set(Some("[\"projects:write\"]".into()))
        }),
    ];
    for (case, change) in changes {
        let key = fixture.key(&RUNS_INCIDENTS).await;
        let saved = fixture.turn_on(key).await;
        assert!(saved.owner_access_recorded, "{case}");
        assert_eq!(fixture.owner_problem().await, None, "{case}");
        let automatic = fixture.incidents_after_a_crash().await;
        assert_eq!(automatic.len(), 1, "{case}");
        assert_eq!(incident_owner(&automatic[0]), key, "{case}");

        fixture.change_key(&key, change).await;

        let error = refusal(fixture.service.run_pipeline(&automatic[0]).await);
        assert!(
            error.contains(&format!("API key {}", key.api_key_id().expect("a key"))),
            "{case}: {error}"
        );
        assert!(
            fixture.incidents_after_a_crash().await.is_empty(),
            "{case}: a new crash starts nothing"
        );
        let problem = fixture.owner_problem().await.expect("a problem");
        assert!(problem.contains("API key"), "{case}: {problem}");
        clear_incidents(&fixture).await;
    }

    // Deleted: nothing falls back to the user's own role.
    let key = fixture.key(&RUNS_INCIDENTS).await;
    fixture.turn_on(key).await;
    let incident = fixture.incident(key).await;
    api_keys::Entity::delete_by_id(key.api_key_id().expect("a key"))
        .exec(fixture.db.as_ref())
        .await
        .expect("delete API key");
    refusal(fixture.service.run_pipeline(&incident).await);
    assert!(fixture.incidents_after_a_crash().await.is_empty());

    // Someone signed in saves the settings and takes them over.
    fixture.turn_on(fixture.signed_in()).await;
    assert_eq!(fixture.owner_problem().await, None);
    assert_eq!(fixture.incidents_after_a_crash().await.len(), 1);
}

/// Close what a case left open, so the next one is not held by queue limits.
async fn clear_incidents(fixture: &Fixture) {
    autofix_incidents::Entity::delete_many()
        .filter(autofix_incidents::Column::ProjectId.eq(fixture.project_id))
        .exec(fixture.db.as_ref())
        .await
        .expect("clear incidents");
}

#[tokio::test]
async fn work_follows_the_users_current_role_and_account() {
    let Some(fixture) = Fixture::new("work_follows_the_users_current_role_and_account").await
    else {
        return;
    };
    let admin = roles::Entity::find()
        .filter(roles::Column::Name.eq("admin"))
        .one(fixture.db.as_ref())
        .await
        .expect("read roles");
    let admin_id = match admin {
        Some(role) => role.id,
        None => {
            roles::ActiveModel {
                name: Set("admin".into()),
                ..Default::default()
            }
            .insert(fixture.db.as_ref())
            .await
            .expect("insert role")
            .id
        }
    };
    user_roles::ActiveModel {
        user_id: Set(fixture.user_id),
        role_id: Set(admin_id),
        ..Default::default()
    }
    .insert(fixture.db.as_ref())
    .await
    .expect("make the user an admin");

    let held = [
        Permission::ProjectsWrite,
        Permission::SandboxesExec,
        Permission::UsersWrite,
    ];
    let key = fixture.key(&held).await;
    let owners = [fixture.signed_in(), key];
    for owner in &owners {
        let auth = fixture
            .service
            .owner_authorization(fixture.project_id, owner)
            .await
            .expect("an admin may act");
        assert!(auth.has_permission(&Permission::UsersWrite), "{owner:?}");
    }

    user_roles::Entity::delete_many()
        .filter(user_roles::Column::UserId.eq(fixture.user_id))
        .exec(fixture.db.as_ref())
        .await
        .expect("demote the user");
    for owner in &owners {
        let auth = fixture
            .service
            .owner_authorization(fixture.project_id, owner)
            .await
            .expect("a user may still run incidents");
        assert!(!auth.has_permission(&Permission::UsersWrite), "{owner:?}");
    }

    users::ActiveModel {
        id: Set(fixture.user_id),
        deleted_at: Set(Some(Utc::now())),
        ..Default::default()
    }
    .update(fixture.db.as_ref())
    .await
    .expect("delete the user");
    for owner in &owners {
        refusal(
            fixture
                .service
                .owner_authorization(fixture.project_id, owner)
                .await,
        );
    }
}

/// A key belongs to one user: stored next to another, it lends nothing.
#[tokio::test]
async fn a_key_only_acts_for_its_own_user() {
    let Some(fixture) = Fixture::new("a_key_only_acts_for_its_own_user").await else {
        return;
    };
    let mut key = fixture.key(&RUNS_INCIDENTS).await;
    key.user_id = insert_user(&fixture.db, "colleague").await;
    refusal(
        fixture
            .service
            .owner_authorization(fixture.project_id, &key)
            .await,
    );
}

/// A fix is pushed, and its pull request opened, only with
/// `git_repositories:write`. Without it the fix stays a patch to download.
#[tokio::test]
async fn a_key_without_repository_write_pushes_nothing() {
    let Some(fixture) = Fixture::new("a_key_without_repository_write_pushes_nothing").await else {
        return;
    };
    let connection_id = fixture.git_connection().await;
    let [projects_write, sandboxes_exec] = RUNS_INCIDENTS;
    let reader = fixture
        .key(&[
            projects_write,
            sandboxes_exec,
            Permission::GitRepositoriesRead,
        ])
        .await;
    let incident = fixture.incident(reader).await;
    let delivered = fixture
        .deliver(&incident, connection_id)
        .await
        .expect("the fix is kept as a patch");
    assert_eq!(delivered, "patch");
    let stored = fixture
        .service
        .get_incident(fixture.project_id, &incident.public_id)
        .await
        .expect("read incident");
    assert_eq!(stored.delivery.as_deref(), Some("patch"));
    assert_eq!((stored.branch, stored.pr_url), (None, None));
    let events = autofix_incident_events::Entity::find()
        .filter(autofix_incident_events::Column::IncidentId.eq(incident.id))
        .all(fixture.db.as_ref())
        .await
        .expect("read timeline");
    assert!(events.iter().all(|event| event.kind != "commit_pushed"));
    assert!(
        events
            .iter()
            .any(|event| event.summary.contains("git_repositories:write")),
        "the timeline says what is missing"
    );

    // The Git layer refuses each write by itself too.
    let git = fixture.service.git.as_ref().expect("git");
    let caller = temps_git::ConnectionCaller::from_auth(&fixture.request(&reader).await.0);
    let pushed = git
        .commit_files_for_user(
            connection_id,
            &caller,
            "example-owner",
            "example-repository",
            Some("autofix/1"),
            Some("main"),
            None,
            vec![("a.js".into(), b"fixed".to_vec())],
            "fix: example",
        )
        .await
        .map(|_| ());
    let opened = git
        .open_pull_request_for_user(
            connection_id,
            &caller,
            "example-owner",
            "example-repository",
            "Autofix: example",
            "Example",
            "autofix/1",
            Some("main"),
        )
        .await
        .map(|_| ());
    for refused in [pushed, opened] {
        assert!(
            matches!(
                refused,
                Err(GitProviderManagerError::ConnectionAccess(
                    temps_git::ConnectionAccessError::MissingPermission { .. }
                ))
            ),
            "{refused:?}"
        );
    }

    // With it, or signed in, the delivery goes on to the sandbox, which this
    // server does not have.
    let writer = fixture
        .key(&[
            projects_write,
            sandboxes_exec,
            Permission::GitRepositoriesRead,
            Permission::GitRepositoriesWrite,
        ])
        .await;
    for owner in [writer, fixture.signed_in()] {
        let incident = fixture.incident(owner).await;
        let error = fixture
            .deliver(&incident, connection_id)
            .await
            .expect_err("no sandbox to push from");
        assert!(
            !error.to_string().contains("git_repositories:write"),
            "{error}"
        );
    }
}

/// Every step that takes time or writes asks again: a key that ended after
/// delivery began pushes nothing, opens nothing and runs no more checks.
#[tokio::test]
async fn each_check_and_git_write_reads_the_key_again() {
    let Some(fixture) = Fixture::new("each_check_and_git_write_reads_the_key_again").await else {
        return;
    };
    let connection_id = fixture.git_connection().await;
    let git = fixture.service.git.as_ref().expect("git");
    let target = PullRequestTarget {
        connection_id,
        repo_owner: "example-owner",
        repo_name: "example-repository",
        main_branch: "main",
        commit_sha: "0123456789abcdef0123456789abcdef01234567",
    };
    let push = |incident: autofix_incidents::Model| {
        let (service, target) = (fixture.service.clone(), &target);
        async move {
            let files = vec![("a.js".into(), b"fixed".to_vec())];
            service
                .push_fix(git, &incident, target, target.commit_sha, files)
                .await
                .map(|answer| answer.map(|_| ()))
        }
    };
    let open = |incident: autofix_incidents::Model| {
        let (service, target) = (fixture.service.clone(), &target);
        async move {
            service
                .open_fix_pull_request(git, &incident, target, "autofix/1", "Example")
                .await
                .map(|answer| answer.map(|_| ()))
        }
    };
    let check = |incident: autofix_incidents::Model| {
        let service = fixture.service.clone();
        async move {
            service
                .run_check(&incident, "sbx_example", "/workspace", "npm test", "tests")
                .await
                .map(|_| ())
        }
    };

    let [projects_write, sandboxes_exec] = RUNS_INCIDENTS;
    let key = fixture
        .key(&[
            projects_write,
            sandboxes_exec,
            Permission::GitRepositoriesRead,
            Permission::GitRepositoriesWrite,
        ])
        .await;
    let incident = fixture.incident(key).await;
    // While the key allows them, each gets as far as this server can: no
    // provider answers and there is no sandbox.
    for answer in [push(incident.clone()).await, open(incident.clone()).await] {
        let error = answer.expect("the key may act").expect_err("no provider");
        assert!(
            !matches!(error, GitProviderManagerError::ConnectionAccess(_)),
            "{error:?}"
        );
    }
    let error = check(incident.clone()).await.expect_err("no sandbox");
    assert!(
        !matches!(error, AutofixError::OwnerCannotAct { .. }),
        "{error:?}"
    );

    fixture
        .change_key(&key, |key| {
            key.permissions = Set(Some(
                "[\"projects:write\",\"sandboxes:exec\",\"git_repositories:read\"]".into(),
            ))
        })
        .await;
    for answer in [push(incident.clone()).await, open(incident.clone()).await] {
        let error = answer.expect("the key may act").expect_err("refused");
        assert!(
            matches!(error, GitProviderManagerError::ConnectionAccess(_)),
            "{error:?}"
        );
    }

    fixture
        .change_key(&key, |key| key.is_active = Set(false))
        .await;
    refusal(push(incident.clone()).await);
    refusal(open(incident.clone()).await);
    refusal(check(incident).await);
}

/// Settings saved before the key was recorded say so until they are saved
/// again, and keep acting as their owner meanwhile.
#[tokio::test]
async fn settings_from_an_earlier_version_ask_to_be_saved_again() {
    let Some(fixture) =
        Fixture::new("settings_from_an_earlier_version_ask_to_be_saved_again").await
    else {
        return;
    };
    let unsaved = fixture
        .service
        .settings(fixture.project_id)
        .await
        .expect("read settings");
    assert!(unsaved.owner_access_recorded, "nothing was saved yet");

    // The columns the earlier version knows.
    fixture
        .db
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO project_autofix_settings (project_id, mode, min_confidence, \
             protected_paths, paused, owner_user_id, created_at, updated_at) \
             VALUES ($1, 'propose', 4, '[]', false, $2, now(), now())",
            [fixture.project_id.into(), fixture.user_id.into()],
        ))
        .await
        .expect("insert settings");
    let settings = fixture
        .service
        .settings(fixture.project_id)
        .await
        .expect("read settings");
    assert!(!settings.owner_access_recorded);
    let incidents = fixture.incidents_after_a_crash().await;
    assert_eq!(incidents.len(), 1);
    assert_eq!(incident_owner(&incidents[0]), fixture.signed_in());

    let saved = fixture.turn_on(fixture.signed_in()).await;
    assert!(saved.owner_access_recorded);
}

/// The routes pass on who called them, key included, and audit it.
#[tokio::test]
async fn the_routes_record_the_key_they_were_called_with() {
    let Some(fixture) = Fixture::new("the_routes_record_the_key_they_were_called_with").await
    else {
        return;
    };
    let key = fixture.key(&RUNS_INCIDENTS).await;
    let key_id = serde_json::json!(key.api_key_id());
    let group = fixture.error_group().await;

    autofix_handlers::update_settings(
        fixture.request(&key).await,
        fixture.state(),
        metadata(),
        Path(fixture.project_id),
        Json(settings(Some("propose"))),
    )
    .await
    .map(|_| ())
    .expect("settings saved");
    assert_eq!(settings_owner(&fixture.settings_row().await), Some(key));

    autofix_handlers::set_paused(
        fixture.request(&fixture.signed_in()).await,
        fixture.state(),
        metadata(),
        Path(fixture.project_id),
        Json(crate::autofix::PauseAutofixRequest { paused: false }),
    )
    .await
    .map(|_| ())
    .expect("resumed");
    assert_eq!(
        settings_owner(&fixture.settings_row().await),
        Some(fixture.signed_in()),
        "the next writer takes over, without the key"
    );
    autofix_handlers::open_incident(
        fixture.request(&key).await,
        fixture.state(),
        metadata(),
        Path(fixture.project_id),
        Json(crate::autofix::OpenIncidentRequest {
            error_group_id: group,
        }),
    )
    .await
    .map(|_| ())
    .expect("incident opened");
    let incident = autofix_incidents::Entity::find()
        .filter(autofix_incidents::Column::ErrorGroupId.eq(group))
        .one(fixture.db.as_ref())
        .await
        .expect("read incident")
        .expect("incident exists");
    assert_eq!(incident_owner(&incident), key);

    let audit = &fixture.audit;
    assert_eq!(
        audit.key_id_of("AUTOFIX_SETTINGS_UPDATED"),
        Some(key_id.clone())
    );
    assert_eq!(audit.key_id_of("AUTOFIX_INCIDENT_OPENED"), Some(key_id));
    assert_eq!(
        audit.key_id_of("AUTOFIX_PAUSED"),
        Some(serde_json::Value::Null)
    );
}
