// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::{ConnectionTrait, DatabaseConnection};

use super::*;
use crate::test_support::{
    database, digest, follow_tag, insert_attempt_deployment, insert_deployment, reload, resolved,
    saved_source, AnonymousAccess, RecordingAudit, RecordingNotifications, RecordingQueue,
    ScriptedRegistry, ENVIRONMENT, OTHER_ENVIRONMENT, PROJECT, USER,
};

struct Harness {
    db: Arc<DatabaseConnection>,
    sources: Arc<ImageSourceService>,
    registry: Arc<ScriptedRegistry>,
    queue: Arc<RecordingQueue>,
    audit: Arc<RecordingAudit>,
    notifications: Arc<RecordingNotifications>,
    reconciler: Arc<ImageReconciler>,
}

fn harness(
    db: Arc<DatabaseConnection>,
    registry: Arc<ScriptedRegistry>,
    queue: Arc<RecordingQueue>,
) -> Harness {
    let sources = Arc::new(ImageSourceService::new(db.clone()));
    let audit = RecordingAudit::new();
    let notifications = RecordingNotifications::new(true);
    let reconciler = Arc::new(ImageReconciler::new(
        sources.clone(),
        registry.clone(),
        Arc::new(AnonymousAccess),
        queue.clone(),
        audit.clone(),
        Some(notifications.clone()),
    ));
    Harness {
        db,
        sources,
        registry,
        queue,
        audit,
        notifications,
        reconciler,
    }
}

/// Make every source due again, as if its interval had passed.
async fn interval_passes(db: &DatabaseConnection) {
    db.execute_unprepared(
        "UPDATE environment_image_sources SET next_scan_at = now() - interval '1 second'",
    )
    .await
    .expect("make sources due");
}

fn rate_limited(retry_after_seconds: Option<u64>) -> RegistryError {
    RegistryError::RateLimited {
        host: "ghcr.io".to_string(),
        retry_after_seconds,
    }
}

#[tokio::test]
async fn a_new_digest_queues_one_pinned_deployment_as_the_system_user() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;

    assert_eq!(h.reconciler.tick().await.unwrap(), 1);

    let pinned = format!("ghcr.io/org/app@{}", digest('a'));
    let jobs = h.queue.image_jobs();
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    assert_eq!(job.project_id, PROJECT);
    assert_eq!(job.target_environment_id, Some(ENVIRONMENT));
    assert_eq!(job.image_ref, pinned, "deployed by digest, never by tag");
    assert!(
        !job.docker_socket_authorized,
        "an automated deployment carries no authority over host Docker access"
    );
    assert_eq!(job.recovery_of_deployment_id, None);
    assert_eq!(
        job.image_automation,
        Some(ImageAutomationTrigger {
            source_id: source.id,
            tag: "latest".to_string(),
            digest: digest('a'),
            attempt_id: reload(&h.db, source.id).await.attempt_id,
        })
    );

    let stored = reload(&h.db, source.id).await;
    assert!(stored.attempt_id.is_some());
    assert_eq!(stored.last_attempted_digest, Some(digest('a')));
    assert_eq!(stored.last_scan_status.as_deref(), Some("ok"));

    let entries = h.audit.entries();
    assert_eq!(entries.len(), 1);
    let (operation, user_id, body) = &entries[0];
    assert_eq!(operation, "IMAGE_AUTOMATION_DEPLOYMENT_REQUESTED");
    assert_eq!(*user_id, Some(0), "Temps deployed this, not a person");
    assert!(body.contains(&digest('a')), "{body}");
    assert!(
        body.contains(&format!(r#""configured_by":{USER}"#)),
        "{body}"
    );
    assert_eq!(
        h.registry.calls(),
        vec![("ghcr.io/org/app".to_string(), None)]
    );
}

#[tokio::test]
async fn an_unchanged_registry_deploys_nothing_more() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    saved_source(&h.sources).await;
    h.reconciler.tick().await.unwrap();

    assert_eq!(
        h.reconciler.tick().await.unwrap(),
        0,
        "not due again until its interval has passed"
    );
    interval_passes(&h.db).await;
    assert_eq!(h.reconciler.tick().await.unwrap(), 1);
    interval_passes(&h.db).await;
    assert_eq!(h.reconciler.tick().await.unwrap(), 1);

    assert_eq!(h.queue.image_jobs().len(), 1);
    assert_eq!(h.audit.entries().len(), 1);
    assert_eq!(h.registry.calls().len(), 3);
}

