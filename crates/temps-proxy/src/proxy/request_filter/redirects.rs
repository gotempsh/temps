// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What can answer a request without a project: challenges, then redirects.

use super::super::*;
use super::Flow;

impl LoadBalancer {
    /// The challenge solver's files, for a host without a project: a project's host was answered with Shield.
    pub(super) async fn solver_files_stage(
        &self,
        session: &mut PingoraSession,
        ctx: &mut ProxyContext,
    ) -> Result<Flow> {
        // The challenge solver, for hosts without a project (project hosts
        // were answered with Shield above).
        if self.serve_solver_asset(session, ctx).await? {
            return Ok(Flow::Answered);
        }

        Ok(Flow::Continue)
    }

    /// Answer a stored ACME HTTP-01 challenge. It runs before the redirects, so
    /// a domain configured as one can still complete certificate provisioning,
    /// and again once the upstream request is prepared, for a challenge stored
    /// in between.
    pub(super) async fn acme_challenge_stage(
        &self,
        session: &mut PingoraSession,
        ctx: &mut ProxyContext,
        before_redirects: bool,
    ) -> Result<Flow> {
        if let Some(key_authorization) = self
            .handle_acme_http_challenge(&ctx.host, &ctx.path)
            .await?
        {
            let (lookup_note, done_note) = if before_redirects {
                (" - before redirect check", " (redirect domain)")
            } else {
                ("", "")
            };
            debug!(
                "Serving ACME HTTP-01 challenge response for {}{} (request_id={}){}",
                ctx.host, ctx.path, ctx.request_id, lookup_note
            );

            let key_auth_bytes = Bytes::from(key_authorization.clone());
            let content_length = key_auth_bytes.len();

            let mut resp = ResponseHeader::build(200, None)?;
            resp.insert_header("Content-Type", "text/plain")?;
            resp.insert_header("Cache-Control", "no-cache")?;
            resp.insert_header("X-Request-ID", &ctx.request_id)?;
            resp.insert_header("Content-Length", content_length.to_string())?;
            resp.insert_header("Connection", "close")?;

            self.protect_probe_response(session, &mut resp)?;
            session.write_response_header(Box::new(resp), false).await?;
            session
                .write_response_body(Some(key_auth_bytes), true)
                .await?;

            info!(
                "ACME challenge completed{}: {} {} - 200 OK - {}ms",
                done_note,
                ctx.method,
                ctx.path,
                ctx.start_time.elapsed().as_millis()
            );

            ctx.routing_status = "acme_challenge".to_string();
            return Ok(Flow::Answered);
        }

        Ok(Flow::Continue)
    }

    /// An application's address with the server's IP written the other way
    /// (`app.203.0.113.7.sslip.io` on an install whose domain is
    /// `203-0-113-7.sslip.io`): send the visitor to the address the
    /// application is served on. Both names reach this server, but routes,
    /// access rules and cookies belong to the configured one, so the other
    /// used to fall through to the console (#2475).
    ///
    /// Only a name no project, preview or private route answered gets here,
    /// so a routed request does nothing but that check. The console's own name
    /// is not redirected: it answers on any host outside the domain, and API
    /// clients drop their credentials when a redirect changes the host. Public
    /// ingest and worker calls stay put for the same reason.
    pub(super) async fn respelled_ip_host_stage(
        &self,
        session: &mut PingoraSession,
        ctx: &mut ProxyContext,
    ) -> Result<Flow> {
        if ctx.project.is_some()
            || ctx.private_route.is_some()
            || ctx.preview_route.is_some()
            || ctx.path.starts_with(ROUTE_PREFIX_TEMPS)
            || crate::services::is_worker_api_path(&ctx.path)
        {
            return Ok(Flow::Continue);
        }
        let settings = match self.config_service.settings().await {
            Ok(settings) => settings,
            Err(error) => {
                // Degrade to what the host answered before this check.
                warn!(
                    host = %ctx.host,
                    error = %error,
                    "Failed to read app settings; not checking for another spelling of the host"
                );
                return Ok(Flow::Continue);
            }
        };
        let Some(served_host) =
            temps_config::respelled_in_zone(&settings.preview_domain, &ctx.host)
        else {
            return Ok(Flow::Continue);
        };
        // A name that is spelled out somewhere is that name, not a variant.
        if settings.is_reserved_hostname(&ctx.host)
            || settings.internal_hostname().as_deref() == Some(ctx.host.as_str())
            || self
                .admin_gate
                .as_ref()
                .is_some_and(|gate| gate.current().names_host(&ctx.host))
            || self.upstream_resolver.has_route_for_host(&ctx.host).await
        {
            return Ok(Flow::Continue);
        }
        // A sleeping environment has no route; like a name nothing uses, it is
        // the configured address that decides what it answers.
        if !settings.blocks_unrouted_host(&served_host)
            && !self
                .upstream_resolver
                .has_route_for_host(&served_host)
                .await
        {
            return Ok(Flow::Continue);
        }

        let scheme = if self.is_https_request(session) {
            "https"
        } else {
            "http"
        };
        let port = self
            .request_authority(session)?
            .port
            .map(|port| format!(":{port}"))
            .unwrap_or_default();
        let location = domain_redirect_location(
            &format!("{scheme}://{served_host}{port}"),
            &ctx.path,
            ctx.query_string.as_deref(),
        );
        debug!(
            request_id = %ctx.request_id,
            host = %ctx.host,
            served_host = %served_host,
            "Redirecting to the configured spelling of this host"
        );
        // Temporary: which spelling is configured can change. 307 keeps the
        // method and body.
        let mut resp =
            domain_redirect_response(307, &location, self.expose_probe_markers(session))?;
        resp.insert_header("Content-Length", "0")?;
        resp.insert_header("Cache-Control", "no-store")?;
        resp.insert_header("X-Request-ID", &ctx.request_id)?;
        ctx.routing_status = "respelled_ip_host_redirect".to_string();
        self.protect_probe_response(session, &mut resp)?;
        session.write_response_header(Box::new(resp), true).await?;
        Ok(Flow::Answered)
    }

