// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A workspace created through the service, on a real database, with a
//! provider that records what each container was created with.

use super::*;
use sea_orm::{ConnectionTrait, Statement};
use std::sync::Mutex;
use temps_agent_core::error::AgentError;
use temps_sandbox_providers::{
    KillSignal, SandboxBackend, SandboxExecResult, SandboxHandle, SandboxProvider,
};
use temps_test_utils::TestDatabase;

const RELAY_URL: &str = "http://relay.test:3128/.temps/api";

/// Records the environment of every container it creates.
#[derive(Default)]
struct CapturingProvider {
    /// What `temps_api_url` answers.
    api_url: Option<String>,
    created: Arc<Mutex<Vec<HashMap<String, String>>>>,
}

#[async_trait::async_trait]
impl SandboxProvider for CapturingProvider {
    fn temps_api_url(&self, _config: &SandboxCreateConfig) -> Option<String> {
        self.api_url.clone()
    }

    async fn create(&self, config: SandboxCreateConfig) -> Result<SandboxHandle, AgentError> {
        self.created
            .lock()
            .expect("created log")
            .push(config.env_vars.clone());
        Ok(SandboxHandle {
            node_id: None,
            sandbox_id: format!("fake-{}", config.run_id),
            sandbox_name: format!(
                "temps-sandbox-{}",
                config.container_name_override.unwrap_or_default()
            ),
            work_dir: PathBuf::from("/workspace"),
            backend: SandboxBackend::Docker,
            image: "fake".to_string(),
            conditions: Vec::new(),
        })
    }

    async fn exec(
        &self,
        handle: &SandboxHandle,
        _command: Vec<String>,
        _environment: HashMap<String, String>,
        _on_output: Option<temps_agent_core::OnEventCallback>,
    ) -> Result<SandboxExecResult, AgentError> {
        Err(AgentError::Validation {
            message: format!("not exercised: exec in {}", handle.sandbox_name),
        })
    }

    async fn is_alive(&self, _handle: &SandboxHandle) -> Result<bool, AgentError> {
        Ok(true)
    }

    async fn write_file(
        &self,
        _handle: &SandboxHandle,
        _path: &str,
        _contents: &[u8],
        _mode: u32,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn read_file(&self, _handle: &SandboxHandle, _path: &str) -> Result<Vec<u8>, AgentError> {
        Ok(Vec::new())
    }

    async fn write_directory(
        &self,
        _handle: &SandboxHandle,
        _local_dir: &Path,
        _target_path: &str,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn kill_processes(
        &self,
        _handle: &SandboxHandle,
        _pattern: &str,
        _signal: KillSignal,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn destroy(&self, _handle: &SandboxHandle, _purge: bool) -> Result<(), AgentError> {
        Ok(())
    }

    async fn recover(&self, _run_id: i32) -> Result<Option<SandboxHandle>, AgentError> {
        Ok(None)
    }

    fn name(&self) -> &str {
        "capturing"
    }

    async fn is_available(&self) -> bool {
        true
    }

    async fn image_status(&self) -> Result<(bool, String), AgentError> {
        Ok((true, String::new()))
    }

    async fn rebuild_image(&self) -> Result<String, AgentError> {
        Ok(String::new())
    }
}

/// Mints a real token row, as the deployment token service does, and
/// remembers every scope it was asked for.
struct RecordingIssuer {
    db: Arc<DatabaseConnection>,
    scopes: Arc<Mutex<Vec<temps_core::SandboxApiTokenScope>>>,
    fail: bool,
}

const TOKEN: &str = "dt_workspacetokenvalue0123456789abcdefghij";

#[async_trait::async_trait]
impl temps_core::SandboxApiTokenIssuer for RecordingIssuer {
    async fn issue_for_sandbox(
        &self,
        scope: &temps_core::SandboxApiTokenScope,
    ) -> Result<temps_core::IssuedSandboxApiToken, temps_core::SandboxApiTokenError> {
        self.scopes.lock().expect("scopes").push(scope.clone());
        if self.fail {
            return Err(temps_core::SandboxApiTokenError::Failed {
                sandbox_public_id: scope.sandbox_public_id.clone(),
                reason: "the token store is unavailable".to_string(),
            });
        }
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO deployment_tokens (project_id, environment_id, name, token_hash, \
                 token_prefix, permissions, is_active, sandbox_id, created_at, updated_at) \
                 VALUES ($1, $2, $3, 'hash', 'dt_works', '[\"*\"]', true, $4, now(), now()) \
                 RETURNING id",
                [
                    scope.project_id.into(),
                    scope.environment_id.into(),
                    format!("Workspace {}", scope.sandbox_public_id).into(),
                    scope.sandbox_id.into(),
                ],
            ))
            .await
            .expect("insert token")
            .expect("token row");
        Ok(temps_core::IssuedSandboxApiToken {
            token_id: row.try_get("", "id").expect("token id"),
            token: TOKEN.to_string(),
        })
    }
}

struct Harness {
    _db: TestDatabase,
    db: Arc<DatabaseConnection>,
    service: SandboxService,
    created: Arc<Mutex<Vec<HashMap<String, String>>>>,
    scopes: Arc<Mutex<Vec<temps_core::SandboxApiTokenScope>>>,
    user_id: i32,
    project_id: i32,
    production_id: i32,
    data_root: PathBuf,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.data_root);
    }
}

