// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

#[test]
fn test_health_handler_exists() {
    // Verify the handler function exists and is the right type
    let _: fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = &'static str> + Send>> =
        || Box::pin(health_handler());
}

use futures::{SinkExt as _, StreamExt as _};
use std::sync::atomic::{AtomicBool, Ordering};
use temps_plugin_protocol::channel::{ChannelMessage, ChannelResponse, PlatformCallResponse};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

fn environment(pairs: &[(&str, &str)]) -> Result<ServiceEnvironment, PluginSdkErrorText> {
    let pairs: Vec<(String, String)> = pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    ServiceEnvironment::from_lookup(|name| {
        pairs
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, value)| value.clone())
    })
    .map_err(|error| PluginSdkErrorText(error.to_string()))
}

#[derive(Debug)]
struct PluginSdkErrorText(String);

#[test]
fn a_child_process_is_recognised_by_its_socket_argument() {
    let arguments = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    assert!(started_as_child_process(arguments(&[
        "plugin",
        "--socket-path",
        "/run/p.sock",
        "--data-dir",
        "/data"
    ])));
    assert!(started_as_child_process(arguments(&[
        "plugin",
        "--socket-path=/run/p.sock"
    ])));
    assert!(!started_as_child_process(arguments(&["plugin"])));
    assert!(!started_as_child_process(arguments(&[
        "plugin",
        "--verbose"
    ])));
}

#[test]
fn the_service_environment_is_what_temps_sets_on_a_deployment() {
    let environment = environment(&[
        ("PORT", "3000"),
        ("TEMPS_PLUGIN_SECRET", "secret-of-this-deployment"),
        // The deployment token is not what Temps authenticates with.
        ("TEMPS_API_TOKEN", "dt_example"),
        ("TEMPS_API_URL", "https://temps.example.com/api/"),
    ])
    .expect("a deployment's environment is enough");
    assert_eq!(environment.port, 3000);
    assert_eq!(
        environment.host_api_url.as_deref(),
        Some("https://temps.example.com")
    );
    assert_eq!(environment.data_dir, PathBuf::from("/data"));
    // The secret is the one Temps gave this deployment, as it is.
    assert_eq!(environment.auth_secret(), "secret-of-this-deployment");
    assert!(
        !format!("{environment:?}").contains("secret-of-this-deployment"),
        "the secret is never printed"
    );
}

#[test]
fn the_service_environment_has_defaults_for_everything_but_the_secret() {
    let environment =
        environment(&[("TEMPS_PLUGIN_SECRET", "secret")]).expect("only the secret is required");
    assert_eq!(environment.port, DEFAULT_SERVICE_PORT);
    assert_eq!(environment.host_api_url, None);

    let custom = environment_with_data_dir();
    assert_eq!(custom.data_dir, PathBuf::from("/var/lib/plugin"));
}

fn environment_with_data_dir() -> ServiceEnvironment {
    environment(&[
        ("TEMPS_PLUGIN_SECRET", "secret"),
        ("TEMPS_PLUGIN_DATA_DIR", "/var/lib/plugin"),
    ])
    .expect("a data directory can be named")
}

#[test]
fn a_service_without_its_secret_explains_how_a_plugin_runs() {
    for pairs in [
        &[][..],
        &[("TEMPS_PLUGIN_SECRET", "   ")][..],
        // A deployment token alone is not the secret.
        &[("TEMPS_API_TOKEN", "dt_example")][..],
    ] {
        let error = environment(pairs).expect_err("the secret is required");
        assert!(
            error.0.contains("TEMPS_PLUGIN_SECRET is not set"),
            "{}",
            error.0
        );
        assert!(error.0.contains("Settings > Plugins"), "{}", error.0);
    }
}

#[test]
fn a_service_with_an_unusable_port_names_the_value() {
    for port in ["0", "70000", "http"] {
        let error = environment(&[("PORT", port), ("TEMPS_PLUGIN_SECRET", "secret")])
            .expect_err("the port is invalid");
        assert!(
            error.0.contains(&format!("PORT is '{port}'")),
            "{}",
            error.0
        );
    }
}

