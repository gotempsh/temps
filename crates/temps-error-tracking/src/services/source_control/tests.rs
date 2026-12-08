// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Issues, suspect commits and ownership rules (ADR 111, D5): pure helpers,
//! then the service against a real database and a fake repository.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use super::*;
use async_trait::async_trait;
use temps_core::source_control::{IssueState, RepositoryIssue};

pub(crate) fn github() -> ProjectRepository {
    ProjectRepository {
        provider: "github".into(),
        repository: "acme/shop".into(),
        web_url: "https://github.com/acme/shop".into(),
        default_branch: "main".into(),
    }
}

#[test]
fn issue_urls_of_the_projects_repository_are_recognised() {
    let gh = github();
    assert_eq!(
        issue_number_in(&gh, "https://github.com/acme/shop/issues/12"),
        Some(12)
    );
    assert_eq!(
        issue_number_in(&gh, "https://github.com/acme/shop/issues/12#issuecomment-1"),
        Some(12)
    );
    assert_eq!(
        issue_number_in(&gh, "https://github.com/acme/shop/pull/12"),
        None
    );
    assert_eq!(
        issue_number_in(&gh, "https://github.com/acme/shopx/issues/12"),
        None
    );
    let gl = ProjectRepository {
        provider: "gitlab".into(),
        web_url: "https://git.example.test/acme/shop".into(),
        ..github()
    };
    assert_eq!(
        issue_number_in(&gl, "https://git.example.test/acme/shop/-/issues/3"),
        Some(3)
    );
    assert_eq!(
        issue_number_in(&gl, "https://git.example.test/acme/shop/issues/3"),
        None
    );
}

#[test]
fn pasted_urls_must_be_http_without_credentials() {
    assert!(validate_issue_url("https://tracker.example.test/browse/SHOP-12").is_ok());
    for bad in [
        "",
        "ftp://tracker.example.test/1",
        "javascript:alert(1)",
        "https://user:secret@tracker.example.test/1",
        "not a url",
    ] {
        assert!(validate_issue_url(bad).is_err(), "{bad}");
    }
    assert!(validate_issue_url(&format!("https://x.test/{}", "a".repeat(MAX_URL_CHARS))).is_err());
}

#[test]
fn an_issue_body_has_the_error_its_frames_and_a_link_but_nothing_else() {
    let source = IssueSource {
        group_id: 42,
        title: "TypeError: total is undefined".into(),
        error_type: "TypeError".into(),
        message: Some("total is *undefined*".into()),
        total_count: 7,
        first_seen: Utc::now(),
        last_seen: Utc::now(),
        frames: vec![frames::AppFrame {
            filename: "src/cart.ts".into(),
            function: Some("sum`up".into()),
            lineno: Some(41),
            in_app: true,
        }],
        source_root: None,
        console_url: Some("https://temps.example.test/projects/shop/errors/42".into()),
        short_id: None,
    };
    let body = issue_body(&source);
    assert!(
        body.starts_with("**TypeError**: total is \\*undefined\\*"),
        "{body}"
    );
    assert!(body.contains("- Events: 7"), "{body}");
    assert!(body.contains("`src/cart.ts:41` in `sum'up`"), "{body}");
    assert!(
        body.contains(
            "[Error group 42 in Temps](https://temps.example.test/projects/shop/errors/42)"
        ),
        "{body}"
    );
    assert!(!body.contains("Fixes"), "no short ID, no hint: {body}");

    // With a short ID the link names it, and the body says how a commit
    // resolves the group.
    let body = issue_body(&IssueSource {
        short_id: Some("SHOP-12".into()),
        ..source
    });
    assert!(
        body.contains("[SHOP-12 in Temps](https://temps.example.test/projects/shop/errors/42)"),
        "{body}"
    );
    assert!(body.contains("`Fixes SHOP-12`"), "{body}");
}

#[test]
fn an_issue_body_lists_frames_by_repository_path_and_leaves_out_the_rest() {
    let frame = |filename: &str, lineno: i64| frames::AppFrame {
        filename: filename.into(),
        function: None,
        lineno: Some(lineno),
        in_app: true,
    };
    let source = IssueSource {
        group_id: 42,
        title: "TypeError".into(),
        error_type: "TypeError".into(),
        message: None,
        total_count: 1,
        first_seen: Utc::now(),
        last_seen: Utc::now(),
        frames: vec![
            frame("https://shop.example.test/static/app.js?session=a1b2c3", 1),
            frame("webpack:///./src/cart.ts", 41),
            frame("<anonymous>", 2),
        ],
        source_root: Some("apps/web".into()),
        console_url: None,
        short_id: None,
    };
    let body = issue_body(&source);
    assert!(body.contains("`apps/web/src/cart.ts:41`"), "{body}");
    assert!(!body.contains("shop.example.test"), "{body}");
    assert!(!body.contains("session="), "{body}");
    assert!(!body.contains("anonymous"), "{body}");

    // No frame in the repository: no stack section at all.
    let body = issue_body(&IssueSource {
        frames: vec![frame(
            "https://shop.example.test/static/app.js?session=a1b2c3",
            1,
        )],
        ..source
    });
    assert!(!body.contains("Stack"), "{body}");
    assert!(!body.contains("session="), "{body}");
}

/// A repository in memory.
#[derive(Default)]
pub(crate) struct FakeRepository {
    pub repository: Mutex<Option<ProjectRepository>>,
    pub opened: Mutex<Vec<(String, String)>>,
    /// The labels each issue was opened with.
    pub labels: Mutex<Vec<Vec<String>>>,
    /// `create_issue` fails with a provider error this many more times.
    pub provider_failures: std::sync::atomic::AtomicUsize,
    pub states: Mutex<HashMap<i64, IssueState>>,
    pub commit_calls: Mutex<Vec<(String, Option<String>)>>,
    pub refuse: AtomicBool,
    /// When set, `create_issue` says it was called and waits for this.
    pub hold: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// `create_issue` opens the issue, then answers as if the answer was
    /// lost (a timeout after the provider applied it).
    pub lose_create_answer: AtomicBool,
    /// `find_issue_with_marker` finds nothing, as when the provider has not
    /// finished applying a create it timed out on.
    pub hide_from_search: AtomicBool,
    /// `create_issue` answers as if the answer was lost but opens nothing
    /// (a timeout on a request the provider never applied).
    pub fail_create_ambiguously: AtomicBool,
    /// `find_issue_with_marker` fails, as when the provider is down.
    pub fail_search: AtomicBool,
    /// Calls to `create_issue` that reached the provider.
    pub create_calls: std::sync::atomic::AtomicUsize,
    pub entered: tokio::sync::Notify,
}

impl FakeRepository {
    pub fn on(repository: ProjectRepository) -> Arc<Self> {
        let fake = Self::default();
        *fake.repository.lock().expect("lock") = Some(repository);
        Arc::new(fake)
    }
}

#[async_trait]
impl ProjectSourceControl for FakeRepository {
    async fn repository(
        &self,
        _project_id: i32,
    ) -> Result<Option<ProjectRepository>, SourceControlError> {
        Ok(self.repository.lock().expect("lock").clone())
    }

