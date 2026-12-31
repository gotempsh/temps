// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP reverse proxy from Temps to external plugin processes over Unix socket.

use crate::actor::ActorPrincipal;
use crate::endpoint::PluginEndpoint;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Router;
use std::sync::Arc;
use temps_auth::context::{AuthContext, AuthSource};
use temps_core::problemdetails;
use temps_plugin_protocol::headers;
use temps_plugin_protocol::{PLUGIN_CHANNEL_PATH, PLUGIN_EVENTS_PATH, PLUGIN_HELLO_PATH};
use tracing::{debug, error, warn};

/// Proxy configuration for a single external plugin.
#[derive(Debug, Clone)]
pub struct PluginProxy {
    /// Where the plugin answers
    pub endpoint: PluginEndpoint,
    /// Plugin name for header injection
    pub plugin_name: String,
    /// Per-process assertion secret for authenticating proxied requests.
    pub auth_secret: String,
    /// Route prefixes the plugin authenticates itself, from its manifest.
    /// See [`temps_plugin_protocol::manifest::PluginManifest::public_paths`].
    /// Shared: the proxy is cloned for every request it forwards.
    pub public_paths: Arc<[String]>,
    /// Instance key material for minting the caller's actor token.
    ///
    /// A *shared slot*, not a snapshot, and that distinction is the whole
    /// point: the proxy router is built once during plugin initialization,
    /// while the crypto is installed later, when the console router that
    /// serves plugin API calls finally exists. A cloned `Option` captured at
    /// build time is `None` forever — which is exactly the bug this replaced,
    /// and it presented as "no platform actor is available" with nothing in
    /// the logs, because minting was skipped silently.
    ///
    /// Empty on builds that never wired it: the plugin then gets no actor
    /// header and its API calls fail closed with `Unauthenticated`, rather
    /// than the proxy inventing an identity.
    pub actor_crypto: ActorCryptoSlot,
    /// Whether this plugin asked for any platform API access at all. A
    /// plugin that declares no capability is never handed an actor token —
    /// there is nothing it could legitimately do with one.
    pub wants_api: bool,
    /// Set for a plugin that runs as a Temps service. Its address and secret
    /// change with every deployment and it may be stopped for being idle, so
    /// both are looked up for each request instead of being fixed when the
    /// router is built; `endpoint` and `auth_secret` are then unused.
    pub service: Option<ServiceRoute>,
}

/// Where a plugin's service answers right now, and the paths its current
/// manifest leaves open to anonymous callers.
pub(crate) struct ServiceTarget {
    pub(crate) endpoint: PluginEndpoint,
    pub(crate) auth_secret: String,
    pub(crate) public_paths: Arc<[String]>,
}

/// Looks up where a plugin's service answers right now, starting it again
/// when it was stopped for being idle.
#[derive(Clone)]
pub struct ServiceRoute(std::sync::Weak<crate::manager::ExternalPluginManager>);

impl ServiceRoute {
    pub(crate) fn new(manager: std::sync::Weak<crate::manager::ExternalPluginManager>) -> Self {
        Self(manager)
    }

    /// The address, secret and public paths of the attachment that receives
    /// one request to `plugin_name`, or why the plugin cannot serve it, in
    /// words a caller may be shown.
    async fn target(&self, plugin_name: &str) -> Result<ServiceTarget, String> {
        let Some(manager) = self.0.upgrade() else {
            return Err("The plugin host is shutting down.".to_string());
        };
        manager.service_request_target(plugin_name).await
    }
}

impl std::fmt::Debug for ServiceRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ServiceRoute")
    }
}

