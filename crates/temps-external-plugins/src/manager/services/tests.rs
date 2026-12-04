// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A plugin built with the plugin SDK, served on a local port the way a
//! deployment's container serves it, and the plugin host attaching to it
//! through a real database.

use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ::temps_core::RuntimeContext;
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, Set, Statement,
};
use temps_plugin_sdk::prelude::{ExternalPlugin, PluginContext, PluginManifest};
use temps_plugin_sdk::runtime::{serve_service, ServiceEnvironment};
use tower::ServiceExt;

use super::*;
use crate::manager::ExternalPluginConfig;
use crate::service_runtime::testing::FixedSecret;
use temps_plugin_protocol::channel::PluginHostPermission;

/// The deployment token of every fixture service.
/// The secret every fixture deployment was started with.
pub(crate) const SECRET: &str = "secret-fixture";

/// A plugin with one route, named by the test. It subscribes to deployment
/// events and counts the ones it is given, asks to change platform data and
/// serves one path without a Temps session.
struct Reports {
    name: &'static str,
    privileged: bool,
    /// Permissions a later build asks for on top of the usual ones.
    extra: Vec<PluginHostPermission>,
    events: Arc<AtomicUsize>,
}

impl ExternalPlugin for Reports {
    fn manifest(&self) -> PluginManifest {
        let mut manifest = PluginManifest::builder(self.name, "1.0.0")
            .display_name("Reports")
            .host_permission(PluginHostPermission::EventsRead)
            .host_permission(PluginHostPermission::ApiWrite)
            .public_path("/hooks/*")
            .event("deployment.succeeded")
            .build();
        manifest.host_permissions.extend(self.extra.iter().copied());
        manifest.requires_db = self.privileged;
        manifest
    }

    fn router(&self, _ctx: PluginContext) -> axum::Router {
        axum::Router::new().route("/items", axum::routing::get(|| async { "three items" }))
    }

    fn on_event(&self, _ctx: &PluginContext, _event: temps_plugin_protocol::PluginEvent) {
        self.events.fetch_add(1, AtomicOrdering::SeqCst);
    }
}

/// A plugin service listening on a local port, in a runtime of its own:
/// stopping it closes every connection, as stopping a container does.
pub(crate) struct Served {
    pub(crate) port: u16,
    /// How many events the plugin was given.
    pub(crate) events: Arc<AtomicUsize>,
    runtime: Option<tokio::runtime::Runtime>,
    _data: tempfile::TempDir,
}

impl Served {
    pub(crate) fn stop(mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

pub(crate) fn serve_plugin(name: &'static str, secret: &'static str) -> Served {
    serve_plugin_asking(name, secret, Vec::new())
}

/// A build of the plugin that asks for `extra` permissions as well.
pub(crate) fn serve_plugin_asking(
    name: &'static str,
    secret: &'static str,
    extra: Vec<PluginHostPermission>,
) -> Served {
    serve_plugin_on(local_listener(), name, secret.to_string(), extra)
}

/// A free local port, bound before anything is served on it: a deployment
/// can be recorded for the port first, and its id be known to the plugin.
fn local_listener() -> std::net::TcpListener {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a free local port");
    listener.set_nonblocking(true).expect("non-blocking");
    listener
}

/// Serve the plugin on `listener`, started with `secret` as a deployment's
/// container is.
fn serve_plugin_on(
    listener: std::net::TcpListener,
    name: &'static str,
    secret: String,
    extra: Vec<PluginHostPermission>,
) -> Served {
    let port = listener.local_addr().expect("local address").port();
    let data = tempfile::tempdir().expect("plugin data directory");
    let data_dir = data.path().to_string_lossy().into_owned();
    let environment = ServiceEnvironment::from_lookup(|variable| match variable {
        "TEMPS_PLUGIN_SECRET" => Some(secret.clone()),
        "TEMPS_PLUGIN_DATA_DIR" => Some(data_dir.clone()),
        _ => None,
    })
    .expect("service environment");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("plugin runtime");
    let events = Arc::new(AtomicUsize::new(0));
    let counted = events.clone();
    runtime.spawn(async move {
        let listener = tokio::net::TcpListener::from_std(listener).expect("listener");
        let plugin = Reports {
            name,
            privileged: false,
            extra,
            events: counted,
        };
        let _ = serve_service(plugin, listener, environment).await;
    });
    Served {
        port,
        events,
        runtime: Some(runtime),
        _data: data,
    }
}

/// An ordinary web service: it answers, but it is not a plugin.
async fn serve_ordinary_service() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("a free local port");
    let port = listener.local_addr().expect("local address").port();
    let app = axum::Router::new().route("/", axum::routing::get(|| async { "hello" }));
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, task)
}

/// A service that answers the hello like plugin `name` and has nothing else:
/// the channel is not found, so Temps is refused when it opens one.
async fn serve_hello_only(name: &'static str) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("a free local port");
    let port = listener.local_addr().expect("local address").port();
    let hello = temps_plugin_protocol::PluginServiceHello {
        protocol_version: temps_plugin_protocol::EXTERNAL_PLUGIN_PROTOCOL_VERSION,
        manifest: Box::new(PluginManifest::builder(name, "1.0.0").build()),
        has_ui: false,
        openapi: None,
    };
    let app = axum::Router::new().route(
        temps_plugin_protocol::PLUGIN_HELLO_PATH,
        axum::routing::get(move || {
            let hello = hello.clone();
            async move { axum::Json(hello) }
        }),
    );
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, task)
}

/// A service that is up and refuses whatever it is asked, counting the
/// requests it was sent.
async fn serve_refusing_service() -> (u16, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("a free local port");
    let port = listener.local_addr().expect("local address").port();
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = asked.clone();
    let app = axum::Router::new().fallback(move || {
        counted.fetch_add(1, AtomicOrdering::SeqCst);
        async { StatusCode::SERVICE_UNAVAILABLE }
    });
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, asked, task)
}

/// The build the actor of plugin `name` is recorded with, and whether an
/// administrator let that build offer AI tools.
async fn build_and_consent(platform: &Platform, name: &str) -> (Option<String>, bool) {
    let row = platform
        .db()
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT binary_sha256, ai_tools_enabled FROM external_plugin_actors \
             WHERE plugin_name=$1 AND active=TRUE",
            [name.into()],
        ))
        .await
        .expect("read the actor")
        .expect("the plugin has an actor");
    (
        row.try_get("", "binary_sha256").expect("build"),
        row.try_get("", "ai_tools_enabled").expect("consent"),
    )
}

/// Starts a stopped environment by running the SQL a test gave it, the way
/// the on-demand manager starts containers and clears `sleeping`.
#[derive(Default)]
pub(crate) struct FakeWaker {
    db: Mutex<Option<Arc<DatabaseConnection>>>,
    on_wake: Mutex<Vec<String>>,
    pub(crate) wakes: AtomicUsize,
    pub(crate) activity: AtomicUsize,
    fail: std::sync::atomic::AtomicBool,
    /// While set, a start waits here for a permit: a service that is slow
    /// to start.
    gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
}

impl FakeWaker {
    /// Make every start wait until the returned gate is given a permit.
    fn holds_starts(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.gate.lock().expect("waker lock") = Some(gate.clone());
        gate
    }

    fn starts_by(&self, statements: Vec<String>) {
        *self.on_wake.lock().expect("waker lock") = statements;
    }
}

#[async_trait]
impl ::temps_core::OnDemandWaker for FakeWaker {
    async fn wake_environment(
        &self,
        _environment_id: i32,
        _wake_timeout_seconds: i32,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.wakes.fetch_add(1, AtomicOrdering::SeqCst);
        let gate = self.gate.lock().expect("waker lock").clone();
        if let Some(gate) = gate {
            gate.acquire().await.expect("an open gate").forget();
        }
        if self.fail.load(AtomicOrdering::SeqCst) {
            return Err("the container did not become healthy".into());
        }
        let db = self.db.lock().expect("waker lock").clone();
        let statements = self.on_wake.lock().expect("waker lock").clone();
        if let Some(db) = db {
            for statement in statements {
                db.execute_unprepared(&statement).await?;
            }
        }
        Ok(())
    }

    async fn sleep_environment(
        &self,
        _environment_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(false)
    }

    fn record_activity(&self, _environment_id: i32) {
        self.activity.fetch_add(1, AtomicOrdering::SeqCst);
    }
}

/// A Temps instance: a database and a plugin manager that can attach to
/// services on this machine.
pub(crate) struct Platform {
    pub(crate) database: temps_test_utils::TestDatabase,
    pub(crate) root: tempfile::TempDir,
    pub(crate) waker: Arc<FakeWaker>,
}

pub(crate) async fn platform(reason: &str) -> Option<Platform> {
    let database = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping {reason}: Docker unavailable");
            return None;
        }
        Err(error) => panic!("fixture database: {error}"),
    };
    let waker = Arc::new(FakeWaker::default());
    *waker.db.lock().expect("waker lock") = Some(database.connection_arc());
    Some(Platform {
        database,
        root: tempfile::tempdir().expect("plugin host directory"),
        waker,
    })
}

impl Platform {
    pub(crate) fn db(&self) -> Arc<DatabaseConnection> {
        self.database.connection_arc()
    }

    pub(crate) fn config(&self) -> ExternalPluginConfig {
        ExternalPluginConfig::new(self.root.path().into())
    }

    pub(crate) fn runtime(&self) -> ServiceRuntime {
        ServiceRuntime::new(Arc::new(FixedSecret(SECRET)), RuntimeContext::host())
            .with_waker(self.waker.clone())
    }

    /// A manager as a freshly started Temps process has it.
    async fn manager(&self) -> Arc<ExternalPluginManager> {
        let manager = ExternalPluginManager::new(self.config(), self.db()).shared();
        manager.set_service_runtime(self.runtime()).await;
        manager
    }