/// ADR-140 D4. An operator rolled the environment back because the new image
/// is bad. The registry still serves that image; the poller must leave the
/// rollback alone until something new is pushed.
#[tokio::test]
async fn a_rollback_is_not_undone_until_the_registry_changes() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('b')),
        RecordingQueue::new(),
    );
    // Staging: a rollback there leaves the source running.
    let source = h
        .sources
        .put(
            PROJECT,
            OTHER_ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "latest"),
            Some(USER),
        )
        .await
        .unwrap()
        .after;
    h.reconciler.tick().await.unwrap();
    let first = h.queue.image_jobs().remove(0);
    insert_attempt_deployment(&h.db, 7300, OTHER_ENVIRONMENT, "stopped", &first).await;

    // The rollback: the environment now runs the previous image again.
    h.db.execute_unprepared(&format!(
        "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
             image_name, created_at, updated_at) \
         VALUES (7301, {PROJECT}, {OTHER_ENVIRONMENT}, 'shop-3', 'completed', \
             '{{\"isRollback\": true}}'::jsonb, 'ghcr.io/org/app@{}', now(), now()); \
         UPDATE environments SET current_deployment_id = 7301 WHERE id = {OTHER_ENVIRONMENT}",
        digest('a')
    ))
    .await
    .unwrap();

    for _ in 0..3 {
        interval_passes(&h.db).await;
        let claimed = h.sources.claim_due(8).await.unwrap();
        assert_eq!(h.reconciler.scan(&claimed[0]).await, ScanOutcome::Unchanged);
    }
    assert_eq!(
        h.queue.image_jobs().len(),
        1,
        "the rolled-back environment was re-upgraded"
    );

    // A fix is pushed.
    h.registry.serve(Ok(Some(resolved("latest", &digest('c')))));
    interval_passes(&h.db).await;
    h.reconciler.tick().await.unwrap();

    let jobs = h.queue.image_jobs();
    assert_eq!(jobs.len(), 2);
    assert_eq!(
        jobs[1].image_ref,
        format!("ghcr.io/org/app@{}", digest('c'))
    );
    assert_eq!(
        reload(&h.db, source.id).await.last_attempted_digest,
        Some(digest('c'))
    );
}

/// ADR-140 D5. Two control-plane processes share one database.
#[tokio::test]
async fn two_reconcilers_on_one_database_deploy_once() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let registry = ScriptedRegistry::serving("latest", &digest('a'));
    let queue = RecordingQueue::new();
    let first = harness(db.clone(), registry.clone(), queue.clone());
    let second = harness(db.clone(), registry.clone(), queue.clone());
    saved_source(&first.sources).await;

    let (a, b) = tokio::join!(first.reconciler.tick(), second.reconciler.tick());

    assert_eq!(a.unwrap() + b.unwrap(), 1, "one of them claimed the source");
    assert_eq!(queue.image_jobs().len(), 1);
    assert_eq!(
        registry.calls().len(),
        1,
        "and only that one asked the registry"
    );
}

/// The claim is the first guard. The compare-and-set on the attempted digest
/// is the second: even two scans holding the same row deploy once.
#[tokio::test]
async fn two_scans_of_the_same_row_deploy_once() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;

    let (a, b) = tokio::join!(h.reconciler.scan(&source), h.reconciler.scan(&source));

    let mut outcomes = [a, b];
    outcomes.sort_by_key(|outcome| matches!(outcome, ScanOutcome::Superseded));
    assert_eq!(
        outcomes,
        [
            ScanOutcome::Deployed {
                image_ref: format!("ghcr.io/org/app@{}", digest('a'))
            },
            ScanOutcome::Superseded,
        ]
    );
    assert_eq!(h.queue.image_jobs().len(), 1);
}

#[tokio::test]
async fn a_source_repointed_during_its_scan_deploys_nothing_from_that_scan() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let read_by_the_scan = saved_source(&h.sources).await;
    let repointed = h
        .sources
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/other", "latest"),
            Some(USER),
        )
        .await
        .unwrap()
        .after;

    assert_eq!(
        h.reconciler.scan(&read_by_the_scan).await,
        ScanOutcome::Superseded
    );

    assert!(h.queue.image_jobs().is_empty());
    assert_eq!(reload(&h.db, repointed.id).await, repointed);
}