    /// On-demand TLS's answer on plain HTTP (ADR-018 §5).
    pub(super) async fn on_demand_tls_stage(
        &self,
        session: &mut PingoraSession,
        ctx: &mut ProxyContext,
    ) -> Result<Flow> {
        // On-demand HTTP-01 TLS UX (ADR-018 §5). Only engaged when the manager
        // is wired (on-demand TLS enabled) — otherwise zero overhead, no extra
        // settings fetch. MUST come after ACME challenge handling so a challenge
        // can always complete, and before the HTTPS redirect so a host whose
        // cert is still provisioning gets the 503 instead of a redirect to a
        // non-existent cert.
        // Gate on the cheap, in-memory checks FIRST so the common case (HTTPS
        // traffic, and HTTP hosts with no on-demand cert state) costs nothing.
        // `get_settings()` is TTL-cached (no Postgres round-trip), but the lazy
        // fetch is still kept inside `handle_on_demand_http` so it only runs for
        // the rare ephemeral `redirect_to_env` branch rather than for every
        // plain-HTTP request.
        if self.on_demand_cert_manager.is_some()
            && !self.is_https_request(session)
            && self.handle_on_demand_http(session, ctx).await?
        {
            return Ok(Flow::Answered);
        }

        Ok(Flow::Continue)
    }

