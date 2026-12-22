// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Project saves against a Git provider that keeps its webhooks, for all four
//! providers, with a failure injected at every step of the save.

use super::super::tests::{create_test_services, MockJobQueue};
use super::super::CheckedSource;
use super::providers::HookProvider;
use super::*;
use sea_orm::PaginatorTrait;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use temps_entities::git_webhook_registrations as rows;
use temps_entities::git_webhook_registrations::WebhookState;
use temps_git::services::git_provider::AuthMethod;
use temps_test_utils::TestDatabase;

const KEY: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const ACCESS_TOKEN: &str = "synthetic-access-token";
const OWNER: &str = "example-owner";

type Callback = Pin<Box<dyn Future<Output = ()> + Send>>;

#[derive(Debug, Clone)]
struct Hook {
    id: String,
    repo: String,
    url: String,
    /// What deliveries are signed with, or Bitbucket's token in the URL.
    secret: String,
}

/// How the forge answers the next webhook creations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Creation {
    Accept,
    /// Refuse and create nothing.
    Refuse,
    /// Create the webhook, then fail before answering with its ID: this many
    /// times.
    CreateWithoutAnswer(u32),
}

struct ForgeState {
    provider: HookProvider,
    hooks: Vec<Hook>,
    next_id: u32,
    creation: Creation,
    refuse_deletions: bool,
    /// The access token can no longer see the repository: everything about
    /// its webhooks is answered 404.
    lost_access: bool,
    /// Runs while a creation is being answered.
    during_creation: Option<Callback>,
    /// `POST` and `DELETE` requests on webhooks.
    writes: usize,
}

/// A Git provider that keeps the webhooks it is given.
#[derive(Clone)]
struct Forge {
    state: Arc<Mutex<ForgeState>>,
    url: String,
    db: Arc<temps_database::DbConnection>,
    /// Webhook calls made while a transaction held a project's row.
    called_in_transaction: Arc<std::sync::atomic::AtomicUsize>,
}

impl Forge {
    async fn start(provider: HookProvider, db: Arc<temps_database::DbConnection>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let forge = Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            state: Arc::new(Mutex::new(ForgeState {
                provider,
                hooks: Vec::new(),
                next_id: 100,
                creation: Creation::Accept,
                refuse_deletions: false,
                lost_access: false,
                during_creation: None,
                writes: 0,
            })),
            db,
            called_in_transaction: Arc::default(),
        };
        let app = axum::Router::new()
            .fallback(answer)
            .with_state(forge.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        forge
    }

    fn set(&self, change: impl FnOnce(&mut ForgeState)) {
        change(&mut self.state.lock().unwrap());
    }

    fn hooks(&self) -> Vec<Hook> {
        self.state.lock().unwrap().hooks.clone()
    }

    fn hooks_on(&self, repo: &str) -> Vec<Hook> {
        self.hooks()
            .into_iter()
            .filter(|hook| hook.repo == repo)
            .collect()
    }

    fn writes(&self) -> usize {
        self.state.lock().unwrap().writes
    }

    /// A webhook created before Temps recorded its registrations.
    fn add_hook(&self, repo: &str, secret: &str) -> Hook {
        let mut state = self.state.lock().unwrap();
        let hook = Hook {
            id: state.new_id(),
            repo: repo.to_string(),
            url: "https://temps.example.test/legacy".to_string(),
            secret: secret.to_string(),
        };
        state.hooks.push(hook.clone());
        hook
    }

