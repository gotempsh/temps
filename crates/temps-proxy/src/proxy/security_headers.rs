// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Security response headers: the project or global preset, and the proxy-owned headers no application may send.

use super::*;
use temps_entities::deployment_config::{SecurityConfig, SecurityFeature, SecurityHeadersConfig};

/// Say a response came from this proxy. Upstream responses get this in
/// `upstream_response_filter`; anything the proxy answers itself bypasses that
/// filter, so it marks its own. Monitors and the reachability check read it.
pub(super) fn mark_served_by_proxy(response: &mut ResponseHeader, expose: bool) -> Result<()> {
    if expose {
        response.insert_header("X-Temps-Proxy-Probe-Capable", "1")?;
    }
    Ok(())
}

pub(super) fn strip_proxy_owned_response_headers(response: &mut ResponseHeader) {
    // Applications must not be able to impersonate the pre-upstream redirect
    // used by managed monitors to decide whether a local TLS follow-up is safe.
    response.remove_header("X-Temps-Proxy-Https-Redirect");
    response.remove_header("X-Temps-Proxy-Probe-Capable");
    // Monitors take this for who answered, so no app may name itself.
    response.remove_header(temps_core::probe_auth::RESPONSE_SOURCE_HEADER);
    // Monitors read `x-temps-gate` as the gate's own answer (ADR 065 D10),
    // so no app, gated or not, may send it.
    response.remove_header(temps_core::gate::GATE_HEADER);
}

/// The header values to add, borrowed from wherever they are configured.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SecurityHeaderValues<'a> {
    content_security_policy: Option<&'a str>,
    x_frame_options: Option<&'a str>,
    strict_transport_security: Option<&'a str>,
    referrer_policy: Option<&'a str>,
}

impl<'a> SecurityHeaderValues<'a> {
    /// A preset's values. An unknown preset has none, like `disabled`.
    fn preset(name: &str) -> Self {
        if name.eq_ignore_ascii_case("strict") {
            Self {
                content_security_policy: Some("default-src 'self'; script-src 'self' 'unsafe-inline' 'unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; font-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'"),
                x_frame_options: Some("DENY"),
                strict_transport_security: Some("max-age=31536000; includeSubDomains; preload"),
                referrer_policy: Some("strict-origin-when-cross-origin"),
            }
        } else if name.eq_ignore_ascii_case("moderate") {
            Self {
                content_security_policy: Some("default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; font-src 'self' data:; connect-src 'self' https:; frame-ancestors 'self'"),
                x_frame_options: Some("SAMEORIGIN"),
                strict_transport_security: Some("max-age=31536000; includeSubDomains"),
                referrer_policy: Some("no-referrer-when-downgrade"),
            }
        } else if name.eq_ignore_ascii_case("permissive") {
            Self {
                content_security_policy: Some("default-src 'self'; script-src 'self' 'unsafe-inline' 'unsafe-eval' https:; style-src 'self' 'unsafe-inline' https:; img-src 'self' data: https:; font-src 'self' data: https:; connect-src 'self' https:; frame-ancestors *"),
                x_frame_options: Some("ALLOW-FROM *"),
                strict_transport_security: Some("max-age=31536000"),
                referrer_policy: Some("origin"),
            }
        } else {
            Self::default()
        }
    }

    fn project(headers: &'a SecurityHeadersConfig) -> Self {
        Self {
            content_security_policy: headers.content_security_policy.as_deref(),
            x_frame_options: headers.x_frame_options.as_deref(),
            strict_transport_security: headers.strict_transport_security.as_deref(),
            referrer_policy: headers.referrer_policy.as_deref(),
        }
    }

    fn instance(headers: &'a temps_config::SecurityHeadersSettings) -> Self {
        Self {
            content_security_policy: headers.content_security_policy.as_deref(),
            x_frame_options: Some(&headers.x_frame_options),
            strict_transport_security: Some(&headers.strict_transport_security),
            referrer_policy: Some(&headers.referrer_policy),
        }
    }