    /// HTTP to HTTPS, when the host or its environment asks for it.
    pub(super) async fn https_redirect_stage(
        &self,
        session: &mut PingoraSession,
        ctx: &mut ProxyContext,
    ) -> Result<Flow> {
        // HTTP to HTTPS redirect for non-TLS connections.
        // This MUST come after ACME challenge handling to allow Let's Encrypt
        // HTTP-01 validation. `should_redirect_to_https` additionally exempts the
        // whole `/.well-known/acme-challenge/` prefix, so a validation request
        // that did NOT match a stored token (renewal in flight, token written to
        // a sibling domain row, wildcard parent) still falls through to normal
        // routing instead of being 301'd to a certificate that has expired or
        // does not exist yet.
        //
        // By default the redirect is per-domain: we only redirect when the
        // requesting host actually has an active TLS certificate in the database
        // (exact match or wildcard parent). This means HTTP-only installs
        // (sslip.io quick/local modes, no cert provisioned) never get redirected,
        // while hosts that have gone through SSL provisioning get automatic HTTPS
        // enforcement.
        //
        // The environment resolved above can override that default in either
        // direction (`force_https`): `Some(true)` for sites whose TLS is
        // terminated by an upstream CDN — no local cert exists, so the default
        // heuristic would leave plain HTTP serving a full 200 alongside HTTPS —
        // and `Some(false)` for environments that must stay reachable over HTTP.
        // Reading it off `ctx.environment` costs nothing extra: the environment
        // was already resolved and cloned into the context earlier in this
        // filter, so there is no additional lookup on the hot path.
        //
        // `disable_https_redirect` is a global escape hatch (set by the service
        // unit in local/testing mode) that bypasses the check entirely and
        // outranks the per-environment override.
        // WS3: cert-host check is now a lock-free ArcSwap snapshot read; the
        // background `CertHostCache::run_refresh_loop` keeps it current (±30 s).
        let env_force_https = ctx.environment.as_ref().and_then(|env| env.force_https);
        // An unresolved Host falls through to the console upstream. The console
        // has its own operator-set override rather than inheriting a project's,
        // and it is consulted only when no environment matched — `get_settings`
        // is TTL-cached, so this costs nothing on the project hot path.
        //
        // On a settings read failure this yields `None` (inherit the per-host
        // certificate heuristic), not `Some(true)`: guessing "redirect" here
        // would turn a transient database blip into a console that 301s to a
        // certificate it may not have.
        let console_force_https = if ctx.environment.is_none() {
            match self.config_service.settings().await {
                Ok(settings) => {
                    let request_host = ctx
                        .host
                        .split(':')
                        .next()
                        .unwrap_or(&ctx.host)
                        .trim_end_matches('.')
                        .to_ascii_lowercase();
                    if settings.console_hostname().as_deref() == Some(request_host.as_str()) {
                        settings.console_force_https
                    } else {
                        None
                    }
                }
                Err(error) => {
                    warn!(
                        error = %error,
                        "Failed to read app settings; falling back to the per-host certificate heuristic for HTTPS policy"
                    );
                    None
                }
            }
        } else {
            None
        };
        // Exactly one of these can be set: `console_force_https` is only
        // computed when no environment resolved.
        let force_https = env_force_https.or(console_force_https);
        // `external_tls` is read once at startup, but `temps setup` can switch
        // it while this proxy runs. For a plain-HTTP, redirectable console
        // request under `console_force_https = true` (with or without the
        // kill switch) the stored value is consulted (cached for 30 s). When it cannot be read the
        // TLS owner is unknown: answer 503 rather than forward plaintext
        // (fail closed) or redirect (a loop if TLS ends in front).
        let external_tls = if !self.is_https_request(session)
            && !ctx.path.starts_with(ACME_HTTP01_PREFIX)
            && !ctx.path.starts_with(INTERNAL_CLUSTER_PREFIX)
            && console_override_needs_live_tls_check(self.external_tls, console_force_https)
        {
            match self.live_external_tls().await {
                Some(enabled) => enabled,
                None => {
                    let mut resp = ResponseHeader::build(503, None)?;
                    resp.insert_header("Content-Length", "0")?;
                    resp.insert_header("Retry-After", "5")?;
                    resp.insert_header("Cache-Control", "no-store")?;
                    resp.insert_header("X-Request-ID", &ctx.request_id)?;
                    ctx.routing_status = "console_https_policy_unavailable".to_string();
                    session.write_response_header(Box::new(resp), true).await?;
                    return Ok(Flow::Answered);
                }
            }
        } else {
            self.external_tls
        };
        let globally_disabled = https_redirect_globally_disabled(
            self.disable_https_redirect,
            external_tls,
            console_force_https,
        );
        let production_https = if should_apply_production_https_default(
            globally_disabled,
            // A tunnel's visitor is already on HTTPS (ADR-107 D3); a plain
            // TLS check here would redirect it to itself forever.
            self.is_https_request(session),
            &ctx.path,
            force_https,
            ctx.environment.is_some(),
        ) {
            // The snapshot, like every other read a request makes: the strict
            // reader would wait for a database that is away, and its error
            // sends the visitors of an HTTP-only install to HTTPS.
            match self.config_service.settings().await {
                Ok(settings) => {
                    temps_config::ConfigService::url_scheme_of(settings.external_url.as_deref())
                        != "http"
                }
                Err(error) => {
                    warn!(
                        error = %error,
                        "Failed to read external URL scheme; enforcing HTTPS"
                    );
                    true
                }
            }
        } else {
            false
        };
        let needs_redirect = should_redirect_to_https(
            globally_disabled,
            // A tunnel's visitor is already on HTTPS (ADR-107 D3); a plain
            // TLS check here would redirect it to itself forever.
            self.is_https_request(session),
            &ctx.path,
            force_https,
            // Lock-free ArcSwap snapshot read, and only reached when the
            // environment has no explicit override.
            || {
                inherited_https_policy(
                    production_https,
                    self.cert_host_cache.has_cert_for_host(&ctx.host),
                )
            },
        );
        // A signed probe is Temps' own monitor asking whether the app
        // answers. Redirecting it would make that depend on a certificate
        // and a TLS listener, which are a visitor's concern (reachability),
        // so it is let through to the app over the connection it came on.
        // The signature is bound to this host and expires in seconds, and
        // it is only read for a request that would otherwise be redirected.
        // A probe that asks for a visitor's route is redirected like one.
        if needs_redirect && (!self.authenticated_probe(session) || Self::asks_as_visitor(session))
        {
            // Build the HTTPS redirect URL preserving path and query string
            let redirect_url = if let Some(query) = &ctx.query_string {
                format!(
                    "https://{}{}{}",
                    ctx.host,
                    ctx.path,
                    if query.is_empty() {
                        String::new()
                    } else {
                        format!("?{}", query)
                    }
                )
            } else {
                format!("https://{}{}", ctx.host, ctx.path)
            };

            debug!(
                request_id = %ctx.request_id,
                host = %ctx.host,
                path = %temps_core::plugin_page::path_for_log(&ctx.path),
                "Redirecting HTTP to HTTPS"
            );

            // Use 301 Permanent Redirect for HTTP→HTTPS
            let mut resp = https_redirect_response(
                &redirect_url,
                &ctx.request_id,
                self.expose_probe_markers(session),
            )?;
            // Managed monitors use this marker to distinguish the proxy's
            // pre-upstream protocol upgrade from an application's own 3xx.
            // It carries no trust decision by itself: monitors still require
            // a same-host HTTPS target and pin the follow-up to the configured
            // local TLS listener.
            ctx.routing_status = "http_to_https_redirect".to_string();

            self.protect_probe_response(session, &mut resp)?;
            session.write_response_header(Box::new(resp), true).await?;
            return Ok(Flow::Answered);
        }

        Ok(Flow::Continue)
    }

