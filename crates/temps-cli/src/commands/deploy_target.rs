// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The project and the environment `temps deploy` deploys to.
//!
//! The API token may be limited to one environment. Such a token can start a
//! deployment there, but it may read neither the project nor the project's
//! list of environments, so nothing it names can be looked up. A numeric ID
//! needs no lookup: when the API refuses one (403), the ID is used as given
//! and the deploy request itself says whether the token may use it.
//!
//! `--project` and `--environment` take a name first, and a name can be all
//! digits. So their value is used as an ID unseen only when the token's scope
//! refused the lookup: such a token reaches one project, or one environment,
//! so the ID is that one or the API refuses it. For any other refusal,
//! `--environment-id` says which environment is meant.

use serde::Deserialize;

use super::api_url::management_api_url;

#[derive(Debug, Deserialize)]
pub(crate) struct ProjectResponse {
    pub id: i32,
    pub slug: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct EnvironmentResponse {
    pub id: i32,
    pub name: String,
}

/// The title of the API's answer to a request outside an API key's scope.
const SCOPE_DENIED: &str = "API Key Scope Denied";

/// What a refused lookup by name has to say besides the refusal.
const PASS_IDS: &str = "Pass the numeric IDs with --project and --environment-id instead: an API key limited to one project or environment may not look them up by name";

/// Longest part of an answer's explanation that is shown.
const REASON_CHARS: usize = 400;

#[derive(Deserialize)]
struct Problem {
    title: Option<String>,
    detail: String,
}

/// Why the API refused a request: a Problem's `detail`, or the start of a
/// body that is not one.
pub(crate) fn refusal_reason(body: &str) -> String {
    match serde_json::from_str::<Problem>(body) {
        Ok(problem) => {
            let detail: String = problem.detail.chars().take(REASON_CHARS).collect();
            if problem.title.as_deref() == Some(SCOPE_DENIED) {
                format!("the API key's scope does not allow it ({detail})")
            } else {
                detail
            }
        }
        Err(_) => body.chars().take(REASON_CHARS).collect(),
    }
}

/// An ID, where a name could stand too.
fn numeric_id(value: &str) -> Option<i32> {
    value.parse::<i32>().ok().filter(|id| *id > 0)
}

/// An answer that is not the resource asked for.
struct Refused {
    status: reqwest::StatusCode,
    body: String,
}

impl Refused {
    /// Whether the token's scope refused the request, not a permission it
    /// lacks.
    fn by_scope(&self) -> bool {
        self.status == reqwest::StatusCode::FORBIDDEN
            && serde_json::from_str::<Problem>(&self.body)
                .is_ok_and(|problem| problem.title.as_deref() == Some(SCOPE_DENIED))
    }
}

/// `GET path`: the parsed resource, or the status and body of any other
/// answer.
async fn read<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    path: &str,
    what: &str,
) -> anyhow::Result<Result<T, Refused>> {
    let response = client
        .get(management_api_url(api_url, path))
        .header("Authorization", format!("Bearer {api_token}"))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to fetch {what}: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Ok(Err(Refused { status, body }));
    }
    response
        .json()
        .await
        .map(Ok)
        .map_err(|e| anyhow::anyhow!("Failed to parse {what} response: {e}"))
}

/// The project `--project` names: a slug, or a numeric ID.
pub(crate) async fn find_project(
    client: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    project: &str,
) -> anyhow::Result<ProjectResponse> {
    // Try to get project by slug first
    let by_slug = format!("/projects/by-slug/{project}");
    let mut refused = match read(client, api_url, api_token, &by_slug, "project").await? {
        Ok(found) => return Ok(found),
        Err(refused) => refused,
    };

    // Try as project ID if slug lookup failed
    if let Some(id) = numeric_id(project) {
        let confined = refused.by_scope();
        let by_id = format!("/projects/{id}");
        refused = match read(client, api_url, api_token, &by_id, "project").await? {
            Ok(found) => return Ok(found),
            Err(refused)
                if refused.status == reqwest::StatusCode::FORBIDDEN
                    && (confined || refused.by_scope()) =>
            {
                return Ok(ProjectResponse {
                    id,
                    slug: project.to_string(),
                });
            }
            Err(refused) => refused,
        };
    }

    let Refused { status, body } = refused;
    Err(match status {
        reqwest::StatusCode::NOT_FOUND => anyhow::anyhow!("Project '{project}' not found"),
        reqwest::StatusCode::FORBIDDEN if numeric_id(project).is_none() => anyhow::anyhow!(
            "Could not look up project '{project}' by name: {}. {PASS_IDS}",
            refusal_reason(&body)
        ),
        _ => anyhow::anyhow!(
            "Looking up project '{project}' failed with status {status}: {}",
            refusal_reason(&body)
        ),
    })
}

