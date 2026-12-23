// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::{ConnectionTrait, DatabaseConnection};

use super::*;
use crate::test_support::{
    database, digest, follow_tag, reload, resolved, saved_source, AnonymousAccess, RecordingAudit,
    RecordingQueue, ScriptedRegistry, ENVIRONMENT, OTHER_ENVIRONMENT, PROJECT, USER,
};

struct Harness {
    db: Arc<DatabaseConnection>,
    sources: Arc<ImageSourceService>,
    registry: Arc<ScriptedRegistry>,
    queue: Arc<RecordingQueue>,
    audit: Arc<RecordingAudit>,
    reconciler: Arc<ImageReconciler>,
}

fn harness(
    db: Arc<DatabaseConnection>,
    registry: Arc<ScriptedRegistry>,
    queue: Arc<RecordingQueue>,
) -> Harness {
    let sources = Arc::new(ImageSourceService::new(db.clone()));
    let audit = RecordingAudit::new();
    let reconciler = Arc::new(ImageReconciler::new(
        sources.clone(),
        registry.clone(),
        Arc::new(AnonymousAccess),
        queue.clone(),
        audit.clone(),
    ));
    Harness {
        db,
        sources,
        registry,
        queue,
        audit,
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
async fn a_new_digest_queues_one_pinned_deployment_and_says_who_did_not_do_it() {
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
        })
    );

    let stored = reload(&h.db, source.id).await;
    assert_eq!(stored.last_attempted_digest, Some(digest('a')));
    assert_eq!(stored.last_scan_status.as_deref(), Some("ok"));

    let entries = h.audit.entries();
    assert_eq!(entries.len(), 1);
    let (operation, user_id, body) = &entries[0];
    assert_eq!(operation, "IMAGE_AUTOMATION_DEPLOYMENT_REQUESTED");
    assert_eq!(*user_id, None, "nobody deployed this");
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
    let source = saved_source(&h.sources).await;
    h.reconciler.tick().await.unwrap();
    assert_eq!(h.queue.image_jobs().len(), 1);

    // The rollback: the environment now runs the previous image again.
    h.db.execute_unprepared(&format!(
        "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
             image_name, created_at, updated_at) \
         VALUES (7301, {PROJECT}, {ENVIRONMENT}, 'shop-3', 'completed', \
             '{{\"isRollback\": true}}'::jsonb, 'ghcr.io/org/app@{}', now(), now()); \
         UPDATE environments SET current_deployment_id = 7301 WHERE id = {ENVIRONMENT}",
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

    // A source on another registry is not held back. The limit is met again
    // by another control plane: this one no longer asks that registry.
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
    let elsewhere = harness(
        h.db.clone(),
        ScriptedRegistry::new([Err(rate_limited(Some(900)))]),
        RecordingQueue::new(),
    );
    assert!(matches!(
        elsewhere.reconciler.scan(&limited).await,
        ScanOutcome::Failed { .. }
    ));
    assert!(seconds_until(reload(&h.db, hub.id).await.next_scan_at) <= 5);
}

/// Sources are claimed in batches. Once one of a batch is told to wait, the
/// rest of the batch on that registry is not sent there either, and is not
/// counted as failing; a source on another registry is still scanned.
#[tokio::test]
async fn a_source_claimed_before_its_registry_asked_to_wait_is_not_sent_there() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([
            Err(rate_limited(Some(900))),
            Ok(Some(resolved("stable", &digest('a')))),
        ]),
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
    assert_eq!(
        h.reconciler.scan(&same_registry).await,
        ScanOutcome::RegistryWaiting
    );

    assert_eq!(h.registry.calls().len(), 1, "the registry was asked once");
    let waiting = reload(&h.db, same_registry.id).await;
    assert_eq!(waiting.consecutive_failures, 0);
    assert_eq!(waiting.last_scan_status, None);
    let wait = (waiting.next_scan_at - chrono::Utc::now()).num_seconds();
    assert!((wait - 900).abs() <= 10, "{wait}");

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
    assert!(matches!(
        h.reconciler.scan(&hub).await,
        ScanOutcome::Deployed { .. }
    ));
}

/// Two control planes scan one source at once, and the one that asked the
/// registry first answers last, with the digest the tag had before.
#[tokio::test]
async fn a_slower_scan_with_an_older_answer_deploys_nothing_over_a_newer_one() {
    let Some(test) = database().await else { return };
    let faster = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('b')),
        RecordingQueue::new(),
    );
    let slower = harness(
        faster.db.clone(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let claimed = saved_source(&faster.sources).await;

    assert!(matches!(
        faster.reconciler.scan(&claimed).await,
        ScanOutcome::Deployed { .. }
    ));
    assert_eq!(
        slower.reconciler.scan(&claimed).await,
        ScanOutcome::Superseded
    );

    assert!(slower.queue.image_jobs().is_empty());
    assert_eq!(faster.queue.image_jobs().len(), 1);
    assert_eq!(
        reload(&faster.db, claimed.id).await.last_attempted_digest,
        Some(digest('b'))
    );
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
    paused.paused = true;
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