impl PluginProxy {
    pub fn new(
        endpoint: impl Into<PluginEndpoint>,
        plugin_name: String,
        auth_secret: String,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            plugin_name,
            auth_secret,
            public_paths: Arc::default(),
            actor_crypto: ActorCryptoSlot::default(),
            wants_api: false,
            service: None,
        }
    }

    /// A proxy for a plugin that runs as a Temps service.
    pub(crate) fn for_service(route: ServiceRoute, plugin_name: String) -> Self {
        Self {
            // Never dialled: `service` resolves the address per request.
            endpoint: PluginEndpoint::Tcp(String::new()),
            plugin_name,
            auth_secret: String::new(),
            public_paths: Arc::default(),
            actor_crypto: ActorCryptoSlot::default(),
            wants_api: false,
            service: Some(route),
        }
    }

    /// Supply the key material used to mint actor tokens, and whether this
    /// plugin declared any API capability.
    pub fn with_actor_minting(mut self, crypto: ActorCryptoSlot, wants_api: bool) -> Self {
        self.actor_crypto = crypto;
        self.wants_api = wants_api;
        self
    }

    /// Declare the manifest's self-authenticating routes.
    pub fn with_public_paths(mut self, public_paths: Vec<String>) -> Self {
        self.public_paths = public_paths.into();
        self
    }

    /// Whether `path` is one the plugin gates itself.
    ///
    /// Prefix match, but only at a segment boundary: `/hooks/incoming` must
    /// not also open `/hooks/incoming-admin`.
    fn is_public(&self, path: &str) -> bool {
        self.public_paths.iter().any(|prefix| {
            let prefix = prefix.trim_end_matches('/');
            path == prefix
                || path
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    }
}

/// Create an axum Router that proxies all requests to an external plugin.
///
/// Mounts at `/x/{plugin_name}` — strips the prefix before forwarding.
/// Adds Temps headers (user context, request ID, auth signature).
///
/// Uses explicit wildcard routes instead of `.fallback()` because axum
/// fallbacks are lost when routers are `.merge()`d together.
pub fn create_plugin_proxy_router(proxy: PluginProxy) -> Router {
    use axum::routing::any;

    Router::new()
        .route("/", any(proxy_handler))
        .route("/{*rest}", any(proxy_handler))
        .with_state(proxy)
}

/// Why a request path was refused before any routing decision was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathRejection {
    /// A `..` segment would climb above the plugin's root.
    EscapesRoot,
    /// A backslash, raw or percent-encoded. WHATWG URL parsing (what a
    /// JavaScript plugin's `new URL(req.url)` uses) treats `\` as a path
    /// separator for `http:` URLs, so it could re-split segments after our
    /// checks ran.
    AmbiguousSeparator,
}

/// Resolve dot-segments in a request path the way the plugin will, so every
/// decision this proxy makes is about the path the plugin actually routes.
///
/// This exists because of a real bypass: `is_public` used to match the raw
/// path, so `/public/../api/subscribers` passed as a public route while the
/// plugin's URL parser collapsed it to `/api/subscribers` — its admin API,
/// reached unauthenticated. The same trick walked past the reserved
/// transport-path guard (`/public/../_events`).
///
/// Segments that are `.`/`..` *after* decoding `%2e` are resolved (RFC 3986
/// §5.2.4, WHATWG treats `%2e` as a dot in this position too); every other
/// segment is kept byte-for-byte. A path that climbs above the root, or that
/// contains a backslash a downstream parser might read as `/`, is rejected
/// outright — no legitimate client sends either.
fn normalize_request_path(path: &str) -> Result<String, PathRejection> {
    if path.contains('\\') || path.to_ascii_lowercase().contains("%5c") {
        return Err(PathRejection::AmbiguousSeparator);
    }

    let mut segments: Vec<&str> = Vec::new();
    let raw_segments: Vec<&str> = path.split('/').skip(1).collect();
    let last_index = raw_segments.len().saturating_sub(1);
    // A trailing dot-segment leaves a directory-shaped path behind
    // (`/a/b/..` -> `/a/`), matching both RFC 3986 and WHATWG.
    let mut trailing_slash = false;

    for (index, segment) in raw_segments.iter().enumerate() {
        let decoded = segment.to_ascii_lowercase().replace("%2e", ".");
        match decoded.as_str() {
            "." => {
                trailing_slash = index == last_index;
            }
            ".." => {
                if segments.pop().is_none() {
                    return Err(PathRejection::EscapesRoot);
                }
                trailing_slash = index == last_index;
            }
            _ => {
                segments.push(segment);
                trailing_slash = false;
            }
        }
    }

    let mut normalized = String::with_capacity(path.len());
    for segment in &segments {
        normalized.push('/');
        normalized.push_str(segment);
    }
    if trailing_slash || normalized.is_empty() {
        normalized.push('/');
    }
    Ok(normalized)
}