    /// A service with one environment and nothing deployed.
    pub(crate) async fn service(&self, name: &str) -> ServiceBinding {
        let now = chrono::Utc::now();
        let project = temps_entities::projects::ActiveModel {
            name: Set(name.to_string()),
            slug: Set(format!("{name}-{}", uuid::Uuid::new_v4().simple())),
            repo_name: Set("plugin".into()),
            repo_owner: Set("example".into()),
            directory: Set("/".into()),
            main_branch: Set("main".into()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(self.db().as_ref())
        .await
        .expect("service");
        let environment = temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set(format!("plugin-{}", project.id)),
            host: Set(format!("plugin-{}.example.test", project.id)),
            upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
            ..Default::default()
        }
        .insert(self.db().as_ref())
        .await
        .expect("environment");
        ServiceBinding {
            project_id: project.id,
            environment_id: environment.id,
        }
    }

    /// Deploy `binding`: a new deployment whose one container publishes
    /// `port` on this machine becomes the environment's current deployment.
    pub(crate) async fn deploy(&self, binding: ServiceBinding, port: u16) -> i32 {
        let db = self.db();
        let deployment_id: i32 = db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO deployments (project_id, environment_id, slug, state, metadata, \
                     commit_sha, commit_message, ready_at, created_at, updated_at) \
                 VALUES ($1, $2, $3, 'deployed', '{}'::jsonb, $4, 'Synthetic change', NOW(), \
                     NOW(), NOW()) RETURNING id",
                [
                    binding.project_id.into(),
                    binding.environment_id.into(),
                    format!("deploy-{}", uuid::Uuid::new_v4().simple()).into(),
                    format!("{:040x}", uuid::Uuid::new_v4().as_u128()).into(),
                ],
            ))
            .await
            .expect("deployment")
            .expect("deployment row")
            .try_get("", "id")
            .expect("deployment id");
        let now = chrono::Utc::now();
        temps_entities::deployment_containers::ActiveModel {
            deployment_id: Set(deployment_id),
            container_id: Set(format!("{:032x}", uuid::Uuid::new_v4().as_u128())),
            container_name: Set(format!("plugin-{deployment_id}")),
            container_port: Set(Some(8080)),
            host_port: Set(Some(i32::from(port))),
            health_state: Set("healthy".to_string()),
            status: Set(Some("running".to_string())),
            created_at: Set(now),
            deployed_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("deployment container");
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE environments SET current_deployment_id=$1, sleeping=FALSE WHERE id=$2",
            [deployment_id.into(), binding.environment_id.into()],
        ))
        .await
        .expect("current deployment");
        deployment_id
    }

    /// Deploy `image` to the service the way an image deployment records
    /// it: no commit, and the image reference the client named.
    pub(crate) async fn deploy_image(
        &self,
        binding: ServiceBinding,
        port: u16,
        image: &str,
    ) -> i32 {
        let deployment_id = self.deploy(binding, port).await;
        self.db()
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE deployments SET commit_sha=NULL, commit_message=NULL, image_name=$2, \
                     metadata=jsonb_build_object('externalImageRef', $2::text, \
                         'pulledImageId', $3::text) WHERE id=$1",
                [
                    deployment_id.into(),
                    image.into(),
                    Self::image_id_of(deployment_id).into(),
                ],
            ))
            .await
            .expect("image deployment");
        deployment_id
    }

    /// Deploy an image the way an upload from a client records it: under a
    /// name Temps made up, with the ID it was imported as.
    pub(crate) async fn deploy_upload(&self, binding: ServiceBinding, port: u16) -> i32 {
        let deployment_id = self.deploy(binding, port).await;
        self.db()
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE deployments SET commit_sha=NULL, commit_message=NULL, image_name=$2, \
                     metadata=jsonb_build_object('externalImageRef', $2::text, \
                         'imageUploadedLocally', true, 'uploadedImageId', $3::text) WHERE id=$1",
                [
                    deployment_id.into(),
                    format!(
                        "temps.internal/project-1/environment-1/upload-{deployment_id}:immutable"
                    )
                    .into(),
                    Self::image_id_of(deployment_id).into(),
                ],
            ))
            .await
            .expect("uploaded image deployment");
        deployment_id
    }

    /// The content a synthetic image deployment resolved to: every
    /// deployment pulls its own, as a moved tag would.
    pub(crate) fn image_id_of(deployment_id: i32) -> String {
        format!("sha256:{deployment_id:064x}")
    }

    /// A user with this id, for what records who did something.
    pub(crate) async fn user(&self, id: i32) -> i32 {
        use sea_orm::IntoActiveModel;
        let user = crate::proxy::tests::test_user(id, &format!("operator-{id}@example.test"));
        temps_entities::users::Entity::insert(user.into_active_model())
            .exec(self.db().as_ref())
            .await
            .expect("user");
        id
    }

    /// Record the limits a deployment's container was started with.
    pub(crate) async fn limit(&self, deployment_id: i32, memory_mb: i32, cpu_microcores: i32) {
        self.db()
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE deployments SET deployment_config=\
                     jsonb_build_object('memoryLimit', $2::int, 'cpuLimit', $3::int) WHERE id=$1",
                [
                    deployment_id.into(),
                    memory_mb.into(),
                    cpu_microcores.into(),
                ],
            ))
            .await
            .expect("deployment limits");
    }

    pub(crate) async fn set_sleeping(&self, binding: ServiceBinding, sleeping: bool) {
        self.db()
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE environments SET sleeping=$1 WHERE id=$2",
                [sleeping.into(), binding.environment_id.into()],
            ))
            .await
            .expect("sleeping flag");
    }

    /// The stored plugin row: isolation, service, environment, whether a
    /// manifest is kept, and whether it is active.
    pub(crate) async fn stored(
        &self,
        name: &str,
    ) -> Option<(String, Option<i32>, Option<i32>, bool, bool)> {
        let row = self
            .db()
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT isolation, project_id, environment_id, manifest IS NOT NULL AS kept, \
                     active FROM external_plugin_actors WHERE plugin_name=$1 \
                 ORDER BY active DESC, updated_at DESC LIMIT 1",
                [name.into()],
            ))
            .await
            .expect("plugin row")?;
        Some((
            row.try_get("", "isolation").expect("isolation"),
            row.try_get("", "project_id").expect("project"),
            row.try_get("", "environment_id").expect("environment"),
            row.try_get("", "kept").expect("manifest"),
            row.try_get("", "active").expect("active"),
        ))
    }
}

/// Poll `condition` for up to ten seconds.
pub(crate) async fn eventually<F, Fut>(what: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if condition().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting until {what}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn status_of(manager: &ExternalPluginManager, name: &str) -> Option<ServicePluginStatus> {
    manager
        .service_plugin_statuses()
        .await
        .into_iter()
        .find(|status| status.name == name)
}

/// One request to a plugin through the proxy route Temps mounts for it.
pub(crate) async fn through_proxy(
    manager: &ExternalPluginManager,
    name: &str,
    path: &str,
    signed_in: bool,
) -> (StatusCode, String) {
    let proxy = manager
        .proxy_for(name)
        .await
        .expect("the plugin has a route");
    let router = crate::proxy::create_plugin_proxy_router(proxy);
    let mut request = Request::builder()
        .uri(path)
        .body(Body::empty())
        .expect("request");
    if signed_in {
        request
            .extensions_mut()
            .insert(temps_auth::AuthContext::new_session(
                crate::proxy::tests::test_user(42, "operator@example.test"),
                temps_auth::permissions::Role::Admin,
            ));
    }
    let response = router.oneshot(request).await.expect("proxy response");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("response body");
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployed_service_becomes_a_plugin_and_answers_through_the_proxy() {
    let Some(platform) = platform("attaching to a plugin service").await else {
        return;
    };
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    let deployment_id = platform.deploy(binding, plugin.port).await;
    let manager = platform.manager().await;

    let manifest = manager
        .attach_service(binding, None)
        .await
        .expect("a deployed plugin service attaches");

    assert_eq!(manifest.name, "reports");
    assert_eq!(
        platform.stored("reports").await,
        Some((
            "service".to_string(),
            Some(binding.project_id),
            Some(binding.environment_id),
            true,
            true
        )),
        "the row names the service, keeps the manifest and is active"
    );
    assert_eq!(
        status_of(&manager, "reports").await,
        Some(ServicePluginStatus {
            name: "reports".to_string(),
            binding: Some(binding),
            deployment_id: Some(deployment_id),
            state: ServicePluginState::Running,
            detail: None,
        })
    );
    assert!(manager.is_service_plugin("reports").await);
    assert_eq!(manager.service_binding_of("reports").await, Some(binding));

    let (status, body) = through_proxy(&manager, "reports", "/items", true).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "three items"));
    assert_eq!(
        platform.waker.activity.load(AtomicOrdering::SeqCst),
        1,
        "a request through Temps counts as use of the service"
    );

    // The proxy still authenticates: an anonymous caller never reaches the
    // service, and never starts or keeps it awake.
    let (status, _) = through_proxy(&manager, "reports", "/items", false).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(platform.waker.activity.load(AtomicOrdering::SeqCst), 1);

    // The hello is platform-only, like the channel.
    let (status, _) = through_proxy(
        &manager,
        "reports",
        temps_plugin_protocol::PLUGIN_HELLO_PATH,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A router built from an earlier manifest may still call a path public. The
/// manifest of the attachment that receives the request decides.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replica_that_exited_is_passed_over_for_one_that_runs() {
    let Some(platform) = platform("attaching past an exited replica").await else {
        return;
    };
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    // The deployment's first replica exited: its row and port remain, and
    // nothing listens there any more.
    let gone = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a free local port");
    let dead_port = gone.local_addr().expect("local address").port();
    drop(gone);
    let deployment_id = platform.deploy(binding, dead_port).await;
    let db = platform.db();
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE deployment_containers SET status='exited', health_state='unhealthy' \
         WHERE deployment_id=$1",
        [deployment_id.into()],
    ))
    .await
    .expect("exited replica");
    let now = chrono::Utc::now();
    temps_entities::deployment_containers::ActiveModel {
        deployment_id: Set(deployment_id),
        container_id: Set(format!("{:032x}", uuid::Uuid::new_v4().as_u128())),
        container_name: Set(format!("plugin-{deployment_id}-2")),
        container_port: Set(Some(8080)),
        host_port: Set(Some(i32::from(plugin.port))),
        health_state: Set("healthy".to_string()),
        status: Set(Some("running".to_string())),
        created_at: Set(now),
        deployed_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("running replica");
    let manager = platform.manager().await;

    let manifest = manager
        .attach_service(binding, None)
        .await
        .expect("the running replica is attached");

    assert_eq!(manifest.name, "reports");
    let (status, body) = through_proxy(&manager, "reports", "/items", true).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "three items"));
}