#[tokio::test]
async fn an_environment_already_running_the_digest_is_recorded_not_redeployed() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    h.db.execute_unprepared(&format!(
        "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
             image_name, created_at, updated_at) \
         VALUES (7301, {PROJECT}, {ENVIRONMENT}, 'shop-1', 'completed', '{{}}'::jsonb, \
             'ghcr.io/org/app@{}', now(), now()); \
         UPDATE environments SET current_deployment_id = 7301 WHERE id = {ENVIRONMENT}",
        digest('a')
    ))
    .await
    .unwrap();

    assert_eq!(
        h.reconciler.scan(&source).await,
        ScanOutcome::AlreadyRunning
    );

    assert!(h.queue.image_jobs().is_empty());
    assert!(h.audit.entries().is_empty());
    assert_eq!(
        reload(&h.db, source.id).await.last_attempted_digest,
        Some(digest('a'))
    );
}

#[tokio::test]
async fn the_new_deployment_keeps_the_command_and_health_check_of_the_old_one() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('b')),
        RecordingQueue::new(),
    );
    saved_source(&h.sources).await;
    h.db.execute_unprepared(&format!(
        "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
             image_name, created_at, updated_at) \
         VALUES (7301, {PROJECT}, {ENVIRONMENT}, 'shop-1', 'completed', \
             '{{\"healthCheckPath\": \"/healthz\", \"command\": [\"serve\"]}}'::jsonb, \
             'ghcr.io/org/app:latest', now(), now()); \
         UPDATE environments SET current_deployment_id = 7301 WHERE id = {ENVIRONMENT}"
    ))
    .await
    .unwrap();

    h.reconciler.tick().await.unwrap();

    let jobs = h.queue.image_jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].health_check_path.as_deref(), Some("/healthz"));
    assert_eq!(jobs[0].command, Some(vec!["serve".to_string()]));
}

#[tokio::test]
async fn no_qualifying_tag_is_shown_and_deploys_nothing() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([Ok(None)]),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;

    assert_eq!(h.reconciler.scan(&source).await, ScanOutcome::NoMatchingTag);

    let stored = reload(&h.db, source.id).await;
    assert_eq!(stored.last_scan_status.as_deref(), Some("no_match"));
    assert_eq!(stored.last_seen_tag, None);
    assert_eq!(stored.consecutive_failures, 0);
    assert!(h.queue.image_jobs().is_empty());
}

#[tokio::test]
async fn a_failing_registry_backs_off_and_a_recovery_resets_it() {
    let Some(test) = database().await else { return };
    let unreachable = RegistryError::Transport {
        host: "ghcr.io".to_string(),
        operation: "resolve the tag's digest",
        reason: "the connection could not be established".to_string(),
    };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([Err(unreachable.clone())]),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;

    let mut waits = Vec::new();
    for _ in 0..3 {
        interval_passes(&h.db).await;
        let claimed = h.sources.claim_due(8).await.unwrap();
        assert!(matches!(
            h.reconciler.scan(&claimed[0]).await,
            ScanOutcome::Failed { .. }
        ));
        let stored = reload(&h.db, source.id).await;
        waits.push((stored.next_scan_at - chrono::Utc::now()).num_seconds());
    }

    let stored = reload(&h.db, source.id).await;
    assert_eq!(stored.consecutive_failures, 3);
    assert_eq!(stored.last_scan_status.as_deref(), Some("failed"));
    assert_eq!(
        stored.last_scan_error.as_deref(),
        Some(unreachable.to_string().as_str())
    );
    for (wait, expected) in waits.iter().zip([300, 600, 1200]) {
        assert!((wait - expected).abs() <= 10, "{waits:?}");
    }
    assert!(h.queue.image_jobs().is_empty());

    h.registry.serve(Ok(Some(resolved("latest", &digest('a')))));
    interval_passes(&h.db).await;
    h.reconciler.tick().await.unwrap();

    let recovered = reload(&h.db, source.id).await;
    assert_eq!(recovered.consecutive_failures, 0);
    assert_eq!(recovered.last_scan_error, None);
    assert_eq!(h.queue.image_jobs().len(), 1);
}

