// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Applying a project's edge rules (ADR-089) to a request.

use super::*;

impl LoadBalancer {
    /// Applies the project's edge rules (ADR-089). `Ok(true)` when a rule
    /// answered the request (block, redirect or challenge).
    ///
    /// Cost for a project without rules: one lock-free map lookup. With
    /// rules: the engine's evaluation, a GeoIP lookup only when a rule tests
    /// geography, and a clearance check only when a challenge rule matches.
    ///
    /// Right after a start without the location database, a request whose
    /// location an enforced rule tests is answered 503 until the database is
    /// there or stops being expected (`GeoIpService::location_pending_for`):
    /// without a location no such rule matches, so a country block would let
    /// the visitor in. Other projects are served meanwhile.
    pub(super) async fn enforce_edge_rules(
        &self,
        session: &mut PingoraSession,
        ctx: &mut ProxyContext,
        project_id: i32,
        environment_id: i32,
        client_ip: Option<std::net::IpAddr>,
    ) -> Result<bool> {
        use temps_edge_rules::Decision;

        let Some(rules) = self
            .edge_rules
            .as_ref()
            .and_then(|gate| gate.rules_for(project_id))
        else {
            return Ok(false);
        };
        if crate::edge_rules::is_exempt_path(&ctx.path) {
            return Ok(false);
        }
        // Asked before the lookup, so a database that is loaded in between is
        // used by it. Costs a loaded database one atomic read.
        if let (true, Some(geo), Some(ip)) = (rules.decides_by_geo, &self.edge_geo, client_ip) {
            if geo.location_pending_for(ip)
                || (rules.decides_by_network && geo.network_pending_for(ip))
            {
                return self.answer_location_pending(session, ctx).await;
            }
        }
        let geo = match (&self.edge_geo, client_ip) {
            (Some(geo), Some(ip)) if rules.needs_geo => geo
                .geolocate(ip)
                .await
                .ok()
                .map(crate::edge_rules::GeoSnapshot::from),
            _ => None,
        };
        let ja4 = ctx
            .client_fingerprint
            .and_then(|fingerprint| fingerprint.ja4);
        let ja4_text = ja4.as_ref().map(|ja4| ja4.as_str());
        let identity_source = match ja4_text {
            Some(ja4) => std::borrow::Cow::Borrowed(ja4),
            None => std::borrow::Cow::Owned(format!("none:{}", shield_source(ctx))),
        };
        let identity =
            temps_shield::VisitorIdentity::compute(client_ip, &ctx.user_agent, &identity_source);
        let now = temps_shield::unix_now();
        let (evaluation, navigation) = {
            let header = session.req_header();
            let gate = self.shield.engine.gate();
            let clearance = || {
                find_request_cookie(
                    header,
                    &temps_shield::clearance_cookie_name(environment_id),
                    |value| Some(value.to_string()),
                )
                .is_some_and(|cookie| {
                    gate.admit(&cookie, environment_id, &identity, now)
                        == temps_shield::Admission::Admitted
                })
            };
            let view = crate::edge_rules::ProxyRequestView::new(
                header,
                &ctx.host,
                client_ip,
                &ctx.user_agent,
                ja4_text,
                geo.as_ref(),
                environment_id,
                &clearance,
            );
            let evaluation = rules.program.evaluate(&view);
            let accept = header
                .headers
                .get("accept")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            let navigation = (header.method == pingora::http::Method::GET
                || header.method == pingora::http::Method::HEAD)
                && accept
                    .split(',')
                    .any(|part| part.trim().starts_with("text/html"));
            (evaluation, navigation)
        };
        if let Some(matched) = evaluation.first_match {
            debug!(
                project_id,
                environment_id,
                rule_id = matched.rule_id,
                mode = matched.mode.as_str(),
                request_id = %ctx.request_id,
                "Edge rule matched"
            );
        }

        match evaluation.decision {
            Decision::Forward | Decision::Allow { .. } => Ok(false),
            Decision::Block {
                rule_id,
                status,
                body,
            } => {
                let status = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
                let body = if body.is_empty() {
                    format!(
                        "{}\n",
                        status.canonical_reason().unwrap_or("Request blocked")
                    )
                } else {
                    body
                };
                let body = Bytes::from(body);
                let mut response = ResponseHeader::build(status, None)?;
                self.mark_response_source(session, &mut response, ResponseSource::EdgeRule)?;
                response.insert_header("Content-Type", "text/plain; charset=utf-8")?;
                response.insert_header("Content-Length", body.len().to_string())?;
                response.insert_header("Cache-Control", "no-store")?;
                response.insert_header("X-Request-ID", &ctx.request_id)?;
                session
                    .write_response_header(Box::new(response), false)
                    .await?;
                let length = body.len() as i64;
                session.write_response_body(Some(body), true).await?;
                ctx.routing_status = "edge_rule_blocked".to_string();
                ctx.error_message = Some(format!("Blocked by edge rule {rule_id}"));
                self.log_failed_request(ctx, status.as_u16(), Some(length));
                Ok(true)
            }
            Decision::Redirect {
                rule_id,
                status,
                location,
            } => {
                let status = StatusCode::from_u16(status).unwrap_or(StatusCode::TEMPORARY_REDIRECT);
                let mut response = ResponseHeader::build(status, None)?;
                self.mark_response_source(session, &mut response, ResponseSource::EdgeRule)?;
                response.insert_header("Location", location.as_str())?;
                response.insert_header("Content-Length", "0")?;
                response.insert_header("X-Request-ID", &ctx.request_id)?;
                session
                    .write_response_header(Box::new(response), true)
                    .await?;
                ctx.routing_status = "edge_rule_redirected".to_string();
                ctx.error_message = Some(format!("Redirected by edge rule {rule_id}"));
                self.log_failed_request(ctx, status.as_u16(), Some(0));
                Ok(true)
            }
            Decision::Challenge { rule_id } => {
                // The engine only decides `challenge` for a visitor without
                // a valid clearance; serve Shield's challenge for it.
                let tls = ctx.tls_fingerprint.is_some() || self.is_https_request(session);
                let outcome = if !navigation {
                    temps_shield::Outcome::TooManyRequests
                } else if !tls {
                    temps_shield::Outcome::HttpsRequired
                } else {
                    let difficulty = temps_shield::difficulty::FIRST;
                    match self.shield.engine.gate().issue(
                        environment_id,
                        &identity,
                        difficulty,
                        now,
                    ) {
                        Ok(token) => temps_shield::Outcome::Challenge { token, difficulty },
                        Err(e) => {
                            warn!(
                                project_id,
                                environment_id,
                                rule_id,
                                error = %e,
                                "Edge rule challenge could not be issued"
                            );
                            temps_shield::Outcome::Unavailable
                        }
                    }
                };
                ctx.error_message = Some(format!("Challenged by edge rule {rule_id}"));
                self.answer_shield(session, ctx, outcome, Some("edge_rule_challenged"))
                    .await
            }
        }
    }

