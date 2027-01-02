// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Resource confinement for API keys, in addition to their permission ceiling.

use axum::http::Method;
use serde::{Deserialize, Serialize};

/// Read routes a project key (not an environment key) may call with `GET` or
/// `HEAD` for its own project. `{project}` must be the scope's project ID;
/// `{id}` is any other path segment. Each route's handler confines the read
/// with `project_scope_guard!`, which a source scan in this module's tests
/// checks. The path alone cannot name the project of the `/otel` routes that
/// take it as a query parameter or of the uptime routes addressed by monitor
/// or incident ID: for those the handler's guard is the confinement.
const PROJECT_READ_ROUTES: &[&str] = &[
    // Error tracking
    "projects/{project}/error-groups",
    "projects/{project}/error-groups/{id}",
    "projects/{project}/error-groups/{id}/events",
    "projects/{project}/error-groups/{id}/events/{id}",
    "projects/{project}/error-stats",
    "projects/{project}/error-time-series",
    "projects/{project}/errors/events/by-sentry-id/{id}",
    // Telemetry
    "otel/logs",
    "otel/traces",
    "otel/traces/{project}/{id}",
    "otel/metrics",
    "otel/metric-names/{project}",
    // Check-in monitors
    "projects/{project}/cron-monitors",
    "projects/{project}/cron-monitors/{id}",
    "projects/{project}/cron-monitors/{id}/runs",
    // Uptime monitors and their incidents
    "projects/{project}/status",
    "projects/{project}/monitors",
    "projects/{project}/incidents",
    "projects/{project}/incidents/bucketed",
    "monitors/{id}",
    "monitors/{id}/current-status",
    "monitors/{id}/uptime",
    "monitors/{id}/bucketed",
    "incidents/{id}",
    "incidents/{id}/updates",
];

/// Read routes an environment key may call with `GET` or `HEAD` although
/// their path names no environment: how a deployment it started is going.
/// Exactly these routes, so whatever is added below a deployment stays
/// refused until it is reviewed here. The path cannot say which environment
/// the deployment belongs to, so each route's handler looks it up with
/// `AuthContext::api_key_environment` in the query, and a deployment of
/// another environment is a 404 like one that does not exist. A source scan
/// in this module's tests checks the handlers.
const ENVIRONMENT_READ_ROUTES: &[&str] = &[
    "projects/{project}/deployments/{id}",
    "projects/{project}/deployments/{id}/jobs",
    "projects/{project}/deployments/{id}/jobs/{id}/logs",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyScope {
    pub project_id: i32,
    pub environment_id: Option<i32>,
}

#[derive(Debug)]
pub struct InvalidApiKeyScope {
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
}

impl std::fmt::Display for InvalidApiKeyScope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.project_id, self.environment_id) {
            (None, Some(environment_id)) => write!(
                formatter,
                "environment_id {environment_id} needs project_id: an API key scoped to an \
                 environment must also name its project"
            ),
            (Some(project_id), Some(environment_id)) => write!(
                formatter,
                "project_id {project_id} and environment_id {environment_id} must both be \
                 positive IDs"
            ),
            (Some(project_id), None) => {
                write!(formatter, "project_id {project_id} must be a positive ID")
            }
            (None, None) => write!(formatter, "an API key scope needs a project_id"),
        }
    }
}
impl std::error::Error for InvalidApiKeyScope {}

impl ApiKeyScope {
    pub fn from_ids(
        project_id: Option<i32>,
        environment_id: Option<i32>,
    ) -> Result<Option<Self>, InvalidApiKeyScope> {
        match (project_id, environment_id) {
            (None, None) => Ok(None),
            (Some(project_id), environment_id)
                if project_id > 0 && environment_id.is_none_or(|id| id > 0) =>
            {
                Ok(Some(Self {
                    project_id,
                    environment_id,
                }))
            }
            _ => Err(InvalidApiKeyScope {
                project_id,
                environment_id,
            }),
        }
    }

    /// Whether a scoped key may send `method` to `path`. Instance-wide and
    /// by-ID APIs without a project path are refused, apart from the reviewed
    /// read routes in `PROJECT_READ_ROUTES` (project keys) and
    /// `ENVIRONMENT_READ_ROUTES` (environment keys). This also prevents a scoped key
    /// from minting, rotating or widening API keys. The key's permissions
    /// still apply: the scope only confines, it never grants.
    pub fn allows_request(&self, method: &Method, path: &str) -> bool {
        let path = relative_api_path(path);
        self.allows_path(path)
            || self.inspects_own_archive(method, path)
            || follows_own_approvals(method, path)
            || (matches!(*method, Method::GET | Method::HEAD) && self.allows_read(path))
    }

    /// `POST /drop/inspect`, the step before a source upload: it detects the
    /// presets in the archive the request itself carries, and neither reads
    /// nor stores anything of any project. Only a project key may ask, and the
    /// handler requires `deployments:create` in the key's own project. An
    /// environment key stays refused: it may not read the project's build
    /// settings the detected preset has to match.
    fn inspects_own_archive(&self, method: &Method, path: &str) -> bool {
        self.environment_id.is_none() && *method == Method::POST && path == "drop/inspect"
    }