#[tokio::test]
async fn a_rate_limit_holds_back_every_source_on_that_registry_only() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([Err(rate_limited(Some(900)))]),
        RecordingQueue::new(),
    );
    let limited = saved_source(&h.sources).await;
    let same_registry = h
        .sources
        .put(
            PROJECT,
            OTHER_ENVIRONMENT,
            follow_tag("ghcr.io/org/api", "latest"),
            Some(USER),
        )
        .await
        .unwrap()
        .after;

    assert!(matches!(
        h.reconciler.scan(&limited).await,
        ScanOutcome::Failed { .. }
    ));

    let seconds_until = |at: chrono::DateTime<chrono::Utc>| (at - chrono::Utc::now()).num_seconds();
    assert!(
        (seconds_until(reload(&h.db, limited.id).await.next_scan_at) - 900).abs() <= 10,
        "the wait the registry asked for wins over the one-interval backoff"
    );
    assert!(
        (seconds_until(reload(&h.db, same_registry.id).await.next_scan_at) - 900).abs() <= 10,
        "its neighbour on the same registry waits too"
    );
    assert_eq!(
        reload(&h.db, same_registry.id).await.consecutive_failures,
        0,
        "waiting is not failing"
    );

    // A source on another registry is not held back.
    let hub = h
        .sources
        .put(
            PROJECT,
            OTHER_ENVIRONMENT,
            follow_tag("nginx", "stable"),
            Some(USER),
        )
        .await
        .unwrap()
        .after;
    assert_eq!(
        h.reconciler.scan(&limited).await,
        ScanOutcome::Deferred,
        "this process remembers the limit"
    );
    // Another control plane finds out by itself.
    let other = harness(h.db.clone(), h.registry.clone(), RecordingQueue::new());
    assert!(matches!(
        other.reconciler.scan(&limited).await,
        ScanOutcome::Failed { .. }
    ));
    assert!(seconds_until(reload(&h.db, hub.id).await.next_scan_at) <= 5);
}

#[tokio::test]
async fn a_rate_limit_with_an_absurd_wait_is_capped() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([Err(rate_limited(Some(u64::MAX)))]),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;

    h.reconciler.scan(&source).await;

    let wait = (reload(&h.db, source.id).await.next_scan_at - chrono::Utc::now()).num_seconds();
    assert!((wait - 3600).abs() <= 10, "{wait}");
}

#[tokio::test]
async fn a_deployment_that_could_not_be_queued_is_tried_again() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::failing_once(),
    );
    let source = saved_source(&h.sources).await;

    let outcome = h.reconciler.scan(&source).await;

    assert!(
        matches!(&outcome, ScanOutcome::Failed { message } if message.contains("queue")),
        "{outcome:?}"
    );
    let stored = reload(&h.db, source.id).await;
    assert_eq!(
        stored.last_attempted_digest, None,
        "a digest that was never queued must not count as attempted"
    );
    assert_eq!(stored.last_scan_status.as_deref(), Some("failed"));
    assert!(h.audit.entries().is_empty());

    interval_passes(&h.db).await;
    h.reconciler.tick().await.unwrap();

    assert_eq!(h.queue.image_jobs().len(), 1);
    assert_eq!(
        reload(&h.db, source.id).await.last_attempted_digest,
        Some(digest('a'))
    );
}

#[tokio::test]
async fn a_project_that_stopped_being_deployable_is_not_deployed() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    h.db.execute_unprepared(&format!(
        "UPDATE projects SET hosting = 'external' WHERE id = {PROJECT}"
    ))
    .await
    .unwrap();

    let outcome = h.reconciler.scan(&source).await;

    assert!(
        matches!(&outcome, ScanOutcome::Failed { message } if message.contains("runs outside")),
        "{outcome:?}"
    );
    assert!(h.queue.image_jobs().is_empty());
    assert_eq!(reload(&h.db, source.id).await.last_attempted_digest, None);
}

#[tokio::test]
async fn a_paused_source_is_not_scanned() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let mut paused = follow_tag("ghcr.io/org/app", "latest");
    paused.paused = Some(true);
    h.sources
        .put(PROJECT, ENVIRONMENT, paused, Some(USER))
        .await
        .unwrap();

    assert_eq!(h.reconciler.tick().await.unwrap(), 0);

    assert!(h.registry.calls().is_empty());
    assert!(h.queue.image_jobs().is_empty());
}

#[tokio::test]
async fn a_sync_with_redeploy_deploys_the_same_digest_again() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    saved_source(&h.sources).await;
    h.reconciler.tick().await.unwrap();

    h.sources
        .request_sync(PROJECT, ENVIRONMENT, false)
        .await
        .unwrap();
    h.reconciler.tick().await.unwrap();
    assert_eq!(h.queue.image_jobs().len(), 1, "a plain sync only scans");

    h.sources
        .request_sync(PROJECT, ENVIRONMENT, true)
        .await
        .unwrap();
    h.reconciler.tick().await.unwrap();
    assert_eq!(h.queue.image_jobs().len(), 2);
}