    fn apply(&self, response: &mut ResponseHeader) {
        for (name, value) in [
            ("Content-Security-Policy", self.content_security_policy),
            ("X-Frame-Options", self.x_frame_options),
            ("Strict-Transport-Security", self.strict_transport_security),
            ("Referrer-Policy", self.referrer_policy),
        ] {
            let Some(value) = value.filter(|value| !value.is_empty()) else {
                continue;
            };
            if let Err(e) = response.insert_header(name, value) {
                warn!("Failed to set {} header: {}", name, e);
            }
        }
    }
}

/// Which security headers a project's responses get.
#[derive(Debug, PartialEq, Eq)]
enum ProjectSecurityHeaders<'a> {
    /// These, without reading the instance settings.
    Values(SecurityHeaderValues<'a>),
    /// The instance's, when it adds any.
    FollowInstance,
    /// The instance's values, whether or not it adds them by default: the
    /// project switched its headers on without choosing any of its own.
    InstanceValues,
    /// None, whatever the instance says.
    None,
}

fn project_security_headers(security: Option<&SecurityConfig>) -> ProjectSecurityHeaders<'_> {
    let Some(security) = security else {
        return ProjectSecurityHeaders::FollowInstance;
    };
    let headers = match security.headers_feature() {
        SecurityFeature::Inherit => return ProjectSecurityHeaders::FollowInstance,
        SecurityFeature::Off => return ProjectSecurityHeaders::None,
        SecurityFeature::On(headers) => headers,
    };
    match headers.preset.as_deref() {
        Some(preset) if preset.eq_ignore_ascii_case("disabled") => ProjectSecurityHeaders::None,
        // A header of the project's own replaces the preset as a whole.
        _ if headers.has_own_headers() => {
            ProjectSecurityHeaders::Values(SecurityHeaderValues::project(headers))
        }
        Some(preset) => ProjectSecurityHeaders::Values(SecurityHeaderValues::preset(preset)),
        None => ProjectSecurityHeaders::InstanceValues,
    }
}

impl LoadBalancer {
    /// Add the security headers the project's settings ask for, or the
    /// instance's when the project has none of its own
    /// ([`SecurityConfig::headers_feature`]).
    pub(super) async fn apply_security_headers(
        &self,
        response: &mut ResponseHeader,
        project: Option<&projects::Model>,
    ) -> Result<()> {
        let security = project
            .and_then(|project| project.deployment_config.as_ref())
            .and_then(|config| config.security.as_ref());
        let even_if_disabled = match project_security_headers(security) {
            ProjectSecurityHeaders::None => return Ok(()),
            ProjectSecurityHeaders::Values(values) => {
                values.apply(response);
                return Ok(());
            }
            ProjectSecurityHeaders::FollowInstance => false,
            ProjectSecurityHeaders::InstanceValues => true,
        };
        match self.config_service.settings().await {
            Ok(settings) => {
                let headers = &settings.security_headers;
                if headers.enabled || even_if_disabled {
                    SecurityHeaderValues::instance(headers).apply(response);
                }
            }
            // The response still goes out when the settings cannot be read.
            Err(e) => warn!(
                project_id = project.map(|project| project.id),
                "Failed to get settings for security headers: {}", e
            ),
        }
        Ok(())
    }
}

#[cfg(test)]
mod security_headers_tests {
    use super::super::static_serving::static_path_route_redirect_tests::{
        load_balancer, load_balancer_with_db,
    };
    use super::strip_proxy_owned_response_headers;
    use pingora_http::ResponseHeader;
    use temp_dir::TempDir;
    use temps_entities::deployment_config::{
        DeploymentConfig, SecurityConfig, SecurityHeadersConfig,
    };
    use temps_entities::projects;