/// What a document a plugin serves may do in a browser, wherever it is
/// opened: in the console's frame or in a tab of its own.
///
/// There is no `allow-same-origin`, and that is the point. A plugin's routes
/// are served on the console's origin, so without this a script on a
/// plugin's page would run as the console: it could read the console's
/// storage and call any API with the session of whoever opened the page,
/// whatever the plugin itself was allowed. With it the page has an origin of
/// its own, gets no session cookie, and can only reach the plugin, through
/// the ticket its address carries (see [`temps_auth::plugin_page`]).
///
/// Sent as a header, not only as the frame's attribute, because the address
/// of a page can be opened outside the frame.
const PAGE_SANDBOX: &str =
    "sandbox allow-scripts allow-forms allow-popups allow-top-navigation-by-user-activation";

/// The origin a browser reports for a sandboxed page.
const PAGE_ORIGIN: &str = "null";

/// Whether the request is a call a plugin's page made to its own plugin:
/// the page's ticket authenticated it, and it comes from a sandboxed page.
/// Such a call is cross-origin for the browser, so the page can read the
/// answer only when the answer says so.
///
/// A request the session cookie authenticated is never one: nothing answers
/// those across origins.
fn is_page_call(plugin_name: &str, request: &Request) -> bool {
    request
        .extensions()
        .get::<temps_auth::plugin_page::PluginPageTicket>()
        .is_some_and(|ticket| ticket.plugin == plugin_name)
        && request
            .headers()
            .get(hyper::header::ORIGIN)
            .is_some_and(|origin| origin.as_bytes() == PAGE_ORIGIN.as_bytes())
}

/// Lets the browser hand the answer of a page's call to the page.
fn allow_page_to_read(headers: &mut hyper::HeaderMap) {
    use hyper::header::{self, HeaderValue};
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static(PAGE_ORIGIN),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );
    headers.append(header::VARY, HeaderValue::from_static("Origin"));
}

/// The answer to the question a browser asks before a page's call that is
/// not a plain one (a JSON body, a `DELETE`): may the page make it.
fn page_preflight(request: &Request) -> Response {
    use hyper::header::{self, HeaderValue};
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, HEAD, POST, PUT, PATCH, DELETE"),
    );
    if let Some(asked) = request
        .headers()
        .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
    {
        headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, asked.clone());
    }
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    response
}

/// Answers one request to a plugin: takes the page ticket out of its path,
/// forwards it, and marks whatever comes back as a page that is not the
/// console's.
async fn proxy_handler(State(proxy): State<PluginProxy>, mut request: Request) -> Response {
    use hyper::header::{self, HeaderValue};

    // Before anything is decided, forwarded or logged: the ticket is a
    // credential, and the plugin is asked for the path below it.
    let below_ticket = match temps_auth::plugin_page::path_below_ticket(request.uri().path()) {
        None => false,
        Some(path) => {
            let path_and_query = match request.uri().query() {
                Some(query) => format!("{path}?{query}"),
                None => path.to_string(),
            };
            match path_and_query.parse::<hyper::Uri>() {
                Ok(uri) => *request.uri_mut() = uri,
                Err(_) => {
                    return problemdetails::new(StatusCode::BAD_REQUEST)
                        .with_title("Invalid Plugin Path")
                        .with_detail(format!(
                            "The path below the page ticket of plugin '{}' is not a valid request path",
                            proxy.plugin_name
                        ))
                        .into_response();
                }
            }
            true
        }
    };

    let page_call = is_page_call(&proxy.plugin_name, &request);
    let mut response = if page_call
        && request.method() == hyper::Method::OPTIONS
        && request
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
    {
        page_preflight(&request)
    } else {
        proxy_request(proxy, request).await
    };

    let headers = response.headers_mut();
    // A plugin answers on the console's own address, where a cookie it set
    // would be the console's: one named like the session cookie replaces or
    // clears it. A plugin page has no cookies to keep (it runs in an origin
    // of its own), so none is passed on.
    headers.remove(header::SET_COOKIE);
    // Appended: a policy of the plugin's own still applies next to it.
    headers.append(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(PAGE_SANDBOX),
    );
    if below_ticket {
        // The address of a page carries its ticket: it is not passed on to
        // what the page links to or loads.
        headers.insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        );
    }
    if page_call {
        allow_page_to_read(headers);
    }
    response
}