/// How to print the environment that was asked for.
pub(crate) fn environment_label(environment: &str, environment_id: Option<i32>) -> String {
    environment_id.map_or_else(|| environment.to_string(), |id| format!("environment {id}"))
}

/// The environment of the project `--environment-id` names, or else
/// `--environment`: a name, or a numeric ID.
pub(crate) async fn find_environment(
    client: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    project_id: i32,
    environment: &str,
    environment_id: Option<i32>,
) -> anyhow::Result<EnvironmentResponse> {
    if let Some(id) = environment_id {
        return Ok(EnvironmentResponse {
            id,
            name: environment_label(environment, Some(id)),
        });
    }
    let list = format!("/projects/{project_id}/environments");
    let id = numeric_id(environment);
    match read::<Vec<EnvironmentResponse>>(client, api_url, api_token, &list, "environments")
        .await?
    {
        Ok(environments) => {
            let position = environments
                .iter()
                .position(|e| e.name.eq_ignore_ascii_case(environment))
                .or_else(|| environments.iter().position(|e| Some(e.id) == id));
            position
                .and_then(|index| environments.into_iter().nth(index))
                .ok_or_else(|| {
                    anyhow::anyhow!("Environment '{environment}' not found in project {project_id}")
                })
        }
        Err(refused) => match id {
            Some(id) if refused.by_scope() => Ok(EnvironmentResponse {
                id,
                name: environment.to_string(),
            }),
            _ if refused.status == reqwest::StatusCode::FORBIDDEN => Err(anyhow::anyhow!(
                "Could not look up environment '{environment}' by name: {}. {PASS_IDS}",
                refusal_reason(&refused.body)
            )),
            _ => Err(anyhow::anyhow!(
                "Failed to fetch environments for project {project_id} (status {}): {}",
                refused.status,
                refusal_reason(&refused.body)
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;

    async fn serve(router: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a local port");
        let addr = listener.local_addr().expect("local address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{addr}")
    }

    async fn out_of_scope() -> impl IntoResponse {
        (
            StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({
                "title": "API Key Scope Denied",
                "detail": "This API key is confined to project 7 environment 9",
            })),
        )
    }

    /// The API as a key confined to environment 9 of project 7 sees it.
    async fn confined() -> String {
        serve(axum::Router::new().fallback(out_of_scope)).await
    }

    /// The API as a key of the whole project 7 sees it.
    async fn visible() -> String {
        serve(
            axum::Router::new()
                .route(
                    "/api/projects/7",
                    get(|| async { axum::Json(serde_json::json!({"id": 7, "slug": "web"})) }),
                )
                .route(
                    "/api/projects/by-slug/web",
                    get(|| async { axum::Json(serde_json::json!({"id": 7, "slug": "web"})) }),
                )
                .route(
                    "/api/projects/7/environments",
                    get(|| async {
                        axum::Json(serde_json::json!([
                            {"id": 8, "name": "production"},
                            {"id": 9, "name": "Staging"},
                            {"id": 10, "name": "9"},
                        ]))
                    }),
                ),
        )
        .await
    }

    /// The scope is named only when it is what refused the request, and an
    /// explanation is cut, whether it comes in a Problem or not.
    #[test]
    fn a_refusal_gives_the_reason_the_api_gave() {
        let long = "x".repeat(REASON_CHARS + 1);
        let cut = "x".repeat(REASON_CHARS);
        let problem = |title: &str, detail: &str| {
            serde_json::json!({"title": title, "detail": detail}).to_string()
        };
        for (body, reason) in [
            (
                problem(SCOPE_DENIED, "confined to project 7"),
                "the API key's scope does not allow it (confined to project 7)".to_string(),
            ),
            (
                problem("Insufficient Permissions", "requires projects:read"),
                "requires projects:read".to_string(),
            ),
            (problem("Bad Gateway", &long), cut.clone()),
            (long.clone(), cut.clone()),
        ] {
            assert_eq!(refusal_reason(&body), reason);
        }
    }

    #[test]
    fn only_a_positive_whole_number_is_an_id() {
        assert_eq!(numeric_id("7"), Some(7));
        for name in ["0", "-7", "7a", "0x7", "web", "99999999999"] {
            assert_eq!(numeric_id(name), None, "{name}");
        }
    }

    #[tokio::test]
    async fn an_id_is_used_as_given_when_its_lookup_is_refused() {
        let api = confined().await;
        let client = reqwest::Client::new();
        let project = find_project(&client, &api, "tk", "7").await.expect("ID 7");
        assert_eq!((project.id, project.slug.as_str()), (7, "7"));
        let environment = find_environment(&client, &api, "tk", 7, "9", None)
            .await
            .expect("ID 9");
        assert_eq!((environment.id, environment.name.as_str()), (9, "9"));
    }

    #[tokio::test]
    async fn a_refused_name_says_the_scope_refused_it_and_what_to_pass() {
        let api = confined().await;
        let client = reqwest::Client::new();
        let project = find_project(&client, &api, "tk", "web")
            .await
            .expect_err("a slug cannot be looked up");
        let environment = find_environment(&client, &api, "tk", 7, "production", None)
            .await
            .expect_err("a name cannot be looked up");
        for (error, name) in [(project, "project 'web'"), (environment, "'production'")] {
            let message = error.to_string();
            assert!(message.contains(name), "{message}");
            assert!(
                message.contains("the API key's scope does not allow it")
                    && message.contains("confined to project 7 environment 9")
                    && message.contains("numeric IDs with --project and --environment-id"),
                "{message}"
            );
            assert!(!message.contains("not found"), "{message}");
        }
    }

    #[tokio::test]
    async fn readable_lookups_find_names_and_ids_as_before() {
        let api = visible().await;
        let client = reqwest::Client::new();
        for named in ["web", "7"] {
            let project = find_project(&client, &api, "tk", named).await.expect(named);
            assert_eq!((project.id, project.slug.as_str()), (7, "web"));
        }
        // A name wins over an ID with the same digits.
        for (named, id) in [("staging", 9), ("8", 8), ("9", 10)] {
            let environment = find_environment(&client, &api, "tk", 7, named, None)
                .await
                .expect(named);
            assert_eq!(environment.id, id, "{named}");
        }
        for (error, expected) in [
            (
                find_project(&client, &api, "tk", "shop").await.map(|_| ()),
                "Project 'shop' not found",
            ),
            (
                find_project(&client, &api, "tk", "12").await.map(|_| ()),
                "Project '12' not found",
            ),
            (
                find_environment(&client, &api, "tk", 7, "11", None)
                    .await
                    .map(|_| ()),
                "Environment '11' not found in project 7",
            ),
        ] {
            assert_eq!(error.expect_err(expected).to_string(), expected);
        }
    }

    #[tokio::test]
    async fn another_failure_is_reported_as_what_it_is() {
        let api = serve(
            axum::Router::new().fallback(|| async { (StatusCode::UNAUTHORIZED, "expired key") }),
        )
        .await;
        let client = reqwest::Client::new();
        let project = find_project(&client, &api, "tk", "7")
            .await
            .expect_err("a 401 is not an ID to use as given")
            .to_string();
        let environment = find_environment(&client, &api, "tk", 7, "9", None)
            .await
            .expect_err("a 401 is not an ID to use as given")
            .to_string();
        for message in [project, environment] {
            assert!(
                message.contains("401") && message.contains("expired key"),
                "{message}"
            );
            assert!(!message.contains("not found"), "{message}");
        }
    }

    /// A key that only lacks a permission can reach every environment, and
    /// one of them can be named "9" with another ID: nothing is guessed.
    #[tokio::test]
    async fn digits_are_no_id_when_a_permission_is_what_is_missing() {
        let api = serve(axum::Router::new().fallback(|| async {
            let problem = serde_json::json!({
                "title": "Insufficient Permissions",
                "detail": "This operation requires environments:read",
            });
            (StatusCode::FORBIDDEN, axum::Json(problem))
        }))
        .await;
        let client = reqwest::Client::new();
        let project = find_project(&client, &api, "tk", "7")
            .await
            .expect_err("the ID could be a slug")
            .to_string();
        assert!(
            project.contains("requires environments:read") && !project.contains("not found"),
            "{project}"
        );
        let environment = find_environment(&client, &api, "tk", 7, "9", None)
            .await
            .expect_err("the ID could be a name")
            .to_string();
        assert!(environment.contains("--environment-id"), "{environment}");
        for message in [&project, &environment] {
            assert!(!message.contains("scope does not allow"), "{message}");
        }
        // Said to be an ID, it is one.
        let environment = find_environment(&client, &api, "tk", 7, "production", Some(9))
            .await
            .expect("--environment-id 9");
        assert_eq!(environment.id, 9);
    }
}