async fn execute(db: &DatabaseConnection, sql: &str, values: Vec<sea_orm::Value>) -> i32 {
    db.query_one(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        sql,
        values,
    ))
    .await
    .expect("statement")
    .expect("returned row")
    .try_get("", "id")
    .expect("id")
}

/// A user, a manual project (nothing to clone) with a `preview` and a
/// `production` environment, and a service creating sandboxes through
/// `provider`. `None` when no database is available.
async fn harness(provider: CapturingProvider, issuer_fails: bool) -> Option<Harness> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) => {
            eprintln!("Database unavailable, skipping workspace Temps API test: {error}");
            return None;
        }
    };
    let db = test_db.connection_arc();
    // Each test has a schema of its own; this only keeps the data roots of
    // tests running in parallel apart.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let unique = format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let user_id = execute(
        &db,
        "INSERT INTO users (name, email, created_at, updated_at) \
         VALUES ('Workspace owner', $1, now(), now()) RETURNING id",
        vec![format!("owner-{unique}@example.test").into()],
    )
    .await;
    let project_id = execute(
        &db,
        "INSERT INTO projects (name, slug, repo_name, repo_owner, directory, main_branch, preset, \
         source_type, created_at, updated_at) \
         VALUES ('App', $1, '', '', '/', 'main', 'nextjs', 'manual', now(), now()) RETURNING id",
        vec![format!("app-{unique}").into()],
    )
    .await;
    let environment = |name: &'static str| {
        let db = db.clone();
        let unique = unique.clone();
        async move {
            execute(
                &db,
                "INSERT INTO environments (name, slug, subdomain, host, upstreams, project_id, \
                 created_at, updated_at) \
                 VALUES ($1, $2, $2, '', '[]', $3, now(), now()) RETURNING id",
                vec![
                    name.into(),
                    format!("{name}-{unique}").into(),
                    project_id.into(),
                ],
            )
            .await
        }
    };
    environment("preview").await;
    let production_id = environment("production").await;

    let data_root = std::env::temp_dir().join(format!("temps-workspace-api-{unique}"));
    std::fs::create_dir_all(&data_root).expect("data root");
    let created = provider.created.clone();
    let mut service =
        crate::services::sandbox_service::tests::preview_test_service_with_db(db.clone());
    service.registry = Arc::new(StandaloneSandboxRegistry::local_only(
        Arc::new(provider) as Arc<dyn SandboxProvider>
    ));
    service.data_root = data_root.clone();
    let scopes = Arc::new(Mutex::new(Vec::new()));
    service.set_api_tokens(Arc::new(RecordingIssuer {
        db: db.clone(),
        scopes: scopes.clone(),
        fail: issuer_fails,
    }));
    Some(Harness {
        _db: test_db,
        db,
        service,
        created,
        scopes,
        user_id,
        project_id,
        production_id,
        data_root,
    })
}

