// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests for [`super`].

use super::*;
use crate::compose::test_support::{deploy_request, disabled_executor};
use std::collections::HashSet;

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

fn defaults(compose: &str) -> RestartDefaults {
    ComposeExecutor::restart_defaults(compose, None, &[])
}

#[test]
fn only_services_that_must_keep_running_get_the_default() {
    let compose = r#"
services:
  web:
    image: example/web
    ports: ["127.0.0.1::8080"]
    depends_on:
      db: { condition: service_healthy }
      migrate: { condition: service_completed_successfully }
  db: { image: example/db }
  api:
    image: example/api
    healthcheck: { test: ["CMD", "true"] }
  routed: { image: example/routed }
  migrate: { image: example/web, command: migrate }
  worker: { image: example/web, command: work }
"#;
    let defaults = ComposeExecutor::restart_defaults(compose, None, &["routed".to_string()]);
    assert_eq!(defaults.applied, set(&["api", "db", "routed", "web"]));
    // `migrate` is known to be a task, so only `worker` is worth a message.
    assert_eq!(defaults.undecided, set(&["worker"]));
}

#[test]
fn a_plain_database_gets_the_default_and_its_one_shot_tasks_do_not() {
    let compose = r#"
services:
  web:
    image: example/web
    ports: ["127.0.0.1::8080"]
    depends_on: [db, cache]
  db: { image: "postgres:18", environment: { POSTGRES_PASSWORD: example } }
  cache: { image: "redis:8", command: redis-server --appendonly yes }
  dump: { image: "postgres:18", command: pg_dump -h db -f /backup/all.sql }
  flush: { image: "redis:8", command: [redis-cli, -h, cache, FLUSHALL] }
"#;
    let defaults = defaults(compose);
    assert_eq!(defaults.applied, set(&["cache", "db", "web"]));
    assert_eq!(defaults.undecided, set(&["dump", "flush"]));

    // The inline override can turn the service into a task.
    let inline = "services: { db: { command: pg_dump app } }\n";
    let changed = ComposeExecutor::restart_defaults(compose, Some(inline), &[]);
    assert_eq!(changed.applied, set(&["cache", "web"]));
}

#[test]
fn a_database_keeps_its_own_policy_and_can_be_waited_on_as_a_task() {
    for policy in [
        "restart: \"no\"",
        "restart: on-failure",
        "deploy: { restart_policy: { condition: none } }",
    ] {
        let compose = format!("services:\n  db:\n    image: postgres:18\n    {policy}\n");
        assert_eq!(defaults(&compose), RestartDefaults::default(), "{policy}");
        let plain = "services: { db: { image: \"postgres:18\" } }\n";
        let inline = format!("services:\n  db:\n    {policy}\n");
        assert_eq!(
            ComposeExecutor::restart_defaults(plain, Some(&inline), &[]),
            RestartDefaults::default(),
            "{policy}"
        );
    }
    let waited_on = r#"
services:
  init: { image: "postgres:18" }
  web:
    image: example/web
    depends_on: { init: { condition: service_completed_successfully } }
"#;
    assert!(!defaults(waited_on).applied.contains("init"));
    // Nor does readiness start to refuse its clean exit.
    let expectations = ComposeExecutor::readiness_expectations(waited_on, None, &[]);
    assert_eq!(expectations.why_long_running("init"), None);
}

/// The rule that keeps finished tasks from looping: whatever gets the default
/// already fails the deployment when it exits cleanly.
#[test]
fn every_service_with_the_default_must_keep_running() {
    let compose = r#"
services:
  web: { image: example/web, ports: ["8080"] }
  db: { image: "mariadb:11", command: --character-set-server=utf8mb4 }
  seed: { image: "mariadb:11", command: mariadb -h db app }
"#;
    let expectations = ComposeExecutor::readiness_expectations(compose, None, &[]);
    let defaults = defaults(compose);
    assert_eq!(defaults.applied, set(&["db", "web"]));
    for service in &defaults.applied {
        assert!(
            expectations.why_long_running(service).is_some(),
            "{service}"
        );
    }
    assert_eq!(expectations.why_long_running("seed"), None);
}

#[test]
fn a_policy_in_the_compose_file_is_kept() {
    for policy in [
        "restart: \"no\"",
        "restart: no",
        "restart: always",
        "restart: unless-stopped",
        "restart: on-failure",
        "restart: on-failure:3",
        "deploy: { restart_policy: { condition: none } }",
        "deploy: { restart_policy: { condition: on-failure, max_attempts: 2 } }",
    ] {
        let compose = format!(
            "services:\n  web:\n    image: example/web\n    ports: [\"8080\"]\n    {policy}\n"
        );
        assert_eq!(defaults(&compose), RestartDefaults::default(), "{policy}");
    }
}

#[test]
fn other_deploy_settings_and_an_empty_policy_are_not_a_policy() {
    for setting in [
        "deploy: { resources: { limits: { memory: 64M } } }",
        "restart: \"\"",
    ] {
        let compose = format!(
            "services:\n  web:\n    image: example/web\n    ports: [\"8080\"]\n    {setting}\n"
        );
        assert_eq!(defaults(&compose).applied, set(&["web"]), "{setting}");
    }
}