    /// The redirect configured for this domain.
    pub(super) async fn domain_redirect_stage(
        &self,
        session: &mut PingoraSession,
        ctx: &mut ProxyContext,
    ) -> Result<Flow> {
        // Check if this host should redirect
        if let Some((redirect_target, status_code)) = self
            .project_context_resolver
            .get_redirect_info(&ctx.host)
            .await
        {
            let redirect_url =
                domain_redirect_location(&redirect_target, &ctx.path, ctx.query_string.as_deref());
            debug!(
                request_id = %ctx.request_id,
                host = %ctx.host,
                redirect_url = %redirect_url,
                status_code = status_code,
                "Redirecting request"
            );

            // Build redirect response
            let mut resp = ResponseHeader::build(status_code, None)?;
            resp.insert_header("Location", &redirect_url)?;
            resp.insert_header("Content-Length", "0")?;
            mark_served_by_proxy(&mut resp, self.expose_probe_markers(session))?;

            // Add CORS headers for redirect responses
            resp.insert_header("Access-Control-Allow-Origin", "*")?;

            // Update context for logging
            ctx.routing_status = "redirected".to_string();

            self.protect_probe_response(session, &mut resp)?;
            session.write_response_header(Box::new(resp), true).await?;
            return Ok(Flow::Answered); // Skip proxying
        }

        Ok(Flow::Continue)
    }

    /// A redirect that appeared after `domain_redirect_stage` looked. It answers
    /// with less than that stage, and leaves the routing status as it found it.
    pub(super) async fn late_domain_redirect_stage(
        &self,
        session: &mut PingoraSession,
        ctx: &mut ProxyContext,
    ) -> Result<Flow> {
        if let Some((redirect_target, status_code)) = self
            .project_context_resolver
            .get_redirect_info(&ctx.host)
            .await
        {
            let location =
                domain_redirect_location(&redirect_target, &ctx.path, ctx.query_string.as_deref());
            let mut resp = domain_redirect_response(
                status_code,
                &location,
                self.expose_probe_markers(session),
            )?;
            self.protect_probe_response(session, &mut resp)?;
            session.write_response_header(Box::new(resp), true).await?;
            return Ok(Flow::Answered);
        }

        Ok(Flow::Continue)
    }
}
