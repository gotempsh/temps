// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! TempsMiddleware implementation for authentication
//!
//! This module provides the TempsMiddleware trait implementation for authentication,
//! allowing the auth middleware to integrate properly with the plugin system while
//! maintaining access to the AuthState services.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::{
    extract::{MatchedPath, Request},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use temps_core::plugin::{
    MiddlewareCondition, MiddlewarePriority, PluginContext, PluginError, TempsMiddleware,
};

use crate::permission_denial_recorder::{
    AuthSourceKind, PermissionDenialEvent, PermissionDenialRecorder, SafePrincipal,
};
use crate::{
    apikey_service::ApiKeyService, auth_service::AuthService,
    deployment_token_service::DeploymentTokenValidationService, user_service::UserService,
};

/// Permission-denial events are attacker-triggerable. Keep the queued and
/// persisted origin metadata small even when the HTTP stack accepts a large
/// request header block.
const MAX_AUDIT_USER_AGENT_BYTES: usize = 512;
use temps_core::CookieCrypto;
use tracing::warn;

/// Authentication middleware that implements TempsMiddleware
pub struct AuthMiddleware {
    api_key_service: Arc<ApiKeyService>,
    auth_service: Arc<AuthService>,
    user_service: Arc<UserService>,
    cookie_crypto: Arc<CookieCrypto>,
    deployment_token_service: DeploymentTokenValidationService,
    permission_denial_recorder: Arc<PermissionDenialRecorder>,
}

impl AuthMiddleware {
    pub fn new(
        api_key_service: Arc<ApiKeyService>,
        auth_service: Arc<AuthService>,
        user_service: Arc<UserService>,
        cookie_crypto: Arc<CookieCrypto>,
        db: Arc<sea_orm::DatabaseConnection>,
        permission_denial_recorder: Arc<PermissionDenialRecorder>,
    ) -> Self {
        let deployment_token_service = DeploymentTokenValidationService::new(db);
        Self {
            api_key_service,
            auth_service,
            user_service,
            cookie_crypto,
            deployment_token_service,
            permission_denial_recorder,
        }
    }
}

// Note: Default implementation removed since AuthState is required