/// Temps presents a deployment the secret that deployment was started
/// with. A container that holds another deployment's secret, as a build
/// that waits for approval does next to the approved one, is not answered
/// to, and so cannot pass as Temps either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_deployment_is_presented_the_secret_it_was_started_with() {
    use crate::service_runtime::testing::PerDeployment;

    let Some(platform) = platform("attaching with a secret per deployment").await else {
        return;
    };
    let manager = ExternalPluginManager::new(platform.config(), platform.db()).shared();
    manager
        .set_service_runtime(
            ServiceRuntime::new(Arc::new(PerDeployment), RuntimeContext::host())
                .with_waker(platform.waker.clone()),
        )
        .await;

    let listener = local_listener();
    let port = listener.local_addr().expect("local address").port();
    let binding = platform.service("reports-service").await;
    let deployment = platform.deploy(binding, port).await;
    let _plugin = serve_plugin_on(
        listener,
        "reports",
        PerDeployment::secret(deployment),
        Vec::new(),
    );
    let manifest = manager
        .attach_service(binding, None)
        .await
        .expect("the deployment is presented its own secret");
    assert_eq!(manifest.name, "reports");
    let (status, body) = through_proxy(&manager, "reports", "/items", true).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "three items"));

    // A container started with the first deployment's secret, running as
    // another deployment.
    let listener = local_listener();
    let port = listener.local_addr().expect("local address").port();
    let other = platform.service("other-service").await;
    let other_deployment = platform.deploy(other, port).await;
    assert_ne!(deployment, other_deployment);
    let _stranger = serve_plugin_on(
        listener,
        "audit",
        PerDeployment::secret(deployment),
        Vec::new(),
    );
    let refused = manager
        .attach_service(other, None)
        .await
        .expect_err("another deployment's secret is not this one's");
    assert!(
        matches!(refused, ServiceAttachError::Refused { .. }),
        "{refused:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_path_the_attached_manifest_does_not_leave_public_needs_a_session() {
    let Some(platform) = platform("checking public paths against the attachment").await else {
        return;
    };
    let served = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    platform.deploy(binding, served.port).await;
    let manager = platform.manager().await;
    manager.attach_service(binding, None).await.expect("attach");

    let stale = manager
        .proxy_for("reports")
        .await
        .expect("the plugin has a route")
        .with_public_paths(vec!["/items".to_string()]);
    let response = crate::proxy::create_plugin_proxy_router(stale)
        .oneshot(
            Request::builder()
                .uri("/items")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("proxy response");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // With a session the same route answers.
    let (status, body) = through_proxy(&manager, "reports", "/items", true).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "three items"));

    // The paths of the attached manifest are shared by the requests that
    // are forwarded, not copied for each one.
    let once = manager
        .service_request_target("reports")
        .await
        .expect("where the plugin answers");
    let again = manager
        .service_request_target("reports")
        .await
        .expect("where the plugin answers");
    assert_eq!(&*once.public_paths, ["/hooks/*".to_string()]);
    assert!(Arc::ptr_eq(&once.public_paths, &again.public_paths));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_that_cannot_be_a_plugin_is_refused_with_the_reason_and_nothing_is_recorded() {
    let Some(platform) = platform("refusing services that are not plugins").await else {
        return;
    };
    let manager = platform.manager().await;

    // No such service: the error carries the id that was asked for.
    let missing = ServiceBinding {
        project_id: 987_654,
        environment_id: 1,
    };
    let error = manager.attach_service(missing, None).await.unwrap_err();
    assert!(
        matches!(
            error,
            ServiceAttachError::ServiceNotFound {
                project_id: 987_654
            }
        ),
        "{error}"
    );

    // An environment of another service.
    let binding = platform.service("reports-service").await;
    let other = platform.service("other-service").await;
    let crossed = ServiceBinding {
        project_id: binding.project_id,
        environment_id: other.environment_id,
    };
    let error = manager.attach_service(crossed, None).await.unwrap_err();
    assert!(
        matches!(error, ServiceAttachError::EnvironmentNotFound { .. }),
        "{error}"
    );

    // Nothing deployed yet.
    let error = manager.attach_service(binding, None).await.unwrap_err();
    assert!(
        matches!(error, ServiceAttachError::NotDeployed { .. }),
        "{error}"
    );
    assert!(error.to_string().contains("Deploy the service"), "{error}");

    // A service that answers but is not a plugin.
    let (port, ordinary) = serve_ordinary_service().await;
    platform.deploy(binding, port).await;
    let error = manager.attach_service(binding, None).await.unwrap_err();
    assert!(
        matches!(error, ServiceAttachError::NotAPlugin { .. }),
        "{error}"
    );
    ordinary.abort();

    // A plugin started with a secret this instance did not give it refuses
    // this instance.
    let stranger = serve_plugin("reports", "secret-of-another-instance");
    platform.deploy(binding, stranger.port).await;
    let error = manager.attach_service(binding, None).await.unwrap_err();
    assert!(
        matches!(error, ServiceAttachError::Refused { .. }),
        "{error}"
    );
    assert!(!error.to_string().contains(SECRET), "{error}");

    // Nothing listening where the deployment says the container is.
    let gone = serve_plugin("reports", SECRET);
    let dead_port = gone.port;
    gone.stop();
    platform.deploy(binding, dead_port).await;
    let error = manager.attach_service(binding, None).await.unwrap_err();
    assert!(
        matches!(error, ServiceAttachError::Unreachable { .. }),
        "{error}"
    );

    // A service that declares a different plugin than the one approved.
    let renamed = serve_plugin("invoices", SECRET);
    platform.deploy(binding, renamed.port).await;
    let error = manager
        .attach_service(binding, Some("reports"))
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            ServiceAttachError::NameChanged { expected, found, .. }
                if expected == "reports" && found == "invoices"
        ),
        "{error}"
    );

    // A stopped environment is reported as stopped, not as broken.
    platform.set_sleeping(binding, true).await;
    let error = manager.attach_service(binding, None).await.unwrap_err();
    assert!(error.is_asleep(), "{error}");

    assert_eq!(platform.stored("reports").await, None);
    assert_eq!(platform.stored("invoices").await, None);
    assert!(manager.service_plugin_statuses().await.is_empty());
    assert!(manager.manifests().await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_never_takes_a_plugin_name_installed_from_somewhere_else() {
    let Some(platform) = platform("plugin name ownership").await else {
        return;
    };
    let now = chrono::Utc::now();
    temps_entities::external_plugin_actors::ActiveModel {
        id: Set(uuid::Uuid::new_v4()),
        plugin_name: Set("reports".into()),
        binary_sha256: Set("0".repeat(64)),
        source_identity: Set("registry:reports".into()),
        active: Set(true),
        ai_tools_enabled: Set(false),
        isolation: Set("container".into()),
        project_id: Set(None),
        environment_id: Set(None),
        manifest: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(platform.db().as_ref())
    .await
    .expect("an installed plugin");
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    platform.deploy(binding, plugin.port).await;
    let manager = platform.manager().await;

    let error = manager.attach_service(binding, None).await.unwrap_err();

    assert!(
        matches!(&error, ServiceAttachError::NameTaken { name } if name == "reports"),
        "{error}"
    );
    assert_eq!(
        platform.stored("reports").await,
        Some(("container".to_string(), None, None, false, true)),
        "the installed plugin's row is untouched"
    );
}

/// A service that answers the hello and refuses the channel is not added,
/// and does not keep the plugin's name: a working service takes it next.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_that_never_opened_its_channel_does_not_keep_its_name() {
    let Some(platform) = platform("a first connection that fails").await else {
        return;
    };
    // Answers the hello like a plugin; every other path, the channel
    // included, is not found.
    let (half_port, half) = serve_hello_only("reports").await;
    let broken = platform.service("broken-service").await;
    platform.deploy(broken, half_port).await;
    let manager = platform.manager().await;

    let error = manager.attach_service(broken, None).await.unwrap_err();
    assert!(
        matches!(&error, ServiceAttachError::ChannelRefused { plugin } if plugin == "reports"),
        "{error}"
    );
    half.abort();

    let working = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    platform.deploy(binding, working.port).await;
    manager
        .attach_service(binding, None)
        .await
        .expect("the name is free for a service that works");
    let status = status_of(&manager, "reports").await.expect("listed");
    assert_eq!(status.state, ServicePluginState::Running);
}

/// Events that wait for a stopped plugin to start are bounded: past the
/// limit there is no place, and a place is free again once a wait is over.
#[tokio::test]
async fn only_so_many_events_wait_for_plugins_to_start() {
    let root = tempfile::tempdir().expect("plugin host directory");
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let manager = ExternalPluginManager::new(ExternalPluginConfig::new(root.path().into()), db);

    let mut waiting = (0..MAX_EVENTS_WAITING_FOR_START)
        .map(|_| manager.event_wait_slot().expect("a place below the limit"))
        .collect::<Vec<_>>();
    assert!(manager.event_wait_slot().is_none(), "the limit is reached");

    waiting.pop();
    assert!(
        manager.event_wait_slot().is_some(),
        "a wait that ended frees its place"
    );
}

/// Temps stopped after recording a plugin's actor and before saving its
/// service: nothing lists that plugin, so the name goes to the next service
/// that answers with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_left_by_an_add_that_was_interrupted_goes_to_the_next_service() {
    let Some(platform) = platform("an interrupted add").await else {
        return;
    };
    let interrupted = platform.service("interrupted-service").await;
    PluginGrantService::new(platform.db())
        .ensure_actor("reports", "", &interrupted.source_identity())
        .await
        .expect("the actor an add records before the service is saved");
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    platform.deploy(binding, plugin.port).await;
    let manager = platform.manager().await;

    manager
        .attach_service(binding, None)
        .await
        .expect("the name was never kept by anything that is listed");

    let status = status_of(&manager, "reports").await.expect("listed");
    assert_eq!(status.state, ServicePluginState::Running);
    assert_eq!(status.binding, Some(binding));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_whose_service_could_not_be_saved_does_not_keep_its_name() {
    use sea_orm::ConnectionTrait;
    let Some(platform) = platform("a first binding that cannot be saved").await else {
        return;
    };
    let db = platform.db();
    // The channel opens, then saving the service fails.
    db.execute_unprepared(
        "CREATE FUNCTION refuse_service_binding() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'the service cannot be saved'; END $$; \
         CREATE TRIGGER refuse_service_binding BEFORE UPDATE ON external_plugin_actors \
         FOR EACH ROW WHEN (NEW.isolation = 'service') \
         EXECUTE FUNCTION refuse_service_binding()",
    )
    .await
    .expect("a trigger that refuses the binding");
    let unsaved = serve_plugin("reports", SECRET);
    let first = platform.service("unsaved-service").await;
    platform.deploy(first, unsaved.port).await;
    let manager = platform.manager().await;

    let error = manager.attach_service(first, None).await.unwrap_err();
    assert!(
        matches!(&error, ServiceAttachError::Record { plugin, .. } if plugin == "reports"),
        "{error}"
    );
    assert!(status_of(&manager, "reports").await.is_none());

    db.execute_unprepared("DROP TRIGGER refuse_service_binding ON external_plugin_actors")
        .await
        .expect("the trigger is removed");
    let working = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    platform.deploy(binding, working.port).await;
    manager
        .attach_service(binding, None)
        .await
        .expect("the name is free for another service");
    let status = status_of(&manager, "reports").await.expect("listed");
    assert_eq!(status.state, ServicePluginState::Running);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_seen_running_and_stopped_at_once_has_one_manifest() {
    let Some(platform) = platform("one manifest per plugin").await else {
        return;
    };
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    platform.deploy(binding, plugin.port).await;
    let manager = platform.manager().await;
    let manifest = manager
        .attach_service(binding, None)
        .await
        .expect("attached");
    // What a channel that closes while the manifests are read leaves behind:
    // the plugin still listed as running and already listed as stopped.
    manager.services.dormant.write().await.insert(
        "reports".to_string(),
        DormantService {
            binding: Some(binding),
            manifest: Some(manifest),
            asleep: false,
            update_waiting: false,
            disabled: false,
            reason: "its channel closed".to_string(),
            retry_after: None,
        },
    );

    let names: Vec<String> = manager
        .manifests()
        .await
        .into_iter()
        .map(|manifest| manifest.name)
        .collect();
    assert_eq!(names, vec!["reports".to_string()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_without_deployments_says_why_it_cannot_attach() {
    let Some(platform) = platform("attach prerequisites").await else {
        return;
    };
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    platform.deploy(binding, plugin.port).await;

    let bare = ExternalPluginManager::new(platform.config(), platform.db()).shared();
    assert!(!bare.can_run_services().await);
    let error = bare.attach_service(binding, None).await.unwrap_err();
    assert!(matches!(error, ServiceAttachError::Unavailable), "{error}");

    assert_eq!(platform.stored("reports").await, None);
}

/// Records the audit entries the plugin host writes on its own.
#[derive(Default)]
struct HostAudit {
    entries: Mutex<Vec<(String, Option<i32>, String)>>,
}

#[async_trait]
impl ::temps_core::AuditLogger for HostAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn ::temps_core::audit::AuditOperation,
    ) -> ::temps_core::AuditResult<()> {
        self.entries.lock().expect("audit lock").push((
            operation.operation_type(),
            operation.user_id(),
            operation.serialize()?,
        ));
        Ok(())
    }
}

/// The update of `name` that waits, as the database records it.
async fn waiting_update(platform: &Platform, name: &str) -> Option<crate::updates::PendingUpdate> {
    crate::updates::PluginBuilds::new(platform.db())
        .pin_of(name)
        .await
        .expect("read the pin")
        .and_then(|pin| pin.pending)
}

async fn pinned_deployment(platform: &Platform, name: &str) -> Option<i32> {
    crate::updates::PluginBuilds::new(platform.db())
        .pin_of(name)
        .await
        .expect("read the pin")
        .and_then(|pin| pin.deployment_id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redeployed_plugin_is_held_until_an_administrator_approves_that_build() {
    let Some(platform) = platform("holding a redeployed plugin").await else {
        return;
    };
    let first = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    let first_deployment = platform.deploy(binding, first.port).await;
    let manager = platform.manager().await;
    let audit = Arc::new(HostAudit::default());
    manager.set_audit_service(audit.clone()).await;
    manager.attach_service(binding, None).await.expect("attach");
    assert_eq!(
        pinned_deployment(&platform, "reports").await,
        Some(first_deployment),
        "adding a service pins the build that runs"
    );
    let changed = manager.service_plugins_changed();

    // A deployment replaces the container with a build nobody approved. It
    // asks for exactly what the approved one did.
    let second = serve_plugin("reports", SECRET);
    let second_deployment = platform.deploy(binding, second.port).await;
    first.stop();

    tokio::time::timeout(Duration::from_secs(10), changed.notified())
        .await
        .expect("the manager reports that the plugin changed");
    eventually("the update waits", || async {
        status_of(&manager, "reports")
            .await
            .is_some_and(|status| status.state == ServicePluginState::UpdateWaiting)
    })
    .await;
    let status = status_of(&manager, "reports").await.expect("listed");
    assert_eq!(status.deployment_id, None, "Temps is attached to nothing");
    let detail = status.detail.expect("why it is not running");
    assert!(
        detail.contains(&format!("deployment {second_deployment}")) && detail.contains("approve"),
        "{detail}"
    );
    // The new build is given no request: the proxy explains instead.
    manager.end_retry_pause("reports").await;
    let (status, body) = through_proxy(&manager, "reports", "/items", true).await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("three items"), "{body}");
    assert!(body.contains("approved"), "{body}");

    let waiting = waiting_update(&platform, "reports")
        .await
        .expect("the update is recorded");
    assert_eq!(waiting.deployment_id, second_deployment);
    assert!(waiting.since.is_some());
    assert_eq!(
        pinned_deployment(&platform, "reports").await,
        Some(first_deployment),
        "the pin does not move on its own"
    );
    // Held once, on record, naming the plugin and no user; asking again
    // does not repeat it.
    manager.end_retry_pause("reports").await;
    let _ = manager.revive_service("reports").await;
    let held: Vec<_> = audit
        .entries
        .lock()
        .expect("audit lock")
        .iter()
        .filter(|entry| entry.0 == "EXTERNAL_PLUGIN_UPDATE_HELD")
        .cloned()
        .collect();
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0].1, None);
    let entry: serde_json::Value = serde_json::from_str(&held[0].2).expect("audit json");
    assert_eq!(entry["plugin"], "reports");
    assert_eq!(entry["approved_deployment_id"], first_deployment);
    assert_eq!(entry["deployment_id"], second_deployment);
    assert_eq!(entry["difference"]["asks_for_more"], false);

    // A restarted Temps holds it too, and keeps the plugin's routes.
    let restarted = platform.manager().await;
    let report = restarted.start_service_plugins().await;
    assert_eq!(
        report
            .manifests
            .iter()
            .map(|manifest| manifest.name.as_str())
            .collect::<Vec<_>>(),
        ["reports"]
    );
    assert_eq!(
        status_of(&restarted, "reports")
            .await
            .map(|status| status.state),
        Some(ServicePluginState::UpdateWaiting)
    );

    // Approving something else than what waits attaches nothing.
    let refused = manager
        .approve_service_update("reports", "not-the-review-that-was-shown")
        .await
        .expect_err("another review approves nothing");
    assert!(refused.is_update_waiting(), "{refused}");
    assert_eq!(
        pinned_deployment(&platform, "reports").await,
        Some(first_deployment)
    );

    // Approving what waits attaches to it and moves the pin.
    let manifest = manager
        .approve_service_update("reports", &waiting.review)
        .await
        .expect("the reviewed build is attached");
    assert_eq!(manifest.name, "reports");
    let status = status_of(&manager, "reports").await.expect("listed");
    assert_eq!(status.state, ServicePluginState::Running);
    assert_eq!(status.deployment_id, Some(second_deployment));
    assert_eq!(
        pinned_deployment(&platform, "reports").await,
        Some(second_deployment)
    );
    assert!(waiting_update(&platform, "reports").await.is_none());
    let (status, body) = through_proxy(&manager, "reports", "/items", true).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "three items"));
    assert_eq!(
        platform.stored("reports").await.map(|row| row.4),
        Some(true),
        "the same plugin, with the grants it had"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_that_asks_for_more_says_what_and_approving_it_allows_nothing() {
    let Some(platform) = platform("holding an update that asks for more").await else {
        return;
    };
    let first = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    platform.deploy(binding, first.port).await;
    let manager = platform.manager().await;
    manager.attach_service(binding, None).await.expect("attach");
    let changed = manager.service_plugins_changed();

    let second = serve_plugin_asking("reports", SECRET, vec![PluginHostPermission::AiGenerate]);
    platform.deploy(binding, second.port).await;
    first.stop();
    tokio::time::timeout(Duration::from_secs(10), changed.notified())
        .await
        .expect("the manager reports that the plugin changed");
    eventually("the update waits", || async {
        waiting_update(&platform, "reports").await.is_some()
    })
    .await;

    let pin = crate::updates::PluginBuilds::new(platform.db())
        .pin_of("reports")
        .await
        .expect("read the pin")
        .expect("the plugin is added");
    let difference = pin.pending_difference().expect("a waiting update");
    assert!(difference.asks_for_more);
    assert_eq!(
        difference.added_permissions,
        [PluginHostPermission::AiGenerate]
    );
    assert!(difference.removed_permissions.is_empty());

    let review = pin.pending.expect("a waiting update").review;
    manager
        .approve_service_update("reports", &review)
        .await
        .expect("the reviewed build is attached");
    // The build runs; what it newly asks for is still off.
    let grants = PluginGrantService::new(platform.db())
        .get("reports")
        .await
        .expect("grants");
    assert!(grants.config.permissions.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_approved_build_running_again_is_attached_without_asking() {
    let Some(platform) = platform("rolling a plugin back to its approved build").await else {
        return;
    };
    let first = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    let first_deployment = platform.deploy(binding, first.port).await;
    let manager = platform.manager().await;
    manager.attach_service(binding, None).await.expect("attach");
    let changed = manager.service_plugins_changed();

    let second = serve_plugin("reports", SECRET);
    platform.deploy(binding, second.port).await;
    first.stop();
    tokio::time::timeout(Duration::from_secs(10), changed.notified())
        .await
        .expect("the manager reports that the plugin changed");
    eventually("the update waits", || async {
        waiting_update(&platform, "reports").await.is_some()
    })
    .await;

    // The service is rolled back: the approved deployment is current again,
    // in a container started for it.
    let again = serve_plugin("reports", SECRET);
    platform
        .db()
        .execute_unprepared(&format!(
            "UPDATE deployment_containers SET host_port={} WHERE deployment_id={first_deployment}; \
             UPDATE environments SET current_deployment_id={first_deployment} WHERE id={}",
            again.port, binding.environment_id
        ))
        .await
        .expect("roll back");
    manager.end_retry_pause("reports").await;

    let (status, body) = through_proxy(&manager, "reports", "/items", true).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "three items"));
    let status = status_of(&manager, "reports").await.expect("listed");
    assert_eq!(status.state, ServicePluginState::Running);
    assert_eq!(status.deployment_id, Some(first_deployment));
    assert!(
        waiting_update(&platform, "reports").await.is_none(),
        "nothing waits once the approved build runs"
    );
}

/// An approved update that does not get as far as a channel changes nothing
/// about the build that is still approved: what an administrator allowed
/// that build stays allowed. A build that is attached takes its place, and
/// what was allowed ends with the build it was allowed for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approved_update_that_cannot_be_attached_leaves_the_approved_build_as_it_was() {
    let Some(platform) = platform("approving an update that cannot be attached").await else {
        return;
    };
    let first = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    let first_deployment = platform.deploy(binding, first.port).await;
    let manager = platform.manager().await;
    manager.attach_service(binding, None).await.expect("attach");
    platform
        .db()
        .execute_unprepared(
            "UPDATE external_plugin_actors SET ai_tools_enabled=TRUE \
             WHERE plugin_name='reports' AND active=TRUE",
        )
        .await
        .expect("allow the approved build its AI tools");
    let approved = build_and_consent(&platform, "reports").await;
    assert!(approved.0.is_some() && approved.1, "{approved:?}");

    // The next build answers the hello and refuses the channel.
    let (half_port, half) = serve_hello_only("reports").await;
    platform.deploy(binding, half_port).await;
    first.stop();
    eventually("the update waits", || async {
        waiting_update(&platform, "reports").await.is_some()
    })
    .await;
    let waiting = waiting_update(&platform, "reports")
        .await
        .expect("the update is recorded");

    let error = manager
        .approve_service_update("reports", &waiting.review)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ServiceAttachError::ChannelRefused { plugin } if plugin == "reports"),
        "{error}"
    );
    assert_eq!(build_and_consent(&platform, "reports").await, approved);
    assert_eq!(
        pinned_deployment(&platform, "reports").await,
        Some(first_deployment)
    );
    half.abort();

    // A build that can be attached is held, approved, and becomes the
    // plugin's build.
    let third = serve_plugin("reports", SECRET);
    let third_deployment = platform.deploy(binding, third.port).await;
    manager.end_retry_pause("reports").await;
    let _ = manager.revive_service("reports").await;
    let waiting = waiting_update(&platform, "reports")
        .await
        .expect("the next update is recorded");
    assert_eq!(waiting.deployment_id, third_deployment);
    manager
        .approve_service_update("reports", &waiting.review)
        .await
        .expect("approve the build that works");
    let (build, consent) = build_and_consent(&platform, "reports").await;
    assert_ne!(build, approved.0);
    assert!(!consent, "consent belonged to the build it was given for");
    assert_eq!(
        pinned_deployment(&platform, "reports").await,
        Some(third_deployment)
    );
}