    async fn create_issue(
        &self,
        project_id: i32,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> Result<RepositoryIssue, SourceControlError> {
        let hold = self.hold.lock().expect("lock").clone();
        if let Some(hold) = hold {
            self.entered.notify_one();
            hold.notified().await;
        }
        if self
            .provider_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            return Err(SourceControlError::Provider {
                project_id,
                provider: "github".into(),
                repository: "acme/shop".into(),
                operation: "create an issue",
                reason: "502 Bad Gateway".into(),
            });
        }
        self.create_calls.fetch_add(1, Ordering::SeqCst);
        if self.refuse.load(Ordering::SeqCst) {
            return Err(SourceControlError::Forbidden {
                project_id,
                provider: "github".into(),
                repository: "acme/shop".into(),
                operation: "create an issue",
                status: 403,
            });
        }
        if self.fail_create_ambiguously.load(Ordering::SeqCst) {
            return Err(SourceControlError::Ambiguous {
                project_id,
                provider: "github".into(),
                repository: "acme/shop".into(),
                operation: "create an issue",
                reason: "operation timed out".into(),
            });
        }
        self.labels.lock().expect("lock").push(labels.to_vec());
        let mut opened = self.opened.lock().expect("lock");
        opened.push((title.to_string(), body.to_string()));
        let number = opened.len() as i64;
        if self.lose_create_answer.load(Ordering::SeqCst) {
            return Err(SourceControlError::Ambiguous {
                project_id,
                provider: "github".into(),
                repository: "acme/shop".into(),
                operation: "create an issue",
                reason: "operation timed out".into(),
            });
        }
        Ok(RepositoryIssue {
            number,
            url: format!("https://github.com/acme/shop/issues/{number}"),
            title: title.to_string(),
            state: IssueState::Open,
        })
    }

    async fn find_issue_with_marker(
        &self,
        _project_id: i32,
        marker: &str,
    ) -> Result<Option<RepositoryIssue>, SourceControlError> {
        if self.fail_search.load(Ordering::SeqCst) {
            return Err(SourceControlError::Provider {
                project_id: _project_id,
                provider: "github".into(),
                repository: "acme/shop".into(),
                operation: "search issues",
                reason: "503 Service Unavailable".into(),
            });
        }
        if self.hide_from_search.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let opened = self.opened.lock().expect("lock");
        Ok(opened
            .iter()
            .enumerate()
            .rev()
            .find(|(_, (_, body))| body.contains(marker))
            .map(|(index, (title, _))| {
                let number = index as i64 + 1;
                RepositoryIssue {
                    number,
                    url: format!("https://github.com/acme/shop/issues/{number}"),
                    title: title.clone(),
                    state: IssueState::Open,
                }
            }))
    }

    async fn issue(
        &self,
        project_id: i32,
        number: i64,
    ) -> Result<RepositoryIssue, SourceControlError> {
        if number == 404 {
            return Err(SourceControlError::NotFound {
                project_id,
                provider: "github".into(),
                repository: "acme/shop".into(),
                what: format!("issue #{number}"),
            });
        }
        Ok(RepositoryIssue {
            number,
            url: format!("https://github.com/acme/shop/issues/{number}"),
            title: format!("Issue {number}"),
            state: self
                .states
                .lock()
                .expect("lock")
                .get(&number)
                .copied()
                .unwrap_or(IssueState::Open),
        })
    }

    async fn commits_touching(
        &self,
        _project_id: i32,
        path: &str,
        at: Option<&str>,
        _limit: usize,
    ) -> Result<Vec<RepositoryCommit>, SourceControlError> {
        self.commit_calls
            .lock()
            .expect("lock")
            .push((path.to_string(), at.map(str::to_string)));
        Ok(vec![RepositoryCommit {
            sha: "c0ffee".into(),
            summary: "Change the cart total".into(),
            author_name: Some("Sam Doe".into()),
            authored_at: None,
            url: "https://github.com/acme/shop/commit/c0ffee".into(),
        }])
    }
}