impl TempsMiddleware for AuthMiddleware {
    fn name(&self) -> &'static str {
        "auth_middleware"
    }

    fn plugin_name(&self) -> &'static str {
        "auth"
    }

    fn priority(&self) -> MiddlewarePriority {
        MiddlewarePriority::Security
    }

    fn condition(&self) -> MiddlewareCondition {
        MiddlewareCondition::Always
    }

    fn initialize(&mut self, _context: &PluginContext) -> Result<(), PluginError> {
        // AuthState is already provided in constructor, nothing to initialize
        Ok(())
    }

    fn execute<'a>(
        &'a self,
        req: Request,
        next: Next,
    ) -> Pin<Box<dyn Future<Output = Result<Response, StatusCode>> + Send + 'a>> {
        Box::pin(async move {
            // Use the AuthState directly

            // Call the simplified auth middleware
            match self.execute_auth_middleware_logic(req, next).await {
                Ok(response) => Ok(response),
                Err(status) => Ok(status.into_response()),
            }
        })
    }
}
impl AuthMiddleware {
    /// Simplified auth middleware that replicates the core logic without Send issues
    async fn execute_auth_middleware_logic(
        &self,
        mut req: Request,
        next: Next,
    ) -> Result<Response, StatusCode> {
        let mut user = None;
        // Set only when the credential for this request was a session cookie
        // read off the wire, which is the only credential a browser attaches
        // on its own. It gates the same-origin check below; a bearer token
        // and an `AuthContext` injected by an in-process caller are both
        // unreachable from a hostile page, so neither is affected.
        let mut cookie_session = false;

        // Extract auth context. Each lookup answers valid, rejected or
        // unavailable: a credential the database could not be asked about is
        // not a wrong credential, and must not be answered with a 401 the
        // client reads as "your key is revoked" (a 401 is not retryable).
        let auth_header = req
            .headers()
            .get("authorization")
            .cloned()
            .or_else(|| anthropic_api_key_as_bearer(&req));
        let auth_context = if let Some(auth_header) = auth_header {
            if let Ok(auth_str) = auth_header.to_str() {
                if auth_str.starts_with("Bearer ") {
                    let token = auth_str.trim_start_matches("Bearer ");

                    // Try API key first (they have a specific format: tk_...)
                    if token.starts_with("tk_")
                        || token.starts_with("tkp_")
                        || token.starts_with(crate::apikey_service::AGENT_KEY_PREFIX)
                    {
                        let source = request_source(&req);
                        let lookup = bounded_lookup(
                            self.api_key_service
                                .validate_api_key_with_scope(token, source),
                        )
                        .await;
                        match classify_api_key_lookup(lookup) {
                            CredentialLookup::Valid(validated) => {
                                user = Some(validated.user.clone());
                                Some(validated.into_auth_context())
                            }
                            CredentialLookup::Rejected => None,
                            CredentialLookup::Unavailable(reason) => {
                                return Ok(credential_check_unavailable(
                                    CredentialKind::ApiKey,
                                    &reason,
                                ));
                            }
                        }
                    } else if token.starts_with("dt_") {
                        // Try deployment token (they have a specific format: dt_...)
                        let lookup =
                            bounded_lookup(self.deployment_token_service.validate_token(token))
                                .await;
                        match classify_deployment_token_lookup(lookup) {
                            CredentialLookup::Valid(validated) => {
                                Some(crate::context::AuthContext::new_deployment_token(
                                    validated.project_id,
                                    validated.environment_id,
                                    validated.deployment_id,
                                    validated.token_id,
                                    validated.name,
                                    validated.permissions,
                                ))
                            }
                            CredentialLookup::Rejected => None,
                            CredentialLookup::Unavailable(reason) => {
                                return Ok(credential_check_unavailable(
                                    CredentialKind::DeploymentToken,
                                    &reason,
                                ));
                            }
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            // Try session cookie (only "session" cookie is used for user authentication)
            // Whether this request's cookies carry `Secure` decides which
            // cookie name may authenticate it. It comes from
            // `RequestMetadata` (trusted server-side state, not a client
            // header); with no metadata the strict choice is the safe one,
            // so only the host-only name is read.
            let secure_cookies = req
                .extensions()
                .get::<temps_core::RequestMetadata>()
                .is_none_or(|metadata| metadata.is_secure);
            let cookie_token = self.extract_user_session_from_cookies(
                req.headers(),
                secure_cookies,
                &self.cookie_crypto,
            );
            // A plugin's page has an origin of its own, so its requests carry
            // no cookie. Its address carries a ticket instead, which names
            // the session the page was opened from and is accepted below
            // that plugin only (see `plugin_page`).
            //
            // A valid ticket is the credential also when a cookie came
            // along. Whether a browser sends the cookie with what a
            // sandboxed page loads is the browser's call; the page must
            // work, and be treated, the same either way.
            let page_ticket = crate::plugin_page::ticket_in_path(req.uri().path()).and_then(
                |(plugin, ticket)| {
                    crate::plugin_page::session_of_ticket(
                        &self.cookie_crypto,
                        plugin,
                        ticket,
                        chrono::Utc::now(),
                    )
                    .map(|session_id| (plugin.to_string(), session_id))
                },
            );
            let session_use = crate::session_idle::SessionUse::of(req.headers());
            // The session behind the request, and the plugin whose page
            // ticket named it, when a ticket did.
            let mut verified = None;
            if let Some((plugin, session_id)) = page_ticket {
                let lookup = bounded_lookup(
                    self.auth_service
                        .verify_session_by_id(session_id, session_use),
                )
                .await;
                match classify_session_lookup(lookup) {
                    CredentialLookup::Valid(session) => verified = Some((session, Some(plugin))),
                    // The session ended and the ticket with it. A cookie
                    // that came along still speaks for itself.
                    CredentialLookup::Rejected => {}
                    CredentialLookup::Unavailable(reason) => {
                        return Ok(credential_check_unavailable(
                            CredentialKind::Session,
                            &reason,
                        ));
                    }
                }
            }
            if verified.is_none() {
                if let Some(session_token) = &cookie_token {
                    let lookup = bounded_lookup(
                        self.auth_service
                            .verify_session_details(session_token, session_use),
                    )
                    .await;
                    match classify_session_lookup(lookup) {
                        CredentialLookup::Valid(session) => verified = Some((session, None)),
                        CredentialLookup::Rejected => {}
                        CredentialLookup::Unavailable(reason) => {
                            return Ok(credential_check_unavailable(
                                CredentialKind::Session,
                                &reason,
                            ));
                        }
                    }
                }
            }
            match verified {
                Some((verified, page_of)) => {
                    let session_user = verified.user;
                    // Resolved from the database on every request (never
                    // cached on the session), so a role removal applies to
                    // this session's very next request. A lookup failure
                    // degrades to the least-privileged session role.
                    let user_role = self
                        .user_service
                        .current_session_role(session_user.id)
                        .await
                        .unwrap_or(crate::permissions::Role::User);
                    user = Some(session_user.clone());
                    match page_of {
                        // The ticket authenticated this request, not the
                        // cookie, so the same-origin check below, which
                        // exists for the cookie, does not apply: a page with
                        // an origin of its own is never same-origin, and a
                        // ticket is not something a browser attaches on its
                        // own.
                        Some(plugin) => {
                            req.extensions_mut()
                                .insert(crate::plugin_page::PluginPageTicket { plugin });
                        }
                        None => cookie_session = true,
                    }

                    Some(crate::context::AuthContext::new_persisted_session(
                        session_user,
                        user_role,
                        verified.session_id,
                    ))
                }
                None => None,
            }
        };

        // `RequestMetadata` is injected by
        // `temps_core::RequestMetadataMiddleware` (Observability priority),
        // which runs before this middleware on both the admin and public
        // routers. Auth used to build it inline; that responsibility moved
        // out so public ingest endpoints get metadata without auth.

        // Insert authenticated user and context. Anonymous requests stay
        // anonymous: there is no implicit promotion to a Reader role for
        // unauthenticated callers. Issue an authenticated reader API key
        // if you want read-only programmatic access.
        if let Some(auth) = &auth_context {
            if let Err(problem) =
                temps_authz::enforce_api_key_request(auth, req.method(), req.uri().path())
            {
                return Ok(problem.into_response());
            }
        }

        if let Some(user) = user {
            req.extensions_mut().insert(user);
        }
        let principal = safe_principal_for_request(&req, auth_context.as_ref());
        if let Some(auth_ctx) = auth_context {
            req.extensions_mut().insert(auth_ctx);
        }

        let method = req.method().as_str().to_string();
        let route = matched_route_template(&req);
        let (ip_address, user_agent) = req
            .extensions()
            .get::<temps_core::RequestMetadata>()
            .map(|metadata| {
                (
                    Some(metadata.ip_address.clone()),
                    bounded_audit_user_agent(&metadata.user_agent),
                )
            })
            .unwrap_or_else(|| (None, "unknown".to_string()));

        // The console's CSRF boundary, enforced once here rather than in each
        // of the handlers that change state. `SameSite=Strict` keeps the
        // session cookie off a *cross-site* request but not off a
        // sibling-subdomain one, and a bodyless, `multipart/form-data` or
        // plain-text request needs no preflight to ask for. So a request that
        // authenticated with the session cookie must also prove it came from
        // this origin before it reaches a handler.
        if cookie_session
            && temps_core::same_origin::is_state_changing_method(req.method())
            && !temps_core::same_origin::request_is_same_origin(req.headers())
        {
            warn!(
                method = %req.method(),
                route = %route,
                "Refused a cookie-authenticated request from another origin"
            );
            let response = cross_origin_rejection().into_response();
            record_permission_denial_response(
                self.permission_denial_recorder.as_ref(),
                &response,
                principal,
                method,
                route,
                ip_address,
                user_agent,
            );
            return Ok(response);
        }

        // Run the next middleware/handler
        let response = next.run(req).await;
        record_permission_denial_response(
            self.permission_denial_recorder.as_ref(),
            &response,
            principal,
            method,
            route,
            ip_address,
            user_agent,
        );
        Ok(response)
    }

    /// The session token from the session cookie, host-only name first.
    ///
    /// Only this cookie authenticates a user. Preferring `__Host-session`
    /// over the unprefixed name is what stops a sibling app's planted
    /// parent-domain cookie standing in for the console's own; see
    /// [`crate::auth_cookies`].
    fn extract_user_session_from_cookies(
        &self,
        headers: &axum::http::HeaderMap,
        secure: bool,
        crypto: &temps_core::CookieCrypto,
    ) -> Option<String> {
        crate::auth_cookies::read_sealed(headers, crate::auth_cookies::SESSION, secure, crypto)
    }
}

/// How long one credential lookup may take before the request is answered
/// with a 503. The lookups are a few indexed reads that take milliseconds; a
/// lookup still waiting after this long is queued on a database that cannot
/// be reached, and holding the request for the pool's acquire timeout on
/// every query (minutes in total) only delays the same answer.
const CREDENTIAL_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Seconds a client is asked to wait before retrying a credential check the
/// server could not complete.
const CREDENTIAL_CHECK_RETRY_AFTER_SECS: u64 = 5;

/// Problem `type` of the 503 answered when a credential could not be checked.
pub const CREDENTIAL_CHECK_UNAVAILABLE_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/credential-check-unavailable";

/// The outcome of looking one credential up.
#[derive(Debug)]
enum CredentialLookup<T> {
    /// The credential is valid.
    Valid(T),
    /// The credential is unknown, revoked, expired or otherwise refused: the
    /// request is anonymous, and a protected route answers 401.
    Rejected,
    /// The lookup itself failed (the database could not be reached or timed
    /// out): nothing is known about the credential.
    Unavailable(String),
}

/// A lookup that timed out, as distinct from one that returned an error.
#[derive(Debug)]
struct LookupTimedOut;

/// The AI gateway's Anthropic-native routes, with or without the `/api`
/// prefix the outer router adds.
const ANTHROPIC_KEY_ROUTES: [&str; 2] = ["/ai/v1/messages", "/ai/v1/messages/count_tokens"];

/// Anthropic's SDKs and Claude Code send their API key as `x-api-key`, not
/// as a bearer token. On the AI gateway's Anthropic-native routes only, and
/// only when no `Authorization` header came, a Temps API key or deployment
/// token sent that way is read as `Bearer <key>`. A browser never attaches
/// this header on its own, so it adds no ambient credential.
fn anthropic_api_key_as_bearer(req: &Request) -> Option<axum::http::HeaderValue> {
    let path = req.uri().path();
    let path = path.strip_prefix("/api").unwrap_or(path);
    if !ANTHROPIC_KEY_ROUTES.contains(&path) {
        return None;
    }
    let key = req.headers().get("x-api-key")?.to_str().ok()?.trim();
    if key.is_empty() {
        return None;
    }
    axum::http::HeaderValue::from_str(&format!("Bearer {key}")).ok()
}

async fn bounded_lookup<T, E>(
    lookup: impl Future<Output = Result<T, E>>,
) -> Result<Result<T, E>, LookupTimedOut> {
    tokio::time::timeout(CREDENTIAL_LOOKUP_TIMEOUT, lookup)
        .await
        .map_err(|_| LookupTimedOut)
}

fn timed_out_reason() -> String {
    format!(
        "the credential lookup did not finish within {}s",
        CREDENTIAL_LOOKUP_TIMEOUT.as_secs()
    )
}

/// The address a request came from, for a key that lists the networks it
/// may be used from: the TCP peer, or the client a trusted proxy forwarded
/// for. `None` when the listener recorded no peer, which such a key is
/// refused for.
fn request_source(req: &Request) -> Option<std::net::IpAddr> {
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|connect| connect.0);
    temps_core::client_ip::resolve_client_ip_addr(req.headers(), peer)
}

fn classify_api_key_lookup<T>(
    lookup: Result<Result<T, crate::apikey_service::ApiKeyServiceError>, LookupTimedOut>,
) -> CredentialLookup<T> {
    use crate::apikey_service::ApiKeyServiceError as E;
    match lookup {
        Ok(Ok(validated)) => CredentialLookup::Valid(validated),
        Ok(Err(E::DatabaseError(error))) => CredentialLookup::Unavailable(error.to_string()),
        // Validating a key does not read the limits; if it ever does,
        // limits that cannot be read say nothing about the key.
        Ok(Err(E::Limits(error))) => CredentialLookup::Unavailable(error.to_string()),
        // Unknown, inactive, expired or mis-scoped keys, and a key whose
        // stored permissions cannot be read: the key itself is refused.
        Ok(Err(
            E::NotFound(_)
            | E::ValidationError(_)
            | E::Unauthorized(_)
            | E::Conflict(_)
            | E::InternalServerError(_)
            | E::InvalidName { .. }
            | E::ExpiryInPast { .. }
            | E::LifetimeTooLong { .. }
            | E::InvalidAllowedCidr { .. }
            | E::TooManyAllowedCidrs { .. }
            | E::SourceNotAllowed { .. }
            | E::PermissionsNeedCustomRole { .. }
            | E::PermissionsImmutable { .. }
            | E::ExpiryRequired { .. }
            | E::OwnerNotFound { .. }
            | E::OwnerInactive { .. }
            | E::OwnerRequiresCustomRole { .. }
            | E::CallingKeyIssuedByAnother { .. }
            | E::RotationDropsKeyCreator { .. }
            | E::OwnerPermissionExceeded { .. }
            | E::AgentKeyIssuedFromVault { .. }
            | E::AgentKeyExpiryTooLate { .. }
            | E::AgentKeyLifetimeTooLong { .. }
            | E::AgentKeyRevoked { .. }
            | E::AgentKeyAdminOnly { .. }
            | E::NetworksWidenedByMachine { .. }
            | E::NetworksWideningUnconfirmed { .. }
            | E::NetworksExceedCaller { .. }
            | E::ExpiryExceedsCaller { .. },
        )) => CredentialLookup::Rejected,
        Err(LookupTimedOut) => CredentialLookup::Unavailable(timed_out_reason()),
    }
}

fn classify_deployment_token_lookup<T>(
    lookup: Result<
        Result<T, crate::deployment_token_service::DeploymentTokenValidationError>,
        LookupTimedOut,
    >,
) -> CredentialLookup<T> {
    use crate::deployment_token_service::DeploymentTokenValidationError as E;
    match lookup {
        Ok(Ok(validated)) => CredentialLookup::Valid(validated),
        Ok(Err(E::DatabaseError(error))) => CredentialLookup::Unavailable(error.to_string()),
        Ok(Err(E::InvalidToken | E::TokenExpired | E::TokenInactive)) => CredentialLookup::Rejected,
        Err(LookupTimedOut) => CredentialLookup::Unavailable(timed_out_reason()),
    }
}

fn classify_session_lookup<T>(
    lookup: Result<Result<T, crate::auth_service::AuthError>, LookupTimedOut>,
) -> CredentialLookup<T> {
    use crate::auth_service::AuthError as E;
    match lookup {
        Ok(Ok(verified)) => CredentialLookup::Valid(verified),
        Ok(Err(E::DatabaseError { reason })) => CredentialLookup::Unavailable(reason),
        Ok(Err(E::DatabaseConnectionError(reason))) => CredentialLookup::Unavailable(reason),
        // Every other variant (not found, expired, idle for too long, no
        // second factor where one is required, deleted user) means the
        // session is refused.
        Ok(Err(_)) => CredentialLookup::Rejected,
        Err(LookupTimedOut) => CredentialLookup::Unavailable(timed_out_reason()),
    }
}

#[derive(Debug, Clone, Copy)]
enum CredentialKind {
    ApiKey,
    DeploymentToken,
    Session,
}

impl CredentialKind {
    fn label(self) -> &'static str {
        match self {
            CredentialKind::ApiKey => "API key",
            CredentialKind::DeploymentToken => "deployment token",
            CredentialKind::Session => "session",
        }
    }
}

/// The 503 for a credential the server could not check. The database
/// error stays in the log; the client is told only that the check, not its
/// credential, failed, and when to try again.
fn credential_check_unavailable(kind: CredentialKind, reason: &str) -> Response {
    tracing::error!(
        credential = kind.label(),
        reason = %reason,
        "Could not check the request's credential: the database lookup failed; \
         answering 503 instead of treating the request as unauthenticated"
    );
    temps_core::problemdetails::new(StatusCode::SERVICE_UNAVAILABLE)
        .with_type(CREDENTIAL_CHECK_UNAVAILABLE_PROBLEM_TYPE)
        .with_title("Credential Check Unavailable")
        .with_detail(format!(
            "The server could not check this request's {} because its database is \
             unavailable. The credential was not rejected; retry after {} seconds",
            kind.label(),
            CREDENTIAL_CHECK_RETRY_AFTER_SECS
        ))
        .with_retry_after(CREDENTIAL_CHECK_RETRY_AFTER_SECS)
        .into_response()
}

/// The console's answer to a cookie-authenticated request from another
/// origin. Says what to do instead, because a legitimate non-browser caller
/// that trips this has a supported way through: a bearer token, which no
/// browser attaches on its own.
fn cross_origin_rejection() -> temps_core::problemdetails::Problem {
    temps_core::error_builder::ErrorBuilder::new(StatusCode::FORBIDDEN)
        .title("Cross-Origin Request Refused")
        .detail(
            "This request changes state, authenticated with the session cookie, and did not \
             come from this origin. Browsers must call the API from the console itself; \
             programmatic clients should authenticate with an API key or token instead.",
        )
        .permission_denial(
            temps_core::problemdetails::PermissionDenialKind::CrossOriginRequest,
            None,
        )
        .build()
}

fn record_permission_denial_response(
    recorder: &PermissionDenialRecorder,
    response: &Response,
    principal: SafePrincipal,
    method: String,
    route: String,
    ip_address: Option<String>,
    user_agent: String,
) {
    if let Some(event) =
        permission_denial_event(response, principal, method, route, ip_address, user_agent)
    {
        recorder.record(event);
    }
}

fn bounded_audit_user_agent(user_agent: &str) -> String {
    if user_agent.len() <= MAX_AUDIT_USER_AGENT_BYTES {
        return user_agent.to_string();
    }

    let mut end = MAX_AUDIT_USER_AGENT_BYTES;
    while !user_agent.is_char_boundary(end) {
        end -= 1;
    }
    user_agent[..end].to_string()
}

fn safe_principal(auth: &crate::context::AuthContext) -> SafePrincipal {
    let (source, credential_id) = match &auth.source {
        crate::context::AuthSource::Session { .. } => (AuthSourceKind::Session, None),
        crate::context::AuthSource::CliToken { .. } => (AuthSourceKind::CliToken, None),
        crate::context::AuthSource::ApiKey { key_id, .. } => {
            (AuthSourceKind::ApiKey, Some(*key_id))
        }
        crate::context::AuthSource::DeploymentToken { token_id, .. } => {
            (AuthSourceKind::DeploymentToken, Some(*token_id))
        }
    };

    SafePrincipal {
        user_id: auth.user_id_opt(),
        source,
        credential_id,
    }
}

/// Resolve audit attribution from the credential authenticated here or from a
/// trusted context injected by an in-process caller before the router runs.
///
/// Normal HTTP credentials take precedence. A request extension cannot be
/// supplied by an external HTTP caller, while delegated bridges such as the
/// external-plugin host API use it to carry their already-verified actor.
fn safe_principal_for_request(
    req: &Request,
    authenticated: Option<&crate::context::AuthContext>,
) -> SafePrincipal {
    authenticated
        .or_else(|| req.extensions().get::<crate::context::AuthContext>())
        .map(safe_principal)
        .unwrap_or_else(SafePrincipal::anonymous)
}

fn matched_route_template(req: &Request) -> String {
    req.extensions()
        .get::<MatchedPath>()
        .map(|matched| matched.as_str().to_string())
        .unwrap_or_else(|| "unmatched".to_string())
}

fn permission_denial_event(
    response: &Response,
    principal: SafePrincipal,
    method: String,
    route: String,
    ip_address: Option<String>,
    user_agent: String,
) -> Option<PermissionDenialEvent> {
    if response.status() != StatusCode::FORBIDDEN {
        return None;
    }

    let marker = response
        .extensions()
        .get::<temps_core::problemdetails::PermissionDenialMarker>()?;
    Some(PermissionDenialEvent {
        principal,
        method,
        route,
        denial_kind: marker.kind().as_str().to_string(),
        required_permission: marker.required_permission().map(str::to_string),
        ip_address,
        user_agent,
    })
}

#[cfg(test)]
mod tests;