/// A plugin with one route, which also asks the platform for projects.
#[derive(Default)]
struct Probe {
    started: Arc<AtomicBool>,
    /// Whether the start hook fails.
    refuses_to_start: bool,
    /// Whether the manifest declares a page the plugin's own routes serve.
    declares_page: bool,
}

impl ExternalPlugin for Probe {
    fn manifest(&self) -> crate::manifest::PluginManifest {
        let manifest = crate::manifest::PluginManifest::builder("probe", "1.2.3");
        if !self.declares_page {
            return manifest.build();
        }
        manifest
            .ui(crate::manifest::UiManifest {
                entry_js: "/ui/app.js".to_string(),
                css: Vec::new(),
                routes: vec![crate::manifest::UiRoute {
                    path: "/ui/".to_string(),
                    title: "Probe".to_string(),
                }],
            })
            .build()
    }

    fn router(&self, ctx: PluginContext) -> Router {
        Router::new()
            .route("/ping", get(|| async { "pong" }))
            .route(
                "/projects",
                get(move || {
                    let ctx = ctx.clone();
                    async move {
                        match ctx.temps().list_projects().await {
                            Ok(projects) => projects.len().to_string(),
                            Err(error) => format!("error: {error}"),
                        }
                    }
                }),
            )
    }

    fn on_start(&self, _ctx: &PluginContext) -> Result<(), crate::error::PluginSdkError> {
        if self.refuses_to_start {
            return Err(crate::error::PluginSdkError::Initialization {
                plugin_name: "probe".to_string(),
                reason: "the start hook failed".to_string(),
            });
        }
        self.started.store(true, Ordering::SeqCst);
        Ok(())
    }
}

const SECRET: &str = "test-request-assertion-secret";

struct Served {
    address: std::net::SocketAddr,
    started: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<Result<(), crate::error::PluginSdkError>>,
    _data: tempfile_free::Directory,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A unique directory under the system temporary directory, removed on
/// drop. The SDK has no temporary-directory dependency of its own.
mod tempfile_free {
    pub struct Directory(pub std::path::PathBuf);