/// Forwards one request to the plugin, when its caller may reach it.
async fn proxy_request(proxy: PluginProxy, request: Request) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let raw_path = uri.path();

    // Normalize before *any* decision below. Every check — reserved
    // transport paths, the public-route exemption — and the forwarded
    // request itself must all see the same path, or a dot-segment can make
    // the proxy authorize one route while the plugin serves another.
    let normalized_path = match normalize_request_path(raw_path) {
        Ok(normalized) => normalized,
        Err(rejection) => {
            warn!(
                plugin = %proxy.plugin_name,
                method = %method,
                path = %raw_path,
                reason = ?rejection,
                "Rejecting plugin request with an unresolvable path"
            );
            return problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Plugin Path")
                .with_detail(format!(
                    "Request path '{}' for plugin '{}' contains dot-segments that escape \
                     the plugin root or an ambiguous path separator",
                    raw_path, proxy.plugin_name
                ))
                .into_response();
        }
    };
    let path = normalized_path.as_str();
    if path != raw_path {
        debug!(
            plugin = %proxy.plugin_name,
            raw_path = %raw_path,
            normalized_path = %path,
            "Normalized dot-segments in plugin request path"
        );
    }

    // These endpoints accept assertions that only the platform may make.
    // They remain reachable over the plugin's private Unix socket for event
    // delivery and channel setup, but must never be exposed through the
    // wildcard user-facing proxy — doing so would let an external caller
    // borrow the proxy's trusted signature.
    if is_reserved_internal_path(path) {
        warn!(
            plugin = %proxy.plugin_name,
            method = %method,
            path = %path,
            "Rejecting external request to reserved plugin transport endpoint"
        );
        return problemdetails::new(StatusCode::NOT_FOUND)
            .with_title("Not Found")
            .with_detail("The requested plugin route does not exist.")
            .into_response();
    }

    // Authenticate here, because nothing else will. Ordinary routes enforce
    // auth per-handler via the `RequireAuth` extractor; a proxied plugin
    // route has no handler of ours to put that extractor in. The auth
    // middleware that runs ahead of us only *populates* `AuthContext` for
    // callers who presented a credential — it lets anonymous requests
    // through for the public ingest endpoints to handle themselves. So
    // without this check every `/api/x/<plugin>/…` path is reachable
    // unauthenticated, whatever the plugin behind it does.
    //
    // TODO(defense-in-depth): plugins should not rely on this routing
    // decision alone. The plugin SDKs should refuse any non-`public_paths`
    // route that arrives without the proxy-injected `x-temps-*` identity
    // headers (and a valid `x-temps-auth-signature`), so a future proxy
    // parsing gap fails closed inside the plugin instead of exposing its
    // admin API.
    let auth = request.extensions().get::<AuthContext>().cloned();
    if auth.is_none() && !proxy.is_public(path) {
        warn!(
            plugin = %proxy.plugin_name,
            method = %method,
            path = %path,
            "Rejecting unauthenticated request to external plugin"
        );
        return problemdetails::new(StatusCode::UNAUTHORIZED)
            .with_title("Authentication Required")
            .with_detail(format!(
                "Plugin '{}' is only reachable by an authenticated caller",
                proxy.plugin_name
            ))
            .into_response();
    }

    debug!(
        plugin = %proxy.plugin_name,
        method = %method,
        path = %path,
        user_id = ?auth.as_ref().and_then(|a| a.user.as_ref()).map(|u| u.id),
        role = ?auth.as_ref().map(|a| a.effective_role.to_string()),
        "Proxying request to external plugin"
    );

    // Forward the normalized path — exactly the one the checks above
    // approved — never the raw one.
    let path_and_query = match uri.query() {
        Some(query) => format!("{}?{}", path, query),
        None => path.to_string(),
    };

    // A plugin that runs as a Temps service is looked up now: the caller is
    // authenticated (or the route is one the plugin gates itself), so this
    // is also the point at which an idle plugin may be started again.
    let proxy = match proxy.service.clone() {
        None => proxy,
        Some(route) => match route.target(&proxy.plugin_name).await {
            Ok(target) => PluginProxy {
                endpoint: target.endpoint,
                auth_secret: target.auth_secret,
                public_paths: target.public_paths,
                ..proxy
            },
            Err(reason) => {
                warn!(
                    plugin = %proxy.plugin_name,
                    path = %path,
                    reason = %reason,
                    "The plugin's service cannot serve the request"
                );
                return problemdetails::new(StatusCode::SERVICE_UNAVAILABLE)
                    .with_title("Plugin Unavailable")
                    .with_detail(reason)
                    .into_response();
            }
        },
    };

    // The check above used the manifest the router was built from. Looking
    // the service up may have attached a build whose manifest no longer
    // leaves this path public, so an anonymous request is checked again
    // against the attachment that would receive it.
    if auth.is_none() && !proxy.is_public(path) {
        warn!(
            plugin = %proxy.plugin_name,
            method = %method,
            path = %path,
            "Rejecting unauthenticated request: the path is no longer public in the plugin's current manifest"
        );
        return problemdetails::new(StatusCode::UNAUTHORIZED)
            .with_title("Authentication Required")
            .with_detail(format!(
                "Plugin '{}' is only reachable by an authenticated caller",
                proxy.plugin_name
            ))
            .into_response();
    }

    match forward_to_unix_socket(&proxy, auth.as_ref(), request, &path_and_query).await {
        Ok(response) => response,
        Err(e) => {
            error!(
                plugin = %proxy.plugin_name,
                path = %path,
                "Failed to proxy request to plugin: {}", e
            );
            problemdetails::new(StatusCode::BAD_GATEWAY)
                .with_title("Plugin Unavailable")
                .with_detail("The plugin could not complete the request.")
                .into_response()
        }
    }
}