    /// Refuses a request an edge rule would decide by location, while the
    /// location database is still expected after a start.
    async fn answer_location_pending(
        &self,
        session: &mut PingoraSession,
        ctx: &mut ProxyContext,
    ) -> Result<bool> {
        let status = StatusCode::SERVICE_UNAVAILABLE;
        let body = Bytes::from_static(b"Starting up, try again in a few seconds\n");
        let mut response = ResponseHeader::build(status, None)?;
        self.mark_response_source(session, &mut response, ResponseSource::EdgeRule)?;
        response.insert_header("Content-Type", "text/plain; charset=utf-8")?;
        response.insert_header("Content-Length", body.len().to_string())?;
        response.insert_header("Cache-Control", "no-store")?;
        response.insert_header("Retry-After", LOCATION_PENDING_RETRY_AFTER)?;
        response.insert_header("X-Request-ID", &ctx.request_id)?;
        session
            .write_response_header(Box::new(response), false)
            .await?;
        let length = body.len() as i64;
        session.write_response_body(Some(body), true).await?;
        ctx.routing_status = "edge_rule_location_pending".to_string();
        ctx.error_message = Some(
            "An edge rule tests the visitor's location, and the location database is still \
             being loaded after a start"
                .to_string(),
        );
        self.log_failed_request(ctx, status.as_u16(), Some(length));
        Ok(true)
    }
}

/// `Retry-After` on the 503 of [`LoadBalancer::answer_location_pending`]. The
/// database is normally there within seconds.
const LOCATION_PENDING_RETRY_AFTER: &str = "5";