fn workspace(project_id: Option<i32>) -> CreateSandboxRequest {
    CreateSandboxRequest {
        lifecycle: Some("workspace".to_string()),
        project_id,
        temps_api_token_permissions: vec!["*".to_string()],
        ..Default::default()
    }
}

/// The events of `sandbox_id` of `event_type`, as stored.
async fn events(db: &DatabaseConnection, sandbox_id: i32, event_type: &str) -> Vec<String> {
    sandbox_events::Entity::find()
        .filter(sandbox_events::Column::SandboxId.eq(sandbox_id))
        .filter(sandbox_events::Column::EventType.eq(event_type))
        .all(db)
        .await
        .expect("events")
        .into_iter()
        .map(|event| event.detail.map(|d| d.to_string()).unwrap_or_default())
        .collect()
}

fn relay_provider() -> CapturingProvider {
    CapturingProvider {
        api_url: Some(RELAY_URL.to_string()),
        ..Default::default()
    }
}

/// A workspace attached to a project gets both variables in its container,
/// overriding the caller's own, with a token minted for this sandbox in the
/// project's production environment. Destroying it revokes the token.
#[tokio::test]
async fn a_project_attached_workspace_gets_the_api_url_and_its_own_token() {
    let Some(h) = harness(relay_provider(), false).await else {
        return;
    };
    let mut request = workspace(Some(h.project_id));
    request.env = HashMap::from([
        (
            "TEMPS_API_URL".to_string(),
            "http://caller.test".to_string(),
        ),
        ("APP_MODE".to_string(), "dev".to_string()),
    ]);

    let row = h
        .service
        .create_sandbox(h.user_id, request)
        .await
        .expect("create");

    let created = h.created.lock().expect("created").clone();
    assert_eq!(created.len(), 1);
    let env = &created[0];
    assert_eq!(
        env.get(TEMPS_API_URL_VAR).map(String::as_str),
        Some(RELAY_URL)
    );
    assert_eq!(
        env.get(TEMPS_API_TOKEN_VAR).map(String::as_str),
        Some(TOKEN)
    );
    assert_eq!(env.get("APP_MODE").map(String::as_str), Some("dev"));

    let scopes = h.scopes.lock().expect("scopes").clone();
    assert_eq!(
        scopes,
        vec![temps_core::SandboxApiTokenScope {
            sandbox_id: row.id,
            sandbox_public_id: row.public_id.clone(),
            project_id: h.project_id,
            environment_id: Some(h.production_id),
            created_by: Some(h.user_id),
            permissions: vec!["*".to_string()],
        }]
    );

    let issued = events(&h.db, row.id, TEMPS_API_ISSUED_EVENT).await;
    assert_eq!(issued.len(), 1, "{issued:?}");
    assert!(issued[0].contains(RELAY_URL), "{}", issued[0]);
    assert!(!issued[0].contains(TOKEN), "the token is never recorded");
    assert!(events(&h.db, row.id, TEMPS_API_UNAVAILABLE_EVENT)
        .await
        .is_empty());

    h.service
        .destroy_sandbox(&row.public_id, h.user_id)
        .await
        .expect("destroy");
    let active =
        h.db.query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT is_active FROM deployment_tokens WHERE sandbox_id = $1",
            [row.id.into()],
        ))
        .await
        .expect("token query")
        .expect("token row")
        .try_get::<bool>("", "is_active")
        .expect("is_active");
    assert!(!active, "destroying the workspace revokes its token");
}