/// Whether a user-facing proxy path targets a platform-only transport route.
///
/// Descendants are reserved as well so future nested transport endpoints do
/// not become reachable accidentally. Segment-boundary matching keeps benign
/// routes such as `/_events-calendar` available to plugins.
fn is_reserved_internal_path(path: &str) -> bool {
    [PLUGIN_EVENTS_PATH, PLUGIN_CHANNEL_PATH, PLUGIN_HELLO_PATH]
        .into_iter()
        .any(|reserved| {
            path == reserved
                || path
                    .strip_prefix(reserved)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
}

/// Forward an HTTP request to a plugin over its socket or service address.
async fn forward_to_unix_socket(
    proxy: &PluginProxy,
    auth: Option<&AuthContext>,
    original_request: Request,
    path_and_query: &str,
) -> Result<Response, String> {
    use hyper_util::rt::TokioIo;

    let stream = proxy
        .endpoint
        .connect()
        .await
        .map_err(|e| format!("Cannot connect to plugin {}: {}", proxy.endpoint, e))?;

    let io = TokioIo::new(stream);

    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| format!("HTTP handshake failed: {}", e))?;

    // The stream pins a particular process even if its socket path is replaced.
    // Validate after all connection awaits and before transmitting any credentials.
    if original_request
        .extensions()
        .get::<temps_ai_api_tools::PluginDispatchGuard>()
        .is_some_and(|guard| !guard.is_current())
    {
        return Err(format!(
            "AI tool publication for plugin '{}' changed before dispatch",
            proxy.plugin_name
        ));
    }

    tokio::spawn(async move {
        if let Err(e) = conn.await {
            // hyper reports "error shutting down connection" when the Unix
            // socket closes without a clean TCP shutdown — this is expected
            // for short-lived HTTP/1.1 connections over Unix sockets.
            debug!("Plugin proxy connection closed: {}", e);
        }
    });

    let (mut parts, body) = original_request.into_parts();

    inject_temps_headers(&mut parts.headers, proxy, auth);
    inject_chat_origin(&mut parts.headers, &parts.extensions, auth);
    if let Some(guard) = parts
        .extensions
        .get::<temps_ai_api_tools::PluginDispatchGuard>()
    {
        guard.record_response_credentials(
            parts
                .headers
                .get(headers::AUTH_SIGNATURE)
                .and_then(|value| value.to_str().ok()),
            parts
                .headers
                .get(headers::ACTOR_TOKEN)
                .and_then(|value| value.to_str().ok()),
        );
    }

    let target_uri: hyper::Uri = path_and_query
        .parse()
        .map_err(|e| format!("Invalid URI '{}': {}", path_and_query, e))?;
    parts.uri = target_uri;

    parts.headers.insert(
        hyper::header::HOST,
        hyper::header::HeaderValue::from_str(proxy.endpoint.host_header())
            .unwrap_or_else(|_| hyper::header::HeaderValue::from_static("localhost")),
    );

    let forwarded_request = Request::from_parts(parts, body);

    let response = sender
        .send_request(forwarded_request)
        .await
        .map_err(|e| format!("Plugin request failed: {}", e))?;

    let (parts, body) = response.into_parts();
    let body = Body::new(body);
    Ok(Response::from_parts(parts, body))
}

/// The re-checkable principal behind an `AuthContext`, if the actor-token
/// format can represent one.
///
/// Only credentials backed by a row that redemption can independently
/// re-query (a session, an API key) get a principal. `CliToken` is dead code
/// in this repo today, and `DeploymentToken` has no user to act as, so both
/// fall through to `None` — the plugin then gets no actor token at all rather
/// than one redemption would have to trust blindly.
fn actor_principal(auth: &AuthContext) -> Option<ActorPrincipal> {
    match &auth.source {
        AuthSource::Session {
            session_id: Some(session_id),
            ..
        } => Some(ActorPrincipal::Session {
            session_id: *session_id,
        }),
        AuthSource::ApiKey { key_id, .. } => Some(ActorPrincipal::ApiKey {
            key_id: *key_id,
            source: auth.api_key_source(),
        }),
        AuthSource::Session {
            session_id: None, ..
        }
        | AuthSource::CliToken { .. }
        | AuthSource::DeploymentToken { .. } => None,
    }
}

fn inject_chat_origin(
    headers: &mut hyper::HeaderMap,
    extensions: &hyper::http::Extensions,
    auth: Option<&AuthContext>,
) {
    use temps_core::ai_tool_call::{AiToolOrigin, ConfirmedAiWrite};
    let Some(origin) = extensions.get::<AiToolOrigin>() else {
        return;
    };
    if let Some(chat_id) = origin.chat_id {
        headers.insert(headers::CHAT_ID, chat_id.into());
        if auth.is_some() && extensions.get::<ConfirmedAiWrite>().is_some() {
            if let Some(name) = origin
                .agent_name
                .as_deref()
                .and_then(|s| hyper::header::HeaderValue::from_bytes(s.as_bytes()).ok())
            {
                headers.insert(headers::AGENT_NAME, name);
            }
        }
    }
}

/// Replace the `x-temps-*` header namespace with Temps' own assertions.
///
/// Stripping first is the security-relevant half: these headers are the
/// plugin's only source of identity, so a caller who can set them can pick
/// their own user id and role. An authenticated `reader` sending
/// `x-temps-user-role: admin` would otherwise be an admin inside every
/// plugin. Removing the whole prefix — rather than only the names we are
/// about to set — means a header added to the protocol later cannot be
/// spoofed by a Temps build that predates it.
fn inject_temps_headers(
    headers: &mut hyper::HeaderMap,
    proxy: &PluginProxy,
    auth: Option<&AuthContext>,
) {
    // The browser's session cookie and any Authorization header are the
    // caller's real platform credential — good for far more than this one
    // plugin. Installed plugins are trusted host code running under the same
    // OS user as Temps, so this is defense in depth and least credential
    // disclosure, not a process-isolation boundary: the plugin should receive
    // only the scoped, single-plugin actor token it needs. Identity arrives via
    // `x-temps-*` headers and that actor token, never the caller's credential.
    for name in [
        hyper::header::COOKIE,
        hyper::header::AUTHORIZATION,
        hyper::header::PROXY_AUTHORIZATION,
    ] {
        if headers.remove(&name).is_some() {
            debug!(
                plugin = %proxy.plugin_name,
                header = %name,
                "Stripping platform credential header before proxying to plugin"
            );
        }
    }

    let spoofed: Vec<_> = headers
        .keys()
        .filter(|name| name.as_str().starts_with(headers::PREFIX))
        .cloned()
        .collect();
    for name in spoofed {
        warn!(
            plugin = %proxy.plugin_name,
            header = %name,
            "Stripping client-supplied Temps header before proxying to plugin"
        );
        headers.remove(&name);
    }

    let mut set = |name: &'static str, value: String| match value.parse() {
        Ok(parsed) => {
            headers.insert(name, parsed);
        }
        Err(e) => {
            // Only reachable if a value contains bytes illegal in a header
            // (a user email, realistically). Dropping the header is right:
            // the plugin then sees the field as absent rather than as some
            // silently mangled substitute.
            warn!(
                plugin = %proxy.plugin_name,
                header = %name,
                "Skipping unencodable Temps header value: {}", e
            );
        }
    };

    set(headers::PLUGIN_NAME, proxy.plugin_name.clone());
    set(headers::REQUEST_ID, uuid::Uuid::new_v4().to_string());
    set(headers::AUTH_SIGNATURE, proxy.auth_secret.clone());

    // No context on a self-authenticating route (see `public_paths`). The
    // absence of every identity header is the signal: a plugin must not be
    // able to mistake an anonymous caller for a reader we vouched for.
    let Some(auth) = auth else {
        return;
    };

    // `Role`'s Display is the wire form the SDK's `TempsAuth` parses back.
    set(headers::USER_ROLE, auth.effective_role.to_string());
    let effective_permissions = temps_auth::permissions::Permission::all()
        .into_iter()
        .filter(|permission| auth.has_permission(permission))
        .map(|permission| permission.to_string())
        .collect::<Vec<_>>()
        .join(",");
    set(headers::USER_PERMISSIONS, effective_permissions);

    // Absent for credentials not bound to a user (deployment tokens). The
    // plugin decides what to do with a roled-but-anonymous caller; we do not
    // invent an id for it.
    if let Some(user) = auth.user.as_ref() {
        set(headers::USER_ID, user.id.to_string());
        set(headers::USER_EMAIL, user.email.clone());

        // Mint the proof the plugin echoes back on channel API calls. Bound
        // to this plugin, this user, and a specific principal (a browser
        // session or an API key) that redemption re-checks — see
        // `crate::actor` for why the principal exists
        // at all: without it, redemption could only rebuild the *user's*
        // full role, silently discarding whatever a restricted API key had
        // scoped the caller down to.
        if proxy.wants_api {
            match actor_principal(auth) {
                Some(principal) => {
                    if let Some(crypto) = proxy.actor_crypto.get() {
                        match crate::actor::encode_plugin_actor_token(
                            &crypto,
                            &proxy.plugin_name,
                            user.id,
                            principal,
                            crate::actor::PLUGIN_ACTOR_TOKEN_TTL,
                            std::time::SystemTime::now(),
                        ) {
                            Ok((token, _exp)) => set(headers::ACTOR_TOKEN, token),
                            Err(e) => warn!(
                                plugin = %proxy.plugin_name,
                                "Could not mint an actor token; this plugin's platform API \
                                 calls will be refused: {e}"
                            ),
                        }
                    } else {
                        // Say it once per request rather than never: a plugin
                        // that declared a capability and gets no token will
                        // fail every API call, and "no actor" on the plugin
                        // side gives no clue that the platform simply had no
                        // key to sign with.
                        warn!(
                            plugin = %proxy.plugin_name,
                            "This plugin declared an API capability but the platform has no \
                             actor signing key installed, so its platform API calls will be \
                             refused"
                        );
                    }
                }
                None => {
                    // Not a bug — a credential that authenticated this
                    // request but has no revocable row to re-check at
                    // redemption (today: a CLI token). Minting anyway would
                    // hand the plugin an unlinkable grant no "sign out" or
                    // "deactivate" could ever reach; refusing is the correct
                    // failure. Debug, not warn: this is the expected shape
                    // for every such request, not an operator-actionable
                    // problem.
                    debug!(
                        plugin = %proxy.plugin_name,
                        "No actor token minted: this request's credential has no principal \
                         the token format can represent, so this plugin's platform API calls \
                         will be refused for it"
                    );
                }
            }
        }
    }
}

