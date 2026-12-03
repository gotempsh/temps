// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What may reach the console: no unrouted application host, then the admin
//! gate (ADR-051).

use super::super::*;
use super::Flow;

impl LoadBalancer {
    /// A host under the application domain that routes to nothing answers
    /// 404 instead of falling through to the console.
    ///
    /// Only names an application could own are refused (see
    /// `AppSettings::blocks_unrouted_host`): the console, internal and public
    /// ingress hosts, the domain's apex, bare IPs, every other host and the
    /// hosts the operator allows (in the `unrouted_hosts` setting or the
    /// admin gate) keep reaching the console, so first access by IP and the
    /// setup wizard still work. Nothing is refused until the external URL is
    /// set, and the operator can turn the check off.
    /// Public ingest paths under `/api/_temps` work from any host, as for the
    /// admin gate. So do the calls workers make (`is_worker_api_path`): a
    /// worker keeps the address it joined with, and a 404 there would cut it
    /// off from the control plane. Those calls still meet the admin gate and
    /// their own token checks. Runs only for console fall-throughs: the route lookup is in
    /// memory and the settings read is cached.
    pub(super) async fn unrouted_application_host_stage(
        &self,
        session: &mut PingoraSession,
        ctx: &mut ProxyContext,
    ) -> Result<Flow> {
        if ctx.private_route.is_some()
            || ctx.preview_route.is_some()
            || ctx.path.starts_with(ROUTE_PREFIX_TEMPS)
            || crate::services::is_worker_api_path(&ctx.path)
            || self.is_public_ingress_request(&ctx.host)
            || self.upstream_resolver.has_route_for_host(&ctx.host).await
        {
            return Ok(Flow::Continue);
        }
        let settings = match self.config_service.get_settings().await {
            Ok(settings) => settings,
            Err(error) => {
                // Degrade to the console, as before this check existed,
                // rather than 404 every console request on a database blip.
                warn!(
                    host = %ctx.host,
                    error = %error,
                    "Failed to read app settings; not checking for an unrouted application host"
                );
                return Ok(Flow::Continue);
            }
        };
        // A host the admin gate lists is the operator's own name for the
        // console; the gate still decides who may reach it there.
        if !settings.blocks_unrouted_host(&ctx.host)
            || self
                .admin_gate
                .as_ref()
                .is_some_and(|gate| gate.current().names_host(&ctx.host))
        {
            return Ok(Flow::Continue);
        }
        debug!(
            host = %ctx.host,
            path = %temps_core::plugin_page::path_for_log(&ctx.path),
            "host under the application domain routes to nothing; answering 404"
        );
        self.write_branded_not_found(session, ctx, "unrouted_application_host")
            .await
    }

    /// The branded 404 page, never cached, for a host the console must not
    /// answer.
    async fn write_branded_not_found(
        &self,
        session: &mut PingoraSession,
        ctx: &mut ProxyContext,
        routing_status: &str,
    ) -> Result<Flow> {
        let mut response = ResponseHeader::build(StatusCode::NOT_FOUND, None)?;
        self.mark_response_source(session, &mut response, ResponseSource::NoRoute)?;
        response.insert_header("Cache-Control", "no-store")?;
        response.insert_header("X-Request-ID", &ctx.request_id)?;
        response.insert_header("Content-Type", "text/html; charset=utf-8")?;
        let body = Bytes::from(crate::branded_404::render_with_identity(
            &ctx.host,
            &ctx.request_id,
            !self.expose_platform_identity(),
        ));
        response.insert_header("Content-Length", body.len().to_string())?;
        session
            .write_response_header(Box::new(response), false)
            .await?;
        session.write_response_body(Some(body), true).await?;
        ctx.routing_status = routing_status.to_string();
        Ok(Flow::Answered)
    }

    /// The admin gate, for a request about to fall through to the console.
    pub(super) async fn admin_gate_stage(
        &self,
        session: &mut PingoraSession,
        ctx: &mut ProxyContext,
    ) -> Result<Flow> {
        // Admin gate: when a non-noop gate is wired and the request is
        // about to fall back to the console (no deployed app for this host,
        // not a public ingest path under /api/_temps/*, not a preview),
        // require the (IP, Host) tuple to pass the gate. If it doesn't, the
        // management surface must stay invisible from non-admin hosts.
        //
        // The public ingress hostname (ADR-051) is not gated at all: the
        // resolver pins it to the public-only listener for every client, so
        // there is no management surface behind it to protect.
        if let Some(gate) = self
            .admin_gate
            .as_ref()
            .filter(|_| !self.is_public_ingress_request(&ctx.host))
            // A private request has its route and never reaches the console.
            .filter(|_| ctx.private_route.is_none())
        {
            let config = gate.current();
            if Self::should_consult_admin_gate(&config, &ctx.path, ctx.preview_route.is_some()) {
                let host_has_route = self.upstream_resolver.has_route_for_host(&ctx.host).await;
                if !host_has_route {
                    let client_ip = ctx
                        .ip_address
                        .as_deref()
                        .and_then(|s| s.parse::<std::net::IpAddr>().ok())
                        .unwrap_or_else(|| std::net::IpAddr::from([127, 0, 0, 1]));
                    match Self::console_fall_through(
                        &config,
                        client_ip,
                        &ctx.host,
                        self.upstream_resolver.console_ingress_address().is_some(),
                    ) {
                        ConsoleFallThrough::Console => {}
                        // A denied client is still a legitimate caller of the
                        // public routes: a mail client fetching a tracking
                        // pixel, a git provider delivering a push. Hand it to
                        // the listener that mounts those and nothing else.
                        // That listener answers everything that is not a
                        // public route with a 404, so the console stays as
                        // invisible as when the proxy answered itself.
                        ConsoleFallThrough::PublicSurfaceOnly => {
                            debug!(
                                host = %ctx.host,
                                client_ip = %client_ip,
                                path = %temps_core::plugin_page::path_for_log(&ctx.path),
                                "admin gate denied request; serving the public-only surface"
                            );
                            ctx.public_surface_only = true;
                        }
                        ConsoleFallThrough::NotFound => {
                            warn!(
                                host = %ctx.host,
                                client_ip = %client_ip,
                                path = %temps_core::plugin_page::path_for_log(&ctx.path),
                                "admin gate denied request to non-admin host"
                            );
                            return self
                                .write_branded_not_found(session, ctx, "admin_gate_denied")
                                .await;
                        }
                    }
                }
            }
        }

        Ok(Flow::Continue)
    }
}