/// Temps keeps trying to reach a plugin whose connection was lost. Once the
/// plugin is switched off it is sent nothing more: not by the attempt that
/// was waiting for its turn, and not by anything that attaches to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_switched_off_while_temps_reconnects_is_not_asked_again() {
    let Some(platform) = platform("disabling a plugin that is being reconnected").await else {
        return;
    };
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    platform.deploy(binding, plugin.port).await;
    let manager = platform.manager().await;
    manager.attach_service(binding, None).await.expect("attach");

    // The service is replaced by one that is up and answers no hello, so
    // Temps tries again after a pause, and again after a longer one.
    let (refusing_port, asked, refusing) = serve_refusing_service().await;
    platform.deploy(binding, refusing_port).await;
    plugin.stop();
    eventually("Temps tries to reach the plugin again", || async {
        asked.load(AtomicOrdering::SeqCst) > 0
    })
    .await;

    assert!(manager.disable_service("reports").await);
    let asked_before = asked.load(AtomicOrdering::SeqCst);
    // Past the pause before the next attempt.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let error = manager
        .attach_service(binding, Some("reports"))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ServiceAttachError::Disabled { plugin } if plugin == "reports"),
        "{error}"
    );
    assert_eq!(asked.load(AtomicOrdering::SeqCst), asked_before);
    // Adding the same service again names no plugin. It is not asked who it
    // is either: Temps knows which plugin was switched off on that service.
    let error = manager.add_service(binding, None).await.unwrap_err();
    assert!(
        matches!(&error, ServiceAttachError::Disabled { plugin } if plugin == "reports"),
        "{error}"
    );
    assert_eq!(asked.load(AtomicOrdering::SeqCst), asked_before);
    refusing.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_plugin_keeps_its_routes_and_is_started_by_the_next_request() {
    let Some(platform) = platform("stopping and starting an idle plugin").await else {
        return;
    };
    let first = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    let deployment_id = platform.deploy(binding, first.port).await;
    let manager = platform.manager().await;
    manager.attach_service(binding, None).await.expect("attach");

    // The environment goes idle: its container stops.
    platform.set_sleeping(binding, true).await;
    first.stop();
    eventually(
        "the plugin is reported as stopped for being idle",
        || async {
            status_of(&manager, "reports")
                .await
                .is_some_and(|status| status.state == ServicePluginState::Asleep)
        },
    )
    .await;
    let status = status_of(&manager, "reports").await.expect("status");
    assert_eq!(status.binding, Some(binding));
    assert!(
        status
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("starts again on the next request")),
        "{status:?}"
    );
    assert!(
        manager
            .manifests()
            .await
            .iter()
            .any(|manifest| manifest.name == "reports"),
        "a stopped plugin keeps its routes and navigation"
    );
    assert!(
        manager.start_failures().await.is_empty(),
        "being idle is not a failure"
    );

    // An anonymous request does not start it.
    let (status, _) = through_proxy(&manager, "reports", "/items", false).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(platform.waker.wakes.load(AtomicOrdering::SeqCst), 0);

    // A start that fails is explained, and the plugin stays listed.
    platform.waker.fail.store(true, AtomicOrdering::SeqCst);
    let (status, body) = through_proxy(&manager, "reports", "/items", true).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("did not start within"), "{body}");
    assert!(manager.is_service_plugin("reports").await);
    // A start that just failed is not repeated by the very next request.
    let (status, body) = through_proxy(&manager, "reports", "/items", true).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("did not start within"), "{body}");
    assert_eq!(platform.waker.wakes.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(
        status_of(&manager, "reports")
            .await
            .map(|status| status.state),
        Some(ServicePluginState::Asleep),
        "it is still only stopped, not broken"
    );
    platform.waker.fail.store(false, AtomicOrdering::SeqCst);
    manager.end_retry_pause("reports").await;

    // The next signed-in request starts the environment and is answered.
    let second = serve_plugin("reports", SECRET);
    platform.waker.starts_by(vec![
        format!(
            "UPDATE deployment_containers SET host_port={} WHERE deployment_id={deployment_id}",
            second.port
        ),
        format!(
            "UPDATE environments SET sleeping=FALSE WHERE id={}",
            binding.environment_id
        ),
    ]);
    let (status, body) = through_proxy(&manager, "reports", "/items", true).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "three items"));
    assert_eq!(platform.waker.wakes.load(AtomicOrdering::SeqCst), 2);
    assert_eq!(
        status_of(&manager, "reports")
            .await
            .map(|status| status.state),
        Some(ServicePluginState::Running)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_is_disabled_at_once_while_another_one_is_still_starting() {
    let Some(platform) = platform("disabling a plugin during another's start").await else {
        return;
    };
    let idle = serve_plugin("reports", SECRET);
    let idle_binding = platform.service("reports-service").await;
    platform.deploy(idle_binding, idle.port).await;
    let busy = serve_plugin("audit", SECRET);
    let busy_binding = platform.service("audit-service").await;
    platform.deploy(busy_binding, busy.port).await;
    let manager = platform.manager().await;
    manager
        .attach_service(idle_binding, None)
        .await
        .expect("attach the plugin that goes idle");
    manager
        .attach_service(busy_binding, None)
        .await
        .expect("attach the plugin that stays in use");

    platform.set_sleeping(idle_binding, true).await;
    idle.stop();
    eventually("the plugin is stopped for being idle", || async {
        status_of(&manager, "reports")
            .await
            .is_some_and(|status| status.state == ServicePluginState::Asleep)
    })
    .await;

    // A request starts the idle plugin's service, which takes its time.
    let gate = platform.waker.holds_starts();
    let starting = tokio::spawn({
        let manager = manager.clone();
        async move { manager.revive_service("reports").await }
    });
    eventually("the idle plugin's service is being started", || async {
        platform.waker.wakes.load(AtomicOrdering::SeqCst) == 1
    })
    .await;

    // The other plugin is cut off now, not when that start ends.
    let disabled = tokio::time::timeout(Duration::from_secs(5), manager.disable_service("audit"))
        .await
        .expect("disabling a plugin does not wait for another plugin's start");
    assert!(disabled);
    assert!(manager.is_disabled("audit").await);
    assert!(!starting.is_finished(), "the start is still in progress");

    // The start ends without its service having come up: the request is
    // told so and the plugin stays stopped.
    gate.add_permits(1);
    let outcome = starting.await.expect("the start does not panic");
    assert!(outcome.is_err(), "{outcome:?}");
    assert_eq!(
        status_of(&manager, "reports")
            .await
            .map(|status| status.state),
        Some(ServicePluginState::Asleep)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_plugin_explains_itself_where_nothing_can_start_it() {
    let Some(platform) = platform("an idle plugin without the on-demand manager").await else {
        return;
    };
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    platform.deploy(binding, plugin.port).await;
    // A process that does not run the proxy has nothing to start services.
    let manager = ExternalPluginManager::new(platform.config(), platform.db()).shared();
    manager
        .set_service_runtime(ServiceRuntime::new(
            Arc::new(FixedSecret(SECRET)),
            RuntimeContext::host(),
        ))
        .await;
    manager.attach_service(binding, None).await.expect("attach");
    platform.set_sleeping(binding, true).await;
    plugin.stop();
    eventually("the plugin is reported as stopped", || async {
        status_of(&manager, "reports")
            .await
            .is_some_and(|status| status.state == ServicePluginState::Asleep)
    })
    .await;

    let (status, body) = through_proxy(&manager, "reports", "/items", true).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body.contains("Start the environment from the service's page"),
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_temps_attaches_again_and_remembers_plugins_it_cannot_reach() {
    let Some(platform) = platform("restarting Temps with service plugins").await else {
        return;
    };
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    platform.deploy(binding, plugin.port).await;
    let before = platform.manager().await;
    before.attach_service(binding, None).await.expect("attach");
    before.stop_supervising_services();
    before.shutdown_all().await;
    drop(before);

    // The plugin kept running while Temps was down and takes the new channel.
    let restarted = platform.manager().await;
    let report = restarted.discover_and_start_report().await;
    assert_eq!(
        report
            .manifests
            .iter()
            .map(|manifest| manifest.name.as_str())
            .collect::<Vec<_>>(),
        ["reports"]
    );
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let (status, body) = through_proxy(&restarted, "reports", "/items", true).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "three items"));
    restarted.stop_supervising_services();
    restarted.shutdown_all().await;
    drop(restarted);

    // Temps starts while the plugin is stopped for being idle: its routes
    // come from the manifest it last answered with, and it is not a failure.
    platform.set_sleeping(binding, true).await;
    let idle = platform.manager().await;
    let report = idle.discover_and_start_report().await;
    assert_eq!(report.manifests.len(), 1, "{:?}", report.failures);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(
        status_of(&idle, "reports").await.map(|status| status.state),
        Some(ServicePluginState::Asleep)
    );
    assert!(idle.proxy_for("reports").await.is_some());
    drop(idle);

    // The same, but the saved manifest cannot be read: the plugin has no
    // routes a request could start it through, and that is reported.
    let set_manifest = |sql: &'static str| {
        let db = platform.db();
        async move {
            db.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                ["reports".into()],
            ))
            .await
            .expect("rewrite the saved manifest");
        }
    };
    set_manifest(
        "UPDATE external_plugin_actors SET manifest=jsonb_build_object('unreadable', manifest) \
         WHERE plugin_name=$1 AND active=TRUE",
    )
    .await;
    let unreadable = platform.manager().await;
    let report = unreadable.discover_and_start_report().await;
    assert!(report.manifests.is_empty(), "{:?}", report.manifests);
    assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
    assert_eq!(report.failures[0].plugin.as_deref(), Some("reports"));
    assert!(
        report.failures[0]
            .reason
            .contains("no readable record of its routes"),
        "{}",
        report.failures[0].reason
    );
    drop(unreadable);
    set_manifest(
        "UPDATE external_plugin_actors SET manifest=manifest->'unreadable' \
         WHERE plugin_name=$1 AND active=TRUE",
    )
    .await;

    // Temps starts while the plugin's container is down: the plugin is
    // listed with the reason instead of vanishing, and keeps the routes of
    // its approved manifest, because a request to them is what attaches to
    // it once the container is back.
    platform.set_sleeping(binding, false).await;
    plugin.stop();
    let broken = platform.manager().await;
    let report = broken.discover_and_start_report().await;
    assert_eq!(
        report
            .manifests
            .iter()
            .map(|manifest| manifest.name.as_str())
            .collect::<Vec<_>>(),
        ["reports"]
    );
    assert!(broken.proxy_for("reports").await.is_some());
    assert_eq!(report.failures.len(), 1);
    assert_eq!(report.failures[0].plugin.as_deref(), Some("reports"));
    assert!(
        report.failures[0].reason.contains("did not answer"),
        "{}",
        report.failures[0].reason
    );
    let status = status_of(&broken, "reports").await.expect("still listed");
    assert_eq!(status.state, ServicePluginState::Unavailable);
    assert_eq!(status.binding, Some(binding));
    drop(broken);

    // The service was deleted: the plugin row outlives it and says so.
    platform
        .db()
        .execute_unprepared(&format!(
            "DELETE FROM projects WHERE id={}",
            binding.project_id
        ))
        .await
        .expect("delete the service");
    assert_eq!(
        platform.stored("reports").await,
        Some(("service".to_string(), None, None, true, true))
    );
    let orphaned = platform.manager().await;
    let report = orphaned.discover_and_start_report().await;
    assert_eq!(report.failures.len(), 1);
    assert!(
        report.failures[0].reason.contains("was deleted"),
        "{}",
        report.failures[0].reason
    );
    let status = status_of(&orphaned, "reports").await.expect("still listed");
    assert_eq!(status.binding, None);
    assert_eq!(status.state, ServicePluginState::Unavailable);
}