#[tokio::test]
async fn a_tick_drains_more_sources_than_one_claim_holds() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let total = CLAIM_BATCH as i32 + 3;
    for index in 0..total {
        let environment = 7400 + index;
        h.db.execute_unprepared(&format!(
            "INSERT INTO environments(id, name, slug, subdomain, host, upstreams, project_id, \
                 created_at, updated_at) \
             VALUES ({environment}, 'Env {index}', 'env-{index}', 'shop-env-{index}', '', '[]', \
                 {PROJECT}, now(), now())"
        ))
        .await
        .unwrap();
        h.sources
            .put(
                PROJECT,
                environment,
                follow_tag("ghcr.io/org/app", "latest"),
                Some(USER),
            )
            .await
            .unwrap();
    }

    assert_eq!(h.reconciler.tick().await.unwrap(), total as usize);
    assert_eq!(h.queue.image_jobs().len(), total as usize);
}

#[test]
fn backoff_doubles_from_one_interval_up_to_the_ceiling() {
    assert_eq!(backoff(300, 0), Duration::from_secs(300));
    assert_eq!(backoff(300, 1), Duration::from_secs(600));
    assert_eq!(backoff(300, 3), Duration::from_secs(2400));
    assert_eq!(backoff(300, 10), MAX_BACKOFF);
    assert_eq!(backoff(86_400, 0), MAX_BACKOFF);
    // Values that should never be stored still produce a bounded wait.
    assert_eq!(backoff(300, i32::MAX), MAX_BACKOFF);
    assert_eq!(backoff(300, -4), Duration::from_secs(300));
    assert_eq!(backoff(0, 0), Duration::from_secs(1));
    assert_eq!(backoff(-10, 2), Duration::from_secs(4));
}

// ---------------------------------------------------------------------------
// Rollbacks, other people's deployments, lost and failed attempts
// ---------------------------------------------------------------------------

const ROLLBACK: &str = r#"{"isRollback": true}"#;

async fn scan_again(h: &Harness) -> ScanOutcome {
    interval_passes(&h.db).await;
    let claimed = h.sources.claim_due(8).await.unwrap();
    assert_eq!(claimed.len(), 1, "one source is due");
    h.reconciler.scan(&claimed[0]).await
}

/// ADR-140 D10. The rollback path pauses the source itself; this is a
/// rollback that could not (it was rebuilt from source, or the process died).
/// A newer image must still not replace it.
#[tokio::test]
async fn a_rolled_back_production_environment_is_paused_instead_of_upgraded() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    h.reconciler.tick().await.unwrap();
    let job = h.queue.image_jobs().remove(0);
    insert_attempt_deployment(&h.db, 7300, ENVIRONMENT, "completed", &job).await;
    insert_deployment(&h.db, 7301, ENVIRONMENT, "completed", "{}", ROLLBACK).await;
    h.registry.serve(Ok(Some(resolved("latest", &digest('b')))));

    assert_eq!(
        scan_again(&h).await,
        ScanOutcome::PausedAfterRollback {
            deployment_id: 7301
        }
    );

    assert_eq!(h.queue.image_jobs().len(), 1, "nothing new was deployed");
    let stored = reload(&h.db, source.id).await;
    assert!(stored.paused);
    assert_eq!(stored.pause_reason.as_deref(), Some("rollback"));
    assert_eq!(stored.paused_by_deployment_id, Some(7301));
    assert!(stored.paused_at.is_some());
    let entries = h.audit.entries();
    let (operation, user_id, body) = entries.last().unwrap();
    assert_eq!(operation, "IMAGE_SOURCE_PAUSED_AFTER_ROLLBACK");
    assert_eq!(*user_id, Some(0));
    assert!(body.contains(r#""rollback_deployment_id":7301"#), "{body}");

    // Resuming confirms the rollback: the same one does not pause it again.
    let mut resume = follow_tag("ghcr.io/org/app", "latest");
    resume.paused = Some(false);
    let resumed = h
        .sources
        .put(PROJECT, ENVIRONMENT, resume, Some(USER))
        .await
        .unwrap()
        .after;
    assert_eq!(resumed.pause_reason, None);
    assert_eq!(resumed.paused_by_deployment_id, None);
    assert!(matches!(scan_again(&h).await, ScanOutcome::Deployed { .. }));
}

#[tokio::test]
async fn an_update_waits_for_a_deployment_somebody_else_started() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    insert_deployment(
        &h.db,
        7301,
        ENVIRONMENT,
        "running",
        r#"{"trigger": "manual"}"#,
        "{}",
    )
    .await;

    let outcome = scan_again(&h).await;
    assert!(
        matches!(&outcome, ScanOutcome::Held { reason } if reason.contains("7301")),
        "{outcome:?}"
    );
    let stored = reload(&h.db, source.id).await;
    assert_eq!(stored.last_scan_status.as_deref(), Some("held"));
    assert_eq!(stored.last_seen_digest, Some(digest('a')));
    assert_eq!(
        stored.last_attempted_digest, None,
        "it is still to be deployed"
    );

    h.db.execute_unprepared("UPDATE deployments SET state = 'completed' WHERE id = 7301")
        .await
        .unwrap();
    assert!(matches!(scan_again(&h).await, ScanOutcome::Deployed { .. }));
}