    /// Whether some transaction holds a project's row right now.
    async fn note_open_transaction(&self) {
        let free = self
            .db
            .execute_unprepared("SELECT id FROM projects FOR UPDATE NOWAIT")
            .await;
        if free.is_err() {
            self.called_in_transaction
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

impl ForgeState {
    fn new_id(&mut self) -> String {
        self.next_id += 1;
        match self.provider {
            HookProvider::Bitbucket => format!("{{hook-{}}}", self.next_id),
            HookProvider::GitHub | HookProvider::GitLab | HookProvider::Gitea => {
                self.next_id.to_string()
            }
        }
    }

    /// A webhook as this provider writes it.
    fn describe(&self, hook: &Hook) -> serde_json::Value {
        match self.provider {
            HookProvider::GitHub | HookProvider::Gitea => serde_json::json!({
                "id": hook.id.parse::<i64>().unwrap(), "config": { "url": hook.url }
            }),
            HookProvider::GitLab => serde_json::json!({
                "id": hook.id.parse::<i64>().unwrap(), "url": hook.url
            }),
            HookProvider::Bitbucket => serde_json::json!({ "uuid": hook.id, "url": hook.url }),
        }
    }
}

/// `text` with percent escapes decoded.
fn decoded(text: &str) -> String {
    url::form_urlencoded::parse(format!("v={text}").as_bytes())
        .next()
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

fn reply(status: u16, body: serde_json::Value) -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        http::StatusCode::from_u16(status).unwrap(),
        axum::Json(body),
    )
        .into_response()
}

async fn answer(
    axum::extract::State(forge): axum::extract::State<Forge>,
    request: axum::extract::Request,
) -> axum::response::Response {
    let method = request.method().clone();
    let path = decoded(request.uri().path());
    let first_page = !request.uri().query().unwrap_or_default().contains("page=2");
    let body = axum::body::to_bytes(request.into_body(), 1 << 20)
        .await
        .unwrap();
    let provider = forge.state.lock().unwrap().provider;
    let Some((before, after)) = path.split_once("/hooks") else {
        // The branch every save checks, and GitLab's access level.
        let author = serde_json::json!({
            "name": "Example Author", "email": "author@example.com",
            "date": "2026-01-01T00:00:00Z", "raw": "Example Author <author@example.com>"
        });
        let sha = "0123456789abcdef0123456789abcdef01234567";
        return reply(
            200,
            serde_json::json!({
                "sha": sha, "id": sha, "hash": sha, "message": "Example",
                "author": author, "date": "2026-01-01T00:00:00Z",
                "author_name": "Example Author", "author_email": "author@example.com",
                "committed_date": "2026-01-01T00:00:00Z",
                "commit": { "message": "Example", "author": author, "committer": author },
                "values": [{
                    "hash": sha, "message": "Example", "author": author,
                    "date": "2026-01-01T00:00:00Z"
                }],
                "permissions": { "project_access": { "access_level": 40 } }
            }),
        );
    };
    let repo = before.rsplit('/').next().unwrap().to_string();
    if forge.state.lock().unwrap().lost_access {
        return reply(404, serde_json::json!({ "message": ACCESS_TOKEN }));
    }
    if method == http::Method::GET {
        let state = forge.state.lock().unwrap();
        let hooks: Vec<_> = state
            .hooks
            .iter()
            .filter(|hook| first_page && hook.repo == repo)
            .map(|hook| state.describe(hook))
            .collect();
        return reply(
            200,
            match provider {
                HookProvider::Bitbucket => serde_json::json!({ "values": hooks }),
                HookProvider::GitHub | HookProvider::GitLab | HookProvider::Gitea => {
                    serde_json::Value::Array(hooks)
                }
            },
        );
    }

    forge.note_open_transaction().await;
    let during = {
        let mut state = forge.state.lock().unwrap();
        state.writes += 1;
        if method == http::Method::POST {
            state.during_creation.take()
        } else {
            None
        }
    };
    if let Some(during) = during {
        during.await;
    }
    let mut state = forge.state.lock().unwrap();
    if method == http::Method::DELETE {
        let id = after.trim_start_matches('/');
        let requested = |hook: &Hook| hook.repo == repo && hook.id == id;
        let secret = state
            .hooks
            .iter()
            .find(|hook| requested(hook))
            .map(|hook| hook.secret.clone());
        if state.refuse_deletions {
            // A provider that echoes credentials back.
            return reply(
                400,
                serde_json::json!({ "message": format!("{secret:?} {ACCESS_TOKEN}") }),
            );
        }
        let existed = state.hooks.iter().any(requested);
        state.hooks.retain(|hook| !requested(hook));
        return reply(if existed { 204 } else { 404 }, serde_json::json!({}));
    }
    assert_eq!(method, http::Method::POST, "{path}");
    if state.creation == Creation::Refuse {
        return reply(422, serde_json::json!({ "message": ACCESS_TOKEN }));
    }
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let text = |value: &serde_json::Value| value.as_str().unwrap_or_default().to_string();
    let (url, secret) = match provider {
        HookProvider::GitHub | HookProvider::Gitea => (
            text(&body["config"]["url"]),
            text(&body["config"]["secret"]),
        ),
        HookProvider::GitLab => (text(&body["url"]), text(&body["signing_token"])),
        HookProvider::Bitbucket => {
            let url = text(&body["url"]);
            let token = url
                .rsplit('/')
                .next()
                .and_then(|last| last.split('?').next())
                .unwrap_or_default()
                .to_string();
            (url, token)
        }
    };
    assert!(!url.is_empty() && !secret.is_empty(), "{body}");
    let hook = Hook {
        id: state.new_id(),
        repo,
        url,
        secret,
    };
    let described = state.describe(&hook);
    state.hooks.push(hook);
    match state.creation {
        Creation::CreateWithoutAnswer(times) if times > 0 => {
            state.creation = Creation::CreateWithoutAnswer(times - 1);
            reply(502, described)
        }
        Creation::Accept | Creation::Refuse | Creation::CreateWithoutAnswer(_) => {
            reply(201, described)
        }
    }
}

/// The three requests that can move a project to another repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    Git,
    Settings,
    Project,
}

const REQUESTS: [Request; 3] = [Request::Git, Request::Settings, Request::Project];

struct Fixture {
    db: Arc<temps_database::DbConnection>,
    service: Arc<ProjectService>,
    _test_db: TestDatabase,
}

/// `None` without a test database.
async fn fixture() -> Option<Fixture> {
    if !temps_test_utils::docker_available().await {
        eprintln!("Test database unavailable, skipping");
        return None;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = Arc::new(create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await);
    Some(Fixture {
        db,
        service,
        _test_db: test_db,
    })
}

impl Fixture {
    /// A provider of `provider`'s kind and a token connection to it.
    async fn forge(&self, provider: HookProvider) -> (Forge, i32) {
        let forge = Forge::start(provider, self.db.clone()).await;
        let encryption = temps_core::EncryptionService::new(KEY).unwrap();
        let row = git_providers::ActiveModel {
            name: Set(format!("{} test provider", provider.as_str())),
            provider_type: Set(provider.as_str().to_string()),
            base_url: Set(Some(forge.url.clone())),
            api_url: Set(Some(forge.url.clone())),
            auth_method: Set("pat".to_string()),
            auth_config: Set(serde_json::json!({
                "PersonalAccessToken": { "token": ACCESS_TOKEN }
            })),
            webhook_secret: Set(None),
            is_active: Set(true),
            is_default: Set(false),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .unwrap();
        if provider == HookProvider::Bitbucket {
            self.service
                .git_provider_manager
                .use_provider_service(
                    row.id,
                    Arc::new(
                        temps_git::services::bitbucket_provider::BitbucketProvider::with_api_base(
                            AuthMethod::PersonalAccessToken {
                                token: ACCESS_TOKEN.to_string(),
                            },
                            forge.url.clone(),
                        ),
                    ),
                )
                .await;
        }
        let connection = git_provider_connections::ActiveModel {
            provider_id: Set(row.id),
            account_name: Set(OWNER.to_string()),
            account_type: Set("User".to_string()),
            access_token: Set(Some(encryption.encrypt_string(ACCESS_TOKEN).unwrap())),
            is_active: Set(true),
            is_expired: Set(false),
            syncing: Set(false),
            synced_repository_count: Set(0),
            health_status: Set("unknown".to_string()),
            consecutive_health_failures: Set(0),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .unwrap();
        (forge, connection.id)
    }

    async fn insert_project(&self, slug: &str) -> projects::Model {
        projects::ActiveModel {
            name: Set(slug.to_string()),
            slug: Set(slug.to_string()),
            repo_owner: Set(OWNER.to_string()),
            repo_name: Set("unconnected".to_string()),
            preset: Set(temps_entities::preset::Preset::Nixpacks),
            main_branch: Set("main".to_string()),
            directory: Set(".".to_string()),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .unwrap()
    }

    /// A project connected to `repo`, with the webhook that save registered.
    async fn connected_project(
        &self,
        forge: &Forge,
        connection_id: i32,
        slug: &str,
        repo: &str,
    ) -> projects::Model {
        let project = self.insert_project(slug).await;
        self.save_git(project.id, connection_id, repo)
            .await
            .unwrap();
        self.assert_webhook_works(forge, project.id, repo).await;
        self.stored(project.id).await
    }

    async fn save_git(
        &self,
        project_id: i32,
        connection_id: i32,
        repo: &str,
    ) -> Result<(), ProjectError> {
        self.service
            .update_git_settings(
                project_id,
                Some(connection_id),
                "main".to_string(),
                OWNER.to_string(),
                repo.to_string(),
                None,
                ".".to_string(),
                None,
                None,
                None,
                None,
                DeployCaller::default(),
            )
            .await
            .map(|_| ())
    }

    /// Move `project` to `repo` with `request`.
    async fn save(
        &self,
        request: Request,
        project: &projects::Model,
        repo: &str,
    ) -> Result<(), ProjectError> {
        match request {
            Request::Git => {
                self.save_git(
                    project.id,
                    project.git_provider_connection_id.unwrap(),
                    repo,
                )
                .await
            }
            Request::Settings => self
                .service
                .update_project_settings(
                    project.id,
                    UpdateProjectSettingsParams {
                        repo_name: Some(repo.to_string()),
                        image_retention_hours: Some(Some(48)),
                        ..Default::default()
                    },
                )
                .await
                .map(|_| ()),
            Request::Project => self
                .service
                .update_project(
                    project.id,
                    CreateProjectRequest {
                        repo_owner: None,
                        repo_name: Some(repo.to_string()),
                        directory: ".".to_string(),
                        ..super::super::tests::create_request(&project.name)
                    },
                    DeployCaller::default(),
                )
                .await
                .map(|_| ()),
        }
    }

    async fn stored(&self, project_id: i32) -> projects::Model {
        projects::Entity::find_by_id(project_id)
            .one(self.db.as_ref())
            .await
            .unwrap()
            .unwrap()
    }

    async fn registrations(&self, project_id: i32) -> Vec<rows::Model> {
        rows::Entity::find()
            .filter(rows::Column::ProjectId.eq(project_id))
            .order_by_asc(rows::Column::Id)
            .all(self.db.as_ref())
            .await
            .unwrap()
    }

    /// The forge has exactly one webhook with the secret the project expects,
    /// it is on `repo`, and it is the only one recorded for the project.
    async fn assert_webhook_works(&self, forge: &Forge, project_id: i32, repo: &str) {
        let provider = forge.state.lock().unwrap().provider;
        let project = self.stored(project_id).await;
        let secret = stored_secret(&project, provider)
            .unwrap_or_else(|| panic!("{provider:?}: the project has a webhook"));
        let hooks: Vec<_> = forge
            .hooks()
            .into_iter()
            .filter(|hook| hook.secret == secret)
            .collect();
        assert_eq!(hooks.len(), 1, "{provider:?}: {hooks:?}");
        assert_eq!(hooks[0].repo, repo, "{provider:?}");
        if provider != HookProvider::Gitea {
            assert_eq!(
                provider.recorded_hook_id(&project).as_ref(),
                Some(&hooks[0].id),
                "{provider:?}"
            );
        }
        let rows = self.registrations(project_id).await;
        assert_eq!(rows.len(), 1, "{provider:?}: {rows:?}");
        assert_eq!(rows[0].state, WebhookState::Active, "{provider:?}");
        assert_eq!(rows[0].hook_id.as_ref(), Some(&hooks[0].id), "{provider:?}");
        assert_eq!(rows[0].repo_name, repo, "{provider:?}");
    }

    async fn sql(&self, statement: &str) {
        self.db.execute_unprepared(statement).await.unwrap();
    }

    /// Run the background worker once, with everything it holds due.
    async fn run_worker_when_due(&self) -> usize {
        self.sql("UPDATE git_webhook_registrations SET next_attempt_at = now() - interval '1 second', created_at = created_at - interval '1 hour'")
            .await;
        self.service.webhooks.remove_due().await.unwrap()
    }
}

fn stored_secret(project: &projects::Model, provider: HookProvider) -> Option<String> {
    let encrypted = match provider {
        HookProvider::GitHub => project.github_webhook_signing_token.as_deref(),
        HookProvider::GitLab => project.gitlab_webhook_signing_token.as_deref(),
        HookProvider::Gitea => project.gitea_webhook_signing_token.as_deref(),
        HookProvider::Bitbucket => project.bitbucket_webhook_token.as_deref(),
    }?;
    Some(
        temps_core::EncryptionService::new(KEY)
            .unwrap()
            .decrypt_string(encrypted)
            .unwrap(),
    )
}

/// Fails the write of a project, or its COMMIT, once the webhook exists.
#[derive(Debug, Clone, Copy)]
enum DatabaseFault {
    Write,
    Commit,
}

impl DatabaseFault {
    fn inject(self) -> &'static str {
        match self {
            Self::Write => {
                "CREATE FUNCTION refuse_project() RETURNS trigger AS $$ \
                 BEGIN RAISE EXCEPTION 'injected write failure'; END $$ LANGUAGE plpgsql; \
                 CREATE TRIGGER refuse_project BEFORE UPDATE ON projects \
                 FOR EACH ROW EXECUTE FUNCTION refuse_project();"
            }
            Self::Commit => {
                "CREATE FUNCTION refuse_project() RETURNS trigger AS $$ \
                 BEGIN RAISE EXCEPTION 'injected commit failure'; END $$ LANGUAGE plpgsql; \
                 CREATE CONSTRAINT TRIGGER refuse_project AFTER UPDATE ON projects \
                 DEFERRABLE INITIALLY DEFERRED \
                 FOR EACH ROW EXECUTE FUNCTION refuse_project();"
            }
        }
    }

    const REMOVE: &'static str =
        "DROP TRIGGER refuse_project ON projects; DROP FUNCTION refuse_project();";
}

#[tokio::test]
async fn a_save_that_moves_the_repository_moves_its_webhook_and_leaves_a_neighbours() {
    let Some(fixture) = fixture().await else {
        return;
    };
    for provider in HookProvider::ALL {
        let (forge, connection_id) = fixture.forge(provider).await;
        for request in REQUESTS {
            let name = format!("{}-{request:?}", provider.as_str()).to_lowercase();
            let (current, next) = (format!("{name}-current"), format!("{name}-next"));
            let project = fixture
                .connected_project(&forge, connection_id, &name, &current)
                .await;
            // Another project on the same repository and connection.
            let neighbour = fixture
                .connected_project(&forge, connection_id, &format!("{name}-other"), &current)
                .await;

            fixture.save(request, &project, &next).await.unwrap();

            fixture
                .assert_webhook_works(&forge, project.id, &next)
                .await;
            assert_eq!(forge.hooks_on(&next).len(), 1, "{provider:?} {request:?}");
            fixture
                .assert_webhook_works(&forge, neighbour.id, &current)
                .await;
            assert_eq!(
                forge.hooks_on(&current).len(),
                1,
                "{provider:?} {request:?}: only the neighbour's is left"
            );
        }
        assert_eq!(
            forge
                .called_in_transaction
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "{provider:?} was called with a transaction open"
        );
    }
}

#[tokio::test]
async fn a_save_that_fails_in_the_database_leaves_the_project_and_its_webhook_as_they_were() {
    let Some(fixture) = fixture().await else {
        return;
    };
    for provider in HookProvider::ALL {
        let (forge, connection_id) = fixture.forge(provider).await;
        for request in REQUESTS {
            for fault in [DatabaseFault::Write, DatabaseFault::Commit] {
                let name = format!("{}-{request:?}-{fault:?}", provider.as_str()).to_lowercase();
                let (current, next) = (format!("{name}-current"), format!("{name}-next"));
                let project = fixture
                    .connected_project(&forge, connection_id, &name, &current)
                    .await;
                let writes = forge.writes();
                fixture.sql(fault.inject()).await;

                let result = fixture.save(request, &project, &next).await;

                fixture.sql(DatabaseFault::REMOVE).await;
                let error = result.expect_err("the save was made to fail").to_string();
                assert!(!error.contains(ACCESS_TOKEN), "{error}");
                assert_eq!(
                    forge.writes() - writes,
                    2,
                    "{name}: the new webhook was created and removed again"
                );
                assert!(forge.hooks_on(&next).is_empty(), "{name}");
                fixture
                    .assert_webhook_works(&forge, project.id, &current)
                    .await;
                assert_eq!(fixture.stored(project.id).await, project, "{name}");
            }
        }
    }
}

#[tokio::test]
async fn a_save_overtaken_by_another_change_of_source_keeps_that_change_and_its_webhook() {
    let Some(fixture) = fixture().await else {
        return;
    };
    for provider in HookProvider::ALL {
        let (forge, connection_id) = fixture.forge(provider).await;
        for request in REQUESTS {
            let name = format!("{}-{request:?}", provider.as_str()).to_lowercase();
            let current = format!("{name}-current");
            let project = fixture
                .connected_project(&forge, connection_id, &name, &current)
                .await;
            let db = fixture.db.clone();
            let project_id = project.id;
            forge.set(|state| {
                state.during_creation = Some(Box::pin(async move {
                    projects::ActiveModel {
                        id: Set(project_id),
                        main_branch: Set("release".to_string()),
                        ..Default::default()
                    }
                    .update(db.as_ref())
                    .await
                    .unwrap();
                }));
            });

            let error = fixture
                .save(request, &project, &format!("{name}-next"))
                .await
                .expect_err("the source changed meanwhile");

            assert!(
                matches!(error, ProjectError::SourceChangedWhileSaving { .. }),
                "{name}: {error:?}"
            );
            assert_eq!(fixture.stored(project.id).await.main_branch, "release");
            fixture
                .assert_webhook_works(&forge, project.id, &current)
                .await;
            assert!(forge.hooks_on(&format!("{name}-next")).is_empty(), "{name}");
        }
    }
}

/// A setting outside the source saved while the provider answers survives.
#[tokio::test]
async fn a_save_does_not_overwrite_fields_another_save_set_meanwhile() {
    let Some(fixture) = fixture().await else {
        return;
    };
    let (forge, connection_id) = fixture.forge(HookProvider::GitHub).await;
    for request in [Request::Git, Request::Settings] {
        let name = format!("{request:?}").to_lowercase();
        let project = fixture
            .connected_project(&forge, connection_id, &name, &format!("{name}-current"))
            .await;
        let service = fixture.service.clone();
        let project_id = project.id;
        forge.set(|state| {
            state.during_creation = Some(Box::pin(async move {
                service
                    .update_project_settings(
                        project_id,
                        UpdateProjectSettingsParams {
                            preview_envs_wake_timeout_seconds: Some(77),
                            error_source_root: Some("src".to_string()),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }));
        });

        fixture
            .save(request, &project, &format!("{name}-next"))
            .await
            .unwrap();

        let stored = fixture.stored(project.id).await;
        assert_eq!(stored.repo_name, format!("{name}-next"));
        assert_eq!(stored.preview_envs_wake_timeout_seconds, 77, "{name}");
        assert_eq!(stored.error_source_root.as_deref(), Some("src"), "{name}");
    }
}

/// Saves of different fields at the same time each keep what they set.
#[tokio::test]
async fn concurrent_settings_saves_all_survive() {
    let Some(fixture) = fixture().await else {
        return;
    };
    let project = fixture.insert_project("concurrent").await;
    let save = |params: UpdateProjectSettingsParams| {
        let service = fixture.service.clone();
        let project_id = project.id;
        async move { service.update_project_settings(project_id, params).await }
    };
    for round in 1..=5 {
        let (a, b, c, d) = tokio::join!(
            save(UpdateProjectSettingsParams {
                image_retention_hours: Some(Some(round)),
                ..Default::default()
            }),
            save(UpdateProjectSettingsParams {
                ai_alert_summaries_enabled: Some(round % 2 == 0),
                ..Default::default()
            }),
            save(UpdateProjectSettingsParams {
                preview_envs_idle_timeout_seconds: Some(100 + round),
                ..Default::default()
            }),
            save(UpdateProjectSettingsParams {
                attack_mode: Some(round % 2 == 0),
                ..Default::default()
            }),
        );
        for result in [a, b, c, d] {
            result.map(|_| ()).unwrap();
        }
        let stored = fixture.stored(project.id).await;
        assert_eq!(stored.image_retention_hours, Some(round));
        assert_eq!(stored.ai_alert_summaries_enabled, Some(round % 2 == 0));
        assert_eq!(stored.preview_envs_idle_timeout_seconds, 100 + round);
        assert_eq!(stored.attack_mode, round % 2 == 0);
    }
}

#[tokio::test]
async fn a_refused_webhook_costs_an_unmoved_project_nothing_and_a_moved_one_only_its_webhook() {
    let Some(fixture) = fixture().await else {
        return;
    };
    for provider in HookProvider::ALL {
        let (forge, connection_id) = fixture.forge(provider).await;
        let name = provider.as_str();
        let (current, next) = (format!("{name}-current"), format!("{name}-next"));
        let project = fixture
            .connected_project(&forge, connection_id, name, &current)
            .await;
        forge.set(|state| state.creation = Creation::Refuse);

        // Saving the Git settings again tries to refresh the webhook.
        fixture
            .save(Request::Git, &project, &current)
            .await
            .unwrap();
        fixture
            .assert_webhook_works(&forge, project.id, &current)
            .await;

        fixture.save(Request::Git, &project, &next).await.unwrap();
        let stored = fixture.stored(project.id).await;
        assert_eq!(stored.repo_name, next, "{name}");
        assert_eq!(stored_secret(&stored, provider), None, "{name}");
        assert!(forge.hooks().is_empty(), "{name}: {:?}", forge.hooks());
        assert!(fixture.registrations(project.id).await.is_empty(), "{name}");
    }
}

#[tokio::test]
async fn a_webhook_created_without_an_answer_is_found_and_removed_later() {
    let Some(fixture) = fixture().await else {
        return;
    };
    for provider in HookProvider::ALL {
        let (forge, connection_id) = fixture.forge(provider).await;
        for unanswered in [1, 2] {
            let name = format!("{}-{unanswered}", provider.as_str());
            let (current, next) = (format!("{name}-current"), format!("{name}-next"));
            let project = fixture
                .connected_project(&forge, connection_id, &name, &current)
                .await;
            forge.set(|state| state.creation = Creation::CreateWithoutAnswer(unanswered));

            fixture
                .save(Request::Settings, &project, &next)
                .await
                .unwrap();

            // The provider kept every webhook it did not answer for.
            let answered = usize::from(unanswered == 1);
            assert_eq!(
                forge.hooks_on(&next).len(),
                unanswered as usize + answered,
                "{name}"
            );
            assert!(forge.hooks_on(&current).is_empty(), "{name}");
            fixture.run_worker_when_due().await;
            assert_eq!(forge.hooks_on(&next).len(), answered, "{name}");
            if answered == 1 {
                fixture
                    .assert_webhook_works(&forge, project.id, &next)
                    .await;
            } else {
                assert!(fixture.registrations(project.id).await.is_empty(), "{name}");
            }
            forge.set(|state| state.creation = Creation::Accept);
        }
    }
}

/// A webhook that is not there yet is looked for again: not finding it right
/// after an unanswered creation proves nothing.
#[tokio::test]
async fn an_unanswered_webhook_is_looked_for_until_it_can_no_longer_appear() {
    let Some(fixture) = fixture().await else {
        return;
    };
    let (_forge, connection_id) = fixture.forge(HookProvider::GitHub).await;
    fixture
        .sql(&format!(
            "INSERT INTO git_webhook_registrations \
             (project_id, connection_id, provider_type, repo_owner, repo_name, url_marker, state) \
             VALUES (1, {connection_id}, 'github', '{OWNER}', 'any', 'marker', 'removing')"
        ))
        .await;

    assert_eq!(fixture.service.webhooks.remove_due().await.unwrap(), 1);
    let rows = fixture.registrations(1).await;
    assert_eq!(rows.len(), 1, "kept while it may still appear");
    assert_eq!(rows[0].attempts, 0, "waiting is not a failure");

    assert_eq!(fixture.run_worker_when_due().await, 1);
    assert!(fixture.registrations(1).await.is_empty());
}

#[tokio::test]
async fn a_failed_removal_is_recorded_without_credentials_and_retried_until_it_works() {
    let Some(fixture) = fixture().await else {
        return;
    };
    for provider in HookProvider::ALL {
        let (forge, connection_id) = fixture.forge(provider).await;
        for save_fails in [false, true] {
            let name = format!("{}-{save_fails}", provider.as_str());
            let (current, next) = (format!("{name}-current"), format!("{name}-next"));
            let project = fixture
                .connected_project(&forge, connection_id, &name, &current)
                .await;
            forge.set(|state| state.refuse_deletions = true);
            if save_fails {
                fixture.sql(DatabaseFault::Write.inject()).await;
            }

            let result = fixture.save(Request::Settings, &project, &next).await;

            if save_fails {
                fixture.sql(DatabaseFault::REMOVE).await;
            }
            // The outcome of the save is its own, whatever the removal does.
            assert_eq!(result.is_err(), save_fails, "{name}: {result:?}");
            let (kept, unused) = if save_fails {
                (&current, &next)
            } else {
                (&next, &current)
            };
            assert_eq!(forge.hooks_on(unused).len(), 1, "{name}");
            let secret = forge.hooks_on(unused)[0].secret.clone();
            let rows = fixture.registrations(project.id).await;
            let removing: Vec<_> = rows
                .iter()
                .filter(|row| row.state == WebhookState::Removing)
                .collect();
            assert_eq!(removing.len(), 1, "{name}: {rows:?}");
            assert_eq!(&removing[0].repo_name, unused, "{name}");
            assert_eq!(removing[0].attempts, 1, "{name}");
            assert!(removing[0].next_attempt_at > chrono::Utc::now(), "{name}");
            let reason = removing[0].last_error.clone().expect("the reason is kept");
            assert!(!reason.contains(ACCESS_TOKEN), "{name}: {reason}");
            assert!(!reason.contains(&secret), "{name}: {reason}");

            forge.set(|state| state.refuse_deletions = false);
            fixture.run_worker_when_due().await;
            assert!(forge.hooks_on(unused).is_empty(), "{name}");
            fixture.assert_webhook_works(&forge, project.id, kept).await;
        }
    }
}

/// Providers answer 404 both for a webhook that is gone and to a credential
/// that lost the repository. Only the first is a removed webhook.
#[tokio::test]
async fn a_webhook_that_is_not_found_is_forgotten_only_while_the_repository_can_be_seen() {
    let Some(fixture) = fixture().await else {
        return;
    };
    for provider in HookProvider::ALL {
        let (forge, connection_id) = fixture.forge(provider).await;
        let name = provider.as_str();
        let (gone, hidden) = (format!("{name}-gone"), format!("{name}-hidden"));

        // Deleted by hand in the repository's settings.
        let project = fixture
            .connected_project(&forge, connection_id, &gone, &gone)
            .await;
        forge.set(|state| state.hooks.retain(|hook| hook.repo != gone));
        fixture
            .service
            .delete_project(project.id, &project.name)
            .await
            .unwrap();
        let rows = fixture.registrations(project.id).await;
        assert!(rows.is_empty(), "{name}: {rows:?}");

        // Still there, but the token no longer sees it.
        let project = fixture
            .connected_project(&forge, connection_id, &hidden, &hidden)
            .await;
        forge.set(|state| state.lost_access = true);
        fixture
            .service
            .delete_project(project.id, &project.name)
            .await
            .unwrap();
        let rows = fixture.registrations(project.id).await;
        assert_eq!(rows.len(), 1, "{name}: {rows:?}");
        assert_eq!(rows[0].state, WebhookState::Removing, "{name}");
        assert_eq!(rows[0].attempts, 1, "{name}");
        let reason = rows[0].last_error.clone().expect("the reason is kept");
        assert!(reason.contains("lost access"), "{name}: {reason}");
        assert!(!reason.contains(ACCESS_TOKEN), "{name}: {reason}");

        forge.set(|state| state.lost_access = false);
        assert_eq!(forge.hooks_on(&hidden).len(), 1, "{name}");
        fixture.run_worker_when_due().await;
        assert!(forge.hooks_on(&hidden).is_empty(), "{name}");
        assert!(fixture.registrations(project.id).await.is_empty(), "{name}");
    }
}

#[tokio::test]
async fn a_webhook_that_cannot_be_recorded_is_never_created() {
    let Some(fixture) = fixture().await else {
        return;
    };
    for provider in HookProvider::ALL {
        let (forge, connection_id) = fixture.forge(provider).await;
        let name = provider.as_str();
        let current = format!("{name}-current");
        let project = fixture
            .connected_project(&forge, connection_id, name, &current)
            .await;
        let writes = forge.writes();
        fixture
            .sql(
                "CREATE FUNCTION refuse_row() RETURNS trigger AS $$ \
                 BEGIN RAISE EXCEPTION 'injected'; END $$ LANGUAGE plpgsql; \
                 CREATE TRIGGER refuse_row BEFORE INSERT ON git_webhook_registrations \
                 FOR EACH ROW EXECUTE FUNCTION refuse_row();",
            )
            .await;

        let result = fixture
            .save(Request::Git, &project, &format!("{name}-next"))
            .await;

        fixture
            .sql(
                "DROP TRIGGER refuse_row ON git_webhook_registrations; \
                 DROP FUNCTION refuse_row();",
            )
            .await;
        assert!(result.is_err(), "{name}");
        assert_eq!(
            forge.writes(),
            writes,
            "{name}: the provider was not called"
        );
        fixture
            .assert_webhook_works(&forge, project.id, &current)
            .await;
    }
}

/// Losing the ID right after the creation costs nothing: the save writes it.
#[tokio::test]
async fn a_webhook_whose_id_could_not_be_recorded_at_once_is_still_used() {
    let Some(fixture) = fixture().await else {
        return;
    };
    fixture
        .sql(
            "CREATE FUNCTION refuse_id() RETURNS trigger AS $$ \
             BEGIN IF NEW.state = 'staged' THEN RAISE EXCEPTION 'injected'; END IF; \
             RETURN NEW; END $$ LANGUAGE plpgsql; \
             CREATE TRIGGER refuse_id BEFORE UPDATE ON git_webhook_registrations \
             FOR EACH ROW EXECUTE FUNCTION refuse_id();",
        )
        .await;
    for provider in HookProvider::ALL {
        let (forge, connection_id) = fixture.forge(provider).await;
        let name = provider.as_str();
        fixture
            .connected_project(&forge, connection_id, name, &format!("{name}-current"))
            .await;
    }
}

/// A process that stops between the creation and the save leaves a staged
/// webhook, which the worker removes once no save can still be using it.
#[tokio::test]
async fn a_webhook_whose_save_never_finished_is_removed_by_the_worker() {
    let Some(fixture) = fixture().await else {
        return;
    };
    for provider in HookProvider::ALL {
        let (forge, connection_id) = fixture.forge(provider).await;
        let name = provider.as_str();
        let (current, next) = (format!("{name}-current"), format!("{name}-next"));
        let project = fixture
            .connected_project(&forge, connection_id, name, &current)
            .await;
        fixture
            .service
            .webhooks
            .prepare(
                &project,
                RepositoryTarget {
                    connection_id: Some(connection_id),
                    owner: OWNER,
                    name: &next,
                },
                false,
            )
            .await
            .unwrap();
        assert_eq!(forge.hooks_on(&next).len(), 1, "{name}");

        // A save may still be running.
        assert_eq!(fixture.service.webhooks.remove_due().await.unwrap(), 0);
        assert_eq!(forge.hooks_on(&next).len(), 1, "{name}");

        assert_eq!(fixture.run_worker_when_due().await, 1);
        assert!(forge.hooks_on(&next).is_empty(), "{name}");
        fixture
            .assert_webhook_works(&forge, project.id, &current)
            .await;
    }
}

/// The other side of the same race: a save slower than that must not record
/// a webhook the worker already took.
#[tokio::test]
async fn a_save_whose_webhook_was_given_up_saves_nothing() {
    let Some(fixture) = fixture().await else {
        return;
    };
    for provider in HookProvider::ALL {
        let (forge, connection_id) = fixture.forge(provider).await;
        let name = provider.as_str();
        let current = format!("{name}-current");
        let project = fixture
            .connected_project(&forge, connection_id, name, &current)
            .await;
        let db = fixture.db.clone();
        forge.set(|state| {
            state.during_creation = Some(Box::pin(async move {
                db.execute_unprepared(
                    "UPDATE git_webhook_registrations SET state = 'removing' WHERE state = 'staged'",
                )
                .await
                .unwrap();
            }));
        });

        let error = fixture
            .save(Request::Git, &project, &format!("{name}-next"))
            .await
            .expect_err("its webhook is being removed");

        assert!(
            matches!(error, ProjectError::WebhookNoLongerStaged { .. }),
            "{name}: {error:?}"
        );
        assert_eq!(fixture.stored(project.id).await, project, "{name}");
        fixture.run_worker_when_due().await;
        fixture
            .assert_webhook_works(&forge, project.id, &current)
            .await;
        assert_eq!(forge.hooks().len(), 1, "{name}");
    }
}

/// A COMMIT that took effect but whose answer was lost looks like a failure.
/// The webhook is in use, so it must not be removed.
#[tokio::test]
async fn a_save_that_committed_without_an_answer_keeps_its_webhook() {
    let Some(fixture) = fixture().await else {
        return;
    };
    for provider in HookProvider::ALL {
        let (forge, connection_id) = fixture.forge(provider).await;
        let name = provider.as_str();
        let project = fixture
            .connected_project(&forge, connection_id, name, "current")
            .await;
        let webhooks = &fixture.service.webhooks;
        let change = webhooks
            .prepare(&project, RepositoryTarget::of(&project), true)
            .await
            .unwrap();
        let txn = fixture.db.begin().await.unwrap();
        let mut active: projects::ActiveModel = project.clone().into();
        webhooks
            .apply(&txn, &project, &mut active, &change)
            .await
            .unwrap();
        if active.is_changed() {
            active.update(&txn).await.unwrap();
        }
        txn.commit().await.unwrap();

        let lost: Result<(), _> = webhooks
            .finish(
                project.id,
                change,
                Err(ProjectError::Other("connection lost".to_string())),
            )
            .await;

        assert!(lost.is_err());
        // The replaced one was marked in the same commit; the worker has it.
        fixture.run_worker_when_due().await;
        fixture
            .assert_webhook_works(&forge, project.id, "current")
            .await;
        assert_eq!(forge.hooks().len(), 1, "{name}");
    }
}

#[tokio::test]
async fn disconnecting_or_deleting_a_project_removes_its_webhook_and_no_other() {
    let Some(fixture) = fixture().await else {
        return;
    };
    for provider in HookProvider::ALL {
        let (forge, connection_id) = fixture.forge(provider).await;
        let name = provider.as_str();
        let repo = format!("{name}-shared");
        let neighbour = fixture
            .connected_project(&forge, connection_id, &format!("{name}-other"), &repo)
            .await;
        let disconnected = fixture
            .connected_project(&forge, connection_id, &format!("{name}-disconnect"), &repo)
            .await;
        let deleted = fixture
            .connected_project(&forge, connection_id, &format!("{name}-delete"), &repo)
            .await;
        assert_eq!(forge.hooks_on(&repo).len(), 3, "{name}");

        fixture
            .service
            .update_project_settings(
                disconnected.id,
                UpdateProjectSettingsParams {
                    git_provider_connection_id: Some(0),
                    ..Default::default()
                },
            )
            .await
            .map(|_| ())
            .unwrap();
        let stored = fixture.stored(disconnected.id).await;
        assert_eq!(stored.git_provider_connection_id, None, "{name}");
        assert_eq!(stored_secret(&stored, provider), None, "{name}");
        assert!(fixture.registrations(disconnected.id).await.is_empty());

        // One the provider refuses to delete does not keep the project.
        forge.set(|state| state.refuse_deletions = true);
        fixture
            .service
            .delete_project(deleted.id, &deleted.name)
            .await
            .unwrap();
        assert_eq!(forge.hooks_on(&repo).len(), 2, "{name}");
        forge.set(|state| state.refuse_deletions = false);
        fixture.run_worker_when_due().await;
        assert!(fixture.registrations(deleted.id).await.is_empty(), "{name}");

        assert_eq!(forge.hooks_on(&repo).len(), 1, "{name}");
        fixture
            .assert_webhook_works(&forge, neighbour.id, &repo)
            .await;
    }
}

/// Webhooks registered before this record existed are known only from the
/// project's columns.
#[tokio::test]
async fn a_webhook_from_before_registrations_were_recorded_is_replaced_too() {
    let Some(fixture) = fixture().await else {
        return;
    };
    for provider in [
        HookProvider::GitHub,
        HookProvider::GitLab,
        HookProvider::Bitbucket,
    ] {
        let (forge, connection_id) = fixture.forge(provider).await;
        let name = provider.as_str();
        let (current, next) = (format!("{name}-current"), format!("{name}-next"));
        let hook = forge.add_hook(&current, "legacy-secret");
        let neighbours = forge.add_hook(&current, "neighbour-secret");
        let mut project: projects::ActiveModel = fixture.insert_project(name).await.into();
        project.repo_name = Set(current.clone());
        project.git_provider_connection_id = Set(Some(connection_id));
        match provider {
            HookProvider::GitHub => project.github_webhook_id = Set(hook.id.parse().ok()),
            HookProvider::GitLab => project.gitlab_webhook_id = Set(hook.id.parse().ok()),
            HookProvider::Bitbucket | HookProvider::Gitea => {
                project.bitbucket_webhook_hook_id = Set(Some(hook.id.clone()));
            }
        }
        let project = project.update(fixture.db.as_ref()).await.unwrap();

        fixture
            .save(Request::Settings, &project, &next)
            .await
            .unwrap();

        fixture
            .assert_webhook_works(&forge, project.id, &next)
            .await;
        let left: Vec<_> = forge
            .hooks_on(&current)
            .into_iter()
            .map(|hook| hook.id)
            .collect();
        assert_eq!(left, [neighbours.id], "{name}");
    }
}

/// A change held for a second person is replayed with the source and the
/// state it was held against, and takes the same path.
#[tokio::test]
async fn a_replayed_held_change_moves_the_webhook_or_leaves_everything_alone() {
    let Some(fixture) = fixture().await else {
        return;
    };
    for provider in HookProvider::ALL {
        let (forge, connection_id) = fixture.forge(provider).await;
        for request in REQUESTS {
            let name = format!("{}-{request:?}", provider.as_str()).to_lowercase();
            let (current, next) = (format!("{name}-current"), format!("{name}-next"));
            let project = fixture
                .connected_project(&forge, connection_id, &name, &current)
                .await;
            let held = CheckedSource::with_settings_of(&project);
            let replay = || async {
                match request {
                    Request::Git => fixture
                        .service
                        .update_git_settings_checked(
                            project.id,
                            Some(connection_id),
                            "main".to_string(),
                            OWNER.to_string(),
                            next.clone(),
                            None,
                            ".".to_string(),
                            None,
                            None,
                            None,
                            None,
                            DeployCaller::default(),
                            Some(&held),
                        )
                        .await
                        .map(|_| ()),
                    Request::Settings => fixture
                        .service
                        .update_project_settings(
                            project.id,
                            UpdateProjectSettingsParams {
                                repo_name: Some(next.clone()),
                                checked_source: Some(held.clone()),
                                ..Default::default()
                            },
                        )
                        .await
                        .map(|_| ()),
                    Request::Project => fixture
                        .service
                        .update_project_with_build_settings_checked(
                            project.id,
                            CreateProjectRequest {
                                repo_name: Some(next.clone()),
                                repo_owner: None,
                                directory: ".".to_string(),
                                ..super::super::tests::create_request(&project.name)
                            },
                            TopLevelBuildSettings::default(),
                            DeployCaller::default(),
                            Some(&held),
                        )
                        .await
                        .map(|_| ()),
                }
            };

            // Someone edited another setting while it was held.
            let retention = |hours| UpdateProjectSettingsParams {
                image_retention_hours: Some(hours),
                ..Default::default()
            };
            fixture
                .service
                .update_project_settings(project.id, retention(Some(24)))
                .await
                .map(|_| ())
                .unwrap();
            let writes = forge.writes();
            let error = replay().await.expect_err("held against another state");
            assert!(
                matches!(error, ProjectError::SourceChangedWhileSaving { .. }),
                "{name}: {error:?}"
            );
            assert_eq!(forge.writes(), writes, "{name}: nothing was sent");
            fixture
                .assert_webhook_works(&forge, project.id, &current)
                .await;

            fixture
                .service
                .update_project_settings(project.id, retention(None))
                .await
                .map(|_| ())
                .unwrap();
            replay().await.unwrap();
            fixture
                .assert_webhook_works(&forge, project.id, &next)
                .await;
        }
    }
}

/// Why a notice reaches nobody.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unheard {
    NoDestination,
    /// Sent, and refused by every destination.
    NotReceived,
    Failed,
}

#[derive(Default)]
struct RecordedNotifications {
    received: Mutex<Vec<temps_core::notifications::NotificationData>>,
    unheard: Mutex<Option<Unheard>>,
}

impl RecordedNotifications {
    fn count(&self) -> usize {
        self.received.lock().unwrap().len()
    }

    fn fail(&self, unheard: Option<Unheard>) {
        *self.unheard.lock().unwrap() = unheard;
    }
}

#[async_trait::async_trait]
impl NotificationService for RecordedNotifications {
    async fn send_email(
        &self,
        _message: temps_core::notifications::EmailMessage,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }

    /// Like the real one, successful even when nobody received it.
    async fn send_notification(
        &self,
        notification: temps_core::notifications::NotificationData,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        self.send_notification_confirmed(notification)
            .await
            .map(|_| ())
    }

    async fn send_notification_confirmed(
        &self,
        notification: temps_core::notifications::NotificationData,
    ) -> Result<bool, temps_core::notifications::NotificationError> {
        let unheard = *self.unheard.lock().unwrap();
        match unheard {
            None => {
                self.received.lock().unwrap().push(notification);
                Ok(true)
            }
            Some(Unheard::NotReceived) => Ok(false),
            Some(Unheard::Failed) => Err(
                temps_core::notifications::NotificationError::ServiceUnavailable(
                    "injected".to_string(),
                ),
            ),
            Some(Unheard::NoDestination) => panic!("sent without a destination"),
        }
    }

    async fn is_configured(&self) -> Result<bool, temps_core::notifications::NotificationError> {
        Ok(*self.unheard.lock().unwrap() != Some(Unheard::NoDestination))
    }
}

/// Once while removal keeps failing and once when it is given up, however
/// long it takes until somebody receives either.
#[tokio::test]
async fn administrators_are_told_about_every_webhook_that_cannot_be_removed() {
    let Some(fixture) = fixture().await else {
        return;
    };
    let told = Arc::new(RecordedNotifications::default());
    let _ = fixture.service.webhooks.notifications.set(told.clone());
    for provider in HookProvider::ALL {
        told.received.lock().unwrap().clear();
        let (forge, connection_id) = fixture.forge(provider).await;
        let name = provider.as_str();
        let project = fixture
            .connected_project(&forge, connection_id, name, &format!("{name}-current"))
            .await;
        forge.set(|state| state.refuse_deletions = true);
        fixture
            .save(Request::Settings, &project, &format!("{name}-next"))
            .await
            .unwrap();
        for _ in 0..4 {
            fixture.run_worker_when_due().await;
        }
        assert_eq!(told.count(), 0, "{name}: too early");
        let unused = || async {
            let rows = fixture.registrations(project.id).await;
            rows.into_iter()
                .find(|row| row.state != WebhookState::Active)
                .expect("the unused webhook is recorded")
        };

        // The sixth failure is reported, by the next one if nobody heard.
        told.fail(Some(Unheard::NotReceived));
        fixture.run_worker_when_due().await;
        let row = unused().await;
        assert_eq!((row.attempts, row.reported_at), (6, None), "{name}");
        told.fail(None);
        for _ in 0..2 {
            fixture.run_worker_when_due().await;
            assert_eq!(told.count(), 1, "{name}");
        }
        let row = unused().await;
        assert_eq!(row.attempts, 8, "{name}");
        assert!(row.reported_at.is_some(), "{name}");
        {
            let received = told.received.lock().unwrap();
            assert!(
                received[0].message.contains(&format!("{name}-current")),
                "{}",
                received[0].message
            );
            assert!(!received[0].message.contains(ACCESS_TOKEN));
            // Not merged with the alert about another webhook.
            assert!(received[0].bypass_throttling, "{name}");
        }

        // Without a connection there is nothing left to delete it with. It is
        // given up only once somebody has heard.
        fixture
            .sql(&format!(
                "UPDATE git_webhook_registrations SET connection_id = NULL \
                 WHERE project_id = {} AND state = 'removing'",
                project.id
            ))
            .await;
        for unheard in [
            Unheard::NoDestination,
            Unheard::NotReceived,
            Unheard::Failed,
        ] {
            told.fail(Some(unheard));
            fixture.run_worker_when_due().await;
            let row = unused().await;
            assert_eq!(row.state, WebhookState::Removing, "{name} {unheard:?}");
            assert_eq!(row.attempts, 8, "{name} {unheard:?}");
            assert_eq!(told.count(), 1, "{name} {unheard:?}");
        }
        told.fail(None);
        fixture.run_worker_when_due().await;
        let row = unused().await;
        assert_eq!(row.state, WebhookState::Abandoned, "{name}");
        assert!(row.last_error.is_some(), "{name}");
        assert_eq!(told.count(), 2, "{name}");
        // Given up: the worker leaves it alone.
        assert_eq!(fixture.run_worker_when_due().await, 0, "{name}");
    }
}

/// A worker that outlived its lease does not undo what the next one recorded.
#[tokio::test]
async fn a_result_recorded_after_the_lease_ended_changes_nothing() {
    let Some(fixture) = fixture().await else {
        return;
    };
    let db = fixture.db.as_ref();
    let staged = registrations::stage(
        db,
        1,
        fixture.forge(HookProvider::GitHub).await.1,
        HookProvider::GitHub,
        providers::HookRepository {
            owner: OWNER,
            name: "example",
        },
        "marker",
    )
    .await
    .unwrap();
    let end_lease =
        "UPDATE git_webhook_registrations SET next_attempt_at = now() - interval '1 second'";
    let mut claims = Vec::new();
    for _ in 0..2 {
        fixture.sql(end_lease).await;
        claims.push(registrations::claim_due(db).await.unwrap().unwrap());
    }
    assert_eq!(registrations::claim_due(db).await.unwrap(), None);
    let told = chrono::Utc::now();
    for (claim, attempts, reported_at) in [(&claims[1], 7, Some(told)), (&claims[0], 1, None)] {
        registrations::record_attempt(
            db,
            claim,
            WebhookState::Removing,
            attempts,
            told + chrono::Duration::hours(1),
            Some("refused"),
            reported_at,
        )
        .await
        .unwrap();
    }
    let row = rows::Entity::find_by_id(staged.id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.attempts, 7);
    assert!(row.reported_at.is_some());
}

/// Everything a settings save sets, with the last write of the save failing.
#[tokio::test]
async fn a_settings_save_that_fails_late_saves_none_of_its_settings() {
    let Some(fixture) = fixture().await else {
        return;
    };
    let (forge, connection_id) = fixture.forge(HookProvider::GitHub).await;
    let project = fixture
        .connected_project(&forge, connection_id, "atomic", "current")
        .await;
    environments::ActiveModel {
        name: Set("production".to_string()),
        slug: Set("production".to_string()),
        subdomain: Set("atomic-production".to_string()),
        host: Set(String::new()),
        upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
        project_id: Set(project.id),
        branch: Set(Some("main".to_string())),
        ..Default::default()
    }
    .insert(fixture.db.as_ref())
    .await
    .unwrap();
    let everything = || UpdateProjectSettingsParams {
        name: Some("Renamed".to_string()),
        slug: Some("renamed".to_string()),
        main_branch: Some("release".to_string()),
        repo_name: Some("next".to_string()),
        attack_mode: Some(true),
        enable_preview_environments: Some(true),
        preview_envs_on_demand: Some(true),
        preview_envs_idle_timeout_seconds: Some(120),
        preview_envs_wake_timeout_seconds: Some(20),
        ai_alert_summaries_enabled: Some(true),
        ai_api_traffic_summary_enabled: Some(true),
        error_source_context_enabled: Some(true),
        vulnerability_scanning_enabled: Some(true),
        error_source_root: Some("src".to_string()),
        cross_project_trace_sharing: Some(false),
        serves_own_temps_api: Some(true),
        image_retention_hours: Some(Some(48)),
        log_ingest_lines_per_sec: Some(Some(500)),
        log_ingest_kib_per_sec: Some(Some(500)),
        ..Default::default()
    };
    // Following the project's branch is the last write of the save.
    fixture
        .sql(
            "CREATE FUNCTION refuse_branch() RETURNS trigger AS $$ \
             BEGIN IF NEW.branch IS DISTINCT FROM OLD.branch THEN \
             RAISE EXCEPTION 'injected'; END IF; RETURN NEW; END $$ LANGUAGE plpgsql; \
             CREATE TRIGGER refuse_branch BEFORE UPDATE ON environments \
             FOR EACH ROW EXECUTE FUNCTION refuse_branch();",
        )
        .await;

    let failed = fixture
        .service
        .update_project_settings(project.id, everything())
        .await;

    assert!(failed.is_err());
    assert_eq!(fixture.stored(project.id).await, project);
    let renamed = environments::Entity::find()
        .filter(environments::Column::Subdomain.eq("renamed-production"))
        .count(fixture.db.as_ref())
        .await
        .unwrap();
    assert_eq!(renamed, 0);
    fixture
        .assert_webhook_works(&forge, project.id, "current")
        .await;

    // The same request saves all of it once nothing fails.
    fixture
        .sql("DROP TRIGGER refuse_branch ON environments; DROP FUNCTION refuse_branch();")
        .await;
    let update = fixture
        .service
        .update_project_settings(project.id, everything())
        .await
        .map_err(|error| error.to_string())
        .unwrap();
    assert_eq!(update.rename.unwrap().from, "atomic");
    let stored = fixture.stored(project.id).await;
    assert_eq!(
        (stored.name.as_str(), stored.slug.as_str()),
        ("Renamed", "renamed")
    );
    assert_eq!(stored.main_branch, "release");
    assert!(stored.attack_mode && stored.enable_preview_environments);
    assert!(stored.error_source_context_enabled && stored.vulnerability_scanning_enabled);
    assert!(stored.serves_own_temps_api && !stored.cross_project_trace_sharing);
    assert_eq!(stored.error_source_root.as_deref(), Some("src"));
    assert_eq!(stored.image_retention_hours, Some(48));
    assert_eq!(stored.log_ingest_lines_per_sec, Some(500));
    let environment = environments::Entity::find()
        .filter(environments::Column::ProjectId.eq(project.id))
        .one(fixture.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(environment.subdomain, "renamed-production");
    assert_eq!(environment.branch.as_deref(), Some("release"));
    fixture
        .assert_webhook_works(&forge, project.id, "next")
        .await;
}
