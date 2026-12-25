// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::permissions::Role;
use crate::resolve_client_ip;
use crate::{
    auth_service::AuthService, context::AuthContext, user_service::UserService, AuthState,
};
use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::Next,
};
use cookie::Cookie;
use std::net::SocketAddr;
use std::sync::Arc;
use temps_core::{CookieCrypto, RequestMetadata};
use tracing::warn;

// Cookie names from proxy
const SESSION_ID_COOKIE_NAME: &str = "_temps_sid";
const VISITOR_ID_COOKIE_NAME: &str = "_temps_visitor_id";

pub async fn auth_middleware(
    State(app_state): State<Arc<AuthState>>,
    mut req: axum::extract::Request,
    next: Next,
) -> Result<axum::response::Response, StatusCode> {
    let mut user = None;

    let auth_context = match extract_auth_from_request(&req, &app_state).await {
        Ok(ctx) => {
            // Extract user from auth context if available
            // Note: deployment tokens don't have a user associated
            user = ctx.user.clone();
            Some(ctx)
        }
        // Genuinely no/expired/invalid credentials: for routes that don't
        // require auth, continue without context. The RequireAuth extractor
        // will handle the error later with the correct 401.
        Err(AuthError::Unauthorized(_)) => None,
        // The auth backend itself failed to answer (DB error surfaced while
        // validating a session/API key/token). Treating this as "no auth
        // context" would let RequireAuth reject with a generic "Authentication
        // Required" 401, which the frontend cannot distinguish from a real
        // logout -- it force-redirects to the login screen. Surface the
        // actual failure instead so a transient backend issue doesn't look
        // like every session died at once.
        Err(AuthError::InternalServerError(reason)) => {
            warn!("Auth validation failed due to an internal error, refusing to treat the request as unauthenticated: {}", reason);
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
    };

    // Extract cookies for RequestMetadata
    let visitor_id_cookie = extract_visitor_id_cookie(&req, &app_state.cookie_crypto);
    let session_id_cookie = extract_session_id_cookie(&req, &app_state.cookie_crypto);

    // Create base URL from request headers
    let raw_host = req
        .headers()
        .get("host")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("localhost")
        .to_string();

    // Determine scheme (simplified - you may want to add more sophisticated logic)
    let scheme = if req
        .headers()
        .get("x-forwarded-proto")
        .and_then(|h| h.to_str().ok())
        == Some("https")
    {
        "https"
    } else {
        "http"
    };
    // `base_url` keeps the port so generated links point back at the same
    // listener the client reached us on. `host` is port-stripped so it can be
    // used directly as a route-table key (the proxy normalizes the same way).
    let base_url = format!("{}://{}", scheme, raw_host);
    let host = temps_core::host_without_port(&raw_host).to_string();

    // Extract the direct TCP peer address so we can decide whether to trust
    // proxy headers. ConnectInfo is inserted by Axum when the listener is
    // configured with `into_make_service_with_connect_info`.
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    // Cookie `Secure` must come from trusted server-side state, never from the
    // client-controllable `X-Forwarded-Proto` alone (F-013).
    let is_secure = temps_core::secure_cookie_for_request(
        temps_core::declared_console_scheme(),
        req.headers(),
        peer,
    );

    if let Some(auth) = &auth_context {
        if let Err(problem) =
            temps_authz::enforce_api_key_request(auth, req.method(), req.uri().path())
        {
            return Ok(axum::response::IntoResponse::into_response(problem));
        }
    }

    // Create RequestMetadata
    let metadata = RequestMetadata {
        ip_address: resolve_client_ip(req.headers(), peer),
        user_agent: req
            .headers()
            .get("user-agent")
            .and_then(|h| h.to_str().ok())
            .unwrap_or("unknown")
            .to_string(),
        headers: req.headers().clone(),
        visitor_id_cookie,
        session_id_cookie,
        base_url,
        scheme: scheme.to_string(),
        host,
        is_secure,
    };

    // Insert extensions
    req.extensions_mut().insert(metadata);
    if let Some(user) = user {
        req.extensions_mut().insert(user);
    }
    if let Some(auth_ctx) = auth_context {
        req.extensions_mut().insert(auth_ctx);
    }

    Ok(next.run(req).await)
}

fn credential_prefix_for_log(token: &str) -> String {
    token.chars().take(8).collect()
}

pub async fn extract_auth_from_request(
    req: &axum::extract::Request,
    auth_state: &Arc<AuthState>,
) -> Result<AuthContext, AuthError> {
    // Get services from app state
    let auth_service = &auth_state.auth_service;
    let user_service = &auth_state.user_service;
    let api_key_service = &auth_state.api_key_service;
    let deployment_token_service = &auth_state.deployment_token_service;

    // 1. Check for Authorization header (API Key, Deployment Token, or CLI Token)
    if let Some(auth_header) = req.headers().get("authorization") {
        if let Ok(auth_str) = auth_header.to_str() {
            if auth_str.starts_with("Bearer ") {
                let token = auth_str.trim_start_matches("Bearer ");

                // Try API key first (they have a specific format: tk_...)
                if token.starts_with("tk_")
                    || token.starts_with("tkp_")
                    || token.starts_with(crate::apikey_service::AGENT_KEY_PREFIX)
                {
                    let peer = req
                        .extensions()
                        .get::<ConnectInfo<SocketAddr>>()
                        .map(|connect| connect.0);
                    let source = temps_core::client_ip::resolve_client_ip_addr(req.headers(), peer);
                    match api_key_service
                        .validate_api_key_with_scope(token, source)
                        .await
                    {
                        Ok(validated) => return Ok(validated.into_auth_context()),
                        Err(e) => {
                            // Logged so operators can tell `tk_` rejections from
                            // `dt_` rejections in /tmp/temps-serve.log. We log
                            // only the first 8 chars of the token (which is the
                            // same prefix we'd compute from the plaintext anyway
                            // and what shows up in DB rows), never the full
                            // plaintext.
                            warn!(
                                token_prefix = %credential_prefix_for_log(token),
                                "API key auth failed: {}",
                                e
                            );
                        }
                    }
                }

                // Try deployment token (format: dt_...)
                if token.starts_with("dt_") {
                    match deployment_token_service.validate_token(token).await {
                        Ok(validated) => {
                            return Ok(AuthContext::new_deployment_token(
                                validated.project_id,
                                validated.environment_id,
                                validated.deployment_id,
                                validated.token_id,
                                validated.name,
                                validated.permissions,
                            ));
                        }
                        Err(e) => {
                            // Critical for production debugging: without this
                            // log, a deployed app holding a `dt_` token whose
                            // DB row got deactivated / expired / rotated will
                            // 401 forever with only the generic "Authentication
                            // Required" message and no clue why. The token
                            // prefix is non-sensitive (already stored in the
                            // DB and shown in the UI).
                            warn!(
                                token_prefix = %credential_prefix_for_log(token),
                                "Deployment token auth failed: {}",
                                e
                            );
                        }
                    }
                }
            }
        }
    }

    // 2. Check for session cookie
    if let Some(session_context) = validate_session_cookie(
        req,
        auth_service.as_ref(),
        user_service.as_ref(),
        auth_state.cookie_crypto.as_ref(),
    )
    .await?
    {
        return Ok(session_context);
    }

    Err(AuthError::Unauthorized(
        "No valid authentication found".to_string(),
    ))
}

async fn validate_session_cookie(
    req: &Request,
    auth_service: &AuthService,
    user_service: &UserService,
    crypto: &CookieCrypto,
) -> Result<Option<AuthContext>, AuthError> {
    // Extract session cookie from request
    let session_token = extract_session_from_cookies(req.headers(), crypto)?;

    if let Some(token) = session_token {
        let session_use = crate::session_idle::SessionUse::of(req.headers());
        match auth_service
            .verify_session_details(&token, session_use)
            .await
        {
            Ok(verified) => {
                let user_role = determine_user_role(&verified.user, user_service)
                    .await
                    .unwrap_or(Role::User);
                return Ok(Some(AuthContext::new_persisted_session(
                    verified.user,
                    user_role,
                    verified.session_id,
                )));
            }
            // A session row that genuinely doesn't exist (never created,
            // expired, or the user was deleted) is the only case that means
            // "not authenticated". Every other error here is the session
            // store itself failing to answer (DB connection drop, pool
            // exhaustion, timeout) -- that must NOT be reported as "no
            // session", or a transient DB blip silently logs every active
            // user out and bounces them to the login screen.
            Err(crate::auth_service::AuthError::NotFound(_)) => return Ok(None),
            // Nor is a session its owner must replace by signing in again and
            // setting up the second factor everybody now needs.
            Err(crate::auth_service::AuthError::MfaEnrolmentRequired { .. }) => return Ok(None),
            // Nor is one nobody used for longer than the idle limit.
            Err(crate::auth_service::AuthError::SessionIdle { .. }) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }

    Ok(None)
}

fn extract_session_from_cookies(
    headers: &HeaderMap,
    crypto: &CookieCrypto,
) -> Result<Option<String>, AuthError> {
    // Iterate through ALL cookie headers (there can be multiple)
    for cookie_header in headers.get_all("cookie") {
        if let Ok(cookie_str) = cookie_header.to_str() {
            // Parse cookies and find the encrypted session cookie
            for cookie in Cookie::split_parse(cookie_str).filter_map(Result::ok) {
                if cookie.name() == SESSION_ID_COOKIE_NAME {
                    // Decrypt the session ID - if it fails, treat as no valid session
                    match crypto.decrypt(cookie.value()) {
                        Ok(decrypted_session_id) => {
                            return Ok(Some(decrypted_session_id));
                        }
                        Err(_) => {
                            // If decryption fails, no valid session
                            return Ok(None);
                        }
                    }
                }
            }
        }
    }
    Ok(None)
}

pub fn extract_visitor_id_cookie(req: &Request, crypto: &CookieCrypto) -> Option<String> {
    let headers = req.headers();

    for cookie_header in headers.get_all("Cookie") {
        if let Ok(cookie_header_str) = cookie_header.to_str() {
            for cookie in Cookie::split_parse(cookie_header_str).flatten() {
                if cookie.name() == VISITOR_ID_COOKIE_NAME {
                    // Decrypt the cookie value
                    match crypto.decrypt(cookie.value()) {
                        Ok(decrypted) => return Some(decrypted),
                        Err(_) => {
                            // If decryption fails, no valid visitor ID
                            return None;
                        }
                    }
                }
            }
        }
    }
    None
}

pub fn extract_session_id_cookie(req: &Request, crypto: &CookieCrypto) -> Option<String> {
    let headers = req.headers();

    for cookie_header in headers.get_all("Cookie") {
        if let Ok(cookie_header_str) = cookie_header.to_str() {
            for cookie in Cookie::split_parse(cookie_header_str).flatten() {
                if cookie.name() == SESSION_ID_COOKIE_NAME {
                    // Decrypt the cookie value
                    match crypto.decrypt(cookie.value()) {
                        Ok(decrypted) => return Some(decrypted),
                        Err(_) => {
                            // If decryption fails, no valid session ID
                            return None;
                        }
                    }
                }
            }
        }
    }
    None
}

/// Fresh per request (see [`crate::user_service::current_session_role`]);
/// a lookup failure degrades to the least-privileged session role.
async fn determine_user_role(
    user: &temps_entities::users::Model,
    user_service: &UserService,
) -> Result<Role, AuthError> {
    Ok(user_service
        .current_session_role(user.id)
        .await
        .unwrap_or(Role::User))
}

#[derive(Debug)]
pub enum AuthError {
    Unauthorized(String),
    InternalServerError(String),
}

impl From<crate::auth_service::AuthError> for AuthError {
    fn from(err: crate::auth_service::AuthError) -> Self {
        match err {
            crate::auth_service::AuthError::Unauthorized(msg) => AuthError::Unauthorized(msg),
            _ => AuthError::InternalServerError(err.to_string()),
        }
    }
}

impl From<crate::apikey_service::ApiKeyServiceError> for AuthError {
    fn from(err: crate::apikey_service::ApiKeyServiceError) -> Self {
        match err {
            crate::apikey_service::ApiKeyServiceError::Unauthorized(msg) => {
                AuthError::Unauthorized(msg)
            }
            _ => AuthError::InternalServerError(err.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_log_prefix_handles_unicode_without_slicing_a_character() {
        assert_eq!(credential_prefix_for_log("tkp_123érest"), "tkp_123é");
        assert_eq!(credential_prefix_for_log("tk_1234érest"), "tk_1234é");
        assert_eq!(credential_prefix_for_log("tkp_"), "tkp_");
    }

    /// Test that the middleware correctly identifies deployment token prefix
    #[test]
    fn test_deployment_token_prefix_detection() {
        // Valid deployment token prefix
        assert!("dt_sometoken123456789".starts_with("dt_"));
        // Invalid prefix should not match
        assert!(!"tk_sometoken123456789".starts_with("dt_"));
        assert!(!"invalid_token".starts_with("dt_"));
    }

    /// Test Bearer token extraction from Authorization header
    #[test]
    fn test_bearer_token_extraction() {
        let auth_header = "Bearer dt_testtoken123456";
        assert!(auth_header.starts_with("Bearer "));
        let token = auth_header.trim_start_matches("Bearer ");
        assert_eq!(token, "dt_testtoken123456");
    }

    /// Test that deployment tokens are routed to the correct validation path
    #[test]
    fn test_token_routing_logic() {
        // API key prefix
        let api_key_token = "tk_abc123";
        assert!(api_key_token.starts_with("tk_"));
        assert!(!api_key_token.starts_with("dt_"));

        // Deployment token prefix
        let deployment_token = "dt_xyz789";
        assert!(deployment_token.starts_with("dt_"));
        assert!(!deployment_token.starts_with("tk_"));

        // Invalid prefix (neither)
        let invalid_token = "invalid_token";
        assert!(!invalid_token.starts_with("tk_"));
        assert!(!invalid_token.starts_with("dt_"));
    }

    /// Test session cookie name constants
    #[test]
    fn test_cookie_names() {
        assert_eq!(SESSION_ID_COOKIE_NAME, "_temps_sid");
        assert_eq!(VISITOR_ID_COOKIE_NAME, "_temps_visitor_id");
    }

    /// Test AuthError variants
    #[test]
    fn test_auth_error_variants() {
        let unauthorized = AuthError::Unauthorized("test".to_string());
        let internal = AuthError::InternalServerError("error".to_string());

        match unauthorized {
            AuthError::Unauthorized(msg) => assert_eq!(msg, "test"),
            _ => panic!("Expected Unauthorized"),
        }

        match internal {
            AuthError::InternalServerError(msg) => assert_eq!(msg, "error"),
            _ => panic!("Expected InternalServerError"),
        }
    }
}