    fn project_with_security(security: SecurityConfig) -> projects::Model {
        let mut project: projects::Model = serde_json::from_value(serde_json::json!({
            "id": 1, "name": "app", "slug": "app", "repo_name": "app",
            "repo_owner": "example", "directory": ".", "main_branch": "main",
            "preset": "dockerfile", "created_at": chrono::Utc::now(),
            "updated_at": chrono::Utc::now(), "pull_only_root_directory": false,
            "is_deleted": false, "is_public_repo": false, "attack_mode": false,
            "shield_mode": "log",
            "ai_write_actions_enabled": false, "error_source_context_enabled": false,
            "vulnerability_scanning_enabled": false, "enable_preview_environments": false,
            "preview_envs_on_demand": false, "preview_envs_idle_timeout_seconds": 300,
            "preview_envs_wake_timeout_seconds": 30, "source_type": "docker_image",
            "project_type": temps_entities::types::ProjectType::Server,
            "hosting": temps_entities::types::Hosting::Hosted,
            "cross_project_trace_sharing": true, "cloud_telemetry_fidelity": "metered",
            "cloud_telemetry_attribute_allowlist": [], "cloud_telemetry_write_mode": "local",
            "cloud_analytics_write_mode": "local"
        }))
        .expect("test project fixture deserializes");
        project.deployment_config = Some(DeploymentConfig {
            security: Some(security),
            ..DeploymentConfig::default()
        });
        project
    }