#[cfg(test)]
mod edge_rules_tests {
    use super::super::static_serving::static_path_route_redirect_tests::load_balancer;
    use crate::edge_rules::EdgeRuleGate;
    use pingora_proxy::{ProxyHttp, Session};
    use std::sync::Arc;
    use temp_dir::TempDir;
    use temps_entities::project_edge_rules;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const PROJECT_ID: i32 = 10;

    fn block_admin() -> project_edge_rules::Model {
        project_edge_rules::Model {
            id: 1,
            project_id: PROJECT_ID,
            environment_id: None,
            position: 1,
            name: "block admin".into(),
            enabled: true,
            mode: "enforce".into(),
            expression: serde_json::json!({"combinator": "all", "children": [
                {"kind": "condition", "field": "path", "op": "starts_with", "values": ["/admin"]}
            ]}),
            action: serde_json::json!({"type": "block", "status": 403}),
            revision: 1,
            created_by: None,
            updated_by: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    /// Runs `enforce_edge_rules` for `GET path` and returns its verdict and
    /// whatever it wrote to the client.
    async fn enforce(path: &str) -> anyhow::Result<(bool, String)> {
        enforce_rule(block_admin(), path, None, None).await
    }

    async fn enforce_rule(
        rule: project_edge_rules::Model,
        path: &str,
        geo: Option<Arc<temps_geo::GeoIpService>>,
        client_ip: Option<std::net::IpAddr>,
    ) -> anyhow::Result<(bool, String)> {
        let dir = TempDir::new()?;
        let gate = EdgeRuleGate::with_rules_for_tests(vec![rule]);
        let lb = load_balancer(dir.path())?.with_edge_rules(Arc::new(gate), geo);
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        client
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: app.example.com\r\n\r\n").as_bytes())
            .await?;
        let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
        assert!(session.read_request().await?, "request must parse");
        let mut ctx = lb.new_ctx();
        ctx.host = "app.example.com".to_string();
        ctx.path = path.to_string();

        let answered = lb
            .enforce_edge_rules(&mut session, &mut ctx, PROJECT_ID, 1, client_ip)
            .await?;
        drop(session);
        let mut raw = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.read_to_end(&mut raw),
        )
        .await??;
        Ok((answered, String::from_utf8_lossy(&raw).to_string()))
    }

    #[tokio::test]
    async fn a_matching_block_rule_answers_the_request() -> anyhow::Result<()> {
        let (answered, response) = enforce("/admin/users").await?;
        assert!(answered);
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        Ok(())
    }

    #[tokio::test]
    async fn a_request_no_rule_matches_is_forwarded() -> anyhow::Result<()> {
        let (answered, response) = enforce("/public").await?;
        assert!(!answered);
        assert!(response.is_empty(), "nothing is written: {response}");
        Ok(())
    }

    /// Blocks visitors from the United States.
    fn block_us() -> project_edge_rules::Model {
        project_edge_rules::Model {
            name: "block us".into(),
            expression: serde_json::json!({"combinator": "all", "children": [
                {"kind": "condition", "field": "country", "op": "in", "values": ["US"]}
            ]}),
            ..block_admin()
        }
    }

    /// A geo service started without its database, expected for `wait`.
    fn geo_without_database(
        dir: &TempDir,
        wait: std::time::Duration,
    ) -> anyhow::Result<Arc<temps_geo::GeoIpService>> {
        Ok(Arc::new(temps_geo::GeoIpService::open(
            &dir.path().join(temps_geo::CITY_DB_FILENAME),
            &dir.path().join(temps_geo::ASN_DB_FILENAME),
            std::time::Instant::now() + wait,
        )?))
    }

    const EXPECTED: std::time::Duration = std::time::Duration::from_secs(600);

    fn us_visitor() -> Option<std::net::IpAddr> {
        Some(std::net::IpAddr::from([8, 8, 8, 8]))
    }

    /// The proxy serves before the location database is there. A country block
    /// cannot tell who it is about yet, so it must refuse, not let through.
    #[tokio::test]
    async fn a_country_rule_never_opens_while_the_location_database_is_expected(
    ) -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let geo = geo_without_database(&dir, EXPECTED)?;

        let (answered, response) =
            enforce_rule(block_us(), "/", Some(geo.clone()), us_visitor()).await?;
        assert!(answered);
        assert!(response.starts_with("HTTP/1.1 503"), "{response}");
        assert!(response.contains("Retry-After: 5"), "{response}");
        assert!(response.contains("no-store"), "{response}");

        // The database arrives: the rule decides, with no restart.
        let database = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../temps-cli")
            .join(temps_geo::CITY_DB_FILENAME);
        if !database.exists() {
            println!("the bundled database is not in this checkout; skipping the rest");
            return Ok(());
        }
        geo.refresh_from_path(&database)?;
        let (answered, response) = enforce_rule(block_us(), "/", Some(geo), us_visitor()).await?;
        assert!(answered);
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        Ok(())
    }