    /// The reviewed reads whose path does not say on its own what they are
    /// confined to. An environment key gets its own, shorter list: the
    /// handlers of `PROJECT_READ_ROUTES` check the project, not the
    /// environment, so it would read its project's other environments there.
    fn allows_read(&self, path: &str) -> bool {
        self.read_routes()
            .iter()
            .any(|route| self.allows_read_route(route, path))
    }

    fn read_routes(&self) -> &'static [&'static str] {
        match self.environment_id {
            None => PROJECT_READ_ROUTES,
            Some(_) => ENVIRONMENT_READ_ROUTES,
        }
    }

    fn allows_read_route(&self, route: &str, path: &str) -> bool {
        let mut segments = path.split('/');
        route.split('/').all(|expected| {
            segments.next().is_some_and(|segment| match expected {
                "{project}" => segment.parse::<i32>().ok() == Some(self.project_id),
                "{id}" => !segment.is_empty(),
                literal => segment == literal,
            })
        }) && segments.next().is_none()
    }

    fn allows_path(&self, path: &str) -> bool {
        // CLI login reads only the authenticated owner's existing identity.
        // This GET-only route cannot mint credentials or mutate the account.
        if path == "user/me" {
            return true;
        }
        // The running server's version: a compile-time value, GET-only, the
        // same for every caller, and nothing about any project or account.
        if path == "platform/version" {
            return true;
        }
        let mut segments = path.split('/');
        if segments.next() != Some("projects")
            || segments.next().and_then(|id| id.parse::<i32>().ok()) != Some(self.project_id)
        {
            return false;
        }
        match segments.next() {
            Some("environments") => self.allows_environment_path(segments),
            // Static uploads stage caller-supplied content for this project;
            // deployment still requires the bound environment's deploy route.
            // No artifact listing, retrieval or other upload namespace is open.
            Some("upload") => segments.next() == Some("static") && segments.next().is_none(),
            Some("trigger-pipeline") => segments.next().is_none(),
            // A project key may register a new sender domain for its own
            // project and verify a domain granted to that project. Granting an
            // existing domain stays under /email-domains, which is refused.
            Some("email-domains") if self.environment_id.is_none() => match segments.next() {
                None => true,
                Some(domain_id) => {
                    domain_id.parse::<i32>().is_ok_and(|id| id > 0)
                        && segments.next() == Some("verify")
                        && segments.next().is_none()
                }
            },
            resource if self.environment_id.is_none() => matches!(
                resource,
                None | Some(
                    "deployments"
                        | "last-deployment"
                        | "deployment-config"
                        | "automatic-deploy"
                        | "containers"
                )
            ),
            _ => false,
        }
    }

    fn allows_environment_path<'a>(&self, mut segments: impl Iterator<Item = &'a str>) -> bool {
        let Some(environment) = segments.next() else {
            return self.environment_id.is_none();
        };
        let Some(environment_id) = environment.parse::<i32>().ok().filter(|id| *id > 0) else {
            return false;
        };
        if !self.allows_environment(self.project_id, environment_id) {
            return false;
        }
        match segments.next() {
            None => true,
            Some("deploy") => match segments.next() {
                Some("image" | "static") => segments.next().is_none(),
                // An upload, and by its `upload_request_id` the deployment it
                // started in this environment, for a client that lost the
                // answer.
                Some("source" | "image-upload") => match segments.next() {
                    None => true,
                    Some(request_id) => !request_id.is_empty() && segments.next().is_none(),
                },
                _ => false,
            },
            // Both project and environment keys use the same reviewed route
            // namespaces. In particular, workflows/credential is never admitted.
            Some("variables" | "domains" | "ip-access" | "resource-limits" | "scaling") => true,
            // The image the environment follows in a registry (ADR-140), and
            // asking for a scan of it: exactly these two routes. What the key
            // may do there is still its permissions' to say: reading needs
            // `deployments:read`, every write `deployments:create`.
            Some("image-source") => match segments.next() {
                None => true,
                Some("sync") => segments.next().is_none(),
                Some(_) => false,
            },
            _ => false,
        }
    }

    pub fn allows_environment(&self, project_id: i32, environment_id: i32) -> bool {
        self.project_id == project_id && self.environment_id.is_none_or(|id| id == environment_id)
    }
}

/// Following and withdrawing approval requests (ADR-136): what a pipeline
/// needs after its deployment was held for a second person. The approval
/// service shows a scoped key only the requests that key made, within its
/// project and environment. Deciding a request and the approval settings
/// stay closed.
fn follows_own_approvals(method: &Method, path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    match (method, segments.as_slice()) {
        (&Method::GET | &Method::HEAD, ["approvals", "requests"]) => true,
        (&Method::GET | &Method::HEAD, ["approvals", "requests", id])
        | (&Method::POST, ["approvals", "requests", id, "cancel"]) => {
            id.parse::<i32>().is_ok_and(|id| id > 0)
        }
        _ => false,
    }
}

fn relative_api_path(path: &str) -> &str {
    path.strip_prefix("/api/")
        .unwrap_or_else(|| path.strip_prefix('/').unwrap_or(path))
}