#[test]
fn a_policy_in_the_inline_override_is_kept() {
    let compose = "services:\n  web:\n    image: example/web\n    ports: [\"8080\"]\n";
    for policy in [
        "restart: \"no\"",
        "restart: always",
        "deploy: { restart_policy: { condition: none } }",
    ] {
        let inline = format!("services:\n  web:\n    {policy}\n");
        let defaults = ComposeExecutor::restart_defaults(compose, Some(&inline), &[]);
        assert_eq!(defaults, RestartDefaults::default(), "{policy}");
    }
    // An override that is about something else leaves the default in place.
    let inline = "services:\n  web:\n    environment: { A: b }\n";
    let defaults = ComposeExecutor::restart_defaults(compose, Some(inline), &[]);
    assert_eq!(defaults.applied, set(&["web"]));
}

#[test]
fn a_task_others_wait_for_never_gets_the_default() {
    // It inherits a healthcheck, which would otherwise make it long-running.
    let compose = r#"
x-app: &app
  image: example/web
  healthcheck: { test: ["CMD", "true"] }
services:
  migrate: { <<: *app, command: migrate }
  web:
    <<: *app
    depends_on: { migrate: { condition: service_completed_successfully } }
"#;
    let defaults = defaults(compose);
    assert_eq!(defaults.applied, set(&["web"]));
    assert_eq!(defaults.undecided, set(&[]));
}

#[test]
fn an_override_can_change_what_a_dependency_is_waited_for() {
    let compose = r#"
services:
  web:
    image: example/web
    restart: always
    depends_on: { db: { condition: service_completed_successfully } }
  db: { image: example/db }
"#;
    let inline = "services: { web: { depends_on: { db: { condition: service_healthy } } } }\n";
    assert_eq!(defaults(compose), RestartDefaults::default());
    let changed = ComposeExecutor::restart_defaults(compose, Some(inline), &[]);
    assert_eq!(changed.applied, set(&["db"]));

    // The short form means `service_started`; an entry without a condition
    // keeps the earlier one.
    for (depends_on, undecided) in [
        ("[db]", set(&["db"])),
        ("{ db: { required: true } }", set(&[])),
    ] {
        let inline = format!("services: {{ web: {{ depends_on: {depends_on} }} }}\n");
        let changed = ComposeExecutor::restart_defaults(compose, Some(&inline), &[]);
        assert_eq!(changed.undecided, undecided, "{depends_on}");
    }

    // Another service still waits for it to complete.
    let compose = format!(
        "{compose}  job:\n    image: example/job\n    restart: \"no\"\n    \
         depends_on: {{ db: {{ condition: service_completed_successfully }} }}\n"
    );
    assert_eq!(
        ComposeExecutor::restart_defaults(&compose, Some(inline), &[]),
        RestartDefaults::default()
    );
}

#[test]
fn settings_inherited_through_merge_keys_count() {
    let compose = r#"
x-pinned: &pinned { restart: "no" }
x-public: &public { ports: ["8080"] }
services:
  pinned: { <<: [*pinned, *public], image: example/web }
  public: { <<: *public, image: example/web }
"#;
    let defaults = defaults(compose);
    assert_eq!(defaults.applied, set(&["public"]));
    assert_eq!(defaults.undecided, set(&[]));
}

#[test]
fn an_unreadable_document_gets_no_defaults() {
    assert_eq!(defaults("{{{"), RestartDefaults::default());
    let compose = "services:\n  web: { image: example/web, ports: [\"8080\"] }\n";
    assert_eq!(
        ComposeExecutor::restart_defaults(compose, Some("{{{"), &[]),
        RestartDefaults::default()
    );
}

#[test]
fn the_warning_names_only_undecided_services_that_run() {
    let defaults = RestartDefaults {
        applied: set(&["web"]),
        undecided: set(&["migrate", "queue", "worker"]),
    };
    assert_eq!(defaults.undecided_warning(["web"]), None);
    let warning = defaults
        .undecided_warning(["worker", "web", "queue"])
        .expect("two undecided services run");
    assert!(warning.contains("'queue', 'worker'"), "{warning}");
    assert!(!warning.contains("migrate"), "{warning}");
    assert!(warning.contains("restart: unless-stopped"), "{warning}");
}

/// The generated override carries the default; the user's own document and what
/// readiness reads stay as they were.
#[tokio::test]
async fn the_default_is_written_to_the_generated_override_only() {
    let data = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let compose = "services:\n  web:\n    image: example/web\n    ports: [\"127.0.0.1::8080\"]\n  \
                   pinned:\n    image: example/web\n    ports: [\"127.0.0.1::8081\"]\n    \
                   restart: \"no\"\n  task:\n    image: example/web\n";
    let request = deploy_request(compose, "docker-compose.yml");
    let executor = disabled_executor(data.path().to_path_buf());
    executor
        .write_compose_files(project.path(), &request, "generation")
        .await
        .unwrap();

    let read = |name: &str| std::fs::read_to_string(project.path().join(name)).unwrap();
    assert_eq!(read("docker-compose.yml"), compose);
    let generated: YamlValue =
        yaml_serde::from_str(&read("docker-compose.temps-security.yml")).unwrap();
    let restart = |service: &str| generated["services"][service].get("restart").cloned();
    assert_eq!(
        restart("web"),
        Some(YamlValue::String("unless-stopped".to_string()))
    );
    assert_eq!(restart("pinned"), None);
    assert_eq!(restart("task"), None);

    // Written again once the images are known; the default must survive that.
    executor
        .write_security_override(
            project.path(),
            &request,
            &HashSet::from(["web".to_string()]),
        )
        .await
        .unwrap();
    let again: YamlValue =
        yaml_serde::from_str(&read("docker-compose.temps-security.yml")).unwrap();
    assert_eq!(
        again["services"]["web"]["restart"].as_str(),
        Some(DEFAULT_RESTART_POLICY)
    );
}