    /// The startup download fetches the ASN database after the city one. A rule
    /// on the visitor's network must not open in between.
    #[tokio::test]
    async fn a_network_rule_waits_for_the_asn_database_too() -> anyhow::Result<()> {
        let bundled = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../temps-cli");
        let city = bundled.join(temps_geo::CITY_DB_FILENAME);
        let asn = bundled.join(temps_geo::ASN_DB_FILENAME);
        if !city.exists() || !asn.exists() {
            println!("the bundled databases are not in this checkout; skipping");
            return Ok(());
        }
        let block_network = || project_edge_rules::Model {
            name: "block a network".into(),
            expression: serde_json::json!({"combinator": "all", "children": [
                {"kind": "condition", "field": "asn", "op": "in", "values": ["15169"]}
            ]}),
            ..block_admin()
        };
        let dir = TempDir::new()?;
        let geo = geo_without_database(&dir, EXPECTED)?;
        geo.refresh_from_path(&city)?;

        let (_, response) =
            enforce_rule(block_network(), "/", Some(geo.clone()), us_visitor()).await?;
        assert!(response.starts_with("HTTP/1.1 503"), "{response}");
        // The country is known by now, so a country rule decides.
        let (_, response) = enforce_rule(block_us(), "/", Some(geo.clone()), us_visitor()).await?;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");

        geo.refresh_asn_from_path_if_changed(&asn)?;
        let (_, response) = enforce_rule(block_network(), "/", Some(geo), us_visitor()).await?;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");

        // A server that runs without an ASN database does not wait for one at
        // every start: its network conditions do not match, as before.
        let without_asn = temps_geo::GeoIpService::open(
            &city,
            &dir.path().join(temps_geo::ASN_DB_FILENAME),
            std::time::Instant::now() + EXPECTED,
        )?;
        let (answered, _) = enforce_rule(
            block_network(),
            "/",
            Some(Arc::new(without_asn)),
            us_visitor(),
        )
        .await?;
        assert!(!answered);
        Ok(())
    }

    /// Only the rules that decide by location wait for one.
    #[tokio::test]
    async fn rules_that_do_not_act_on_location_are_applied_while_it_is_pending(
    ) -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let geo = || geo_without_database(&dir, EXPECTED).map(Some);

        let (answered, response) =
            enforce_rule(block_admin(), "/admin/users", geo()?, us_visitor()).await?;
        assert!(
            answered && response.starts_with("HTTP/1.1 403"),
            "{response}"
        );
        let (answered, _) = enforce_rule(block_admin(), "/public", geo()?, us_visitor()).await?;
        assert!(!answered);

        let log_only = project_edge_rules::Model {
            mode: "log_only".into(),
            ..block_us()
        };
        let (answered, _) = enforce_rule(log_only, "/", geo()?, us_visitor()).await?;
        assert!(!answered, "a log-only rule refuses nobody");

        let logs = project_edge_rules::Model {
            action: serde_json::json!({"type": "log"}),
            ..block_us()
        };
        let (answered, _) = enforce_rule(logs, "/", geo()?, us_visitor()).await?;
        assert!(!answered, "an enforced rule that only logs refuses nobody");

        // No database can place this one, now or later.
        let private = Some(std::net::IpAddr::from([10, 0, 0, 5]));
        let (answered, _) = enforce_rule(block_us(), "/", geo()?, private).await?;
        assert!(!answered);
        Ok(())
    }

    /// A server that never gets the database behaves as it always has: its
    /// location conditions do not match (ADR-089).
    #[tokio::test]
    async fn a_database_that_never_arrives_stops_being_waited_for() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let geo = geo_without_database(&dir, std::time::Duration::ZERO)?;
        let (answered, response) = enforce_rule(block_us(), "/", Some(geo), us_visitor()).await?;
        assert!(!answered, "{response}");
        Ok(())
    }
}