    impl Directory {
        pub fn new(label: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "temps-plugin-sdk-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

async fn serve_probe(service: bool) -> Served {
    serve_plugin(Probe::default(), service).await
}

async fn serve_plugin(plugin: Probe, service: bool) -> Served {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let started = plugin.started.clone();
    let manifest = plugin.manifest();
    let data = tempfile_free::Directory::new("probe");
    let config = ServeConfig {
        auth_secret: SECRET.to_string(),
        data_dir: data.0.clone(),
        database_url: None,
        host_data_dir: None,
        host_api_url: None,
        service,
    };
    let task = tokio::spawn(serve(
        Arc::new(plugin),
        manifest,
        PluginListener::Tcp(listener),
        config,
    ));
    Served {
        address,
        started,
        task,
        _data: data,
    }
}

/// One request on a fresh connection: the status and the body.
async fn get_path(
    address: std::net::SocketAddr,
    path: &str,
    secret: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let mut request = format!("GET {path} HTTP/1.1\r\nhost: plugin\r\nconnection: close\r\n");
    if let Some(secret) = secret {
        request.push_str(&format!(
            "{}: {secret}\r\n",
            crate::protocol::headers::AUTH_SIGNATURE
        ));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("no status line in {text:?}"));
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default();
    (status, body)
}

async fn open_channel(
    address: std::net::SocketAddr,
    secret: Option<&str>,
) -> Result<WebSocketStream<TcpStream>, tokio_tungstenite::tungstenite::Error> {
    let stream = TcpStream::connect(address).await.unwrap();
    let mut request = format!("ws://{address}{PLUGIN_CHANNEL_PATH}")
        .into_client_request()
        .unwrap();
    if let Some(secret) = secret {
        request.headers_mut().insert(
            crate::protocol::headers::AUTH_SIGNATURE,
            secret.parse().unwrap(),
        );
    }
    tokio_tungstenite::client_async(request, stream)
        .await
        .map(|(socket, _)| socket)
}

/// Poll until the plugin's own routes are being served.
async fn wait_until_serving(address: std::net::SocketAddr) {
    for _ in 0..200 {
        if get_path(address, "/ping", Some(SECRET)).await.0 == 200 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the plugin never started serving its routes");
}

fn handshake_status(error: tokio_tungstenite::tungstenite::Error) -> u16 {
    match error {
        tokio_tungstenite::tungstenite::Error::Http(response) => response.status().as_u16(),
        other => panic!("expected an HTTP refusal, got {other}"),
    }
}

#[tokio::test]
async fn a_service_answers_its_hello_only_to_the_platform() {
    let served = serve_probe(true).await;

    assert_eq!(
        get_path(served.address, PLUGIN_HELLO_PATH, None).await.0,
        401
    );
    assert_eq!(
        get_path(served.address, PLUGIN_HELLO_PATH, Some("wrong"))
            .await
            .0,
        401
    );

    let (status, body) = get_path(served.address, PLUGIN_HELLO_PATH, Some(SECRET)).await;
    assert_eq!(status, 200);
    let hello: PluginServiceHello = serde_json::from_str(&body).unwrap();
    assert_eq!(hello.protocol_version, EXTERNAL_PLUGIN_PROTOCOL_VERSION);
    assert_eq!(hello.manifest.name, "probe");
    assert_eq!(hello.manifest.version, "1.2.3");
    assert!(!hello.has_ui);

    // The deployment health check needs no secret.
    assert_eq!(
        get_path(served.address, "/health", None).await,
        (200, "ok".to_string())
    );
}

/// A plugin that serves its page from its own routes bundles no assets; the
/// page its manifest declares is what says it has one.
#[tokio::test]
async fn a_service_that_declares_its_page_says_it_has_a_ui() {
    let served = serve_plugin(
        Probe {
            declares_page: true,
            ..Probe::default()
        },
        true,
    )
    .await;

    let (status, body) = get_path(served.address, PLUGIN_HELLO_PATH, Some(SECRET)).await;
    assert_eq!(status, 200);
    let hello: PluginServiceHello = serde_json::from_str(&body).unwrap();
    assert!(hello.has_ui);
    assert!(hello.manifest.ui.is_some());
}

#[tokio::test]
async fn a_service_serves_its_routes_once_the_platform_has_connected() {
    let served = serve_probe(true).await;

    // Before the platform attaches, the plugin has not started.
    assert_eq!(get_path(served.address, "/ping", Some(SECRET)).await.0, 404);
    assert!(!served.started.load(Ordering::SeqCst));

    let refused = open_channel(served.address, None)
        .await
        .expect_err("the channel needs the secret");
    assert_eq!(handshake_status(refused), 401);
    assert!(!served.started.load(Ordering::SeqCst));

    let _channel = open_channel(served.address, Some(SECRET)).await.unwrap();
    wait_until_serving(served.address).await;
    assert!(served.started.load(Ordering::SeqCst));
    assert_eq!(
        get_path(served.address, "/ping", Some(SECRET)).await,
        (200, "pong".to_string())
    );
    // The service port is reachable by more than the platform, so the
    // plugin's own routes stay closed without the secret.
    assert_eq!(get_path(served.address, "/ping", None).await.0, 401);
    // The platform can still read the manifest after the plugin started.
    assert_eq!(
        get_path(served.address, PLUGIN_HELLO_PATH, Some(SECRET))
            .await
            .0,
        200
    );
}

/// A program that serves the plugin itself is told the start hook failed
/// and gets its port back, so it can serve the plugin again.
#[tokio::test]
async fn a_service_whose_start_hook_fails_stops_listening() {
    let mut served = serve_plugin(
        Probe {
            refuses_to_start: true,
            ..Probe::default()
        },
        true,
    )
    .await;
    let _channel = open_channel(served.address, Some(SECRET)).await.unwrap();

    let outcome = (&mut served.task).await.expect("serving ended");
    let error = outcome.expect_err("the start hook failed");
    assert!(
        error.to_string().contains("the start hook failed"),
        "{error}"
    );

    let mut bound_again = false;
    for _ in 0..200 {
        if tokio::net::TcpListener::bind(served.address).await.is_ok() {
            bound_again = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(bound_again, "the port is still held after serving failed");
}

/// The platform restarts while the plugin's container keeps running: the
/// plugin accepts the new channel and its calls go to it.
#[tokio::test]
async fn a_service_accepts_a_new_channel_when_the_platform_reconnects() {
    let served = serve_probe(true).await;
    let mut first = open_channel(served.address, Some(SECRET)).await.unwrap();
    wait_until_serving(served.address).await;

    let mut second = open_channel(served.address, Some(SECRET))
        .await
        .expect("a service accepts the platform again");

    // The replaced connection is closed by the plugin.
    let closed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match first.next().await {
                None | Some(Ok(Message::Close(_))) | Some(Err(_)) => return,
                Some(Ok(_)) => continue,
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "the first channel is closed once replaced");

    // A platform call made by the plugin arrives on the new connection.
    let address = served.address;
    let request = tokio::spawn(async move { get_path(address, "/projects", Some(SECRET)).await });
    let answered = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let Some(Ok(Message::Text(text))) = second.next().await else {
                panic!("the plugin's call never reached the new channel");
            };
            if let Ok(ChannelMessage::Request(call)) = serde_json::from_str(&text) {
                let response = ChannelMessage::Response(ChannelResponse::ok(
                    call.id,
                    PlatformCallResponse::ListProjects(Vec::new()),
                ));
                second
                    .send(Message::Text(
                        serde_json::to_string(&response).unwrap().into(),
                    ))
                    .await
                    .unwrap();
                return;
            }
        }
    })
    .await;
    assert!(
        answered.is_ok(),
        "the new channel carries the plugin's calls"
    );
    assert_eq!(request.await.unwrap(), (200, "0".to_string()));
}

/// With no platform connected, a call fails at once instead of waiting
/// for a connection that may never come.
#[tokio::test]
async fn a_service_whose_platform_went_away_fails_calls_until_it_returns() {
    let served = serve_probe(true).await;
    let channel = open_channel(served.address, Some(SECRET)).await.unwrap();
    wait_until_serving(served.address).await;
    drop(channel);

    let mut body = String::new();
    for _ in 0..200 {
        body = get_path(served.address, "/projects", Some(SECRET)).await.1;
        if body.starts_with("error:") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(body, "error: Platform channel closed unexpectedly");
}

/// The task that hands events to the plugin ends when the plugin stops
/// being served, although the plugin's context still holds the queue the
/// events come from: it lets go of the plugin and of the queue.
#[tokio::test]
async fn the_event_task_ends_when_the_plugin_is_no_longer_served() {
    let (client, events) = TempsClient::detached();
    let ctx = PluginContext::new(
        client,
        "probe".to_string(),
        // Named, never opened: the task under test touches no file.
        std::path::PathBuf::from("probe-data"),
        None,
        None,
        None,
        SECRET.to_string(),
    );
    let plugin = Arc::new(Probe::default());

    let task = spawn_event_delivery(events, plugin.clone(), ctx.clone(), "probe".to_string());
    assert_eq!(Arc::strong_count(&plugin), 2);
    drop(task);

    for _ in 0..500 {
        if Arc::strong_count(&plugin) == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        Arc::strong_count(&plugin),
        1,
        "the task still holds the plugin after it was stopped"
    );
    // The context, and with it the event queue, outlives the task.
    assert_eq!(ctx.plugin_name(), "probe");
}

/// A plugin started as a child process keeps its single channel: a second
/// one is refused, and it never answers the service hello.
#[tokio::test]
async fn a_child_process_accepts_one_channel_and_no_hello() {
    let served = serve_probe(false).await;
    assert_eq!(
        get_path(served.address, PLUGIN_HELLO_PATH, Some(SECRET))
            .await
            .0,
        404
    );
    let _channel = open_channel(served.address, Some(SECRET)).await.unwrap();
    wait_until_serving(served.address).await;

    // Once started, a child process no longer serves the channel path.
    let refused = open_channel(served.address, Some(SECRET))
        .await
        .expect_err("a child process has exactly one channel");
    assert_eq!(handshake_status(refused), 404);
}