#[tokio::test]
async fn an_update_waits_while_the_environment_is_paused() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    saved_source(&h.sources).await;
    insert_deployment(&h.db, 7301, ENVIRONMENT, "paused", "{}", "{}").await;
    h.db.execute_unprepared(&format!(
        "UPDATE environments SET current_deployment_id = 7301 WHERE id = {ENVIRONMENT}"
    ))
    .await
    .unwrap();

    let outcome = scan_again(&h).await;

    assert!(
        matches!(&outcome, ScanOutcome::Held { reason } if reason.contains("paused")),
        "{outcome:?}"
    );
    assert!(h.queue.image_jobs().is_empty());
}

/// The newer image of a source replaces its older one, even one that is still
/// rolling out or waiting for an approval.
#[tokio::test]
async fn a_newer_image_does_not_wait_for_the_source_s_own_older_one() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    saved_source(&h.sources).await;
    h.reconciler.tick().await.unwrap();
    let job = h.queue.image_jobs().remove(0);
    insert_attempt_deployment(&h.db, 7301, ENVIRONMENT, "pending", &job).await;

    h.registry.serve(Ok(Some(resolved("latest", &digest('b')))));
    assert!(matches!(scan_again(&h).await, ScanOutcome::Deployed { .. }));
}

/// ADR-140 D12. The in-memory queue loses its jobs with the process.
#[tokio::test]
async fn a_lost_deployment_job_is_sent_again_as_the_same_attempt() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    saved_source(&h.sources).await;
    h.reconciler.tick().await.unwrap();

    assert_eq!(
        scan_again(&h).await,
        ScanOutcome::Unchanged,
        "the job may still be waiting in the queue"
    );
    let ten_minutes_pass = "UPDATE environment_image_sources \
         SET last_attempted_at = last_attempted_at - interval '11 minutes'";
    h.db.execute_unprepared(ten_minutes_pass).await.unwrap();
    assert!(matches!(scan_again(&h).await, ScanOutcome::Deployed { .. }));

    let jobs = h.queue.image_jobs();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0].image_automation, jobs[1].image_automation);
    assert_eq!(h.audit.entries().len(), 1, "one decision, audited once");

    // Not over an environment a person paused after it was lost, though:
    // pausing adds no deployment that would give the decision away.
    insert_deployment(&h.db, 7201, ENVIRONMENT, "paused", "{}", "{}").await;
    h.db.execute_unprepared(&format!(
        "UPDATE environments SET current_deployment_id = 7201 WHERE id = {ENVIRONMENT}; \
         UPDATE environment_image_sources SET attempt_baseline_deployment_id = 7201"
    ))
    .await
    .unwrap();
    h.db.execute_unprepared(ten_minutes_pass).await.unwrap();
    let outcome = scan_again(&h).await;
    assert!(
        matches!(&outcome, ScanOutcome::Held { reason } if reason.contains("paused")),
        "{outcome:?}"
    );
    assert_eq!(h.queue.image_jobs().len(), 2);
    h.db.execute_unprepared("UPDATE deployments SET state = 'completed' WHERE id = 7201")
        .await
        .unwrap();

    // Once it is a deployment, no time passing sends it again.
    insert_attempt_deployment(&h.db, 7301, ENVIRONMENT, "completed", &jobs[1]).await;
    h.db.execute_unprepared(ten_minutes_pass).await.unwrap();
    assert_eq!(scan_again(&h).await, ScanOutcome::Unchanged);

    // Unless a restart of the control plane cut that deployment short.
    h.db.execute_unprepared(
        "UPDATE deployments SET state = 'failed', \
             cancelled_reason = 'Control plane restarted during deployment' WHERE id = 7301",
    )
    .await
    .unwrap();
    assert!(matches!(scan_again(&h).await, ScanOutcome::Deployed { .. }));
}