/// Shared, late-filled slot for the instance's actor-token signing key.
///
/// See [`PluginProxy::actor_crypto`] for why this is shared rather than
/// copied: the writer runs after every reader has already been constructed.
#[derive(Clone, Default)]
pub struct ActorCryptoSlot(
    std::sync::Arc<std::sync::RwLock<Option<std::sync::Arc<temps_core::CookieCrypto>>>>,
);

/// Debug never reveals whether a key is present, let alone the key: the
/// proxy is `Debug`-printed in request-path logs.
impl std::fmt::Debug for ActorCryptoSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ActorCryptoSlot(..)")
    }
}

impl ActorCryptoSlot {
    pub fn set(&self, crypto: std::sync::Arc<temps_core::CookieCrypto>) {
        if let Ok(mut slot) = self.0.write() {
            *slot = Some(crypto);
        }
    }

    /// The key, if one has been installed.
    ///
    /// A poisoned lock reads as "no key", which fails closed: no token is
    /// minted and the plugin's API calls are refused, rather than a panic on
    /// the request path.
    pub fn get(&self) -> Option<std::sync::Arc<temps_core::CookieCrypto>> {
        self.0.read().ok().and_then(|slot| slot.clone())
    }
}

#[cfg(test)]
pub(crate) mod tests;