    fn header<'a>(response: &'a ResponseHeader, name: &str) -> Option<&'a str> {
        response.headers.get(name).and_then(|v| v.to_str().ok())
    }

    #[tokio::test]
    async fn a_project_preset_sets_its_headers_without_reading_settings() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let lb = load_balancer(dir.path())?;
        let project = project_with_security(SecurityConfig {
            headers: Some(SecurityHeadersConfig {
                preset: Some("strict".to_string()),
                ..SecurityHeadersConfig::default()
            }),
            ..SecurityConfig::default()
        });
        let mut response = ResponseHeader::build(200, None)?;

        lb.apply_security_headers(&mut response, Some(&project))
            .await?;

        assert_eq!(header(&response, "X-Frame-Options"), Some("DENY"));
        assert_eq!(
            header(&response, "Referrer-Policy"),
            Some("strict-origin-when-cross-origin")
        );
        assert!(header(&response, "Content-Security-Policy")
            .is_some_and(|csp| csp.contains("frame-ancestors 'none'")));
        assert!(header(&response, "Strict-Transport-Security").is_some());
        Ok(())
    }

    /// A header of the project's own replaces the preset as a whole, as the
    /// `SecurityHeadersConfig` field descriptions say: the strict preset's CSP,
    /// HSTS and Referrer-Policy are not sent alongside it.
    #[tokio::test]
    async fn a_header_of_the_projects_own_replaces_the_whole_preset() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let lb = load_balancer(dir.path())?;
        let project = project_with_security(SecurityConfig {
            headers: Some(SecurityHeadersConfig {
                preset: Some("strict".to_string()),
                x_frame_options: Some("SAMEORIGIN".to_string()),
                ..SecurityHeadersConfig::default()
            }),
            ..SecurityConfig::default()
        });
        let mut response = ResponseHeader::build(200, None)?;

        lb.apply_security_headers(&mut response, Some(&project))
            .await?;

        assert_eq!(header(&response, "X-Frame-Options"), Some("SAMEORIGIN"));
        assert!(header(&response, "Content-Security-Policy").is_none());
        assert!(header(&response, "Strict-Transport-Security").is_none());
        assert!(header(&response, "Referrer-Policy").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_project_that_disables_security_gets_no_headers() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let lb = load_balancer(dir.path())?;
        let project = project_with_security(SecurityConfig {
            enabled: Some(false),
            ..SecurityConfig::default()
        });
        let mut response = ResponseHeader::build(200, None)?;

        lb.apply_security_headers(&mut response, Some(&project))
            .await?;

        assert!(header(&response, "X-Frame-Options").is_none());
        assert!(header(&response, "Content-Security-Policy").is_none());
        Ok(())
    }

    /// The response's `Referrer-Policy` for a project with this stored
    /// security configuration. The instance's is `same-origin`.
    async fn referrer_policy(
        instance_enabled: bool,
        security: serde_json::Value,
    ) -> anyhow::Result<Option<String>> {
        let dir = TempDir::new()?;
        let now = chrono::Utc::now();
        let mut settings = temps_config::AppSettings::default();
        settings.security_headers.enabled = instance_enabled;
        settings.security_headers.referrer_policy = "same-origin".into();
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![temps_entities::settings::Model {
                id: 1,
                data: serde_json::to_value(settings)?,
                created_at: now,
                updated_at: now,
            }]])
            .into_connection();
        let lb = load_balancer_with_db(dir.path(), db)?;
        let project = project_with_security(serde_json::from_value(security)?);
        let mut response = ResponseHeader::build(200, None)?;
        lb.apply_security_headers(&mut response, Some(&project))
            .await?;
        Ok(header(&response, "Referrer-Policy").map(str::to_string))
    }

    #[tokio::test]
    async fn security_headers_follow_their_own_switch() -> anyhow::Result<()> {
        use serde_json::json;
        let strict = Some("strict-origin-when-cross-origin");
        let instance = Some("same-origin");
        // (stored security, with the instance headers off, with them on)
        for (security, off, on) in [
            // On without a preset is "Inherit from global".
            (
                json!({ "headers": { "enabled": true } }),
                instance,
                instance,
            ),
            (
                json!({ "headers": { "enabled": true, "preset": "strict" }, "rateLimiting": { "enabled": false } }),
                strict,
                strict,
            ),
            (
                json!({ "headers": { "enabled": true, "preset": "strict" }, "rateLimiting": { "enabled": true } }),
                strict,
                strict,
            ),
            // Limits off say nothing about headers.
            (
                json!({ "rateLimiting": { "enabled": false } }),
                None,
                instance,
            ),
            (
                json!({ "rateLimiting": { "enabled": true } }),
                None,
                instance,
            ),
            (
                json!({ "headers": { "enabled": false, "preset": "strict" }, "rateLimiting": { "enabled": true } }),
                None,
                None,
            ),
            (
                json!({ "headers": { "enabled": false }, "rateLimiting": { "enabled": false } }),
                None,
                None,
            ),
            (json!({}), None, instance),
            // "custom" with no header of its own has no values, and does not
            // fall back to the instance's.
            (
                json!({ "headers": { "enabled": true, "preset": "custom" } }),
                None,
                None,
            ),
        ] {
            assert_eq!(
                referrer_policy(false, security.clone()).await?.as_deref(),
                off,
                "{security}"
            );
            assert_eq!(
                referrer_policy(true, security.clone()).await?.as_deref(),
                on,
                "{security}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn headers_saved_with_the_shared_switch_apply_as_before() -> anyhow::Result<()> {
        use serde_json::json;
        let strict = Some("strict-origin-when-cross-origin");
        for (security, expected) in [
            (
                json!({ "enabled": true, "headers": { "preset": "strict" } }),
                strict,
            ),
            (json!({ "headers": { "preset": "strict" } }), strict),
            (
                json!({ "enabled": false, "headers": { "preset": "strict" } }),
                None,
            ),
            (json!({ "enabled": true }), Some("same-origin")),
            // The shared off outranks inheriting the instance's headers and the
            // headers set here alike.
            (json!({ "enabled": false }), None),
            (
                json!({ "enabled": false, "headers": { "referrerPolicy": "origin" } }),
                None,
            ),
            // Saved as "Inherit from global", which never applied any. Live
            // sites do not gain a Content-Security-Policy until someone
            // switches their headers on.
            (json!({ "enabled": true, "headers": {} }), None),
            (json!({ "headers": {}, "rateLimiting": {} }), None),
        ] {
            assert_eq!(
                referrer_policy(true, security.clone()).await?.as_deref(),
                expected,
                "{security}"
            );
        }
        Ok(())
    }

    #[test]
    fn applications_cannot_send_proxy_owned_headers() -> anyhow::Result<()> {
        let mut response = ResponseHeader::build(200, None)?;
        response.insert_header("X-Temps-Proxy-Https-Redirect", "1")?;
        response.insert_header("X-Temps-Proxy-Probe-Capable", "1")?;
        response.insert_header(temps_core::gate::GATE_HEADER, "allow")?;
        response.insert_header("X-App", "kept")?;

        strip_proxy_owned_response_headers(&mut response);

        assert!(header(&response, "X-Temps-Proxy-Https-Redirect").is_none());
        assert!(header(&response, "X-Temps-Proxy-Probe-Capable").is_none());
        assert!(header(&response, temps_core::gate::GATE_HEADER).is_none());
        assert_eq!(header(&response, "X-App"), Some("kept"));
        Ok(())
    }
}