/// No project, or not a workspace: neither variable, and no token minted.
#[tokio::test]
async fn only_a_workspace_with_a_project_gets_the_temps_api() {
    let Some(h) = harness(relay_provider(), false).await else {
        return;
    };
    h.service
        .create_sandbox(h.user_id, workspace(None))
        .await
        .expect("create without a project");
    let mut ephemeral = workspace(Some(h.project_id));
    ephemeral.lifecycle = None;
    h.service
        .create_sandbox(h.user_id, ephemeral)
        .await
        .expect("create an ephemeral sandbox");

    for env in h.created.lock().expect("created").iter() {
        assert!(!env.contains_key(TEMPS_API_URL_VAR), "{env:?}");
        assert!(!env.contains_key(TEMPS_API_TOKEN_VAR), "{env:?}");
    }
    assert!(h.scopes.lock().expect("scopes").is_empty());
}

/// A creator who may not create deployment tokens gets the address but no
/// token, and the timeline says why.
#[tokio::test]
async fn a_creator_without_token_permission_gets_no_token() {
    let Some(h) = harness(relay_provider(), false).await else {
        return;
    };
    let mut request = workspace(Some(h.project_id));
    request.temps_api_token_permissions = Vec::new();
    let row = h
        .service
        .create_sandbox(h.user_id, request)
        .await
        .expect("create");

    let env = h.created.lock().expect("created")[0].clone();
    assert_eq!(
        env.get(TEMPS_API_URL_VAR).map(String::as_str),
        Some(RELAY_URL)
    );
    assert!(!env.contains_key(TEMPS_API_TOKEN_VAR));
    assert!(h.scopes.lock().expect("scopes").is_empty());
    let reasons = events(&h.db, row.id, TEMPS_API_UNAVAILABLE_EVENT).await;
    assert_eq!(reasons.len(), 1);
    assert!(
        reasons[0].contains("deployment_tokens:create"),
        "{}",
        reasons[0]
    );
}

/// The token gets the permissions the handler decided, and nothing more.
#[tokio::test]
async fn the_token_carries_the_permissions_the_creator_could_grant() {
    let Some(h) = harness(relay_provider(), false).await else {
        return;
    };
    let mut request = workspace(Some(h.project_id));
    request.temps_api_token_permissions =
        vec!["ai_gateway:execute".to_string(), "kv:read".to_string()];
    h.service
        .create_sandbox(h.user_id, request)
        .await
        .expect("create");
    let scopes = h.scopes.lock().expect("scopes").clone();
    assert_eq!(scopes.len(), 1);
    assert_eq!(scopes[0].permissions, ["ai_gateway:execute", "kv:read"]);
}

/// A backend without a route of its own gives the address a deployed
/// container gets; a token that cannot be minted leaves the create intact.
#[tokio::test]
async fn a_backend_without_a_relay_gets_the_deployed_containers_address() {
    let Some(h) = harness(CapturingProvider::default(), true).await else {
        return;
    };
    let row = h
        .service
        .create_sandbox(h.user_id, workspace(Some(h.project_id)))
        .await
        .expect("a token failure never fails the create");

    let expected = format!(
        "{}/api",
        h.service
            .platform_config
            .workload_api_base_url()
            .await
            .expect("workload address")
    );
    let env = h.created.lock().expect("created")[0].clone();
    assert_eq!(env.get(TEMPS_API_URL_VAR), Some(&expected));
    assert!(!env.contains_key(TEMPS_API_TOKEN_VAR));
    let reasons = events(&h.db, row.id, TEMPS_API_UNAVAILABLE_EVENT).await;
    assert_eq!(reasons.len(), 1);
    assert!(
        reasons[0].contains("the token store is unavailable"),
        "{}",
        reasons[0]
    );
}

/// The environment a workspace's variables come from: production when the
/// project has one, else its oldest, else none.
#[tokio::test]
async fn the_attached_environment_prefers_production() {
    let Some(h) = harness(relay_provider(), false).await else {
        return;
    };
    let chosen = h
        .service
        .attached_environment(h.project_id)
        .await
        .expect("environments")
        .expect("an environment");
    assert_eq!(chosen.id, h.production_id);
    assert_eq!(
        h.service
            .attached_environment(h.project_id + 1000)
            .await
            .expect("environments"),
        None
    );
}