#[tokio::test]
async fn a_lost_job_is_not_sent_over_what_somebody_deployed_since() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    saved_source(&h.sources).await;
    h.reconciler.tick().await.unwrap();
    insert_deployment(&h.db, 7301, ENVIRONMENT, "completed", "{}", "{}").await;
    h.db.execute_unprepared(
        "UPDATE environment_image_sources \
         SET last_attempted_at = last_attempted_at - interval '1 hour'",
    )
    .await
    .unwrap();

    let outcome = scan_again(&h).await;

    assert!(
        matches!(&outcome, ScanOutcome::Held { reason } if reason.contains("7301")),
        "{outcome:?}"
    );
    assert_eq!(h.queue.image_jobs().len(), 1);
}

/// ADR-140 D4. Neither while the tag stays, nor when it moves away and back.
#[tokio::test]
async fn a_digest_that_failed_is_not_deployed_again_until_asked() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    h.reconciler.tick().await.unwrap();
    let bad = h.queue.image_jobs().remove(0);
    insert_attempt_deployment(&h.db, 7301, ENVIRONMENT, "failed", &bad).await;
    h.db.execute_unprepared(
        "UPDATE environment_image_sources \
         SET last_attempted_at = last_attempted_at - interval '1 hour'",
    )
    .await
    .unwrap();
    assert_eq!(scan_again(&h).await, ScanOutcome::Unchanged);

    h.registry.serve(Ok(Some(resolved("latest", &digest('b')))));
    assert!(matches!(scan_again(&h).await, ScanOutcome::Deployed { .. }));
    let good = h.queue.image_jobs().remove(1);
    insert_attempt_deployment(&h.db, 7302, ENVIRONMENT, "completed", &good).await;

    h.registry.serve(Ok(Some(resolved("latest", &digest('a')))));
    for _ in 0..2 {
        let outcome = scan_again(&h).await;
        assert!(
            matches!(&outcome, ScanOutcome::Held { reason } if reason.contains("7301")),
            "{outcome:?}"
        );
    }
    assert_eq!(h.queue.image_jobs().len(), 2);

    let history = h
        .sources
        .history(&reload(&h.db, source.id).await)
        .await
        .unwrap();
    let failed = history.last_failed.unwrap();
    assert_eq!(failed.deployment_id, 7301);
    assert_eq!(failed.digest, Some(digest('a')));
    let deployed = history.last_deployed.unwrap();
    assert_eq!(deployed.deployment_id, 7302);
    assert_eq!(deployed.digest, Some(digest('b')));
    assert_eq!(history.last_attempt.unwrap().deployment_id, 7302);

    h.sources
        .request_sync(PROJECT, ENVIRONMENT, true)
        .await
        .unwrap();
    assert!(matches!(scan_again(&h).await, ScanOutcome::Deployed { .. }));
}

// ---------------------------------------------------------------------------
// Registry hosts and notifications
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sources_already_claimed_leave_a_rate_limited_registry_alone() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([Err(rate_limited(Some(900)))]),
        RecordingQueue::new(),
    );
    let first = saved_source(&h.sources).await;
    let second = h
        .sources
        .put(
            PROJECT,
            OTHER_ENVIRONMENT,
            follow_tag("ghcr.io/org/api", "latest"),
            Some(USER),
        )
        .await
        .unwrap()
        .after;

    assert!(matches!(
        h.reconciler.scan(&first).await,
        ScanOutcome::Failed { .. }
    ));
    assert_eq!(h.reconciler.scan(&second).await, ScanOutcome::Deferred);

    assert_eq!(h.registry.calls().len(), 1);
    assert_eq!(reload(&h.db, second.id).await.last_scan_status, None);
}

/// Somebody asked for the scan of a source that is read once a day.
#[tokio::test]
async fn a_scan_a_registry_held_back_runs_when_the_wait_ends_not_an_interval_later() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([Err(rate_limited(Some(600)))]),
        RecordingQueue::new(),
    );
    let first = saved_source(&h.sources).await;
    h.reconciler.scan(&first).await;
    let mut daily = follow_tag("ghcr.io/org/api", "latest");
    daily.interval_seconds = Some(86_400);
    let second = h
        .sources
        .put(PROJECT, OTHER_ENVIRONMENT, daily, Some(USER))
        .await
        .unwrap()
        .after;

    assert_eq!(h.reconciler.tick().await.unwrap(), 1);

    assert_eq!(h.registry.calls().len(), 1, "the registry was left alone");
    let wait = reload(&h.db, second.id).await.next_scan_at - chrono::Utc::now();
    assert!(
        (540..=605).contains(&wait.num_seconds()),
        "due when the ten minutes are over, not tomorrow: {wait}"
    );
}