/// The only requests an agent key (`tkv_`) may make: `POST` to start a
/// session, `POST` to renew one and `DELETE` to end one, of its own bundle
/// (ADR-132). This is an allowlist of method and route checked before any
/// handler runs, so a route that accepts any authenticated caller
/// (`user/me`, `platform/version`) refuses an agent key too, and so does a
/// route added later. `method` is the upper-case HTTP method.
pub fn agent_key_allows(method: &str, path: &str) -> bool {
    let segments: Vec<&str> = relative_api_path(path).split('/').collect();
    match (method, segments.as_slice()) {
        ("POST", ["vault-agent", "sessions"]) => true,
        ("POST", ["vault-agent", "sessions", id, "renew"]) => !id.is_empty(),
        ("DELETE", ["vault-agent", "sessions", id]) => !id.is_empty(),
        _ => false,
    }
}

/// Whether an API key's scope lets it make this request. Shared by both
/// middleware adapters, the extractors and in-process API callers.
pub fn enforce_api_key_request(
    auth: &crate::AuthContext,
    method: &Method,
    path: &str,
) -> Result<(), temps_core::problemdetails::Problem> {
    if let Some(bundle_id) = auth.api_key_bundle() {
        if !agent_key_allows(method.as_str(), path) {
            return Err(temps_core::error_builder::ErrorBuilder::new(
                axum::http::StatusCode::FORBIDDEN,
            )
            .type_("https://temps.sh/probs/api-key-scope-denied")
            .title("API Key Scope Denied")
            .detail(format!(
                "This agent key is confined to the sessions of vault bundle {bundle_id}: \
                 it can only start (POST /api/vault-agent/sessions), renew \
                 (POST /api/vault-agent/sessions/{{id}}/renew) and end \
                 (DELETE /api/vault-agent/sessions/{{id}}) them, not {method} {path}"
            ))
            .build());
        }
        return Ok(());
    }
    if let Some(scope) = auth.api_key_scope() {
        if !scope.allows_request(method, path) {
            return Err(temps_core::error_builder::ErrorBuilder::new(
                axum::http::StatusCode::FORBIDDEN,
            )
            .type_("https://temps.sh/probs/api-key-scope-denied")
            .title("API Key Scope Denied")
            .detail(format!(
                "This API key is confined to project {}{}; {method} /{} is outside that scope",
                scope.project_id,
                scope
                    .environment_id
                    .map(|id| format!(" environment {id}"))
                    .unwrap_or_default(),
                relative_api_path(path)
            ))
            .build());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_key_makes_only_its_three_session_requests() {
        for (method, path) in [
            ("POST", "/api/vault-agent/sessions"),
            ("POST", "/api/vault-agent/sessions/session_abc/renew"),
            ("DELETE", "/api/vault-agent/sessions/session_abc"),
            ("POST", "vault-agent/sessions"),
        ] {
            assert!(agent_key_allows(method, path), "{method} {path}");
        }
        for (method, path) in [
            // Routes any authenticated caller reaches.
            ("GET", "/api/user/me"),
            ("GET", "/api/platform/version"),
            ("GET", "/api/api-keys"),
            ("GET", "/api/vaults"),
            ("GET", "/api/projects/1/deployments"),
            // The session routes, with any other method.
            ("GET", "/api/vault-agent/sessions"),
            ("PUT", "/api/vault-agent/sessions"),
            ("DELETE", "/api/vault-agent/sessions"),
            ("GET", "/api/vault-agent/sessions/session_abc"),
            ("PATCH", "/api/vault-agent/sessions/session_abc"),
            ("POST", "/api/vault-agent/sessions/session_abc"),
            ("GET", "/api/vault-agent/sessions/session_abc/renew"),
            ("DELETE", "/api/vault-agent/sessions/session_abc/renew"),
            ("HEAD", "/api/vault-agent/sessions"),
            ("OPTIONS", "/api/vault-agent/sessions"),
            // Neighbouring and malformed paths.
            ("POST", "/api/vault-agent"),
            ("POST", "/api/vault-agent/sessions/"),
            ("DELETE", "/api/vault-agent/sessions/"),
            ("POST", "/api/vault-agent/sessions//renew"),
            ("POST", "/api/vault-agent/sessions/session_abc/grants"),
            ("POST", "/api/vault-agent/sessions/session_abc/renew/again"),
            ("post", "/api/vault-agent/sessions"),
        ] {
            assert!(!agent_key_allows(method, path), "{method} {path}");
        }
    }

    #[test]
    fn scope_errors_say_what_is_wrong_in_plain_words() {
        let message = |project_id, environment_id| {
            ApiKeyScope::from_ids(project_id, environment_id)
                .expect_err("invalid scope")
                .to_string()
        };
        assert_eq!(
            message(None, Some(1)),
            "environment_id 1 needs project_id: an API key scoped to an environment must also \
             name its project"
        );
        assert_eq!(message(Some(0), None), "project_id 0 must be a positive ID");
        assert_eq!(
            message(Some(1), Some(-1)),
            "project_id 1 and environment_id -1 must both be positive IDs"
        );
        for text in [
            message(None, Some(1)),
            message(Some(0), None),
            message(Some(1), Some(-1)),
        ] {
            assert!(!text.contains("Some(") && !text.contains("None"), "{text}");
        }
    }

    #[test]
    fn malformed_scope_fails_closed() {
        assert_eq!(ApiKeyScope::from_ids(None, None).unwrap(), None);
        for (project, env) in [(None, Some(1)), (Some(0), None), (Some(1), Some(-1))] {
            assert!(ApiKeyScope::from_ids(project, env).is_err());
        }
    }

    #[test]
    fn scoped_keys_follow_and_withdraw_approvals_but_decide_none() {
        for environment_id in [None, Some(9)] {
            let scope = ApiKeyScope {
                project_id: 7,
                environment_id,
            };
            for (method, path) in [
                (Method::GET, "/api/approvals/requests"),
                (Method::GET, "/api/approvals/requests/12"),
                (Method::POST, "/api/approvals/requests/12/cancel"),
            ] {
                assert!(scope.allows_request(&method, path), "{method} {path}");
            }
            for (method, path) in [
                (Method::POST, "/api/approvals/requests/12/approve"),
                (Method::POST, "/api/approvals/requests/12/reject"),
                (Method::GET, "/api/approvals/requests/12/cancel"),
                (Method::POST, "/api/approvals/requests"),
                (Method::DELETE, "/api/approvals/requests/12"),
                (Method::GET, "/api/approvals/requests/settings"),
                (Method::GET, "/api/approvals/requests/"),
                (Method::GET, "/api/approvals/requests/12/anything"),
                (Method::GET, "/api/approvals/settings"),
                (Method::PUT, "/api/approvals/settings"),
                (Method::GET, "/api/approvals/status"),
            ] {
                assert!(!scope.allows_request(&method, path), "{method} {path}");
            }
        }
    }

    #[test]
    fn project_scope_does_not_admit_environment_workflow_credentials() {
        for environment_id in [None, Some(9)] {
            let scope = ApiKeyScope {
                project_id: 7,
                environment_id,
            };
            for suffix in [
                "workflows/credential",
                "workflows/settings",
                "workflows",
                "new-credential-api",
            ] {
                assert!(
                    !scope.allows_request(
                        &Method::GET,
                        &format!("/api/projects/7/environments/9/{suffix}")
                    ),
                    "{suffix}"
                );
            }
        }
    }

    #[test]
    fn scoped_keys_can_use_only_bound_reviewed_upload_deployment_routes() {
        for environment_id in [None, Some(9)] {
            let scope = ApiKeyScope {
                project_id: 7,
                environment_id,
            };
            for suffix in [
                "source",
                "source/attempt",
                "image",
                "static",
                "image-upload",
                "image-upload/attempt",
            ] {
                assert!(
                    scope.allows_request(
                        &Method::GET,
                        &format!("/api/projects/7/environments/9/deploy/{suffix}")
                    ),
                    "{suffix}"
                );
                assert!(!scope.allows_request(
                    &Method::GET,
                    &format!("/api/projects/8/environments/9/deploy/{suffix}")
                ));
                if environment_id.is_some() {
                    assert!(!scope.allows_request(
                        &Method::GET,
                        &format!("/api/projects/7/environments/8/deploy/{suffix}")
                    ));
                }
            }
            for suffix in [
                "credential",
                "new-route",
                "image/extra",
                "source/",
                "source/attempt/extra",
                "image-upload/attempt/extra",
            ] {
                assert!(!scope.allows_request(
                    &Method::GET,
                    &format!("/api/projects/7/environments/9/deploy/{suffix}")
                ));
            }
        }
    }

    #[test]
    fn scoped_keys_reach_the_image_source_of_their_own_environments_only() {
        let routes = ["image-source", "image-source/sync"];
        for environment_id in [None, Some(9)] {
            let scope = ApiKeyScope {
                project_id: 7,
                environment_id,
            };
            for route in routes {
                for method in [Method::GET, Method::PUT, Method::POST, Method::DELETE] {
                    assert!(
                        scope.allows_request(
                            &method,
                            &format!("/api/projects/7/environments/9/{route}")
                        ),
                        "{method} {route} with environment {environment_id:?}"
                    );
                    assert!(
                        !scope.allows_request(
                            &method,
                            &format!("/api/projects/8/environments/9/{route}")
                        ),
                        "another project: {method} {route}"
                    );
                    // A key bound to one environment stays out of its
                    // siblings; a project key reaches each of the project's.
                    assert_eq!(
                        scope.allows_request(
                            &method,
                            &format!("/api/projects/7/environments/8/{route}")
                        ),
                        environment_id.is_none(),
                        "a sibling environment: {method} {route}"
                    );
                }
            }
            // Nothing wider than the two routes.
            for suffix in [
                "image-source/sync/extra",
                "image-source/history",
                "image-sources",
                "image-source-credentials",
            ] {
                assert!(
                    !scope.allows_request(
                        &Method::GET,
                        &format!("/api/projects/7/environments/9/{suffix}")
                    ),
                    "{suffix}"
                );
            }
        }
    }

    #[test]
    fn static_bundle_staging_is_project_bound_and_does_not_open_artifact_access() {
        for environment_id in [None, Some(9)] {
            let scope = ApiKeyScope {
                project_id: 7,
                environment_id,
            };
            assert!(scope.allows_request(&Method::GET, "/api/projects/7/upload/static"));
            for path in [
                "/api/projects/8/upload/static",
                "/api/projects/7/upload/source",
                "/api/projects/7/upload/static/extra",
                "/api/projects/7/static-bundles",
                "/api/projects/7/static-bundles/1",
            ] {
                assert!(!scope.allows_request(&Method::GET, path), "{path}");
            }
            assert!(
                scope.allows_request(&Method::GET, "/api/projects/7/environments/9/deploy/static")
            );
            if environment_id.is_some() {
                assert!(!scope
                    .allows_request(&Method::GET, "/api/projects/7/environments/8/deploy/static"));
            }
        }
    }

    /// Every request `temps drop --project 7` makes with a key of project 7,
    /// and the same ones for another project.
    #[test]
    fn project_keys_drop_source_into_their_own_project_only() {
        let scope = ApiKeyScope {
            project_id: 7,
            environment_id: None,
        };
        assert!(scope.allows_request(&Method::POST, "/api/drop/inspect"));
        for (method, path) in [
            (Method::GET, "projects/7"),
            (Method::GET, "projects/7/environments"),
            (Method::POST, "projects/7/environments/9/deploy/source"),
            (
                Method::GET,
                "projects/7/environments/9/deploy/source/attempt",
            ),
            (Method::POST, "projects/7/upload/static"),
            (Method::POST, "projects/7/environments/9/deploy/static"),
            (Method::GET, "projects/7/deployments/42"),
        ] {
            assert!(
                scope.allows_request(&method, &format!("/api/{path}")),
                "{method} {path}"
            );
            let other = path.replace("projects/7", "projects/8");
            assert!(
                !scope.allows_request(&method, &format!("/api/{other}")),
                "{method} {other}"
            );
        }
        for (method, path) in [
            // A bare `drop` creates a project, and looking one up by name
            // would say whether another project has that name.
            (Method::POST, "projects"),
            (Method::GET, "projects/by-slug/web"),
            // Build settings stay as they are.
            (Method::POST, "projects/7/settings"),
        ] {
            assert!(
                !scope.allows_request(&method, &format!("/api/{path}")),
                "{method} {path}"
            );
        }
    }

    #[test]
    fn archive_inspection_is_one_exact_request_for_project_keys() {
        let scope = |environment_id| ApiKeyScope {
            project_id: 7,
            environment_id,
        };
        for (method, path) in [
            (Method::GET, "/api/drop/inspect"),
            (Method::HEAD, "/api/drop/inspect"),
            (Method::PUT, "/api/drop/inspect"),
            (Method::DELETE, "/api/drop/inspect"),
            (Method::POST, "/api/drop"),
            (Method::POST, "/api/drop/inspect/"),
            (Method::POST, "/api/drop/inspect/extra"),
            (Method::POST, "/api/drop/other"),
            (Method::POST, "/api/projects/7/drop/inspect"),
        ] {
            assert!(
                !scope(None).allows_request(&method, path),
                "{method} {path}"
            );
        }
        assert!(!scope(Some(9)).allows_request(&Method::POST, "/api/drop/inspect"));
    }

    #[test]
    fn scoped_cli_login_can_read_own_identity_without_account_management() {
        for environment_id in [None, Some(9)] {
            let scope = ApiKeyScope {
                project_id: 7,
                environment_id,
            };
            assert!(scope.allows_request(&Method::GET, "/api/user/me"));
            assert!(scope.allows_request(&Method::GET, "/user/me"));
            for path in [
                "/users",
                "/user/8",
                "/user/me/password",
                "/api-keys",
                "/api/settings",
            ] {
                assert!(!scope.allows_request(&Method::GET, path));
            }
        }
    }

    /// A scoped key may read the server's version, and only that: the
    /// neighbouring platform routes stay refused.
    #[test]
    fn scoped_keys_can_read_the_server_version_only() {
        for environment_id in [None, Some(9)] {
            let scope = ApiKeyScope {
                project_id: 7,
                environment_id,
            };
            assert!(scope.allows_request(&Method::GET, "/api/platform/version"));
            assert!(scope.allows_request(&Method::GET, "/platform/version"));
            for path in [
                "/platform/features",
                "/platform/version/extra",
                "/platform/access-info",
                "/platform/public-ip",
            ] {
                assert!(!scope.allows_request(&Method::GET, path), "{path}");
            }
        }
    }

    #[test]
    fn project_keys_refuse_other_projects_and_instance_routes() {
        let scope = ApiKeyScope {
            project_id: 7,
            environment_id: None,
        };
        for path in [
            "/projects/7",
            "/api/projects/7/deployments",
            "/projects/7/trigger-pipeline",
        ] {
            assert!(scope.allows_request(&Method::GET, path), "{path}");
        }
        for path in [
            "/projects/8",
            "/projects/70/deployments",
            "/deployments/7",
            "/api-keys",
            "/api/settings",
            "/users",
            "/projects",
            "/projects/invalid",
            "/projects/7/ai/chat",
            "/projects/7/new-unreviewed-feature",
        ] {
            assert!(!scope.allows_request(&Method::GET, path), "{path}");
        }
    }

    #[test]
    fn project_keys_can_register_and_verify_only_their_own_sender_domains() {
        let scope = ApiKeyScope {
            project_id: 7,
            environment_id: None,
        };
        for path in [
            "/api/projects/7/email-domains",
            "/projects/7/email-domains",
            "/api/projects/7/email-domains/12/verify",
        ] {
            assert!(scope.allows_request(&Method::GET, path), "{path}");
        }
        for path in [
            "/api/projects/8/email-domains",
            "/api/projects/8/email-domains/12/verify",
            "/api/projects/7/email-domains/",
            "/api/projects/7/email-domains/12",
            "/api/projects/7/email-domains/12/projects/7",
            "/api/projects/7/email-domains/12/setup-dns",
            "/api/projects/7/email-domains/12/verify/extra",
            "/api/projects/7/email-domains/0/verify",
            "/api/projects/7/email-domains/-1/verify",
            "/api/projects/7/email-domains/import",
            "/api/email-domains",
            "/api/email-domains/12/verify",
            "/api/email-domains/12/projects/7",
            "/api/email-providers",
        ] {
            assert!(!scope.allows_request(&Method::GET, path), "{path}");
        }
    }

    #[test]
    fn environment_keys_cannot_register_or_verify_sender_domains() {
        let scope = ApiKeyScope {
            project_id: 7,
            environment_id: Some(9),
        };
        for path in [
            "/api/projects/7/email-domains",
            "/api/projects/7/email-domains/12/verify",
        ] {
            assert!(!scope.allows_request(&Method::GET, path), "{path}");
        }
    }

    #[test]
    fn environment_keys_cannot_read_or_mutate_sibling_environments() {
        let scope = ApiKeyScope {
            project_id: 7,
            environment_id: Some(9),
        };
        assert!(scope.allows_request(&Method::GET, "/api/projects/7/environments/9/variables"));
        assert!(scope.allows_request(&Method::GET, "/projects/7/trigger-pipeline"));
        // Its own environment's image source, which is why the CLI takes that
        // environment by ID: the list a name is looked up in is refused below,
        // and so is the project lookup by slug.
        assert!(scope.allows_request(&Method::GET, "/api/projects/7/environments/9/image-source"));
        assert!(!scope.allows_request(&Method::GET, "/api/projects/by-slug/web"));
        for path in [
            "/projects/7",
            "/projects/7/deployments",
            "/projects/7/last-deployment",
            "/projects/7/environments",
            "/projects/7/environments/8",
            "/projects/8/environments/9",
            "/projects/7/trigger-pipeline/extra",
        ] {
            assert!(!scope.allows_request(&Method::GET, path), "{path}");
        }
        assert!(scope.allows_environment(7, 9));
        assert!(!scope.allows_environment(7, 8));
        assert!(!scope.allows_environment(8, 9));
    }

    const WRITES: [Method; 4] = [Method::POST, Method::PUT, Method::PATCH, Method::DELETE];

    /// Each admitted read route, with 7 for the scope's project and IDs that
    /// belong to no project.
    fn own_project_reads() -> Vec<String> {
        PROJECT_READ_ROUTES
            .iter()
            .map(|route| {
                format!(
                    "/api/{}",
                    route.replace("{project}", "7").replace("{id}", "42")
                )
            })
            .collect()
    }

    #[test]
    fn project_keys_read_their_projects_errors_telemetry_and_monitors() {
        let scope = ApiKeyScope {
            project_id: 7,
            environment_id: None,
        };
        for path in own_project_reads() {
            assert!(scope.allows_request(&Method::GET, &path), "{path}");
            assert!(scope.allows_request(&Method::HEAD, &path), "{path}");
            for method in WRITES {
                assert!(!scope.allows_request(&method, &path), "{method} {path}");
            }
            if path.contains("/7") {
                let other = path.replace("/7", "/8");
                assert!(!scope.allows_request(&Method::GET, &other), "{other}");
            }
        }
        for path in [
            "/api/projects/7/error-groups",
            "/api/projects/7/error-groups/3/events/0123abcd",
            "/api/otel/logs",
            "/api/otel/traces/7/4bf92f3577b34da6a3ce929d0e0e4736",
            "/api/projects/7/cron-monitors/3/runs",
            "/api/monitors/3/uptime",
        ] {
            assert!(scope.allows_request(&Method::GET, path), "{path}");
        }
    }

    #[test]
    fn project_keys_cannot_read_across_projects_or_beyond_the_reviewed_routes() {
        let scope = ApiKeyScope {
            project_id: 7,
            environment_id: None,
        };
        for path in [
            "/api/error-groups",
            "/api/otel/global/spans",
            "/api/otel/global/trace-summaries",
            "/api/otel/global/traces/abc",
            "/api/otel/traces/cross-project/abc",
            "/api/otel/span-stats",
            "/api/otel/trace-summaries",
            "/api/otel/insights/7",
            "/api/otel/health/7",
            "/api/otel/dashboards",
            "/api/otel/alerts",
            "/api/otel/traces/8/abc",
            "/api/otel/metric-names/8",
            "/api/monitors-health/projects",
            "/api/projects/7/error-groups/3/assignee",
            "/api/projects/7/error-groups/3/fingerprints",
            "/api/projects/7/error-groups/3/issues",
            "/api/projects/7/error-groups/3/events/4/attachments",
            "/api/projects/7/error-attachments/3/content",
            "/api/projects/7/monitors/targets",
            "/api/projects/7/monitors/probe-locations",
            "/api/incidents/3/updates/4",
            "/api/status-pages",
            "/api/projects/7/error-groups/",
            "/api/projects/7/error-groups//events",
            "/api/monitors/",
            "/api/projects/7/cron-monitors/3/runs/extra",
        ] {
            assert!(!scope.allows_request(&Method::GET, path), "{path}");
        }
        for method in WRITES {
            assert!(!scope.allows_request(&method, "/api/otel/v1/logs"));
            assert!(!scope.allows_request(&method, "/api/incidents/3/status"));
        }
    }

    /// How a deployment is going, on exactly three routes, and nothing else
    /// about it. Whether the deployment is the key's own is the handler's
    /// query to say, which the source scan below checks.
    #[test]
    fn environment_keys_read_a_deployment_its_jobs_and_their_logs_only() {
        let scope = ApiKeyScope {
            project_id: 7,
            environment_id: Some(9),
        };
        let admitted = [
            "/api/projects/7/deployments/42",
            "/api/projects/7/deployments/42/jobs",
            "/api/projects/7/deployments/42/jobs/build_image/logs",
        ];
        for path in admitted {
            assert!(scope.allows_request(&Method::GET, path), "{path}");
            assert!(scope.allows_request(&Method::HEAD, path), "{path}");
            for method in WRITES.into_iter().chain([Method::OPTIONS]) {
                assert!(!scope.allows_request(&method, path), "{method} {path}");
            }
            let other = path.replace("/7/", "/8/");
            assert!(!scope.allows_request(&Method::GET, &other), "{other}");
        }
        for path in [
            // The lists of the project's deployments.
            "/api/projects/7/deployments",
            "/api/projects/7/deployments/",
            "/api/projects/7/last-deployment",
            "/api/deployments/latest-media",
            "/api/deployments/activity-graph",
            // Everything else below one deployment.
            "/api/projects/7/deployments/42/",
            "/api/projects/7/deployments/42/cancel",
            "/api/projects/7/deployments/42/rollback",
            "/api/projects/7/deployments/42/promote",
            "/api/projects/7/deployments/42/pause",
            "/api/projects/7/deployments/42/resume",
            "/api/projects/7/deployments/42/teardown",
            "/api/projects/7/deployments/42/container-logs",
            "/api/projects/7/deployments/42/container-logs/3",
            "/api/projects/7/deployments/42/jobs/",
            "/api/projects/7/deployments/42/jobs/build_image",
            "/api/projects/7/deployments/42/jobs//logs",
            "/api/projects/7/deployments/42/jobs/build_image/logs/",
            "/api/projects/7/deployments/42/jobs/build_image/logs/tail",
            "/api/projects/7/deployments/42/jobs/build_image/failure-report",
            "/api/projects/7/deployments/42/new-unreviewed-feature",
            "/api/projects/7/deployments//jobs",
            "/api/deployments/42",
        ] {
            for method in WRITES.into_iter().chain([Method::GET, Method::HEAD]) {
                assert!(!scope.allows_request(&method, path), "{method} {path}");
            }
        }
    }

    /// No route exists under these two names, so neither kind of key has a
    /// blanket permission for whatever is added there.
    #[test]
    fn unregistered_environment_namespaces_are_refused() {
        for environment_id in [None, Some(9)] {
            let scope = ApiKeyScope {
                project_id: 7,
                environment_id,
            };
            for path in [
                "/api/projects/7/environments/9/deployments",
                "/api/projects/7/environments/9/deployments/42",
                "/api/projects/7/environments/9/logs",
                "/api/projects/7/environments/9/logs/tail",
            ] {
                for method in WRITES.into_iter().chain([Method::GET]) {
                    assert!(!scope.allows_request(&method, path), "{method} {path}");
                }
            }
        }
    }

    #[test]
    fn environment_keys_cannot_use_the_project_read_routes() {
        let scope = ApiKeyScope {
            project_id: 7,
            environment_id: Some(9),
        };
        for path in own_project_reads() {
            assert!(!scope.allows_request(&Method::GET, &path), "{path}");
        }
    }

    #[test]
    fn a_refused_request_names_its_method_and_path() {
        let user = temps_entities::users::Model {
            id: 1,
            name: "Test".into(),
            email: "test@example.com".into(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let auth = crate::AuthContext::new_api_key(user, None, None, "key".into(), 1)
            .with_api_key_scope(Some(ApiKeyScope {
                project_id: 7,
                environment_id: None,
            }));
        assert!(enforce_api_key_request(&auth, &Method::GET, "/api/otel/logs").is_ok());
        let problem =
            enforce_api_key_request(&auth, &Method::PATCH, "/api/projects/7/error-groups/3")
                .expect_err("writes are outside a key scope");
        assert_eq!(
            problem.body["detail"].as_str(),
            Some(
                "This API key is confined to project 7; PATCH /projects/7/error-groups/3 is \
                 outside that scope"
            )
        );
    }

    /// A route is admitted for scoped keys only because its handler confines
    /// the read to the key's project, and for an environment key also to its
    /// environment.
    #[test]
    fn every_admitted_read_route_is_confined_by_its_handler() {
        // Split so the companion-guard scan does not count this file.
        let project_guard = concat!("project_scope_guard", "!(");
        assert_handlers_confine(None, &[project_guard]);
        // The lookup itself takes the environment; reading it for anything
        // else in the handler does not confine the query.
        let lookup = "(project_id, deployment_id, auth.api_key_environment())";
        assert_handlers_confine(Some(7), &[project_guard, lookup]);
    }

    /// Finds every `.route(..)` registration in the workspace whose `GET`
    /// path the read rule admits for a key of project 7 (every placeholder
    /// set to 7, so a project in any position matches) and checks that its
    /// handler contains each of `required`. It also fails when an admitted
    /// route no longer matches any registration.
    fn assert_handlers_confine(environment_id: Option<i32>, required: &[&str]) {
        let crates_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates directory");
        let scope = ApiKeyScope {
            project_id: 7,
            environment_id,
        };
        let mut matched = std::collections::BTreeSet::new();
        let mut violations = Vec::new();
        for entry in walkdir::WalkDir::new(crates_dir)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "rs"))
            .filter(|entry| {
                !entry
                    .path()
                    .components()
                    .any(|part| part.as_os_str() == "target")
            })
        {
            let file = entry.path();
            let Ok(source) = std::fs::read_to_string(file) else {
                continue;
            };
            for (template, handler) in get_routes(&source) {
                let path = placeholders_to(&template, "7");
                let path = path.trim_start_matches('/');
                if !scope.allows_read(path) {
                    continue;
                }
                matched.extend(
                    scope
                        .read_routes()
                        .iter()
                        .filter(|route| scope.allows_read_route(route, path))
                        .copied(),
                );
                let Some(body) = handler_body(file, &handler) else {
                    violations.push(format!(
                        "{}: GET {template} -> {handler} not found",
                        file.display()
                    ));
                    continue;
                };
                for call in required {
                    if !body.contains(call) {
                        violations.push(format!(
                            "{}: GET {template} -> {handler} has no {call}",
                            file.display()
                        ));
                    }
                }
            }
        }
        assert!(violations.is_empty(), "{}", violations.join("\n"));
        let unmatched: Vec<_> = scope
            .read_routes()
            .iter()
            .filter(|route| !matched.contains(*route))
            .collect();
        assert!(
            unmatched.is_empty(),
            "admitted routes with no GET registration: {unmatched:?}"
        );
    }

    fn placeholders_to(template: &str, value: &str) -> String {
        let mut out = String::new();
        let mut rest = template;
        while let Some(start) = rest.find('{') {
            out.push_str(&rest[..start]);
            out.push_str(value);
            rest = rest[start..]
                .find('}')
                .map_or("", |end| &rest[start + end + 1..]);
        }
        out.push_str(rest);
        out
    }

    /// `(path template, GET handler name)` of each `.route("..", ..get(h)..)`.
    fn get_routes(source: &str) -> Vec<(String, String)> {
        let mut routes = Vec::new();
        let mut rest = source;
        while let Some(start) = rest.find(".route(") {
            rest = &rest[start + ".route(".len()..];
            let mut depth = 1;
            let end = rest
                .char_indices()
                .find(|(_, c)| {
                    match c {
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        _ => {}
                    }
                    depth == 0
                })
                .map_or(rest.len(), |(index, _)| index);
            let call = &rest[..end];
            let Some(template) = call
                .trim_start()
                .strip_prefix('"')
                .and_then(|text| text.split('"').next())
            else {
                continue;
            };
            let mut methods = call;
            while let Some(get) = methods.find("get(") {
                let preceded_by_ident = methods[..get]
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_');
                methods = &methods[get + "get(".len()..];
                if preceded_by_ident {
                    continue;
                }
                let handler: String = methods
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == ':')
                    .collect();
                let handler = handler.trim_end_matches(':');
                routes.push((template.to_string(), handler.to_string()));
            }
        }
        routes
    }

    /// Body of `fn name` in the registering file, or in the sibling module
    /// the handler path names (`query_handler::query_logs`).
    fn handler_body(file: &std::path::Path, handler: &str) -> Option<String> {
        let mut parts: Vec<&str> = handler.split("::").collect();
        let name = parts.pop()?;
        let source = match parts.last() {
            Some(module) => {
                let directory = file.parent()?;
                std::fs::read_to_string(directory.join(format!("{module}.rs")))
                    .or_else(|_| std::fs::read_to_string(directory.join(module).join("mod.rs")))
                    .ok()?
            }
            None => std::fs::read_to_string(file).ok()?,
        };
        let start = [format!("fn {name}("), format!("fn {name}<")]
            .iter()
            .filter_map(|signature| source.find(signature.as_str()))
            .min()?;
        let body = &source[start..];
        let end = body.find("\n}\n").map_or(body.len(), |end| end + 2);
        Some(body[..end].to_string())
    }
}