/// A deployment token with every permission and no expiry for `project_id`:
/// what a deployment is handed in `TEMPS_API_TOKEN`.
pub(crate) async fn deployment_token(platform: &Platform, project_id: i32, token: &str) {
    use sea_orm::{ActiveModelTrait, Set};
    temps_entities::deployment_tokens::ActiveModel {
        project_id: Set(project_id),
        name: Set(format!("default-{project_id}")),
        token_hash: Set(temps_core::crypto::sha256_hex(token)),
        token_prefix: Set(token.chars().take(8).collect()),
        permissions: Set(Some(serde_json::json!(["*"]))),
        is_active: Set(true),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(platform.db().as_ref())
    .await
    .expect("a deployment token");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_deployment_token_of_a_plugin_s_service_opens_nothing_while_it_is_a_plugin() {
    use crate::grants::PluginGrantService;
    use temps_auth::{DeploymentTokenValidationError, DeploymentTokenValidationService};

    let Some(platform) = platform("the deployment token of a plugin's service").await else {
        return;
    };
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    platform.deploy(binding, plugin.port).await;
    let ordinary = platform.service("storefront").await;
    const OF_THE_PLUGIN: &str = "dt_reportsservicefixture0000000000000000001";
    const OF_ANOTHER: &str = "dt_storefrontfixture000000000000000000000002";
    deployment_token(&platform, binding.project_id, OF_THE_PLUGIN).await;
    deployment_token(&platform, ordinary.project_id, OF_ANOTHER).await;
    let tokens = DeploymentTokenValidationService::new(platform.db());
    let project_of = |token: &'static str| {
        let tokens = &tokens;
        async move {
            tokens
                .validate_token(token)
                .await
                .map(|valid| valid.project_id)
        }
    };

    // A service like any other: its token is its own project's.
    assert_eq!(
        project_of(OF_THE_PLUGIN).await.ok(),
        Some(binding.project_id)
    );

    // Once it is a plugin, what it may do is what it was granted through
    // its channel. The token it was deployed with opens nothing, whether or
    // not anything was granted yet.
    let manager = platform.manager().await;
    manager.attach_service(binding, None).await.expect("attach");
    assert!(matches!(
        project_of(OF_THE_PLUGIN).await,
        Err(DeploymentTokenValidationError::InvalidToken)
    ));
    // Switching the plugin off leaves its service running, and its token
    // still opens nothing.
    PluginGrantService::new(platform.db())
        .set_disabled("reports", Some(platform.user(7).await))
        .await
        .expect("disabled");
    assert!(matches!(
        project_of(OF_THE_PLUGIN).await,
        Err(DeploymentTokenValidationError::InvalidToken)
    ));
    // Every other service keeps its token.
    assert_eq!(project_of(OF_ANOTHER).await.ok(), Some(ordinary.project_id));

    // Removed, the service is an ordinary one again.
    PluginGrantService::new(platform.db())
        .revoke_actor("reports")
        .await
        .expect("removed");
    assert_eq!(
        project_of(OF_THE_PLUGIN).await.ok(),
        Some(binding.project_id)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detaching_forgets_the_plugin_and_leaves_its_service_running() {
    let Some(platform) = platform("detaching a service plugin").await else {
        return;
    };
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    platform.deploy(binding, plugin.port).await;
    let manager = platform.manager().await;
    manager.attach_service(binding, None).await.expect("attach");

    assert!(manager.detach_service("reports").await);
    assert!(!manager.detach_service("reports").await, "already detached");

    assert!(!manager.is_service_plugin("reports").await);
    assert!(manager.manifests().await.is_empty());
    assert!(manager.proxy_for("reports").await.is_none());
    // The service is still up and still a plugin anyone may add again.
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(
        !manager.is_service_plugin("reports").await,
        "a closed channel does not bring a removed plugin back"
    );
    manager
        .attach_service(binding, None)
        .await
        .expect("the untouched service can be added again");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_starts_an_idle_plugin_only_when_it_may_receive_events() {
    use crate::event_listener::PluginEventListener;
    use crate::grants::{PluginGrantConfig, PluginGrantService};

    let Some(platform) = platform("delivering an event to an idle plugin").await else {
        return;
    };
    let first = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    let deployment_id = platform.deploy(binding, first.port).await;
    let manager = platform.manager().await;
    manager.attach_service(binding, None).await.expect("attach");
    platform.set_sleeping(binding, true).await;
    first.stop();
    eventually(
        "the plugin is reported as stopped for being idle",
        || async {
            status_of(&manager, "reports")
                .await
                .is_some_and(|status| status.state == ServicePluginState::Asleep)
        },
    )
    .await;
    let second = serve_plugin("reports", SECRET);
    platform.waker.starts_by(vec![
        format!(
            "UPDATE deployment_containers SET host_port={} WHERE deployment_id={deployment_id}",
            second.port
        ),
        format!(
            "UPDATE environments SET sleeping=FALSE WHERE id={}",
            binding.environment_id
        ),
    ]);
    let event = temps_plugin_protocol::PluginEvent {
        id: uuid::Uuid::new_v4().to_string(),
        event_type: "deployment.succeeded".to_string(),
        timestamp: chrono::Utc::now(),
        project_id: Some(binding.project_id),
        data: serde_json::json!({}),
    };

    // The plugin asks for events but no administrator granted them: an
    // event does not start it.
    assert!(
        !manager
            .stopped_service_takes_event("reports", Some(1))
            .await
    );
    PluginEventListener::deliver_to_plugins(&manager, &event).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(platform.waker.wakes.load(AtomicOrdering::SeqCst), 0);
    assert_eq!(second.events.load(AtomicOrdering::SeqCst), 0);

    // Once granted, the next event starts the plugin and reaches it.
    PluginGrantService::new(platform.db())
        .update(
            "reports",
            PluginGrantConfig {
                permissions: vec![PluginHostPermission::EventsRead],
                ..Default::default()
            },
        )
        .await
        .expect("grant events");
    assert!(
        manager
            .stopped_service_takes_event("reports", Some(1))
            .await
    );
    PluginEventListener::deliver_to_plugins(&manager, &event).await;
    eventually("the started plugin is given the event", || async {
        second.events.load(AtomicOrdering::SeqCst) == 1
    })
    .await;
    assert_eq!(platform.waker.wakes.load(AtomicOrdering::SeqCst), 1);

    // A second event of the same burst, whose task runs once the first one
    // started the plugin, reaches it too, without starting it again.
    assert!(
        PluginEventListener::deliver_after_start(
            manager.clone(),
            "reports".to_string(),
            event.clone()
        )
        .await
    );
    eventually("the second event of the burst is given to it", || async {
        second.events.load(AtomicOrdering::SeqCst) == 2
    })
    .await;
    assert_eq!(platform.waker.wakes.load(AtomicOrdering::SeqCst), 1);
    // While it runs, its grant still decides.
    PluginGrantService::new(platform.db())
        .update("reports", PluginGrantConfig::default())
        .await
        .expect("revoke events");
    assert!(
        !PluginEventListener::deliver_after_start(
            manager.clone(),
            "reports".to_string(),
            event.clone()
        )
        .await
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(second.events.load(AtomicOrdering::SeqCst), 2);
    PluginGrantService::new(platform.db())
        .update(
            "reports",
            PluginGrantConfig {
                permissions: vec![PluginHostPermission::EventsRead],
                ..Default::default()
            },
        )
        .await
        .expect("grant events again");

    // A start that fails drops the event, and is not repeated for the next
    // one while it has just failed.
    platform.set_sleeping(binding, true).await;
    second.stop();
    eventually("the plugin is stopped again", || async {
        status_of(&manager, "reports")
            .await
            .is_some_and(|status| status.state == ServicePluginState::Asleep)
    })
    .await;
    // An event matched while it was granted, whose grant was taken away
    // before the service was started for it, does not start it.
    let granted = PluginGrantService::new(platform.db());
    granted
        .update("reports", PluginGrantConfig::default())
        .await
        .expect("revoke events");
    assert!(
        !PluginEventListener::deliver_after_start(
            manager.clone(),
            "reports".to_string(),
            event.clone()
        )
        .await
    );
    assert_eq!(platform.waker.wakes.load(AtomicOrdering::SeqCst), 1);
    granted
        .update(
            "reports",
            PluginGrantConfig {
                permissions: vec![PluginHostPermission::EventsRead],
                ..Default::default()
            },
        )
        .await
        .expect("grant events again");

    platform.waker.fail.store(true, AtomicOrdering::SeqCst);
    for _ in 0..2 {
        assert!(
            !PluginEventListener::deliver_after_start(
                manager.clone(),
                "reports".to_string(),
                event.clone()
            )
            .await
        );
    }
    assert_eq!(
        platform.waker.wakes.load(AtomicOrdering::SeqCst),
        2,
        "the second event did not try to start the service again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_permission_a_build_dropped_is_not_back_when_a_later_build_asks_again() {
    use crate::grants::{PluginGrantConfig, PluginGrantService};

    let Some(platform) = platform("dropping a grant with the build that dropped it").await else {
        return;
    };
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    let deployment_id = platform.deploy(binding, plugin.port).await;
    let manager = platform.manager().await;
    let first = manager.attach_service(binding, None).await.expect("attach");
    assert!(first
        .host_permissions
        .contains(&PluginHostPermission::EventsRead));
    let grants = PluginGrantService::new(platform.db());
    grants
        .update(
            "reports",
            PluginGrantConfig {
                permissions: vec![PluginHostPermission::EventsRead],
                ..Default::default()
            },
        )
        .await
        .expect("grant events");

    // The next approved build no longer asks to receive events.
    let mut second = first.clone();
    second
        .host_permissions
        .retain(|permission| *permission != PluginHostPermission::EventsRead);
    // The same for a platform permission: the first build asked for two and
    // the next one for one.
    let mut first = first;
    let api = |permission: &str| crate::grants::PluginPermissionScope {
        permission: permission.into(),
        project_ids: Some(vec![binding.project_id]),
    };
    first.api_permissions = ["vulnerability_scans:read", "emails:read"]
        .map(|permission| temps_plugin_protocol::ApiPermissionRequest {
            permission: permission.into(),
            reason: "Reports on it".into(),
        })
        .to_vec();
    second.api_permissions = vec![first.api_permissions[1].clone()];
    grants
        .bind_service("reports", binding, &first, "build-1", deployment_id)
        .await
        .expect("bind the build that asks for both");
    grants
        .update(
            "reports",
            PluginGrantConfig {
                permissions: vec![PluginHostPermission::EventsRead],
                api_permissions: Some(vec![api("vulnerability_scans:read"), api("emails:read")]),
                ..Default::default()
            },
        )
        .await
        .expect("grant reads");
    let granted_reads = || async {
        grants
            .get("reports")
            .await
            .expect("grants")
            .config
            .api_permissions
            .expect("stored")
    };

    // A build whose pin cannot be saved changes nothing: the approved build
    // keeps what it was granted, every entry and project of it.
    let before = grants.get("reports").await.expect("grants");
    let nowhere = ServiceBinding {
        project_id: i32::MAX,
        ..binding
    };
    let error = grants
        .bind_service("reports", nowhere, &second, "build-2", deployment_id)
        .await
        .expect_err("a service that does not exist cannot be bound");
    assert!(
        matches!(error, crate::grants::GrantError::Database { .. }),
        "{error}"
    );
    assert_eq!(
        grants
            .get("reports")
            .await
            .expect("grants")
            .config
            .permissions,
        vec![PluginHostPermission::EventsRead],
        "a binding that was not saved takes no permission away"
    );
    assert_eq!(
        granted_reads().await,
        [api("vulnerability_scans:read"), api("emails:read")]
    );
    // The revision digests the whole stored grant, so it also catches a
    // changed project of an entry, or a changed limit.
    let after = grants.get("reports").await.expect("grants");
    assert_eq!(after.revision, before.revision);
    grants
        .bind_service("reports", binding, &second, "build-2", deployment_id)
        .await
        .expect("bind the build that dropped the permission");
    assert!(
        grants
            .get("reports")
            .await
            .expect("grants")
            .config
            .permissions
            .is_empty(),
        "the grant goes with the build that stopped asking for it"
    );
    assert_eq!(granted_reads().await, [api("emails:read")]);

    // A change checked against the first build and saved only now puts the
    // dropped permission back into the stored grant.
    grants
        .update(
            "reports",
            PluginGrantConfig {
                api_permissions: Some(vec![api("vulnerability_scans:read"), api("emails:read")]),
                ..Default::default()
            },
        )
        .await
        .expect("a late save");

    // A later build asks again: it is approved, and still not allowed.
    grants
        .bind_service("reports", binding, &first, "build-3", deployment_id)
        .await
        .expect("bind the build that asks again");
    assert!(
        grants
            .get("reports")
            .await
            .expect("grants")
            .config
            .permissions
            .is_empty(),
        "asking again does not bring the old grant back"
    );
    assert_eq!(granted_reads().await, [api("emails:read")]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disable_that_was_not_saved_still_holds_after_a_reload() {
    let Some(platform) = platform("reloading after an unsaved disable").await else {
        return;
    };
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    platform.deploy(binding, plugin.port).await;
    let manager = platform.manager().await;
    manager.attach_service(binding, None).await.expect("attach");

    // The switch is made, and its write to the database is lost: the row
    // still says the plugin is enabled.
    assert!(manager.disable_service("reports").await);
    let enabled: bool = platform
        .db()
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT NOT disabled AS enabled FROM external_plugin_actors \
             WHERE plugin_name=$1 AND active",
            ["reports".into()],
        ))
        .await
        .expect("plugin row")
        .expect("an active row")
        .try_get("", "enabled")
        .expect("enabled");
    assert!(enabled, "the row still says the plugin is enabled");

    manager.reload_all().await;

    assert!(manager.is_disabled("reports").await);
    assert_eq!(
        status_of(&manager, "reports")
            .await
            .map(|status| status.state),
        Some(ServicePluginState::Disabled),
        "a reload does not reconnect what was switched off"
    );
    let (status, _) = through_proxy(&manager, "reports", "/items", true).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    // Enabling it is what connects it again, and a reload keeps it so.
    assert!(manager.enable_service("reports").await);
    manager.reload_all().await;
    assert_eq!(
        status_of(&manager, "reports")
            .await
            .map(|status| status.state),
        Some(ServicePluginState::Running)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disabled_plugin_is_cut_off_at_once_and_stays_off_until_it_is_enabled() {
    use crate::event_listener::PluginEventListener;
    use crate::grants::{PluginGrantConfig, PluginGrantService};

    let Some(platform) = platform("disabling a plugin").await else {
        return;
    };
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    let deployment_id = platform.deploy(binding, plugin.port).await;
    let administrator = platform.user(7).await;
    let manager = platform.manager().await;
    manager.attach_service(binding, None).await.expect("attach");
    let grants = PluginGrantService::new(platform.db());
    grants
        .update(
            "reports",
            PluginGrantConfig {
                permissions: vec![PluginHostPermission::EventsRead],
                ..Default::default()
            },
        )
        .await
        .expect("grant events");
    let event = temps_plugin_protocol::PluginEvent {
        id: uuid::Uuid::new_v4().to_string(),
        event_type: "deployment.succeeded".to_string(),
        timestamp: chrono::Utc::now(),
        project_id: Some(binding.project_id),
        data: serde_json::json!({}),
    };
    PluginEventListener::deliver_to_plugins(&manager, &event).await;
    eventually("the running plugin is given the event", || async {
        plugin.events.load(AtomicOrdering::SeqCst) == 1
    })
    .await;
    // Over HTTP too, which is how an event goes when the channel does not
    // take it.
    // An event whose subscribers were listed while the plugin still ran.
    let listed = PluginEventListener::resolve_targets(&manager, &event).await;
    assert_eq!(
        listed
            .iter()
            .map(|target| target.plugin.as_str())
            .collect::<Vec<_>>(),
        vec!["reports"]
    );
    assert!(PluginEventListener::deliver_over_http(&manager, &listed[0], &event).await);
    assert_eq!(plugin.events.load(AtomicOrdering::SeqCst), 2);
    // A grant taken away after the event's plugins were listed, while it
    // waited for its turn, applies to it.
    grants
        .update("reports", PluginGrantConfig::default())
        .await
        .expect("revoke events");
    assert!(!PluginEventListener::deliver_to_target(&manager, &listed[0], &event).await);
    assert_eq!(plugin.events.load(AtomicOrdering::SeqCst), 2);
    grants
        .update(
            "reports",
            PluginGrantConfig {
                permissions: vec![PluginHostPermission::EventsRead],
                ..Default::default()
            },
        )
        .await
        .expect("grant events again");
    assert!(PluginEventListener::deliver_to_target(&manager, &listed[0], &event).await);
    eventually("the granted plugin is given the event again", || async {
        plugin.events.load(AtomicOrdering::SeqCst) == 3
    })
    .await;
    let of_type = |event_type: &str| temps_plugin_protocol::PluginEvent {
        event_type: event_type.to_string(),
        ..event.clone()
    };
    // The plugin under a name answers for its own subscriptions: an event
    // matched against the manifest of one that held the name before is not
    // given to a plugin that never asked for that type.
    assert!(manager
        .event_recipient("reports", &of_type("deployment.succeeded"))
        .await
        .is_some());
    assert!(manager
        .event_recipient("reports", &of_type("backup.completed"))
        .await
        .is_none());
    // The grant was checked against the plugin's actor. A plugin under the
    // same name that is another actor, as one added after this one was
    // removed would be, is not given the event by either way in.
    let replaced = crate::event_listener::EventTarget {
        plugin: "reports".to_string(),
        actor: "another-actor".to_string(),
    };
    assert!(
        !manager
            .send_event_via_channel("reports", &replaced.actor, &event)
            .await
    );
    assert!(!PluginEventListener::deliver_over_http(&manager, &replaced, &event).await);
    assert_eq!(plugin.events.load(AtomicOrdering::SeqCst), 3);

    assert!(!manager.disable_service("absent").await, "no such plugin");
    assert!(manager.disable_service("reports").await);
    // The plugin was disabled before that event got to it: nothing is sent,
    // though its service still runs and would take the request.
    for target in &listed {
        assert!(!PluginEventListener::deliver_over_http(&manager, target, &event).await);
    }

    // It stays listed, with its routes, and says why nothing reaches it.
    assert!(manager.is_disabled("reports").await);
    assert!(manager.is_service_plugin("reports").await);
    let status = status_of(&manager, "reports").await.expect("still listed");
    assert_eq!(status.state, ServicePluginState::Disabled);
    assert_eq!(status.binding, Some(binding));
    let detail = status.detail.expect("a disabled plugin says so");
    assert!(
        detail.contains("was disabled by an administrator"),
        "{detail}"
    );
    let (status, body) = through_proxy(&manager, "reports", "/items", true).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("was disabled by an administrator"), "{body}");
    assert!(body.contains("Settings > Plugins"), "{body}");

    // No event reaches it or starts it, and it cannot be added again.
    assert!(
        !manager
            .stopped_service_takes_event("reports", Some(1))
            .await
    );
    PluginEventListener::deliver_to_plugins(&manager, &event).await;
    let error = manager
        .attach_service(binding, None)
        .await
        .expect_err("a disabled plugin is not attached");
    assert!(
        matches!(&error, ServiceAttachError::Disabled { plugin } if plugin == "reports"),
        "{error}"
    );
    // Its service still runs and its channel was closed: nothing connects to
    // it again on its own.
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(
        status_of(&manager, "reports")
            .await
            .map(|status| status.state),
        Some(ServicePluginState::Disabled)
    );
    assert_eq!(plugin.events.load(AtomicOrdering::SeqCst), 3);
    assert_eq!(platform.waker.wakes.load(AtomicOrdering::SeqCst), 0);

    // A restarted Temps keeps it off, and keeps its routes.
    grants
        .set_disabled("reports", Some(administrator))
        .await
        .expect("record the switch");
    manager.stop_supervising_services();
    manager.shutdown_all().await;
    drop(manager);
    let restarted = platform.manager().await;
    let report = restarted.discover_and_start_report().await;
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(
        report
            .manifests
            .iter()
            .map(|manifest| manifest.name.as_str())
            .collect::<Vec<_>>(),
        ["reports"]
    );
    assert_eq!(
        status_of(&restarted, "reports")
            .await
            .map(|status| status.state),
        Some(ServicePluginState::Disabled)
    );
    let (status, _) = through_proxy(&restarted, "reports", "/items", true).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    // Enabled, it is connected to at once: the approved build still runs.
    grants
        .set_disabled("reports", None)
        .await
        .expect("record the switch");
    assert!(!restarted.enable_service("absent").await, "no such plugin");
    assert!(restarted.enable_service("reports").await);
    assert!(!restarted.is_disabled("reports").await);
    let status = status_of(&restarted, "reports").await.expect("listed");
    assert_eq!(status.state, ServicePluginState::Running);
    assert_eq!(status.deployment_id, Some(deployment_id));
    let (status, body) = through_proxy(&restarted, "reports", "/items", true).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "three items"));

    // Enabling a plugin whose service is stopped for being idle does not
    // start it: the next request does.
    assert!(restarted.disable_service("reports").await);
    platform.set_sleeping(binding, true).await;
    plugin.stop();
    assert!(restarted.enable_service("reports").await);
    assert_eq!(
        status_of(&restarted, "reports")
            .await
            .map(|status| status.state),
        Some(ServicePluginState::Asleep)
    );
    assert_eq!(platform.waker.wakes.load(AtomicOrdering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_deployed_from_an_image_is_a_plugin_and_a_new_image_waits() {
    let Some(platform) = platform("a plugin deployed from an image").await else {
        return;
    };
    let first = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    let first_deployment = platform
        .deploy_image(
            binding,
            first.port,
            "registry.example.com/acme/reports:1.0.0",
        )
        .await;
    let manager = platform.manager().await;

    // No repository and no commit: the image is all there is, and it is
    // enough.
    let manifest = manager
        .attach_service(binding, None)
        .await
        .expect("a service deployed from an image attaches");
    assert_eq!(manifest.name, "reports");
    assert_eq!(
        pinned_deployment(&platform, "reports").await,
        Some(first_deployment),
        "the image deployment that runs is the approved build"
    );
    let (status, body) = through_proxy(&manager, "reports", "/items", true).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "three items"));

    // Deploying another image is an update like any other: it waits.
    let second = serve_plugin("reports", SECRET);
    let second_deployment = platform
        .deploy_image(
            binding,
            second.port,
            "registry.example.com/acme/reports:1.1.0",
        )
        .await;
    first.stop();
    eventually("the new image is held for review", || async {
        waiting_update(&platform, "reports")
            .await
            .is_some_and(|update| update.deployment_id == second_deployment)
    })
    .await;
    assert_eq!(
        status_of(&manager, "reports")
            .await
            .map(|status| status.state),
        Some(ServicePluginState::UpdateWaiting)
    );
    assert_eq!(
        pinned_deployment(&platform, "reports").await,
        Some(first_deployment),
        "the pin does not follow the new image"
    );

    // The same tag deployed again is still another build.
    let again = serve_plugin("reports", SECRET);
    let third_deployment = platform
        .deploy_image(
            binding,
            again.port,
            "registry.example.com/acme/reports:1.1.0",
        )
        .await;
    second.stop();
    // Nothing is connected while an update waits, so the next request to
    // the plugin is what finds the newer deployment.
    let (status, _) = through_proxy(&manager, "reports", "/items", true).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        waiting_update(&platform, "reports")
            .await
            .map(|update| update.deployment_id),
        Some(third_deployment),
        "the redeployed tag is held as its own build"
    );
    assert_eq!(
        pinned_deployment(&platform, "reports").await,
        Some(first_deployment)
    );
}