/// The registry answers its other scan with a 429 while this one waits.
#[tokio::test]
async fn a_scan_waiting_for_a_slot_leaves_a_registry_that_asked_for_quiet_alone() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    let all_slots = h
        .reconciler
        .slots
        .acquire_many(SCAN_CONCURRENCY as u32)
        .await
        .unwrap();

    let told_while_waiting = async {
        // The scan has its registry's turn once the host is known here.
        while h.reconciler.host_limits.is_idle("ghcr.io") {
            tokio::task::yield_now().await;
        }
        h.reconciler
            .host_limits
            .defer("ghcr.io", Duration::from_secs(600));
        drop(all_slots);
    };
    let (outcome, ()) = tokio::join!(h.reconciler.scan(&source), told_while_waiting);

    assert_eq!(outcome, ScanOutcome::Deferred);
    assert!(h.registry.calls().is_empty());
}

/// Never answers for `slow.example`; every other registry answers at once.
struct OneRegistryHangs {
    answered: tokio::sync::mpsc::Sender<String>,
}

#[async_trait::async_trait]
impl ImageRegistry for OneRegistryHangs {
    async fn resolve(
        &self,
        repository: &ImageRepository,
        _access: &crate::registry::RegistryAccess,
        _policy: &Policy,
    ) -> Result<Option<ResolvedImage>, RegistryError> {
        if repository.registry_host == "slow.example" {
            std::future::pending::<()>().await;
        }
        let _ = self.answered.send(repository.name()).await;
        Ok(None)
    }
}

#[tokio::test]
async fn sources_of_a_registry_that_hangs_do_not_hold_back_the_others() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    // Five due sources of the slow registry, claimed before a healthy one.
    db.execute_unprepared(&format!(
        "INSERT INTO environments(id, name, slug, subdomain, host, upstreams, project_id, \
             created_at, updated_at) \
         SELECT 7300 + n, 'Slow ' || n, 'slow-' || n, 'shop-slow-' || n, '', '[]', {PROJECT}, \
             now(), now() FROM generate_series(1, 6) n; \
         INSERT INTO environment_image_sources(project_id, environment_id, registry_host, \
             repository, policy, tag, next_scan_at) \
         SELECT {PROJECT}, 7300 + n, \
             CASE WHEN n = 6 THEN 'healthy.example' ELSE 'slow.example' END, 'org/app', 'tag', \
             'latest', now() - (10 - n) * interval '1 minute' FROM generate_series(1, 6) n"
    ))
    .await
    .expect("seed sources");
    let (answered, mut answers) = tokio::sync::mpsc::channel(8);
    let reconciler = ImageReconciler::new(
        Arc::new(ImageSourceService::new(db)),
        Arc::new(OneRegistryHangs { answered }),
        Arc::new(AnonymousAccess),
        RecordingQueue::new(),
        RecordingAudit::new(),
        None,
    );

    let healthy = tokio::select! {
        _ = reconciler.tick() => None,
        name = answers.recv() => name,
        _ = tokio::time::sleep(Duration::from_secs(10)) => None,
    };

    assert_eq!(healthy.as_deref(), Some("healthy.example/org/app"));
}

#[tokio::test]
async fn a_source_that_keeps_failing_notifies_once_until_it_recovers() {
    let Some(test) = database().await else { return };
    let missing = RegistryError::NotFound {
        host: "ghcr.io".to_string(),
        repository: "org/app".to_string(),
        reference: "latest".to_string(),
    };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([Err(missing.clone())]),
        RecordingQueue::new(),
    );
    saved_source(&h.sources).await;

    for _ in 0..4 {
        scan_again(&h).await;
    }
    assert!(h.notifications.sent().is_empty(), "not yet");

    // Nobody received the first one, so the next failure tries again.
    let reachable = &h.notifications.reachable;
    reachable.store(false, std::sync::atomic::Ordering::SeqCst);
    scan_again(&h).await;
    assert_eq!(h.notifications.sent().len(), 1);
    reachable.store(true, std::sync::atomic::Ordering::SeqCst);
    scan_again(&h).await;
    scan_again(&h).await;
    let sent = h.notifications.sent();
    assert_eq!(sent.len(), 2, "received once, then quiet");
    assert!(sent[1].title.contains("Shop") && sent[1].title.contains("Production"));
    assert!(
        sent[1].message.contains(&missing.to_string()),
        "{:?}",
        sent[1]
    );

    // It recovers, and a new run of failures is news again.
    h.registry.serve(Ok(Some(resolved("latest", &digest('a')))));
    scan_again(&h).await;
    h.registry.serve(Err(missing));
    for _ in 0..5 {
        scan_again(&h).await;
    }
    assert_eq!(h.notifications.sent().len(), 3);
}