mod database {
    use super::*;
    use crate::services::error_tracking_service::ErrorTrackingService;
    use crate::services::group_workflow::tests::{create_group, create_project, GroupSpec};
    use crate::services::types::CreateErrorEventData;
    use serde_json::json;
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    macro_rules! test_db {
        ($what:literal) => {
            match TestDatabase::with_migrations().await {
                Ok(db) => db,
                Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                    eprintln!(concat!("Skipping ", $what, ": {}"), error);
                    return;
                }
                Err(error) => panic!(concat!($what, " database setup failed: {}"), error),
            }
        };
    }

    async fn create_user(db: &DatabaseConnection, name: &str) -> i32 {
        db.query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO users (name, email, email_verified, must_change_password, mfa_enabled, \
                                created_at, updated_at) \
             VALUES ($1, $2, TRUE, FALSE, FALSE, NOW(), NOW()) RETURNING id",
            [
                name.into(),
                format!("{}-{}@example.test", name, uuid::Uuid::new_v4()).into(),
            ],
        ))
        .await
        .expect("insert user")
        .expect("user row")
        .try_get("", "id")
        .expect("user id")
    }

    fn service(db: &Arc<DatabaseConnection>) -> SourceControlService {
        SourceControlService::new(
            db.clone(),
            Arc::new(ownership::OwnershipService::new(db.clone())),
        )
    }

    /// An event of the group whose innermost in-app frame is `src/cart.ts`.
    async fn event_with_frames(db: &DatabaseConnection, project: i32, group: i32) {
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_events (error_group_id, project_id, fingerprint_hash, timestamp, \
                                       exception_type, exception_value, source, data, created_at) \
             VALUES ($1, $2, 'synthetic', NOW(), 'TypeError', 'total is undefined', 'sentry', $3, NOW())",
            [
                group.into(),
                project.into(),
                json!({"sentry": {"exception": {"values": [{"type": "TypeError",
                    "stacktrace": {"frames": [
                        {"filename": "node_modules/lib/index.js", "in_app": false},
                        {"filename": "src/app.ts", "function": "main", "lineno": 3, "in_app": true},
                        {"filename": "webpack:///./src/cart.ts", "function": "total", "lineno": 41, "in_app": true}
                    ]}}]}}})
                .into(),
            ],
        ))
        .await
        .expect("insert event");
    }

    async fn activity_kinds(db: &DatabaseConnection, project: i32, group: i32) -> Vec<String> {
        db.query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT kind FROM error_group_activity \
             WHERE project_id = $1 AND error_group_id = $2 ORDER BY id",
            [project.into(), group.into()],
        ))
        .await
        .expect("activity")
        .iter()
        .map(|row| row.try_get("", "kind").expect("kind"))
        .collect()
    }

    async fn assignee(db: &DatabaseConnection, group: i32) -> Option<i32> {
        db.query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT assignee_user_id FROM error_groups WHERE id = $1",
            [group.into()],
        ))
        .await
        .expect("group")
        .expect("row")
        .try_get("", "assignee_user_id")
        .expect("assignee")
    }

    #[tokio::test]
    async fn the_status_says_what_is_missing_and_where_to_fix_it() {
        let test_db = test_db!("source control status");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let service = service(&db);

        let status = service.status(project).await.expect("status");
        assert!(!status.configured);
        assert_eq!(status.setup_path.as_deref(), Some(GIT_PROVIDERS_PATH));

        let fake = Arc::new(FakeRepository::default());
        service.set_source_control(fake.clone());
        let status = service.status(project).await.expect("status");
        assert!(!status.configured);
        assert!(
            status
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("not connected")),
            "{status:?}"
        );
        assert!(
            status
                .setup_path
                .as_deref()
                .is_some_and(|p| p.starts_with("/projects/") && p.ends_with("/settings/git")),
            "{status:?}"
        );

        *fake.repository.lock().expect("lock") = Some(ProjectRepository {
            provider: "bitbucket".into(),
            ..github()
        });
        let status = service.status(project).await.expect("status");
        assert!(!status.configured);
        assert!(status
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("bitbucket")));

        *fake.repository.lock().expect("lock") = Some(github());
        let status = service.status(project).await.expect("status");
        assert!(status.configured);
        assert_eq!(status.repository.as_deref(), Some("acme/shop"));
        assert_eq!(status.reason, None);
    }

    #[tokio::test]
    async fn an_issue_is_opened_once_while_it_is_open() {
        let test_db = test_db!("open an issue");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        event_with_frames(db.as_ref(), project, group).await;
        let user = create_user(db.as_ref(), "ines").await;
        let service = service(&db);
        let fake = FakeRepository::on(github());
        service.set_source_control(fake.clone());

        let link = service
            .create_issue(
                project,
                group,
                None,
                Some(user),
                Some("https://temps.example.test/"),
            )
            .await
            .expect("opened");
        assert_eq!(link.provider, "github");
        assert_eq!(link.number, Some(1));
        assert_eq!(link.state.as_deref(), Some("open"));
        assert!(link.state_checked_at.is_some());
        {
            let opened = fake.opened.lock().expect("lock");
            let (_, body) = &opened[0];
            assert!(body.contains("`src/cart.ts:41` in `total`"), "{body}");
            assert!(
                body.contains(&format!("/errors/{group})")),
                "the body links back to the group: {body}"
            );
        }

        let error = service
            .create_issue(project, group, None, Some(user), None)
            .await
            .expect_err("one open issue per group and repository");
        assert!(
            matches!(&error, ErrorTrackingError::IssueAlreadyLinked { group_id, url } if *group_id == group && url.ends_with("/issues/1")),
            "{error}"
        );
        assert_eq!(fake.opened.lock().expect("lock").len(), 1);

        // Closed in the repository: a refresh reads it, and a new one may open.
        fake.states
            .lock()
            .expect("lock")
            .insert(1, IssueState::Closed);
        let (links, failed) = service
            .refresh_links(project, group)
            .await
            .expect("refresh");
        assert_eq!(failed, 0);
        assert_eq!(links[0].state.as_deref(), Some("closed"));
        let again = service
            .create_issue(
                project,
                group,
                Some("Cart total fails again"),
                Some(user),
                None,
            )
            .await
            .expect("a closed issue does not block a new one");
        assert_eq!(again.number, Some(2));
        assert_eq!(again.title, "Cart total fails again");

        let activity = activity_kinds(db.as_ref(), project, group).await;
        assert_eq!(
            activity.iter().filter(|k| *k == "issue_linked").count(),
            2,
            "{activity:?}"
        );
    }

    #[tokio::test]
    async fn issues_follow_the_project_template() {
        let test_db = test_db!("issue template");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let service = service(&db);
        let fake = FakeRepository::on(github());
        service.set_source_control(fake.clone());

        assert_eq!(
            service.issue_template(project).await.expect("template"),
            template::IssueTemplate::default()
        );
        let saved = service
            .set_issue_template(
                project,
                template::IssueTemplate {
                    title_prefix: Some(" [prod] ".into()),
                    labels: vec!["bug".into(), "from-temps".into()],
                    body_footer: Some("Triage in the weekly review.".into()),
                },
            )
            .await
            .expect("save");
        assert_eq!(saved.title_prefix.as_deref(), Some("[prod]"));
        assert_eq!(service.issue_template(project).await.expect("read"), saved);
        let missing = service
            .set_issue_template(project + 1000, template::IssueTemplate::default())
            .await
            .expect_err("no such project");
        assert!(
            matches!(missing, ErrorTrackingError::ProjectNotFound { project_id } if project_id == project + 1000)
        );

        service
            .create_issue(project, group, Some("Cart total fails"), None, None)
            .await
            .expect("opened");
        let opened = fake.opened.lock().expect("lock").clone();
        assert_eq!(opened[0].0, "[prod] Cart total fails");
        // The footer ends the visible body; only the hidden marker follows.
        assert!(
            opened[0].1.ends_with(&format!(
                "---\n\nTriage in the weekly review.\n\n{}\n",
                issue_marker(project, group)
            )),
            "{}",
            opened[0].1
        );
        assert_eq!(
            fake.labels.lock().expect("lock")[0],
            ["bug".to_string(), "from-temps".to_string()]
        );
    }

    #[tokio::test]
    async fn a_lost_answer_after_the_issue_was_opened_links_that_issue() {
        let test_db = test_db!("ambiguous issue");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let service = Arc::new(service(&db));
        let fake = FakeRepository::on(github());
        fake.lose_create_answer.store(true, Ordering::SeqCst);
        service.set_source_control(fake.clone());

        let (automation, rx) = automation::IssueAutomation::new(8);
        let mut worker = automation::IssueAutomationWorker::new(
            rx,
            service.clone(),
            db.clone(),
            automation.stats(),
        )
        .with_retry(
            temps_core::retry::RetryConfig::new(3)
                .with_base_delay(std::time::Duration::from_millis(1)),
        );
        assert!(automation.offer(automation::AutoIssueJob {
            project_id: project,
            group_id: group,
        }));
        worker.drain().await;

        // One POST, and the issue it opened is linked.
        assert_eq!(fake.create_calls.load(Ordering::SeqCst), 1);
        let opened = fake.opened.lock().expect("lock").clone();
        assert_eq!(opened.len(), 1);
        assert!(
            opened[0].1.contains(&issue_marker(project, group)),
            "the body carries the marker: {}",
            opened[0].1
        );
        let links = service.list_links(project, group).await.expect("links");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url, "https://github.com/acme/shop/issues/1");
        assert_eq!(automation.stats().opened.load(Ordering::SeqCst), 1);
        let claims = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT count(*) AS n FROM error_group_issue_claims",
            ))
            .await
            .expect("count")
            .expect("row")
            .try_get::<i64>("", "n")
            .expect("n");
        assert_eq!(claims, 0, "the claim is released with the link");
    }

    #[tokio::test]
    async fn a_restart_while_opening_an_issue_does_not_open_a_second_one() {
        let test_db = test_db!("issue claim after restart");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        // The state a crash leaves: the claim is written and the provider
        // opened the issue, but the process died before linking it.
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_group_issue_claims (project_id, error_group_id) VALUES ($1, $2)",
            [project.into(), group.into()],
        ))
        .await
        .expect("claim");
        let fake = FakeRepository::on(github());
        fake.opened.lock().expect("lock").push((
            "TypeError".into(),
            body_with_marker("details", &issue_marker(project, group)),
        ));

        // A fresh server (no in-memory state) is asked again.
        let service = service(&db);
        service.set_source_control(fake.clone());
        assert!(
            service
                .issue_opening(project, group)
                .await
                .expect("opening"),
            "the claim says an issue is being opened"
        );
        let outcome = service
            .auto_open_issue(project, group, None)
            .await
            .expect("linked");
        assert!(
            matches!(outcome, automation::AutoIssueOutcome::Opened(ref link) if link.number == Some(1)),
            "{outcome:?}"
        );
        assert_eq!(
            fake.create_calls.load(Ordering::SeqCst),
            0,
            "nothing posted"
        );
        assert_eq!(fake.opened.lock().expect("lock").len(), 1);
        assert!(
            !service
                .issue_opening(project, group)
                .await
                .expect("opening"),
            "linked, it is no longer being opened"
        );
    }

    #[test]
    fn a_group_marker_is_not_part_of_another_groups() {
        let body = body_with_marker("details", &issue_marker(4, 123));
        assert!(body.contains(&issue_marker(4, 123)));
        assert!(!body.contains(&issue_marker(4, 12)));
        assert!(!body.contains(&issue_marker(4, 23)));
        assert!(!body.contains(&issue_marker(41, 23)));
    }

    #[tokio::test]
    async fn recovery_does_not_link_the_issue_of_a_group_with_a_longer_id() {
        let test_db = test_db!("issue claim recovery by marker");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        // An earlier attempt for this group stopped before opening its
        // issue; the repository has the issue of a group whose id starts
        // with this one's.
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_group_issue_claims (project_id, error_group_id, claimed_at) \
             VALUES ($1, $2, now() - interval '1 hour')",
            [project.into(), group.into()],
        ))
        .await
        .expect("claim");
        let longer: i32 = format!("{group}3").parse().expect("an id");
        let fake = FakeRepository::on(github());
        fake.opened.lock().expect("lock").push((
            "RangeError".into(),
            body_with_marker("details", &issue_marker(project, longer)),
        ));
        let service = service(&db);
        service.set_source_control(fake.clone());
        let outcome = service
            .auto_open_issue(project, group, None)
            .await
            .expect("opened");
        assert!(
            matches!(outcome, automation::AutoIssueOutcome::Opened(ref link) if link.number == Some(2)),
            "the group gets its own issue, not the other group's: {outcome:?}"
        );
        assert_eq!(fake.create_calls.load(Ordering::SeqCst), 1);
    }

    /// Two servers that find the same claim stale: one takes it over and
    /// opens the issue, the other leaves it to that one.
    #[tokio::test]
    async fn one_of_two_servers_takes_over_a_stale_claim() {
        let test_db = test_db!("stale issue claim takeover");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_group_issue_claims (project_id, error_group_id, claimed_at) \
             VALUES ($1, $2, now() - interval '1 hour')",
            [project.into(), group.into()],
        ))
        .await
        .expect("claim");
        let (first, second) = (service(&db), service(&db));
        let (a, b) = tokio::join!(
            first.take_over_claim(project, group),
            second.take_over_claim(project, group)
        );
        let won = [a.expect("take over"), b.expect("take over")];
        assert_eq!(won.iter().filter(|won| **won).count(), 1, "{won:?}");
        // Fresh now: nobody else takes it.
        assert!(!first
            .take_over_claim(project, group)
            .await
            .expect("take over"));
        // A released claim is taken.
        first.release_claim(project, group).await;
        assert!(second
            .take_over_claim(project, group)
            .await
            .expect("take over"));
    }

    #[tokio::test]
    async fn a_fresh_claim_without_an_issue_is_left_to_its_holder() {
        let test_db = test_db!("fresh issue claim");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_group_issue_claims (project_id, error_group_id) VALUES ($1, $2)",
            [project.into(), group.into()],
        ))
        .await
        .expect("claim");
        let fake = FakeRepository::on(github());
        let service = service(&db);
        service.set_source_control(fake.clone());
        // Another server may be opening it right now: skipped, not posted.
        let outcome = service
            .auto_open_issue(project, group, None)
            .await
            .expect("skipped");
        assert_eq!(outcome, automation::AutoIssueOutcome::Skipped);
        assert_eq!(fake.create_calls.load(Ordering::SeqCst), 0);

        // Once stale, the claim is taken over and the issue opened.
        db.execute(Statement::from_string(
            DatabaseBackend::Postgres,
            "UPDATE error_group_issue_claims SET claimed_at = now() - interval '1 hour'",
        ))
        .await
        .expect("age");
        let outcome = service
            .auto_open_issue(project, group, None)
            .await
            .expect("opened");
        assert!(matches!(outcome, automation::AutoIssueOutcome::Opened(_)));
        assert_eq!(fake.create_calls.load(Ordering::SeqCst), 1);
    }

    /// The provider timed out on a create it went on to apply, and the
    /// immediate search ran before the issue was listed: the claim stays,
    /// so the retry finds and links that issue instead of opening another.
    #[tokio::test]
    async fn a_create_that_times_out_before_its_issue_is_listed_is_not_repeated() {
        let test_db = test_db!("ambiguous create, issue listed later");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let service = service(&db);
        let fake = FakeRepository::on(github());
        fake.lose_create_answer.store(true, Ordering::SeqCst);
        fake.hide_from_search.store(true, Ordering::SeqCst);
        service.set_source_control(fake.clone());

        let first = service.create_issue(project, group, None, None, None).await;
        assert!(
            matches!(
                first,
                Err(ErrorTrackingError::SourceControl {
                    source: SourceControlError::Ambiguous { .. },
                    ..
                })
            ),
            "{first:?}"
        );

        // The provider has finished; the user asks again.
        fake.lose_create_answer.store(false, Ordering::SeqCst);
        fake.hide_from_search.store(false, Ordering::SeqCst);
        let link = service
            .create_issue(project, group, None, None, None)
            .await
            .expect("linked");
        assert_eq!(link.number, Some(1));
        assert_eq!(fake.create_calls.load(Ordering::SeqCst), 1, "one POST");
        assert_eq!(fake.opened.lock().expect("lock").len(), 1);
    }

    /// Another server linked its issue and released its claim between this
    /// one's link check and its claim: the link is seen with the claim
    /// held, and no second issue is opened.
    #[tokio::test]
    async fn a_link_stored_while_the_claim_is_taken_opens_no_second_issue() {
        let test_db = test_db!("issue linked before the claim");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        // Taking the claim is the moment the other server's link lands.
        db.execute_unprepared(
            "CREATE FUNCTION other_server_links() RETURNS trigger AS $$ BEGIN \
               INSERT INTO error_group_issue_links \
                 (project_id, error_group_id, provider, repository, number, url, title, state) \
               VALUES (NEW.project_id, NEW.error_group_id, 'github', 'acme/shop', 7, \
                       'https://github.com/acme/shop/issues/7', 'TypeError', 'open'); \
               RETURN NEW; END $$ LANGUAGE plpgsql; \
             CREATE TRIGGER other_server_links AFTER INSERT ON error_group_issue_claims \
               FOR EACH ROW EXECUTE FUNCTION other_server_links();",
        )
        .await
        .expect("trigger");
        let service = service(&db);
        let fake = FakeRepository::on(github());
        service.set_source_control(fake.clone());

        let outcome = service.create_issue(project, group, None, None, None).await;
        assert!(
            matches!(
                outcome,
                Err(ErrorTrackingError::IssueAlreadyLinked { ref url, .. })
                    if url == "https://github.com/acme/shop/issues/7"
            ),
            "{outcome:?}"
        );
        assert_eq!(
            fake.create_calls.load(Ordering::SeqCst),
            0,
            "nothing posted"
        );
        let claims = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT count(*) AS n FROM error_group_issue_claims",
            ))
            .await
            .expect("count")
            .expect("row")
            .try_get::<i64>("", "n")
            .expect("n");
        assert_eq!(claims, 0, "the claim is released");
    }

    /// The claims left on opening issues, as `(project, group)`.
    async fn issue_claims(db: &DatabaseConnection) -> Vec<(i32, i32)> {
        db.query_all(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT project_id, error_group_id FROM error_group_issue_claims ORDER BY 1, 2",
        ))
        .await
        .expect("claims")
        .iter()
        .map(|row| {
            (
                row.try_get("", "project_id").expect("project"),
                row.try_get("", "error_group_id").expect("group"),
            )
        })
        .collect()
    }

    /// Make every claim older than the stale window.
    async fn age_claims(db: &DatabaseConnection) {
        db.execute_unprepared(
            "UPDATE error_group_issue_claims SET claimed_at = now() - interval '11 minutes'",
        )
        .await
        .expect("age claims");
    }

    /// A rule's worker, retrying fast.
    fn automation_worker(
        service: &Arc<SourceControlService>,
        db: &Arc<DatabaseConnection>,
    ) -> (
        automation::IssueAutomation,
        automation::IssueAutomationWorker,
    ) {
        let (automation, rx) = automation::IssueAutomation::new(8);
        let worker = automation::IssueAutomationWorker::new(
            rx,
            service.clone(),
            db.clone(),
            automation.stats(),
        )
        .with_retry(
            temps_core::retry::RetryConfig::new(3)
                .with_base_delay(std::time::Duration::from_millis(1)),
        );
        (automation, worker)
    }

    /// A rule's create timed out after the provider applied it, and the
    /// provider had not listed the issue yet: the job ends with the claim
    /// kept. The recovery pass leaves the fresh claim alone, and once it is
    /// stale links the issue the lost attempt opened, without a second
    /// create.
    #[tokio::test]
    async fn the_recovery_pass_links_an_issue_whose_create_answer_was_lost() {
        let test_db = test_db!("recover a lost create answer");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let service = Arc::new(service(&db));
        let fake = FakeRepository::on(github());
        fake.lose_create_answer.store(true, Ordering::SeqCst);
        fake.hide_from_search.store(true, Ordering::SeqCst);
        service.set_source_control(fake.clone());
        let (automation, mut worker) = automation_worker(&service, &db);

        assert!(automation.offer(automation::AutoIssueJob {
            project_id: project,
            group_id: group,
        }));
        worker.drain().await;
        assert_eq!(fake.create_calls.load(Ordering::SeqCst), 1, "not retried");
        assert!(service
            .list_links(project, group)
            .await
            .expect("links")
            .is_empty());
        assert_eq!(issue_claims(db.as_ref()).await, vec![(project, group)]);

        // The provider lists the issue now, but the claim is still fresh.
        fake.lose_create_answer.store(false, Ordering::SeqCst);
        fake.hide_from_search.store(false, Ordering::SeqCst);
        worker.recover_claims().await;
        assert!(service
            .list_links(project, group)
            .await
            .expect("links")
            .is_empty());
        assert_eq!(issue_claims(db.as_ref()).await, vec![(project, group)]);

        age_claims(db.as_ref()).await;
        worker.recover_claims().await;
        let links = service.list_links(project, group).await.expect("links");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url, "https://github.com/acme/shop/issues/1");
        assert_eq!(
            fake.create_calls.load(Ordering::SeqCst),
            1,
            "no second create"
        );
        assert_eq!(fake.opened.lock().expect("lock").len(), 1);
        assert!(issue_claims(db.as_ref()).await.is_empty());

        // A later pass has nothing left to do.
        worker.recover_claims().await;
        assert_eq!(fake.create_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            service
                .list_links(project, group)
                .await
                .expect("links")
                .len(),
            1
        );
    }

    /// A rule's create timed out and the provider never applied it: no
    /// issue exists. Once the claim is stale the recovery pass opens the
    /// issue, once, and a later pass opens nothing more.
    #[tokio::test]
    async fn the_recovery_pass_opens_an_issue_whose_create_really_failed() {
        let test_db = test_db!("recover a failed create");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let service = Arc::new(service(&db));
        let fake = FakeRepository::on(github());
        fake.fail_create_ambiguously.store(true, Ordering::SeqCst);
        service.set_source_control(fake.clone());
        let (automation, mut worker) = automation_worker(&service, &db);

        assert!(automation.offer(automation::AutoIssueJob {
            project_id: project,
            group_id: group,
        }));
        worker.drain().await;
        assert!(fake.opened.lock().expect("lock").is_empty());
        assert_eq!(issue_claims(db.as_ref()).await, vec![(project, group)]);

        fake.fail_create_ambiguously.store(false, Ordering::SeqCst);
        worker.recover_claims().await;
        assert_eq!(
            fake.create_calls.load(Ordering::SeqCst),
            1,
            "fresh claim: no create"
        );

        age_claims(db.as_ref()).await;
        worker.recover_claims().await;
        worker.recover_claims().await;
        assert_eq!(fake.create_calls.load(Ordering::SeqCst), 2);
        assert_eq!(fake.opened.lock().expect("lock").len(), 1, "one issue");
        let links = service.list_links(project, group).await.expect("links");
        assert_eq!(links.len(), 1);
        assert!(issue_claims(db.as_ref()).await.is_empty());
    }

    /// A group already linked to a closed issue, and a person opens another
    /// whose answer is lost before the provider lists it. The recovery pass
    /// must not drop that claim because some link exists: it looks for the
    /// issue the attempt opened and links it, so the person's retry finds
    /// it instead of opening a second one.
    #[tokio::test]
    async fn the_recovery_pass_links_a_second_issue_opened_on_a_linked_group() {
        let test_db = test_db!("recover a claim on a linked group");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_group_issue_links \
               (project_id, error_group_id, provider, repository, number, url, title, state) \
             VALUES ($1, $2, 'github', 'acme/shop', 7, \
                     'https://github.com/acme/shop/issues/7', 'TypeError', 'closed')",
            [project.into(), group.into()],
        ))
        .await
        .expect("closed link");
        let service = Arc::new(service(&db));
        let fake = FakeRepository::on(github());
        fake.lose_create_answer.store(true, Ordering::SeqCst);
        fake.hide_from_search.store(true, Ordering::SeqCst);
        service.set_source_control(fake.clone());
        let (_automation, worker) = automation_worker(&service, &db);

        let first = service
            .create_issue(project, group, None, Some(1), None)
            .await;
        assert!(
            matches!(
                first,
                Err(ErrorTrackingError::SourceControl {
                    source: SourceControlError::Ambiguous { .. },
                    ..
                })
            ),
            "{first:?}"
        );
        assert_eq!(issue_claims(db.as_ref()).await, vec![(project, group)]);

        // The provider lists the issue by the time the claim is stale.
        fake.lose_create_answer.store(false, Ordering::SeqCst);
        fake.hide_from_search.store(false, Ordering::SeqCst);
        age_claims(db.as_ref()).await;
        worker.recover_claims().await;
        let urls: Vec<String> = service
            .list_links(project, group)
            .await
            .expect("links")
            .into_iter()
            .map(|link| link.url)
            .collect();
        assert!(
            urls.contains(&"https://github.com/acme/shop/issues/1".to_string()),
            "the issue the lost attempt opened is linked: {urls:?}"
        );
        assert!(issue_claims(db.as_ref()).await.is_empty());

        // The person asks again: the issue is there, nothing is posted.
        let retry = service
            .create_issue(project, group, None, Some(1), None)
            .await;
        assert!(
            matches!(retry, Err(ErrorTrackingError::IssueAlreadyLinked { .. })),
            "{retry:?}"
        );
        assert_eq!(fake.create_calls.load(Ordering::SeqCst), 1, "one create");
        assert_eq!(fake.opened.lock().expect("lock").len(), 1, "no duplicate");
    }

    /// A stale claim on a linked group whose marker search fails stays,
    /// fresh, so nothing is opened before the issue is looked for again.
    #[tokio::test]
    async fn a_failed_search_keeps_a_stale_claim_on_a_linked_group() {
        let test_db = test_db!("keep a claim when the search fails");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_group_issue_links \
               (project_id, error_group_id, provider, repository, number, url, title, state) \
             VALUES ($1, $2, 'github', 'acme/shop', 7, \
                     'https://github.com/acme/shop/issues/7', 'TypeError', 'closed')",
            [project.into(), group.into()],
        ))
        .await
        .expect("closed link");
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_group_issue_claims (project_id, error_group_id, claimed_at) \
             VALUES ($1, $2, now() - interval '1 hour')",
            [project.into(), group.into()],
        ))
        .await
        .expect("claim");
        let service = Arc::new(service(&db));
        let fake = FakeRepository::on(github());
        fake.fail_search.store(true, Ordering::SeqCst);
        service.set_source_control(fake.clone());
        let (_automation, worker) = automation_worker(&service, &db);

        worker.recover_claims().await;
        assert_eq!(issue_claims(db.as_ref()).await, vec![(project, group)]);
        assert!(
            service
                .claims_to_recover(automation::CLAIM_RECOVERY_BATCH)
                .await
                .expect("claims")
                .is_empty(),
            "the kept claim is fresh"
        );
        assert_eq!(fake.create_calls.load(Ordering::SeqCst), 0);
    }

    /// A stale claim on a group that has an issue linked is dropped, and one
    /// whose recovery fails is deferred, not retried on every pass.
    #[tokio::test]
    async fn the_recovery_pass_drops_finished_claims_and_defers_failed_ones() {
        let test_db = test_db!("recovery pass bookkeeping");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let linked = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let refused = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let service = Arc::new(service(&db));
        let fake = FakeRepository::on(github());
        service.set_source_control(fake.clone());
        let (_automation, worker) = automation_worker(&service, &db);
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_group_issue_links \
               (project_id, error_group_id, provider, repository, number, url, title, state) \
             VALUES ($1, $2, 'github', 'acme/shop', 7, \
                     'https://github.com/acme/shop/issues/7', 'TypeError', 'closed')",
            [project.into(), linked.into()],
        ))
        .await
        .expect("link");
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_group_issue_claims (project_id, error_group_id, claimed_at) \
             VALUES ($1, $2, now() - interval '1 hour'), ($1, $3, now() - interval '1 hour')",
            [project.into(), linked.into(), refused.into()],
        ))
        .await
        .expect("claims");
        // The repository was disconnected: the attempt fails before it
        // reaches the claim.
        *fake.repository.lock().expect("lock") = None;

        worker.recover_claims().await;
        assert_eq!(
            issue_claims(db.as_ref()).await,
            vec![(project, refused)],
            "the linked group's claim is dropped; the failed one stays"
        );
        assert_eq!(fake.create_calls.load(Ordering::SeqCst), 0);
        // Deferred: fresh again, so later passes skip it until it is stale.
        let fresh: bool = db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT claimed_at > now() - interval '1 minute' AS fresh \
                 FROM error_group_issue_claims WHERE error_group_id = $1",
                [refused.into()],
            ))
            .await
            .expect("claim")
            .expect("row")
            .try_get("", "fresh")
            .expect("fresh");
        assert!(fresh, "the failed claim is deferred");
        assert!(service
            .claims_to_recover(automation::CLAIM_RECOVERY_BATCH)
            .await
            .expect("claims")
            .is_empty());
    }

    #[tokio::test]
    async fn a_rule_opens_one_issue_per_group_however_often_it_fires() {
        let test_db = test_db!("automatic issues");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let service = Arc::new(service(&db));
        let fake = FakeRepository::on(github());
        service.set_source_control(fake.clone());

        let (automation, rx) = automation::IssueAutomation::new(8);
        let mut worker = automation::IssueAutomationWorker::new(
            rx,
            service.clone(),
            db.clone(),
            automation.stats(),
        );
        for _ in 0..3 {
            assert!(automation.offer(automation::AutoIssueJob {
                project_id: project,
                group_id: group,
            }));
        }
        worker.drain().await;
        assert_eq!(fake.opened.lock().expect("lock").len(), 1);
        let stats = automation.stats();
        assert_eq!(stats.opened.load(Ordering::SeqCst), 1);
        assert_eq!(stats.skipped.load(Ordering::SeqCst), 2);

        // Closed in the repository, the group still had its issue: a rule
        // does not open another.
        fake.states
            .lock()
            .expect("lock")
            .insert(1, IssueState::Closed);
        service
            .refresh_links(project, group)
            .await
            .expect("refresh");
        assert_eq!(
            service
                .auto_open_issue(project, group, None)
                .await
                .expect("skipped"),
            automation::AutoIssueOutcome::Skipped
        );
        assert_eq!(fake.opened.lock().expect("lock").len(), 1);
    }

    #[tokio::test]
    async fn an_automatic_issue_retries_a_failing_provider_but_not_a_refusal() {
        let test_db = test_db!("automatic issue retries");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let flaky = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let refused = create_group(
            db.as_ref(),
            project,
            GroupSpec {
                title: "RangeError: refused",
                ..GroupSpec::default()
            },
        )
        .await;
        let service = Arc::new(service(&db));
        let fake = FakeRepository::on(github());
        service.set_source_control(fake.clone());
        let (automation, rx) = automation::IssueAutomation::new(8);
        let mut worker = automation::IssueAutomationWorker::new(
            rx,
            service.clone(),
            db.clone(),
            automation.stats(),
        )
        .with_retry(
            temps_core::retry::RetryConfig::new(3)
                .with_base_delay(std::time::Duration::from_millis(1))
                .with_max_delay(std::time::Duration::from_millis(5)),
        );

        // Two 502s, then it opens.
        fake.provider_failures.store(2, Ordering::SeqCst);
        automation.offer(automation::AutoIssueJob {
            project_id: project,
            group_id: flaky,
        });
        worker.drain().await;
        assert_eq!(fake.provider_failures.load(Ordering::SeqCst), 0);
        assert_eq!(fake.opened.lock().expect("lock").len(), 1);

        // A refusal is tried once.
        fake.refuse.store(true, Ordering::SeqCst);
        fake.provider_failures.store(0, Ordering::SeqCst);
        automation.offer(automation::AutoIssueJob {
            project_id: project,
            group_id: refused,
        });
        worker.drain().await;
        let stats = automation.stats();
        assert_eq!(stats.opened.load(Ordering::SeqCst), 1);
        assert_eq!(stats.failed.load(Ordering::SeqCst), 1);
        assert_eq!(fake.opened.lock().expect("lock").len(), 1);
        assert!(!automation::is_retryable(
            &ErrorTrackingError::SourceControl {
                project_id: project,
                source: SourceControlError::NotConnected {
                    project_id: project
                },
            }
        ));
    }

    #[test]
    fn a_full_queue_drops_and_counts_the_job() {
        let (automation, _rx) = automation::IssueAutomation::new(1);
        let job = automation::AutoIssueJob {
            project_id: 1,
            group_id: 2,
        };
        assert!(automation.offer(job));
        assert!(!automation.offer(job));
        assert_eq!(automation.stats().dropped.load(Ordering::SeqCst), 1);
        assert_eq!(automation.stats().queued.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_refused_issue_links_nothing_and_says_why() {
        let test_db = test_db!("refused issue");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let service = service(&db);

        let error = service
            .create_issue(project, group, None, None, None)
            .await
            .expect_err("no integration");
        assert!(matches!(
            error,
            ErrorTrackingError::SourceControlUnavailable { .. }
        ));

        let fake = FakeRepository::on(github());
        fake.refuse.store(true, Ordering::SeqCst);
        service.set_source_control(fake);
        let error = service
            .create_issue(project, group, None, None, None)
            .await
            .expect_err("refused");
        assert!(error.to_string().contains("HTTP 403"), "{error}");
        assert!(service
            .list_links(project, group)
            .await
            .expect("list")
            .is_empty());

        let error = service
            .create_issue(
                project,
                group,
                Some(&"t".repeat(MAX_ISSUE_TITLE_CHARS + 1)),
                None,
                None,
            )
            .await
            .expect_err("title too long");
        assert!(matches!(error, ErrorTrackingError::Validation(_)));
        let other = create_project(db.as_ref()).await;
        let error = service
            .create_issue(other, group, None, None, None)
            .await
            .expect_err("another project's group");
        assert!(matches!(
            error,
            ErrorTrackingError::GroupNotInProject { group_id, project_id } if group_id == group && project_id == other
        ));
    }

    #[tokio::test]
    async fn issues_are_linked_by_url_once_up_to_the_limit_and_unlinked() {
        let test_db = test_db!("link issues");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let service = service(&db);
        service.set_source_control(FakeRepository::on(github()));

        let jira = service
            .link_issue(
                project,
                group,
                "https://tracker.example.test/browse/SHOP-12",
                None,
                None,
            )
            .await
            .expect("plain link");
        assert_eq!(jira.provider, "link");
        assert_eq!(jira.state, None);
        assert_eq!(jira.title, "https://tracker.example.test/browse/SHOP-12");

        let own = service
            .link_issue(
                project,
                group,
                "https://github.com/acme/shop/issues/7",
                None,
                None,
            )
            .await
            .expect("own issue");
        assert_eq!(own.provider, "github");
        assert_eq!(own.number, Some(7));
        assert_eq!(own.title, "Issue 7");
        assert_eq!(own.state.as_deref(), Some("open"));

        let unreadable = service
            .link_issue(
                project,
                group,
                "https://github.com/acme/shop/issues/404",
                Some("Old one"),
                None,
            )
            .await
            .expect("an unreadable issue is still linked");
        assert_eq!(unreadable.state, None);
        assert_eq!(unreadable.title, "Old one");

        let error = service
            .link_issue(
                project,
                group,
                "https://github.com/acme/shop/issues/7",
                None,
                None,
            )
            .await
            .expect_err("duplicate");
        assert!(matches!(
            error,
            ErrorTrackingError::IssueAlreadyLinked { .. }
        ));
        let error = service
            .link_issue(project, group, "ftp://tracker.example.test/1", None, None)
            .await
            .expect_err("not http");
        assert!(matches!(error, ErrorTrackingError::Validation(_)));

        for n in 0..(MAX_LINKS_PER_GROUP - 3) {
            service
                .link_issue(
                    project,
                    group,
                    &format!("https://tracker.example.test/{n}"),
                    None,
                    None,
                )
                .await
                .expect("under the limit");
        }
        let error = service
            .link_issue(
                project,
                group,
                "https://tracker.example.test/last",
                None,
                None,
            )
            .await
            .expect_err("limit");
        assert!(matches!(
            error,
            ErrorTrackingError::IssueLinkLimit {
                limit: MAX_LINKS_PER_GROUP,
                ..
            }
        ));

        let removed = service
            .unlink_issue(project, group, jira.id, None)
            .await
            .expect("unlink");
        assert_eq!(removed.url, jira.url);
        let error = service
            .unlink_issue(project, group, jira.id, None)
            .await
            .expect_err("gone");
        assert!(matches!(
            error,
            ErrorTrackingError::IssueLinkNotFound { link_id, .. } if link_id == jira.id
        ));
        let activity = activity_kinds(db.as_ref(), project, group).await;
        assert_eq!(activity.last().map(String::as_str), Some("issue_unlinked"));
    }

    #[tokio::test]
    async fn a_group_at_the_link_limit_opens_no_issue() {
        let test_db = test_db!("issue at the link limit");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        event_with_frames(db.as_ref(), project, group).await;
        let service = service(&db);
        let fake = FakeRepository::on(github());
        service.set_source_control(fake.clone());
        for n in 0..MAX_LINKS_PER_GROUP {
            service
                .link_issue(
                    project,
                    group,
                    &format!("https://tracker.example.test/{n}"),
                    None,
                    None,
                )
                .await
                .expect("under the limit");
        }

        let error = service
            .create_issue(project, group, None, None, None)
            .await
            .expect_err("the group is full");
        assert!(
            matches!(error, ErrorTrackingError::IssueLinkLimit { group_id, .. } if group_id == group),
            "{error}"
        );
        assert!(
            fake.opened.lock().expect("lock").is_empty(),
            "no issue is opened in the repository that could not be linked"
        );
    }

    #[tokio::test]
    async fn a_slow_provider_holds_no_lock_and_an_unlinkable_issue_is_named() {
        let test_db = test_db!("slow provider");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        event_with_frames(db.as_ref(), project, group).await;
        let service = Arc::new(service(&db));
        let fake = FakeRepository::on(github());
        service.set_source_control(fake.clone());
        for n in 0..(MAX_LINKS_PER_GROUP - 1) {
            service
                .link_issue(
                    project,
                    group,
                    &format!("https://tracker.example.test/{n}"),
                    None,
                    None,
                )
                .await
                .expect("under the limit");
        }
        let release = Arc::new(tokio::sync::Notify::new());
        *fake.hold.lock().expect("lock") = Some(release.clone());

        let opening = tokio::spawn({
            let service = service.clone();
            async move { service.create_issue(project, group, None, None, None).await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), fake.entered.notified())
            .await
            .expect("the provider is called");

        // A second request for the group is refused while the first runs.
        let error = service
            .create_issue(project, group, None, None, None)
            .await
            .expect_err("one at a time");
        assert!(
            matches!(error, ErrorTrackingError::IssueCreationInProgress { group_id } if group_id == group),
            "{error}"
        );
        // Nothing in the database waits on the provider: a link to the same
        // group is stored meanwhile, and takes the last free slot.
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            service.link_issue(
                project,
                group,
                "https://tracker.example.test/meanwhile",
                None,
                None,
            ),
        )
        .await
        .expect("a link is not blocked by the provider call")
        .expect("the last slot");

        release.notify_one();
        let error = tokio::time::timeout(std::time::Duration::from_secs(10), opening)
            .await
            .expect("the request finishes")
            .expect("task")
            .expect_err("the group filled up meanwhile");
        match &error {
            ErrorTrackingError::IssueOpenedNotLinked {
                group_id,
                number,
                url,
                source,
            } => {
                assert_eq!(*group_id, group);
                assert_eq!(*number, 1);
                assert_eq!(url, "https://github.com/acme/shop/issues/1");
                assert!(
                    matches!(**source, ErrorTrackingError::IssueLinkLimit { .. }),
                    "{source}"
                );
            }
            other => panic!("expected an opened but unlinked issue, got {other}"),
        }
        assert!(error.to_string().contains("/issues/1"), "{error}");
        assert_eq!(fake.opened.lock().expect("lock").len(), 1);

        // The request released the group: another may be tried.
        *fake.hold.lock().expect("lock") = None;
        let error = service
            .create_issue(project, group, None, None, None)
            .await
            .expect_err("the group is full");
        assert!(
            matches!(error, ErrorTrackingError::IssueLinkLimit { .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn two_links_added_at_once_do_not_pass_the_limit() {
        use sea_orm::TransactionTrait;
        let test_db = test_db!("concurrent links");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let service = Arc::new(service(&db));
        for n in 0..(MAX_LINKS_PER_GROUP - 1) {
            service
                .link_issue(
                    project,
                    group,
                    &format!("https://tracker.example.test/{n}"),
                    None,
                    None,
                )
                .await
                .expect("under the limit");
        }

        // The last free slot, taken by a link not yet committed.
        let first = db.begin().await.expect("transaction");
        SourceControlService::insert_link(
            &first,
            project,
            group,
            "link",
            None,
            None,
            "https://tracker.example.test/first",
            "first",
            None,
            None,
        )
        .await
        .expect("the last slot");

        let second = tokio::spawn({
            let service = service.clone();
            async move {
                service
                    .link_issue(
                        project,
                        group,
                        "https://tracker.example.test/second",
                        None,
                        None,
                    )
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !second.is_finished(),
            "the second link waits for the first to be counted"
        );
        first.commit().await.expect("commit the first");
        let error = tokio::time::timeout(std::time::Duration::from_secs(10), second)
            .await
            .expect("the second link finishes")
            .expect("task")
            .expect_err("the group is full");
        assert!(
            matches!(error, ErrorTrackingError::IssueLinkLimit { .. }),
            "{error}"
        );
        assert_eq!(
            service
                .list_links(project, group)
                .await
                .expect("links")
                .len(),
            MAX_LINKS_PER_GROUP
        );
    }

    #[tokio::test]
    async fn a_refresh_reads_only_issues_of_the_projects_repository() {
        let test_db = test_db!("refresh another repository");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let service = service(&db);
        let fake = FakeRepository::on(github());
        service.set_source_control(fake.clone());
        let own = service
            .link_issue(
                project,
                group,
                "https://github.com/acme/shop/issues/3",
                None,
                None,
            )
            .await
            .expect("own issue");
        // Linked while the project deployed from another repository, where
        // issue 3 is another issue.
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_group_issue_links \
             (project_id, error_group_id, provider, repository, number, url, title, state, \
              state_checked_at) \
             VALUES ($1, $2, 'github', 'acme/legacy', 3, \
                     'https://github.com/acme/legacy/issues/3', 'Legacy issue', 'open', NOW())",
            [project.into(), group.into()],
        ))
        .await
        .expect("old link");
        fake.states
            .lock()
            .expect("lock")
            .insert(3, IssueState::Closed);

        let (links, failed) = service
            .refresh_links(project, group)
            .await
            .expect("refresh");
        assert_eq!(failed, 1, "the other repository's issue is not refreshed");
        let by_url = |url: &str| links.iter().find(|l| l.url == url).cloned().expect("link");
        assert_eq!(by_url(&own.url).state.as_deref(), Some("closed"));
        let legacy = by_url("https://github.com/acme/legacy/issues/3");
        assert_eq!(legacy.state.as_deref(), Some("open"));
        assert_eq!(legacy.title, "Legacy issue");
    }

    #[tokio::test]
    async fn suspect_commits_follow_the_innermost_application_frame() {
        let test_db = test_db!("suspect commits");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let bare = create_group(db.as_ref(), project, GroupSpec::default()).await;
        event_with_frames(db.as_ref(), project, group).await;
        let service = service(&db);

        let without = service
            .suspect_commits(project, group)
            .await
            .expect("no integration");
        assert!(without.commits.is_empty());
        assert!(without.reason.is_some());
        assert_eq!(without.path, None);

        let fake = FakeRepository::on(github());
        service.set_source_control(fake.clone());
        let found = service
            .suspect_commits(project, group)
            .await
            .expect("commits");
        assert_eq!(found.path.as_deref(), Some("src/cart.ts"));
        assert_eq!(found.function.as_deref(), Some("total"));
        assert_eq!(found.lineno, Some(41));
        assert_eq!(found.commits.len(), 1);
        assert_eq!(found.reason, None);
        assert_eq!(
            fake.commit_calls.lock().expect("lock").as_slice(),
            &[("src/cart.ts".to_string(), None)],
            "without a deployment the default branch is read"
        );

        let none = service
            .suspect_commits(project, bare)
            .await
            .expect("no frames");
        assert!(none.commits.is_empty());
        assert!(none
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("no application frame")));
        let error = service
            .suspect_commits(project, 999_999)
            .await
            .expect_err("unknown group");
        assert!(matches!(
            error,
            ErrorTrackingError::GroupNotInProject {
                group_id: 999_999,
                ..
            }
        ));
    }

    fn sentry_event(project: i32, message: &str, file: &str) -> CreateErrorEventData {
        CreateErrorEventData {
            source: Some("sentry".into()),
            exception_type: Some("TypeError".into()),
            exception_value: Some(message.into()),
            project_id: project,
            raw_sentry_event: Some(json!({"exception": {"values": [{"type": "TypeError",
            "stacktrace": {"frames": [
                {"filename": "src/shared/http.ts", "function": "send", "in_app": true},
                {"filename": file, "function": message, "in_app": true}
            ]}}]}})),
            ..Default::default()
        }
    }

    /// An ingested event that fires a rule with `open_issue` opens one
    /// issue; an event below the rule's level does not.
    #[tokio::test]
    async fn an_ingested_error_that_fires_an_open_issue_rule_opens_an_issue() {
        let test_db = test_db!("rule-opened issues on ingest");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let tracking = ErrorTrackingService::new(db.clone());
        let fake = FakeRepository::on(github());
        tracking.source_control.set_source_control(fake.clone());
        let mut worker = tracking
            .take_issue_automation_worker()
            .expect("the worker is taken once");
        assert!(tracking.take_issue_automation_worker().is_none());
        tracking
            .alerts
            .create_rule(
                project,
                "Open an issue".into(),
                "new_issue".into(),
                json!({}),
                None,
                None,
                "High".into(),
                30,
                true,
                crate::services::error_alert_service::RuleActions {
                    open_issue: true,
                    min_event_count: None,
                    min_level: Some("error".into()),
                },
            )
            .await
            .expect("rule");

        let mut warning = sentry_event(project, "slowCheckout", "src/checkout.ts");
        if let Some(event) = warning.raw_sentry_event.as_mut() {
            event["level"] = json!("warning");
        }
        tracking
            .process_error_event_with_receipt(warning)
            .await
            .expect("ingest warning");
        tracking
            .process_error_event_with_receipt(sentry_event(project, "chargeCard", "src/pay.ts"))
            .await
            .expect("ingest error");
        worker.drain().await;

        let opened = fake.opened.lock().expect("lock").clone();
        assert_eq!(opened.len(), 1, "{opened:?}");
        assert!(opened[0].1.contains("chargeCard"), "{}", opened[0].1);
        let stats = tracking.issue_automation_stats();
        assert_eq!(stats.queued.load(Ordering::SeqCst), 1);
        assert_eq!(stats.opened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn ownership_rules_assign_new_groups_by_their_innermost_frame() {
        let test_db = test_db!("ownership rules");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let billing = create_user(db.as_ref(), "bea").await;
        let platform = create_user(db.as_ref(), "pau").await;
        let tracking = ErrorTrackingService::new(db.clone());
        let ownership = tracking.source_control.ownership.clone();
        let rule = |pattern: &str, owner_user_id: i32| ownership::OwnershipRuleInput {
            pattern: pattern.into(),
            owner_user_id,
        };

        let error = ownership
            .replace(project, &[rule("src/billing/", 987_654)])
            .await
            .expect_err("unknown owner");
        assert!(error.to_string().contains("987654"), "{error}");
        let error = ownership
            .replace(project, &[rule("../etc", billing)])
            .await
            .expect_err("bad pattern");
        assert!(matches!(error, ErrorTrackingError::Validation(_)));

        let (rules, previous) = ownership
            .replace(
                project,
                &[rule("src/shared/", platform), rule("src/billing/", billing)],
            )
            .await
            .expect("rules");
        assert!(previous.is_empty());
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[1].owner_name.as_deref(), Some("bea"));

        // The innermost frame is in billing: billing owns the group, though
        // the shared rule comes first and matches an outer frame.
        let receipt = tracking
            .process_error_event_with_receipt(sentry_event(
                project,
                "invoiceTotal",
                "src/billing/invoice.ts",
            ))
            .await
            .expect("ingest");
        assert_eq!(assignee(db.as_ref(), receipt.group_id).await, Some(billing));
        let details: serde_json::Value = db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT details FROM error_group_activity \
                 WHERE error_group_id = $1 AND kind = 'assigned'",
                [receipt.group_id.into()],
            ))
            .await
            .expect("activity")
            .expect("row")
            .try_get("", "details")
            .expect("details");
        assert_eq!(details["ownership_rule"], "src/billing/");

        // Another event of the group changes nothing; a group whose inner
        // frame matches no rule falls to the rule of an outer frame.
        let again = tracking
            .process_error_event_with_receipt(sentry_event(
                project,
                "invoiceTotal",
                "src/billing/invoice.ts",
            ))
            .await
            .expect("ingest again");
        assert_eq!(again.group_id, receipt.group_id);
        let other = tracking
            .process_error_event_with_receipt(sentry_event(project, "buildDocs", "docs/build.ts"))
            .await
            .expect("ingest other");
        assert_ne!(other.group_id, receipt.group_id);
        assert_eq!(assignee(db.as_ref(), other.group_id).await, Some(platform));

        let (rules, previous) = ownership.replace(project, &[]).await.expect("clear");
        assert!(rules.is_empty());
        assert_eq!(previous.len(), 2);
        assert!(!ownership.may_have_rules(project));
    }

    #[tokio::test]
    async fn a_search_that_finds_the_groups_earlier_issue_does_not_link_it_again() {
        let test_db = test_db!("earlier issue found by marker");
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let service = service(&db);
        let fake = FakeRepository::on(github());
        service.set_source_control(fake.clone());
        service
            .create_issue(project, group, Some("Cart total fails"), None, None)
            .await
            .expect("first issue");
        // Someone closed it; the group gets a new issue, and the answer to
        // opening it is lost before the provider lists it.
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE error_group_issue_links SET state = 'closed' WHERE error_group_id = $1",
            [group.into()],
        ))
        .await
        .expect("close");
        fake.fail_create_ambiguously.store(true, Ordering::SeqCst);

        let error = service
            .create_issue(project, group, Some("Cart total fails again"), None, None)
            .await
            .expect_err("the new issue is not found yet");
        assert!(
            matches!(error, ErrorTrackingError::SourceControl { .. }),
            "the search found only the earlier issue, which is not this attempt's: {error:?}"
        );
        // The claim is kept for the next attempt, which does not take the
        // earlier issue for this attempt's either.
        let again = service
            .create_issue(project, group, Some("Cart total fails again"), None, None)
            .await
            .expect_err("still being opened");
        assert!(
            matches!(again, ErrorTrackingError::IssueCreationInProgress { group_id } if group_id == group),
            "{again:?}"
        );
        let links = service.list_links(project, group).await.expect("links");
        assert_eq!(links.len(), 1, "only the earlier issue is linked");
    }
}
