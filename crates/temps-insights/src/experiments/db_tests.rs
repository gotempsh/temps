// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An experiment's life against a migrated PostgreSQL: define, start,
//! record exposures, read results, stop automatically on a breach, and
//! complete at the planned end.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{Duration, Utc};
use sea_orm::{ActiveModelTrait, ConnectionTrait, DatabaseConnection, EntityTrait, Set};
use temps_analytics_funnels::goals::{AnalyticsGoalInput, AnalyticsGoalKind, AnalyticsGoalService};
use temps_analytics_funnels::services::FunnelService;
use temps_core::flag_exposure::{FlagExposure, FlagExposureSink};
use temps_core::notifications::{
    EmailMessage, NotificationData, NotificationError, NotificationService, NotificationSource,
};
use temps_core::NoopAuditLogger;
use temps_entities::{error_events, error_groups, events};
use temps_flags::services::flag_service::{parse_rules, CreateFlag, SetRules};
use temps_flags::{FlagRule, FlagService, FlagValueType, FlagVariant, RuleServe, VariantWeight};
use tokio::sync::mpsc;

use super::exposure::{
    write_batch, write_batch_retrying, ExposureRecorder, ExposureRow, RunningIndex,
};
use super::safety::{SafetyChecker, TickOutcome};
use super::service::{EndedBy, ExperimentService, StopIntent};
use super::types::*;
use crate::common::StorageProfile;
use crate::persons::db_tests::{create_project, create_visitor, test_db};

#[derive(Default)]
struct Notifications(Mutex<Vec<NotificationData>>);

#[async_trait]
impl NotificationService for Notifications {
    async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
        Ok(())
    }

    async fn send_notification(
        &self,
        notification: NotificationData,
    ) -> Result<(), NotificationError> {
        self.0.lock().unwrap().push(notification);
        Ok(())
    }

    async fn is_configured(&self) -> Result<bool, NotificationError> {
        Ok(true)
    }
}

/// A notification service no destination of which accepts anything. Like
/// the real one, its plain send still succeeds.
struct Undeliverable;

#[async_trait]
impl NotificationService for Undeliverable {
    async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
        Ok(())
    }

    async fn send_notification(
        &self,
        _notification: NotificationData,
    ) -> Result<(), NotificationError> {
        Ok(())
    }

    async fn send_notification_confirmed(
        &self,
        _notification: NotificationData,
    ) -> Result<bool, NotificationError> {
        Ok(false)
    }

    async fn is_configured(&self) -> Result<bool, NotificationError> {
        Ok(true)
    }
}

/// Move what the recorder queued into the table, as the writer would.
async fn drain(db: &DatabaseConnection, receiver: &mut mpsc::Receiver<ExposureRow>) -> u64 {
    let mut batch = Vec::new();
    while let Ok(row) = receiver.try_recv() {
        batch.push(row);
    }
    write_batch(db, &batch).await.expect("write exposures")
}

#[tokio::test]
async fn an_experiment_runs_reports_and_stops_itself_on_a_breach() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, environment_id) = create_project(db.as_ref(), "experiment").await;
    let flags = Arc::new(FlagService::new(db.clone()));
    let goals = Arc::new(AnalyticsGoalService::new(db.clone()));
    let variant = |key: &str| FlagVariant {
        key: key.into(),
        value: serde_json::json!(key),
        description: None,
    };
    flags
        .create(
            project_id,
            CreateFlag {
                key: "checkout-button".into(),
                value_type: FlagValueType::String,
                default_value: serde_json::json!("control"),
                description: None,
                client_visible: true,
                variants: vec![variant("control"), variant("test")],
                exposure_sample_rate: 0.1,
            },
        )
        .await
        .expect("flag");
    let split = vec![FlagRule {
        description: None,
        conditions: vec![],
        rollout_percentage: None,
        serve: RuleServe::Split {
            split: vec![
                VariantWeight {
                    variant: "control".into(),
                    weight: 50,
                },
                VariantWeight {
                    variant: "test".into(),
                    weight: 50,
                },
            ],
        },
    }];
    flags
        .set_rules(
            project_id,
            "checkout-button",
            environment_id,
            SetRules {
                rules: split.clone(),
                expected_updated_at: None,
            },
        )
        .await
        .expect("rules");
    let signup = goals
        .create(
            project_id,
            AnalyticsGoalInput {
                name: "Signup".into(),
                kind: AnalyticsGoalKind::Event,
                event_name: Some("signup".into()),
                event_filter: vec![],
                page_path: None,
                revenue_property: None,
                revenue_currency: None,
            },
        )
        .await
        .expect("goal")
        .id;

    let (recorder, mut receiver) = ExposureRecorder::new();
    let recorder = Arc::new(recorder);
    let service = Arc::new(ExperimentService::new(
        db.clone(),
        flags.clone(),
        goals.clone(),
        Arc::new(FunnelService::new(db.clone())),
        recorder.clone(),
        StorageProfile::postgres_only(),
    ));
    let now = Utc::now();
    let request = || CreateExperimentRequest {
        name: "Checkout button".into(),
        hypothesis: Some("A green button converts more".into()),
        flag_key: "checkout-button".into(),
        control_variant: "control".into(),
        variants: None,
        primary_goal_id: Some(signup),
        primary_funnel_id: None,
        secondary_goal_ids: None,
        exposure_sample_rate: Some(0.5),
        planned_days: Some(7),
    };
    let draft = service
        .create(project_id, request(), None, now - Duration::hours(3))
        .await
        .expect("create");
    assert_eq!(draft.status, ExperimentStatus::Draft);
    assert_eq!(draft.variants, vec!["control", "test"]);

    // Starting raises the flag's rate and registers it with the recorder.
    let started = service
        .start(project_id, draft.id, now - Duration::hours(2))
        .await
        .expect("start");
    assert_eq!(started.status, ExperimentStatus::Running);
    assert_eq!(started.previous_exposure_sample_rate, Some(0.1));
    let flag = flags.get(project_id, "checkout-button").await.unwrap().flag;
    assert_eq!(flag.exposure_sample_rate, 0.5);
    let error = service
        .start(project_id, draft.id, now)
        .await
        .expect_err("already running");
    assert!(error.to_string().contains("only a draft"), "{error}");

    // A hundred visitors per side. Control visitors convert; test visitors
    // hit an error and do not.
    let group = error_groups::ActiveModel {
        title: Set("TypeError: button is undefined".into()),
        error_type: Set("TypeError".into()),
        first_seen: Set(now),
        last_seen: Set(now),
        total_count: Set(12),
        status: Set("unresolved".into()),
        ignore_user_count: Set(0),
        ignore_forever: Set(false),
        resolved_in_next_release: Set(false),
        issue_type: Set("error".into()),
        project_id: Set(project_id),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("group");
    for index in 0..200 {
        let side = if index % 2 == 0 { "control" } else { "test" };
        let visitor = create_visitor(
            db.as_ref(),
            project_id,
            environment_id,
            &format!("x{index}"),
            None,
            None,
            1,
        )
        .await;
        let exposed_at = now - Duration::minutes(90);
        recorder.offer(FlagExposure {
            project_id,
            visitor_id: Some(visitor),
            flag_key: "checkout-button",
            variant: side,
            at: exposed_at,
        });
        // A later exposure to the other variant does not move the visitor.
        recorder.offer(FlagExposure {
            project_id,
            visitor_id: Some(visitor),
            flag_key: "checkout-button",
            variant: if side == "control" { "test" } else { "control" },
            at: exposed_at + Duration::minutes(5),
        });
        if side == "control" {
            events::ActiveModel {
                project_id: Set(project_id),
                environment_id: Set(Some(environment_id)),
                session_id: Set(Some(format!("s{index}"))),
                visitor_id: Set(Some(visitor)),
                event_type: Set("custom".into()),
                event_name: Set(Some("signup".into())),
                pathname: Set("/".into()),
                page_path: Set("/".into()),
                hostname: Set("site.example".into()),
                href: Set("https://site.example/".into()),
                timestamp: Set(now - Duration::minutes(60)),
                is_crawler: Set(false),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("conversion");
        } else {
            error_events::ActiveModel {
                error_group_id: Set(group.id),
                project_id: Set(project_id),
                visitor_id: Set(Some(visitor)),
                fingerprint_hash: Set("fp".into()),
                source: Set(Some("custom".into())),
                timestamp: Set(now - Duration::minutes(60)),
                exception_type: Set("TypeError".into()),
                created_at: Set(now),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("error event");
        }
    }
    assert_eq!(drain(db.as_ref(), &mut receiver).await, 200);

    let results = service
        .results(project_id, draft.id, now)
        .await
        .expect("results");
    assert_eq!(results.exposed_total, 200);
    let primary = &results.metrics[0];
    assert!(primary.primary && primary.goal_id == Some(signup));
    let control = &primary.variants[0];
    assert_eq!(
        (control.variant.as_str(), control.exposed, control.converted),
        ("control", 100, 100)
    );
    assert_eq!(
        (primary.variants[1].exposed, primary.variants[1].converted),
        (100, 0)
    );
    assert!(control.probability_best > 0.99);
    assert!(
        !primary.enough_data,
        "10 conversions per variant are needed"
    );
    let error_check = results
        .safety
        .iter()
        .find(|c| c.check == "error_rate")
        .expect("error check");
    assert_eq!(error_check.variant_value, Some(1.0));
    assert!(error_check.enough_data && error_check.breached);
    assert!(results.unavailable.iter().any(|u| u.section == "ai_cost"));

    // Without automatic stop, the checker notifies once.
    let notifications = Arc::new(Notifications::default());
    let audit = Arc::new(crate::handlers::test_support::RecordingAuditLogger::default());
    let checker = SafetyChecker::new(service.clone(), notifications.clone(), audit.clone());
    service
        .update_safety_settings(
            project_id,
            UpdateExperimentSafetySettingsRequest {
                min_exposed_per_variant: Some(100),
                ..Default::default()
            },
            None,
            now,
        )
        .await
        .expect("settings");
    // Two servers checking it at once (one batch ran past its claim) read
    // the same unsent warning; it is sent once.
    let stale = temps_entities::experiments::Entity::find_by_id(draft.id)
        .one(db.as_ref())
        .await
        .expect("read")
        .expect("experiment");
    // A warning that reached nobody is not recorded as sent: the checks
    // below still send it.
    let mut failed = TickOutcome::default();
    SafetyChecker::new(
        service.clone(),
        Arc::new(Undeliverable),
        Arc::new(NoopAuditLogger),
    )
    .check_one(&stale, now, &mut failed)
    .await
    .expect("check");
    assert!(failed.notified.is_empty());
    let other = SafetyChecker::new(
        service.clone(),
        notifications.clone(),
        Arc::new(NoopAuditLogger),
    );
    let (mut first, mut second) = (TickOutcome::default(), TickOutcome::default());
    checker
        .check_one(&stale, now, &mut first)
        .await
        .expect("check");
    other
        .check_one(&stale, now, &mut second)
        .await
        .expect("check");
    assert_eq!(first.notified, vec![draft.id]);
    assert!(second.notified.is_empty());
    {
        let sent = notifications.0.lock().unwrap();
        assert_eq!(sent.len(), 1);
        // What a route filtered by project or source matches on.
        assert_eq!(sent[0].project_id, Some(project_id));
        assert_eq!(sent[0].environment_id, None);
        assert_eq!(sent[0].source, Some(NotificationSource::MetricAlert));
        assert!(sent[0].extra_sources.is_empty());
    }
    let outcome = checker.tick(now).await.expect("tick");
    assert!(outcome.notified.is_empty());
    // Checked again on the next tick, but notified only the once.
    let again = checker
        .tick(now + Duration::minutes(5))
        .await
        .expect("tick");
    assert_eq!(again.checked, vec![draft.id]);
    assert!(again.notified.is_empty());
    assert_eq!(notifications.0.lock().unwrap().len(), 1);

    // With it, the next tick stops the experiment and serves the control.
    let (_, after) = service
        .update_safety_settings(
            project_id,
            UpdateExperimentSafetySettingsRequest {
                auto_stop: Some(true),
                ..Default::default()
            },
            None,
            now,
        )
        .await
        .expect("settings");
    assert!(after.auto_stop && !after.is_default && after.min_exposed_per_variant == 100);
    let outcome = checker
        .tick(now + Duration::minutes(10))
        .await
        .expect("tick");
    assert_eq!(outcome.stopped, vec![draft.id]);
    let stopped = service.get(project_id, draft.id).await.unwrap();
    assert_eq!(stopped.status, ExperimentStatus::Stopped);
    assert!(stopped
        .stop_reason
        .unwrap()
        .starts_with("Automatic stop: error_rate"));
    assert_eq!(
        stopped.replaced_rules.as_deref().unwrap_or_default().len(),
        1
    );
    assert_eq!(
        stopped.replaced_rules.as_deref().unwrap_or_default()[0].rules,
        split
    );
    let flag = flags.get(project_id, "checkout-button").await.unwrap();
    assert_eq!(flag.flag.exposure_sample_rate, 0.1, "rate restored");
    let environment = &flag.environments[0];
    assert_eq!(parse_rules(environment), Some(vec![]));
    assert_eq!(environment.value, Some(serde_json::json!("control")));
    assert!(recorder.dropped() == 0);

    // A second experiment on the free flag completes at its planned end.
    let second = service
        .create(project_id, request(), None, now)
        .await
        .expect("second");
    service
        .start(project_id, second.id, now - Duration::days(8))
        .await
        .expect("start second");
    let outcome = checker.tick(now).await.expect("tick");
    assert_eq!(outcome.completed, vec![second.id]);
    let completed_audits: Vec<_> = audit
        .entries
        .lock()
        .unwrap()
        .iter()
        .filter(|(operation, _)| operation == "EXPERIMENT_COMPLETED")
        .map(|(_, entry)| entry["experiment_id"].clone())
        .collect();
    assert_eq!(completed_audits, vec![serde_json::json!(second.id)]);
    let error = service
        .end(
            project_id,
            second.id,
            StopIntent {
                outcome: ExperimentStatus::Stopped,
                reason: Some("x".into()),
                serve_control: false,
                by: None,
            },
            now,
        )
        .await
        .expect_err("not running");
    assert!(error.to_string().contains("only a running"), "{error}");

    // Exposures after the stop are ignored; a stopped experiment deletes.
    recorder.offer(FlagExposure {
        project_id,
        visitor_id: Some(1),
        flag_key: "checkout-button",
        variant: "control",
        at: now,
    });
    assert!(receiver.try_recv().is_err());
    let deleted = service.delete(project_id, draft.id).await.expect("delete");
    assert_eq!(deleted.id, draft.id);
    let error = service.get(project_id, draft.id).await.expect_err("gone");
    assert!(error
        .to_string()
        .contains(&format!("Experiment {} not found", draft.id)));
}

#[tokio::test]
async fn a_definition_must_name_what_the_project_has() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, _) = create_project(db.as_ref(), "experiment-refusals").await;
    let flags = Arc::new(FlagService::new(db.clone()));
    flags
        .create(
            project_id,
            CreateFlag {
                key: "plain".into(),
                value_type: FlagValueType::Bool,
                default_value: serde_json::json!(false),
                description: None,
                client_visible: true,
                variants: vec![],
                exposure_sample_rate: 0.0,
            },
        )
        .await
        .expect("flag");
    let service = ExperimentService::new(
        db.clone(),
        flags,
        Arc::new(AnalyticsGoalService::new(db.clone())),
        Arc::new(FunnelService::new(db.clone())),
        Arc::new(ExposureRecorder::new().0),
        StorageProfile::postgres_only(),
    );
    let request = |flag_key: &str| CreateExperimentRequest {
        name: "x".into(),
        hypothesis: None,
        flag_key: flag_key.into(),
        control_variant: "control".into(),
        variants: None,
        primary_goal_id: Some(999_999),
        primary_funnel_id: None,
        secondary_goal_ids: None,
        exposure_sample_rate: None,
        planned_days: None,
    };
    let missing = service
        .create(project_id, request("absent"), None, Utc::now())
        .await
        .expect_err("no flag");
    assert!(
        missing.to_string().contains("Flag absent not found"),
        "{missing}"
    );
    let no_variants = service
        .create(project_id, request("plain"), None, Utc::now())
        .await
        .expect_err("no variants");
    assert!(
        no_variants.to_string().contains("add variants to the flag"),
        "{no_variants}"
    );
    let settings = service.safety_settings(project_id).await.expect("defaults");
    assert!(settings.is_default);
    let error = service
        .safety_settings(project_id + 10_000)
        .await
        .expect_err("no project");
    assert_eq!(
        error.to_string(),
        format!("Project {} not found", project_id + 10_000)
    );
}

/// The flag service, but `set_environment_value` fails while `fail` is set:
/// a stop that empties an environment's rules and then cannot set its value.
struct FailingFlags {
    inner: Arc<FlagService>,
    fail: std::sync::atomic::AtomicBool,
    /// Reading the flag fails too: a stop that fails before it records or
    /// changes anything.
    fail_get: std::sync::atomic::AtomicBool,
    /// Updating the flag (its exposure rate) fails too.
    fail_update: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl super::flags::ExperimentFlags for FailingFlags {
    async fn get(
        &self,
        project_id: i32,
        key: &str,
    ) -> Result<temps_flags::services::flag_service::FlagWithEnvironments, temps_flags::FlagError>
    {
        if self.fail_get.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(temps_flags::FlagError::NotFound {
                project_id,
                key: format!("{key} (injected failure)"),
            });
        }
        self.inner.get(project_id, key).await
    }

    async fn update(
        &self,
        project_id: i32,
        key: &str,
        request: temps_flags::services::flag_service::UpdateFlag,
    ) -> Result<(), temps_flags::FlagError> {
        if self.fail_update.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(temps_flags::FlagError::NotFound {
                project_id,
                key: format!("{key} (injected failure)"),
            });
        }
        super::flags::ExperimentFlags::update(self.inner.as_ref(), project_id, key, request).await
    }

    async fn set_rules(
        &self,
        project_id: i32,
        key: &str,
        environment_id: i32,
        request: SetRules,
    ) -> Result<(), temps_flags::FlagError> {
        super::flags::ExperimentFlags::set_rules(
            self.inner.as_ref(),
            project_id,
            key,
            environment_id,
            request,
        )
        .await
    }

    async fn set_environment_value(
        &self,
        project_id: i32,
        key: &str,
        environment_id: i32,
        request: temps_flags::services::flag_service::SetEnvironmentValue,
    ) -> Result<(), temps_flags::FlagError> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(temps_flags::FlagError::NotFound {
                project_id,
                key: format!("{key} (injected failure)"),
            });
        }
        super::flags::ExperimentFlags::set_environment_value(
            self.inner.as_ref(),
            project_id,
            key,
            environment_id,
            request,
        )
        .await
    }
}

/// A running experiment on a flag with a 50/50 split rule in one
/// environment, through `flags`.
async fn running_experiment(
    db: &Arc<DatabaseConnection>,
    slug: &str,
    flags: Arc<dyn super::flags::ExperimentFlags>,
) -> (i32, i32, Arc<ExperimentService>, Vec<FlagRule>) {
    let (project_id, environment_id) = create_project(db.as_ref(), slug).await;
    let real = FlagService::new(db.clone());
    let variant = |key: &str| FlagVariant {
        key: key.into(),
        value: serde_json::json!(key),
        description: None,
    };
    real.create(
        project_id,
        CreateFlag {
            key: "checkout-button".into(),
            value_type: FlagValueType::String,
            default_value: serde_json::json!("control"),
            description: None,
            client_visible: true,
            variants: vec![variant("control"), variant("test")],
            exposure_sample_rate: 0.1,
        },
    )
    .await
    .expect("flag");
    let split = vec![FlagRule {
        description: None,
        conditions: vec![],
        rollout_percentage: None,
        serve: RuleServe::Split {
            split: vec![
                VariantWeight {
                    variant: "control".into(),
                    weight: 50,
                },
                VariantWeight {
                    variant: "test".into(),
                    weight: 50,
                },
            ],
        },
    }];
    real.set_rules(
        project_id,
        "checkout-button",
        environment_id,
        SetRules {
            rules: split.clone(),
            expected_updated_at: None,
        },
    )
    .await
    .expect("rules");
    let goals = Arc::new(AnalyticsGoalService::new(db.clone()));
    let goal = goals
        .create(
            project_id,
            AnalyticsGoalInput {
                name: "Signup".into(),
                kind: AnalyticsGoalKind::Event,
                event_name: Some("signup".into()),
                event_filter: vec![],
                page_path: None,
                revenue_property: None,
                revenue_currency: None,
            },
        )
        .await
        .expect("goal")
        .id;
    let (recorder, _receiver) = ExposureRecorder::new();
    let service = Arc::new(ExperimentService::new(
        db.clone(),
        flags,
        goals,
        Arc::new(FunnelService::new(db.clone())),
        Arc::new(recorder),
        StorageProfile::postgres_only(),
    ));
    let now = Utc::now();
    let draft = service
        .create(
            project_id,
            CreateExperimentRequest {
                name: "Checkout button".into(),
                hypothesis: None,
                flag_key: "checkout-button".into(),
                control_variant: "control".into(),
                variants: None,
                primary_goal_id: Some(goal),
                primary_funnel_id: None,
                secondary_goal_ids: None,
                exposure_sample_rate: Some(0.5),
                planned_days: Some(7),
            },
            None,
            now - Duration::hours(2),
        )
        .await
        .expect("create");
    service
        .start(project_id, draft.id, now - Duration::hours(1))
        .await
        .expect("start");
    (project_id, draft.id, service, split)
}

#[tokio::test]
async fn a_stop_that_fails_part_way_keeps_the_true_original_rules_on_retry() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let real = Arc::new(FlagService::new(db.clone()));
    let failing = Arc::new(FailingFlags {
        inner: real.clone(),
        fail: std::sync::atomic::AtomicBool::new(true),
        fail_get: std::sync::atomic::AtomicBool::new(false),
        fail_update: std::sync::atomic::AtomicBool::new(false),
    });
    let (project_id, experiment_id, service, split) =
        running_experiment(&db, "stop-retry", failing.clone()).await;
    let now = Utc::now();
    let stop = || {
        service.end(
            project_id,
            experiment_id,
            StopIntent {
                outcome: ExperimentStatus::Stopped,
                reason: Some("Error rate up".into()),
                serve_control: true,
                by: None,
            },
            now,
        )
    };

    // The rules are emptied, then setting the value fails.
    stop().await.expect_err("injected failure");
    let midway = service.get(project_id, experiment_id).await.unwrap();
    assert_eq!(midway.status, ExperimentStatus::Stopping);
    assert_eq!(
        midway.replaced_rules.as_deref().unwrap_or_default().len(),
        1,
        "recorded before the change"
    );
    assert_eq!(
        midway.replaced_rules.as_deref().unwrap_or_default()[0].rules,
        split
    );
    let flag = real.get(project_id, "checkout-button").await.unwrap();
    assert_eq!(parse_rules(&flag.environments[0]), Some(vec![]));

    // The retry sees emptied rules but keeps the recorded originals.
    failing
        .fail
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let stopped = stop().await.expect("retry");
    assert_eq!(stopped.status, ExperimentStatus::Stopped);
    assert_eq!(
        stopped.replaced_rules.as_deref().unwrap_or_default().len(),
        1
    );
    assert_eq!(
        stopped.replaced_rules.as_deref().unwrap_or_default()[0].rules,
        split
    );
    let flag = real.get(project_id, "checkout-button").await.unwrap();
    assert_eq!(
        flag.environments[0].value,
        Some(serde_json::json!("control"))
    );
    assert_eq!(flag.flag.exposure_sample_rate, 0.1, "rate restored");
}

#[tokio::test]
async fn two_concurrent_stops_leave_one_winner_and_the_originals_intact() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let real = Arc::new(FlagService::new(db.clone()));
    let (project_id, experiment_id, service, split) =
        running_experiment(&db, "stop-race", real.clone()).await;
    let now = Utc::now();
    let stop = |control: bool| {
        service.end(
            project_id,
            experiment_id,
            StopIntent {
                outcome: ExperimentStatus::Stopped,
                reason: Some("Stop".into()),
                serve_control: control,
                by: None,
            },
            now,
        )
    };
    let (first, second) = tokio::join!(stop(true), stop(true));
    let outcomes = [first.is_ok(), second.is_ok()];
    assert_eq!(
        outcomes.iter().filter(|ok| **ok).count(),
        1,
        "exactly one stop wins: {first:?} / {second:?}"
    );
    let loser = if first.is_ok() { second } else { first };
    assert!(matches!(
        loser,
        Err(crate::error::InsightsError::Conflict { .. })
    ));
    let stopped = service.get(project_id, experiment_id).await.unwrap();
    assert_eq!(stopped.status, ExperimentStatus::Stopped);
    assert_eq!(
        stopped.replaced_rules.as_deref().unwrap_or_default().len(),
        1
    );
    assert_eq!(
        stopped.replaced_rules.as_deref().unwrap_or_default()[0].rules,
        split
    );
    // A stop after the end is a conflict and changes nothing.
    stop(true).await.expect_err("already stopped");
    let again = service.get(project_id, experiment_id).await.unwrap();
    assert_eq!(
        again.replaced_rules.as_deref().unwrap_or_default()[0].rules,
        split
    );
}

#[tokio::test]
async fn the_database_refuses_a_minimum_below_one_hundred_exposed() {
    use sea_orm::ConnectionTrait;
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, _) = create_project(db.as_ref(), "safety-floor").await;
    let insert = |min: i32| {
        format!(
            "INSERT INTO experiment_safety_settings (project_id, min_exposed_per_variant) \
             VALUES ({project_id}, {min})"
        )
    };
    db.execute_unprepared(&insert(50))
        .await
        .expect_err("below the floor");
    db.execute_unprepared(&insert(100))
        .await
        .expect("at the floor");
}

#[tokio::test]
async fn the_safety_checker_reaches_every_running_experiment_in_turn() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let mut ids = Vec::new();
    let mut service = None;
    for slug in ["rotation-a", "rotation-b", "rotation-c"] {
        let real: Arc<dyn super::flags::ExperimentFlags> = Arc::new(FlagService::new(db.clone()));
        let (_, id, svc, _) = running_experiment(&db, slug, real).await;
        ids.push(id);
        service = Some(svc);
    }
    let checker = SafetyChecker::new(
        service.expect("service"),
        Arc::new(Notifications::default()),
        Arc::new(NoopAuditLogger),
    )
    .with_per_tick(2);
    let now = Utc::now();
    let first = checker.tick(now).await.expect("tick");
    assert_eq!(first.checked, vec![ids[0], ids[1]]);
    // The one left out goes first next time, then the least recent.
    let second = checker
        .tick(now + Duration::minutes(5))
        .await
        .expect("tick");
    assert_eq!(second.checked, vec![ids[2], ids[0]]);
}

#[tokio::test]
async fn two_servers_ticking_at_once_check_different_experiments() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let mut ids = Vec::new();
    let mut service = None;
    for slug in ["claim-a", "claim-b", "claim-c"] {
        let real: Arc<dyn super::flags::ExperimentFlags> = Arc::new(FlagService::new(db.clone()));
        let (_, id, svc, _) = running_experiment(&db, slug, real).await;
        ids.push(id);
        service = Some(svc);
    }
    let service = service.expect("service");
    let checker = |per_tick| {
        SafetyChecker::new(
            service.clone(),
            Arc::new(Notifications::default()),
            Arc::new(NoopAuditLogger),
        )
        .with_per_tick(per_tick)
    };
    let (one, other) = (checker(2), checker(2));
    let now = Utc::now();
    let (a, b) = tokio::join!(one.tick(now), other.tick(now));
    let (a, b) = (a.expect("tick"), b.expect("tick"));
    let mut both: Vec<i32> = a.checked.iter().chain(&b.checked).copied().collect();
    both.sort_unstable();
    assert_eq!(both, ids, "each experiment checked once, by one server");
    // Within the recheck gap, nothing is claimed again.
    let soon = one.tick(now + Duration::seconds(30)).await.expect("tick");
    assert!(soon.checked.is_empty());
}

#[tokio::test]
async fn a_tick_completes_on_a_pool_of_one_connection() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let real: Arc<dyn super::flags::ExperimentFlags> = Arc::new(FlagService::new(db.clone()));
    let (_, id, _, _) = running_experiment(&db, "one-connection", real).await;
    // TEMPS_DB_MAX_CONNECTIONS=1: the checker must not hold a connection
    // while its checks ask the pool for another.
    let mut options = sea_orm::ConnectOptions::new(test_db.database_url.clone());
    options
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(10));
    let single = Arc::new(sea_orm::Database::connect(options).await.expect("connect"));
    let flags: Arc<dyn super::flags::ExperimentFlags> = Arc::new(FlagService::new(single.clone()));
    let (recorder, _receiver) = ExposureRecorder::new();
    let service = Arc::new(ExperimentService::new(
        single.clone(),
        flags,
        Arc::new(AnalyticsGoalService::new(single.clone())),
        Arc::new(FunnelService::new(single.clone())),
        Arc::new(recorder),
        StorageProfile::postgres_only(),
    ));
    let checker = SafetyChecker::new(
        service,
        Arc::new(Notifications::default()),
        Arc::new(NoopAuditLogger),
    );
    let outcome =
        tokio::time::timeout(std::time::Duration::from_secs(30), checker.tick(Utc::now()))
            .await
            .expect("the tick finished")
            .expect("tick");
    assert_eq!(outcome.checked, vec![id]);
}

#[tokio::test]
async fn every_server_records_running_experiments_on_its_tick() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let real: Arc<dyn super::flags::ExperimentFlags> = Arc::new(FlagService::new(db.clone()));
    let (project_id, _, service, _) = running_experiment(&db, "follower", real).await;
    // This process has not seen the experiment start (another server
    // started it), so it records none of its exposures yet.
    service.recorder().replace(RunningIndex::new());
    let checker = SafetyChecker::new(
        service.clone(),
        Arc::new(Notifications::default()),
        Arc::new(NoopAuditLogger),
    );
    checker.tick(Utc::now()).await.expect("tick");

    let recorder = service.recorder();
    let offered = recorder.accepted() + recorder.dropped();
    recorder.offer(FlagExposure {
        project_id,
        visitor_id: Some(1),
        flag_key: "checkout-button",
        variant: "test",
        at: Utc::now(),
    });
    assert_eq!(
        recorder.accepted() + recorder.dropped(),
        offered + 1,
        "the tick refreshed the running experiments"
    );
}

/// The flag service, but reading the flag first writes experiment `start`
/// with `write`, as a concurrent request would between an update's draft
/// check and its write.
struct StartingFlags {
    inner: Arc<FlagService>,
    db: Arc<DatabaseConnection>,
    start: std::sync::atomic::AtomicI32,
    write: &'static str,
}

const START_CONCURRENTLY: &str = "UPDATE experiments SET status = 'running', started_at = now(), \
     ends_at = now() + interval '7 days' WHERE id = $1";

#[async_trait]
impl super::flags::ExperimentFlags for StartingFlags {
    async fn get(
        &self,
        project_id: i32,
        key: &str,
    ) -> Result<temps_flags::services::flag_service::FlagWithEnvironments, temps_flags::FlagError>
    {
        let id = self.start.swap(0, std::sync::atomic::Ordering::SeqCst);
        if id != 0 {
            self.db
                .execute(sea_orm::Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::Postgres,
                    self.write,
                    [id.into()],
                ))
                .await
                .expect("write concurrently");
        }
        self.inner.get(project_id, key).await
    }

    async fn update(
        &self,
        project_id: i32,
        key: &str,
        request: temps_flags::services::flag_service::UpdateFlag,
    ) -> Result<(), temps_flags::FlagError> {
        super::flags::ExperimentFlags::update(self.inner.as_ref(), project_id, key, request).await
    }

    async fn set_rules(
        &self,
        project_id: i32,
        key: &str,
        environment_id: i32,
        request: SetRules,
    ) -> Result<(), temps_flags::FlagError> {
        super::flags::ExperimentFlags::set_rules(
            self.inner.as_ref(),
            project_id,
            key,
            environment_id,
            request,
        )
        .await
    }

    async fn set_environment_value(
        &self,
        project_id: i32,
        key: &str,
        environment_id: i32,
        request: temps_flags::services::flag_service::SetEnvironmentValue,
    ) -> Result<(), temps_flags::FlagError> {
        super::flags::ExperimentFlags::set_environment_value(
            self.inner.as_ref(),
            project_id,
            key,
            environment_id,
            request,
        )
        .await
    }
}

#[tokio::test]
async fn an_update_does_not_change_an_experiment_started_since_its_check() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let flags = Arc::new(StartingFlags {
        inner: Arc::new(FlagService::new(db.clone())),
        db: db.clone(),
        start: std::sync::atomic::AtomicI32::new(0),
        write: START_CONCURRENTLY,
    });
    let (project_id, id, service, _) = running_experiment(&db, "update-race", flags.clone()).await;
    // Back to a draft, then started again while the update runs.
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE experiments SET status = 'draft', started_at = NULL, ends_at = NULL WHERE id = $1",
        [id.into()],
    ))
    .await
    .expect("draft");
    flags.start.store(id, std::sync::atomic::Ordering::SeqCst);
    let error = service
        .update(
            project_id,
            id,
            UpdateExperimentRequest {
                name: Some("Renamed while running".into()),
                ..Default::default()
            },
            Utc::now(),
        )
        .await
        .expect_err("the experiment started");
    assert!(
        error
            .to_string()
            .contains("changed while it was being updated"),
        "{error}"
    );
    let now = service.get(project_id, id).await.expect("get");
    assert_eq!(now.status, ExperimentStatus::Running);
    assert_eq!(now.name, "Checkout button");
}

/// A rename saved between a duration-only update's read and its write is not
/// reverted: the update is refused instead.
#[tokio::test]
async fn an_update_does_not_revert_an_edit_saved_since_its_check() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let flags = Arc::new(StartingFlags {
        inner: Arc::new(FlagService::new(db.clone())),
        db: db.clone(),
        start: std::sync::atomic::AtomicI32::new(0),
        write:
            "UPDATE experiments SET name = 'Renamed meanwhile', updated_at = now() WHERE id = $1",
    });
    let (project_id, id, service, _) = running_experiment(&db, "update-edit", flags.clone()).await;
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE experiments SET status = 'draft', started_at = NULL, ends_at = NULL WHERE id = $1",
        [id.into()],
    ))
    .await
    .expect("draft");
    let duration_only = || UpdateExperimentRequest {
        planned_days: Some(14),
        ..Default::default()
    };
    flags.start.store(id, std::sync::atomic::Ordering::SeqCst);
    let error = service
        .update(project_id, id, duration_only(), Utc::now())
        .await
        .expect_err("the draft was renamed meanwhile");
    assert!(
        matches!(error, crate::error::InsightsError::Conflict { .. }),
        "{error}"
    );
    // Retried, it changes the duration and keeps the new name.
    let updated = service
        .update(project_id, id, duration_only(), Utc::now())
        .await
        .expect("retry");
    assert_eq!(
        (updated.name.as_str(), updated.planned_days),
        ("Renamed meanwhile", 14)
    );
}

#[tokio::test]
async fn the_safety_checker_finishes_an_automatic_stop_that_failed_part_way() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let real = Arc::new(FlagService::new(db.clone()));
    let failing = Arc::new(FailingFlags {
        inner: real.clone(),
        fail: std::sync::atomic::AtomicBool::new(false),
        fail_get: std::sync::atomic::AtomicBool::new(false),
        fail_update: std::sync::atomic::AtomicBool::new(false),
    });
    let (project_id, experiment_id, service, _) =
        running_experiment(&db, "stop-resume", failing.clone()).await;
    let now = Utc::now();

    // The stop fails before it records or switches anything.
    failing
        .fail_get
        .store(true, std::sync::atomic::Ordering::SeqCst);
    service
        .end(
            project_id,
            experiment_id,
            StopIntent {
                outcome: ExperimentStatus::Stopped,
                reason: Some("Automatic stop: error rate up".into()),
                serve_control: true,
                by: Some(EndedBy::SafetyCheck),
            },
            now,
        )
        .await
        .expect_err("injected failure");
    let midway = service.get(project_id, experiment_id).await.unwrap();
    assert_eq!(midway.status, ExperimentStatus::Stopping);
    assert!(midway.replaced_rules.unwrap_or_default().is_empty());
    failing
        .fail_get
        .store(false, std::sync::atomic::Ordering::SeqCst);

    // The next tick finishes it as it set out to: stopped, on the control.
    let checker = SafetyChecker::new(
        service.clone(),
        Arc::new(Notifications::default()),
        Arc::new(NoopAuditLogger),
    );
    let outcome = checker
        .tick(now + Duration::minutes(1))
        .await
        .expect("tick");
    assert_eq!(outcome.resumed, vec![experiment_id]);
    let stopped = service.get(project_id, experiment_id).await.unwrap();
    assert_eq!(stopped.status, ExperimentStatus::Stopped);
    assert_eq!(
        stopped.stop_reason.as_deref(),
        Some("Automatic stop: error rate up")
    );
    assert_eq!(
        (stopped.stop_source, stopped.stopped_by),
        (Some(ExperimentStopSource::SafetyCheck), None),
        "the resumed stop keeps what the first attempt recorded"
    );
    assert_eq!(stopped.replaced_rules.unwrap_or_default().len(), 1);
    let flag = real.get(project_id, "checkout-button").await.unwrap();
    assert_eq!(
        flag.environments[0].value,
        Some(serde_json::json!("control"))
    );
    assert_eq!(parse_rules(&flag.environments[0]), Some(vec![]));
}

/// A stop by hand records who stopped it, so the console can tell it from
/// an automatic stop or a planned end.
#[tokio::test]
async fn a_stop_by_hand_records_the_user() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let flags = Arc::new(FlagService::new(db.clone()));
    let (project_id, experiment_id, service, _) =
        running_experiment(&db, "stop-by-hand", flags).await;
    db.execute_unprepared(
        "INSERT INTO users (id, name, email) VALUES (9921, 'Owner', 'owner@example.test')",
    )
    .await
    .expect("user");
    assert_eq!(
        service
            .get(project_id, experiment_id)
            .await
            .unwrap()
            .stop_source,
        None,
        "a running experiment has not been ended"
    );

    let stopped = service
        .end(
            project_id,
            experiment_id,
            StopIntent {
                outcome: ExperimentStatus::Stopped,
                reason: Some("Wrong audience".into()),
                serve_control: false,
                by: Some(EndedBy::User(9921)),
            },
            Utc::now(),
        )
        .await
        .expect("stop");
    assert_eq!(
        (stopped.status, stopped.stop_source, stopped.stopped_by),
        (
            ExperimentStatus::Stopped,
            Some(ExperimentStopSource::User),
            Some(9921)
        )
    );
}

#[tokio::test]
async fn a_stop_whose_rate_restore_fails_stays_pending_and_is_retried() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let real = Arc::new(FlagService::new(db.clone()));
    let failing = Arc::new(FailingFlags {
        inner: real.clone(),
        fail: std::sync::atomic::AtomicBool::new(false),
        fail_get: std::sync::atomic::AtomicBool::new(false),
        fail_update: std::sync::atomic::AtomicBool::new(false),
    });
    let (project_id, experiment_id, service, _) =
        running_experiment(&db, "stop-restore-rate", failing.clone()).await;
    let raised = real.get(project_id, "checkout-button").await.unwrap();
    assert_eq!(raised.flag.exposure_sample_rate, 0.5, "the start raised it");

    failing
        .fail_update
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let stop = || {
        service.end(
            project_id,
            experiment_id,
            StopIntent {
                outcome: ExperimentStatus::Stopped,
                reason: Some("Stop".into()),
                serve_control: false,
                by: None,
            },
            Utc::now(),
        )
    };
    stop().await.expect_err("the rate could not be restored");
    let pending = service.get(project_id, experiment_id).await.unwrap();
    assert_eq!(pending.status, ExperimentStatus::Stopping);

    failing
        .fail_update
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let stopped = stop().await.expect("retry");
    assert_eq!(stopped.status, ExperimentStatus::Stopped);
    let flag = real.get(project_id, "checkout-button").await.unwrap();
    assert_eq!(flag.flag.exposure_sample_rate, 0.1, "rate restored");
}

/// Retrying a stop by hand resumes what the stop set out to do: a planned
/// completion that kept the flag's rules is not turned into an early stop
/// that replaces them because the retry asked to serve the control.
#[tokio::test]
async fn a_retried_stop_keeps_the_outcome_and_rules_the_first_attempt_chose() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let real = Arc::new(FlagService::new(db.clone()));
    let failing = Arc::new(FailingFlags {
        inner: real.clone(),
        fail: std::sync::atomic::AtomicBool::new(false),
        fail_get: std::sync::atomic::AtomicBool::new(false),
        fail_update: std::sync::atomic::AtomicBool::new(false),
    });
    let (project_id, experiment_id, service, split) =
        running_experiment(&db, "stop-retry-intent", failing.clone()).await;
    failing
        .fail_update
        .store(true, std::sync::atomic::Ordering::SeqCst);

    service
        .end(
            project_id,
            experiment_id,
            StopIntent {
                outcome: ExperimentStatus::Completed,
                reason: Some("Planned end".into()),
                serve_control: false,
                by: Some(EndedBy::PlannedEnd),
            },
            Utc::now(),
        )
        .await
        .expect_err("the rate could not be restored");
    let pending = service.get(project_id, experiment_id).await.unwrap();
    assert_eq!(pending.status, ExperimentStatus::Stopping);
    assert!(!pending.stop_serve_control);

    failing
        .fail_update
        .store(false, std::sync::atomic::Ordering::SeqCst);
    // What the console's Retry stop sends.
    let stopped = service
        .end(
            project_id,
            experiment_id,
            StopIntent {
                outcome: ExperimentStatus::Stopped,
                reason: Some("Planned end".into()),
                serve_control: true,
                by: Some(EndedBy::User(1)),
            },
            Utc::now(),
        )
        .await
        .expect("retry");
    assert_eq!(stopped.status, ExperimentStatus::Completed);
    assert!(!stopped.stop_serve_control);
    assert_eq!(
        (stopped.stop_source, stopped.stopped_by),
        (Some(ExperimentStopSource::PlannedEnd), None)
    );
    assert!(stopped.replaced_rules.unwrap_or_default().is_empty());
    let flag = real.get(project_id, "checkout-button").await.unwrap();
    assert_eq!(
        parse_rules(&flag.environments[0]),
        Some(split),
        "the live rules are untouched"
    );
}

/// The flag service, but raising the exposure rate first tries to stop the
/// experiment, as a stop arriving from another request mid-start would.
struct StopDuringRaise {
    inner: Arc<FlagService>,
    service: std::sync::OnceLock<Arc<ExperimentService>>,
    experiment: std::sync::atomic::AtomicI32,
    stop_result: std::sync::Mutex<Option<Result<(), String>>>,
    /// When set to an experiment id, the next update records that
    /// experiment's committed status and rate to restore, read on another
    /// connection: what a crash at that moment would leave.
    observe: std::sync::atomic::AtomicI32,
    db: Arc<DatabaseConnection>,
    observed: std::sync::Mutex<Option<(String, Option<f64>)>>,
    /// When set, the next update writes this exposure, as another server
    /// would while the experiment briefly runs, and then fails.
    expose_then_fail: std::sync::Mutex<Option<ExposureRow>>,
}

#[async_trait]
impl super::flags::ExperimentFlags for StopDuringRaise {
    async fn get(
        &self,
        project_id: i32,
        key: &str,
    ) -> Result<temps_flags::services::flag_service::FlagWithEnvironments, temps_flags::FlagError>
    {
        self.inner.get(project_id, key).await
    }

    async fn update(
        &self,
        project_id: i32,
        key: &str,
        request: temps_flags::services::flag_service::UpdateFlag,
    ) -> Result<(), temps_flags::FlagError> {
        let watched = self.observe.swap(0, std::sync::atomic::Ordering::SeqCst);
        if watched != 0 {
            let row =
                <temps_entities::experiments::Entity as sea_orm::EntityTrait>::find_by_id(watched)
                    .one(self.db.as_ref())
                    .await
                    .expect("read experiment")
                    .expect("experiment");
            *self.observed.lock().unwrap() = Some((row.status, row.previous_exposure_sample_rate));
        }
        let exposure = self.expose_then_fail.lock().unwrap().take();
        if let Some(row) = exposure {
            let written = write_batch(self.db.as_ref(), &[row])
                .await
                .expect("exposure");
            assert_eq!(written, 1, "the experiment was running when it was exposed");
            return Err(temps_flags::FlagError::NotFound {
                project_id,
                key: format!("{key} (injected failure)"),
            });
        }
        let id = self.experiment.swap(0, std::sync::atomic::Ordering::SeqCst);
        if id != 0 {
            if let Some(service) = self.service.get() {
                let stopped = service
                    .end(
                        project_id,
                        id,
                        StopIntent {
                            outcome: ExperimentStatus::Stopped,
                            reason: Some("Stopped mid-start".into()),
                            serve_control: false,
                            by: None,
                        },
                        Utc::now(),
                    )
                    .await;
                *self.stop_result.lock().unwrap() =
                    Some(stopped.map(|_| ()).map_err(|e| e.to_string()));
            }
        }
        super::flags::ExperimentFlags::update(self.inner.as_ref(), project_id, key, request).await
    }

    async fn set_rules(
        &self,
        project_id: i32,
        key: &str,
        environment_id: i32,
        request: SetRules,
    ) -> Result<(), temps_flags::FlagError> {
        super::flags::ExperimentFlags::set_rules(
            self.inner.as_ref(),
            project_id,
            key,
            environment_id,
            request,
        )
        .await
    }

    async fn set_environment_value(
        &self,
        project_id: i32,
        key: &str,
        environment_id: i32,
        request: temps_flags::services::flag_service::SetEnvironmentValue,
    ) -> Result<(), temps_flags::FlagError> {
        super::flags::ExperimentFlags::set_environment_value(
            self.inner.as_ref(),
            project_id,
            key,
            environment_id,
            request,
        )
        .await
    }
}

#[tokio::test]
async fn a_stop_during_a_start_never_leaves_a_stopped_experiment_with_a_raised_rate() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let real = Arc::new(FlagService::new(db.clone()));
    let flags = Arc::new(StopDuringRaise {
        inner: real.clone(),
        service: std::sync::OnceLock::new(),
        experiment: std::sync::atomic::AtomicI32::new(0),
        stop_result: std::sync::Mutex::new(None),
        observe: std::sync::atomic::AtomicI32::new(0),
        db: db.clone(),
        observed: std::sync::Mutex::new(None),
        expose_then_fail: std::sync::Mutex::new(None),
    });
    let (project_id, id, service, _) =
        running_experiment(&db, "stop-mid-start", flags.clone()).await;
    let _ = flags.service.set(service.clone());
    // Back to a draft on a flag at its own rate, then started again.
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE experiments SET status = 'draft', started_at = NULL, ends_at = NULL, \
         previous_exposure_sample_rate = NULL WHERE id = $1",
        [id.into()],
    ))
    .await
    .expect("draft");
    super::flags::ExperimentFlags::update(
        real.as_ref(),
        project_id,
        "checkout-button",
        temps_flags::services::flag_service::UpdateFlag {
            exposure_sample_rate: Some(0.1),
            ..Default::default()
        },
    )
    .await
    .expect("rate back");
    flags
        .experiment
        .store(id, std::sync::atomic::Ordering::SeqCst);

    let started = service.start(project_id, id, Utc::now()).await;
    let stop = flags
        .stop_result
        .lock()
        .unwrap()
        .clone()
        .expect("a stop was tried");
    let rate = real
        .get(project_id, "checkout-button")
        .await
        .unwrap()
        .flag
        .exposure_sample_rate;
    let status = service.get(project_id, id).await.unwrap().status;
    // Whichever wins, the flag's rate matches the experiment's state.
    if status == ExperimentStatus::Running {
        assert!(started.is_ok(), "{started:?}");
        assert_eq!(rate, 0.5);
        assert!(
            stop.is_err(),
            "the stop saw a draft it cannot stop: {stop:?}"
        );
    } else {
        assert_eq!(
            rate, 0.1,
            "a {status:?} experiment left its flag at the raised rate (stop: {stop:?})"
        );
    }
}

#[tokio::test]
async fn the_rate_to_restore_is_committed_before_the_flag_changes() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let real = Arc::new(FlagService::new(db.clone()));
    let flags = Arc::new(StopDuringRaise {
        inner: real.clone(),
        service: std::sync::OnceLock::new(),
        experiment: std::sync::atomic::AtomicI32::new(0),
        stop_result: std::sync::Mutex::new(None),
        observe: std::sync::atomic::AtomicI32::new(0),
        db: db.clone(),
        observed: std::sync::Mutex::new(None),
        expose_then_fail: std::sync::Mutex::new(None),
    });
    let (project_id, id, service, _) =
        running_experiment(&db, "start-crash-safe", flags.clone()).await;
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE experiments SET status = 'draft', started_at = NULL, ends_at = NULL, \
         previous_exposure_sample_rate = NULL WHERE id = $1",
        [id.into()],
    ))
    .await
    .expect("draft");
    super::flags::ExperimentFlags::update(
        real.as_ref(),
        project_id,
        "checkout-button",
        temps_flags::services::flag_service::UpdateFlag {
            exposure_sample_rate: Some(0.1),
            ..Default::default()
        },
    )
    .await
    .expect("rate back");
    flags.observe.store(id, std::sync::atomic::Ordering::SeqCst);

    service
        .start(project_id, id, Utc::now())
        .await
        .expect("start");
    // Had the process died as the rate was raised, a stop would still find
    // the experiment running and know which rate to restore.
    assert_eq!(
        flags.observed.lock().unwrap().clone(),
        Some(("running".to_string(), Some(0.1)))
    );
}

#[tokio::test]
async fn an_experiment_starts_on_a_one_connection_pool() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let options = sea_orm::ConnectOptions::new(test_db.database_url.clone())
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .to_owned();
    let pool: Arc<DatabaseConnection> =
        Arc::new(sea_orm::Database::connect(options).await.expect("pool"));
    let flags = Arc::new(FlagService::new(pool.clone()));
    // Creates a draft and starts it, raising the flag's rate from 0.1 to 0.5.
    let (project_id, id, service, _) =
        running_experiment(&pool, "one-connection", flags.clone()).await;
    assert_eq!(
        service.get(project_id, id).await.unwrap().status,
        ExperimentStatus::Running
    );
    assert_eq!(
        flags
            .get(project_id, "checkout-button")
            .await
            .unwrap()
            .flag
            .exposure_sample_rate,
        0.5
    );
}

#[tokio::test]
async fn a_failed_start_leaves_no_exposures_for_the_next_run() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let real = Arc::new(FlagService::new(db.clone()));
    let flags = Arc::new(StopDuringRaise {
        inner: real.clone(),
        service: std::sync::OnceLock::new(),
        experiment: std::sync::atomic::AtomicI32::new(0),
        stop_result: std::sync::Mutex::new(None),
        observe: std::sync::atomic::AtomicI32::new(0),
        db: db.clone(),
        observed: std::sync::Mutex::new(None),
        expose_then_fail: std::sync::Mutex::new(None),
    });
    let (project_id, id, service, _) =
        running_experiment(&db, "failed-start-exposures", flags.clone()).await;
    let environment_id = scalar_i32(
        &db,
        "SELECT id AS n FROM environments WHERE project_id = $1 LIMIT 1",
        project_id,
    )
    .await;
    let visitor = create_visitor(
        db.as_ref(),
        project_id,
        environment_id,
        "early",
        None,
        None,
        0,
    )
    .await;
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE experiments SET status = 'draft', started_at = NULL, ends_at = NULL, \
         previous_exposure_sample_rate = NULL WHERE id = $1",
        [id.into()],
    ))
    .await
    .expect("draft");
    super::flags::ExperimentFlags::update(
        real.as_ref(),
        project_id,
        "checkout-button",
        temps_flags::services::flag_service::UpdateFlag {
            exposure_sample_rate: Some(0.1),
            ..Default::default()
        },
    )
    .await
    .expect("rate back");
    *flags.expose_then_fail.lock().unwrap() = Some(ExposureRow {
        experiment_id: id,
        visitor_id: visitor,
        variant: "test".into(),
        at: Utc::now(),
    });

    service
        .start(project_id, id, Utc::now())
        .await
        .expect_err("the flag update failed");
    assert_eq!(
        service.get(project_id, id).await.unwrap().status,
        ExperimentStatus::Draft
    );
    let exposures = |db: Arc<DatabaseConnection>| async move {
        scalar_i32(
            &db,
            "SELECT COUNT(*)::int AS n FROM experiment_exposures WHERE experiment_id = $1",
            id,
        )
        .await
    };
    assert_eq!(
        exposures(db.clone()).await,
        0,
        "the failed run's exposures are gone"
    );
    // A batch still queued from the failed run finds a draft and writes nothing.
    let late = write_batch(
        db.as_ref(),
        &[ExposureRow {
            experiment_id: id,
            visitor_id: visitor,
            variant: "control".into(),
            at: Utc::now(),
        }],
    )
    .await
    .expect("late batch");
    assert_eq!(late, 0);
    assert_eq!(exposures(db.clone()).await, 0);
}

#[tokio::test]
async fn exposures_after_the_planned_end_are_neither_written_nor_counted() {
    use sea_orm::EntityTrait;
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let real: Arc<dyn super::flags::ExperimentFlags> = Arc::new(FlagService::new(db.clone()));
    let (project_id, id, service, _) = running_experiment(&db, "late-exposures", real).await;
    let environment = scalar_i32(
        &db,
        "SELECT id AS n FROM environments WHERE project_id = $1 ORDER BY id LIMIT 1",
        project_id,
    )
    .await;
    let early = create_visitor(&db, project_id, environment, "early", None, None, 1).await;
    let late = create_visitor(&db, project_id, environment, "late", None, None, 1).await;
    let model = temps_entities::experiments::Entity::find_by_id(id)
        .one(db.as_ref())
        .await
        .expect("load")
        .expect("experiment");
    let ends_at = model.ends_at.expect("a planned end");
    let row = |visitor_id, at| ExposureRow {
        experiment_id: id,
        visitor_id,
        variant: "control".into(),
        at,
    };
    // Still running past its end (the checker has not completed it yet).
    let after_end = ends_at + Duration::minutes(1);
    assert_eq!(
        write_batch(db.as_ref(), &[row(late, after_end)])
            .await
            .expect("late"),
        0
    );
    let before_end = ends_at - Duration::minutes(1);
    assert_eq!(
        write_batch(db.as_ref(), &[row(early, before_end)])
            .await
            .expect("early"),
        1
    );

    // One written past the end before this guard existed is not counted.
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "INSERT INTO experiment_exposures (experiment_id, visitor_id, variant, exposed_at) \
         VALUES ($1, $2, 'control', $3)",
        [id.into(), late.into(), after_end.into()],
    ))
    .await
    .expect("legacy late exposure");
    let exposed = service
        .exposed_by_variant(project_id, &model, ends_at + Duration::minutes(2))
        .await
        .expect("count");
    assert_eq!(exposed.get("control"), Some(&1));
}

/// An exposure delayed into a later batch replaces a later one already
/// stored, variant included; a later one never replaces an earlier one, and
/// a visitor seen twice in one batch is written once.
#[tokio::test]
async fn a_late_batch_with_an_earlier_exposure_keeps_the_earliest() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let real: Arc<dyn super::flags::ExperimentFlags> = Arc::new(FlagService::new(db.clone()));
    let (project_id, id, _service, _) = running_experiment(&db, "earliest-exposure", real).await;
    let environment = scalar_i32(
        &db,
        "SELECT id AS n FROM environments WHERE project_id = $1 ORDER BY id LIMIT 1",
        project_id,
    )
    .await;
    let visitor = create_visitor(&db, project_id, environment, "delayed", None, None, 1).await;
    let model = temps_entities::experiments::Entity::find_by_id(id)
        .one(db.as_ref())
        .await
        .expect("load")
        .expect("experiment");
    let first = model.ends_at.expect("a planned end") - Duration::hours(2);
    let row = |variant: &str, at| ExposureRow {
        experiment_id: id,
        visitor_id: visitor,
        variant: variant.into(),
        at,
    };
    let stored = || async {
        let (variant, at): (String, chrono::DateTime<Utc>) = db
            .query_one(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT variant, exposed_at FROM experiment_exposures \
                 WHERE experiment_id = $1 AND visitor_id = $2",
                [id.into(), visitor.into()],
            ))
            .await
            .expect("read exposure")
            .expect("an exposure")
            .try_get_many_by_index()
            .expect("columns");
        (variant, at)
    };

    // The later exposure arrives first, twice in its batch.
    write_batch(
        db.as_ref(),
        &[
            row("test", first + Duration::minutes(10)),
            row("test", first + Duration::minutes(5)),
        ],
    )
    .await
    .expect("later batch");
    assert_eq!(
        stored().await,
        ("test".into(), first + Duration::minutes(5))
    );

    // The delayed, earlier one lands in the next batch and wins.
    write_batch(db.as_ref(), &[row("control", first)])
        .await
        .expect("delayed batch");
    assert_eq!(stored().await, ("control".into(), first));

    // A later one changes nothing.
    write_batch(db.as_ref(), &[row("test", first + Duration::minutes(1))])
        .await
        .expect("late batch");
    assert_eq!(stored().await, ("control".into(), first));
}

/// A running experiment with two visitors whose exposures are stored, the
/// first visitor's id lower than the second's.
async fn two_exposed_visitors(
    db: &Arc<DatabaseConnection>,
    slug: &str,
) -> (i32, i32, i32, chrono::DateTime<Utc>) {
    use sea_orm::EntityTrait;
    let real: Arc<dyn super::flags::ExperimentFlags> = Arc::new(FlagService::new(db.clone()));
    let (project_id, id, _service, _) = running_experiment(db, slug, real).await;
    let environment = scalar_i32(
        db,
        "SELECT id AS n FROM environments WHERE project_id = $1 ORDER BY id LIMIT 1",
        project_id,
    )
    .await;
    let low = create_visitor(db, project_id, environment, "low", None, None, 1).await;
    let high = create_visitor(db, project_id, environment, "high", None, None, 1).await;
    assert!(low < high);
    let model = temps_entities::experiments::Entity::find_by_id(id)
        .one(db.as_ref())
        .await
        .expect("load")
        .expect("experiment");
    let first = model.ends_at.expect("a planned end") - Duration::hours(2);
    let row = |visitor_id| ExposureRow {
        experiment_id: id,
        visitor_id,
        variant: "control".into(),
        at: first,
    };
    write_batch(db.as_ref(), &[row(low), row(high)])
        .await
        .expect("seed exposures");
    (id, low, high, first)
}

/// Lock one stored exposure row in `txn`, as another writer would.
async fn lock_exposure(txn: &sea_orm::DatabaseTransaction, experiment_id: i32, visitor_id: i32) {
    txn.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "SELECT 1 FROM experiment_exposures \
         WHERE experiment_id = $1 AND visitor_id = $2 FOR UPDATE",
        [experiment_id.into(), visitor_id.into()],
    ))
    .await
    .expect("lock exposure");
}

/// Two writers with overlapping visitors take their rows in the same order,
/// so neither holds a row the other waits for: no deadlock, no lost batch.
/// Here another writer holds the lower visitor and then wants the higher
/// one, while this batch has the higher visitor's exposure first in time.
#[tokio::test]
async fn overlapping_exposure_batches_lock_visitors_in_one_order() {
    use sea_orm::TransactionTrait;
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (id, low, high, first) = two_exposed_visitors(&db, "lock-order").await;

    let other = db.begin().await.expect("other writer");
    lock_exposure(&other, id, low).await;
    let writer = {
        let db = db.clone();
        tokio::spawn(async move {
            let row = |visitor_id, minutes| ExposureRow {
                experiment_id: id,
                visitor_id,
                variant: "test".into(),
                at: first + Duration::minutes(minutes),
            };
            // By time the higher visitor comes first.
            write_batch(db.as_ref(), &[row(high, 1), row(low, 2)]).await
        })
    };
    // Let the batch reach the lower visitor's row and wait on it.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // Taken in time order, the batch would hold this row now: a deadlock,
    // and Postgres aborts the batch that has waited longest.
    let other_result = other
        .execute(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 1 FROM experiment_exposures \
             WHERE experiment_id = $1 AND visitor_id = $2 FOR UPDATE",
            [id.into(), high.into()],
        ))
        .await;
    if other_result.is_ok() {
        other.commit().await.expect("other writer commits");
    }
    let written = tokio::time::timeout(std::time::Duration::from_secs(15), writer)
        .await
        .expect("the batch finishes")
        .expect("the batch task");
    assert!(
        written.is_ok(),
        "the batch was aborted: {:?}",
        written.err()
    );
    assert!(other_result.is_ok(), "{:?}", other_result.err());
}

/// A visitor deleted while its batch is being written is skipped, and the
/// rest of the batch lands: the foreign key does not fail it whole.
#[tokio::test]
async fn a_visitor_deleted_mid_write_does_not_lose_the_batch() {
    use sea_orm::TransactionTrait;
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (id, low, high, first) = two_exposed_visitors(&db, "deleted-mid-write").await;

    let deletion = db.begin().await.expect("deletion");
    deletion
        .execute(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "DELETE FROM visitor WHERE id = $1",
            [low.into()],
        ))
        .await
        .expect("delete visitor");
    let writer = {
        let db = db.clone();
        tokio::spawn(async move {
            // Earlier than the stored exposures, so a written row shows.
            let row = |visitor_id| ExposureRow {
                experiment_id: id,
                visitor_id,
                variant: "test".into(),
                at: first - Duration::minutes(5),
            };
            write_batch(db.as_ref(), &[row(low), row(high)]).await
        })
    };
    // Let the batch reach the visitor being deleted and wait on it.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    deletion.commit().await.expect("deletion commits");
    let written = tokio::time::timeout(std::time::Duration::from_secs(15), writer)
        .await
        .expect("the batch finishes")
        .expect("the batch task");
    assert_eq!(written.expect("the rest is written"), 1);
}

/// A batch Postgres aborts to break a deadlock is written again rather than
/// lost. Ordering cannot prevent this one: another transaction holds an
/// exposure the batch needs, then wants the experiment row the batch holds
/// (as a failed start does when it puts its experiment back).
#[tokio::test]
async fn an_exposure_batch_aborted_by_a_deadlock_is_written_again() {
    use sea_orm::TransactionTrait;
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (id, low, _high, first) = two_exposed_visitors(&db, "deadlock-retry").await;
    let environment = scalar_i32(
        &db,
        "SELECT environment_id AS n FROM visitor WHERE id = $1",
        low,
    )
    .await;
    let project_id = scalar_i32(
        &db,
        "SELECT project_id AS n FROM visitor WHERE id = $1",
        low,
    )
    .await;
    let newcomer = create_visitor(&db, project_id, environment, "newcomer", None, None, 1).await;

    let other = db.begin().await.expect("other transaction");
    lock_exposure(&other, id, low).await;
    let writer = {
        let db = db.clone();
        tokio::spawn(async move {
            let row = |visitor_id| ExposureRow {
                experiment_id: id,
                visitor_id,
                variant: "test".into(),
                at: first + Duration::minutes(1),
            };
            write_batch_retrying(db.as_ref(), &[row(low), row(newcomer)]).await
        })
    };
    // The batch holds the experiment row (shared) and waits on the exposure.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let other_result = other
        .execute(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 1 FROM experiments WHERE id = $1 FOR UPDATE",
            [id.into()],
        ))
        .await;
    assert!(other_result.is_ok(), "{:?}", other_result.err());
    other.commit().await.expect("other transaction commits");

    let written = tokio::time::timeout(std::time::Duration::from_secs(15), writer)
        .await
        .expect("the batch finishes")
        .expect("the batch task");
    assert!(written.is_ok(), "the batch was lost: {:?}", written.err());
    let stored = scalar_i32(
        &db,
        "SELECT COUNT(*)::int AS n FROM experiment_exposures WHERE visitor_id = $1",
        newcomer,
    )
    .await;
    assert_eq!(stored, 1, "the newcomer in the aborted batch is written");
}

/// The last batch queued before a stop is written after it, and a
/// completion recorded minutes after the planned end does not widen what
/// results count.
#[tokio::test]
async fn exposures_queued_before_a_stop_land_and_a_late_completion_keeps_the_window() {
    use sea_orm::EntityTrait;
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let real: Arc<dyn super::flags::ExperimentFlags> = Arc::new(FlagService::new(db.clone()));
    let (project_id, id, service, _) = running_experiment(&db, "queued-at-stop", real).await;
    let environment = scalar_i32(
        &db,
        "SELECT id AS n FROM environments WHERE project_id = $1 ORDER BY id LIMIT 1",
        project_id,
    )
    .await;
    let before = create_visitor(&db, project_id, environment, "before", None, None, 1).await;
    let after = create_visitor(&db, project_id, environment, "after", None, None, 1).await;
    let row = |visitor_id, at| ExposureRow {
        experiment_id: id,
        visitor_id,
        variant: "control".into(),
        at,
    };
    let stop_at = Utc::now();
    service
        .end(
            project_id,
            id,
            StopIntent {
                outcome: ExperimentStatus::Stopped,
                reason: Some("Enough".into()),
                serve_control: false,
                by: None,
            },
            stop_at,
        )
        .await
        .expect("stop");
    // The writer flushes after the stop.
    assert_eq!(
        write_batch(db.as_ref(), &[row(before, stop_at - Duration::seconds(1))])
            .await
            .expect("queued before the stop"),
        1
    );
    assert_eq!(
        write_batch(db.as_ref(), &[row(after, stop_at + Duration::seconds(1))])
            .await
            .expect("after the stop"),
        0
    );

    // A completion the checker recorded 10 minutes after the planned end
    // counts up to the planned end only.
    let model = temps_entities::experiments::Entity::find_by_id(id)
        .one(db.as_ref())
        .await
        .expect("load")
        .expect("experiment");
    let ends_at = model.ends_at.expect("a planned end");
    let completed = temps_entities::experiments::Model {
        status: "completed".into(),
        stopped_at: Some(ends_at + Duration::minutes(10)),
        ..model
    };
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "INSERT INTO experiment_exposures (experiment_id, visitor_id, variant, exposed_at) \
         VALUES ($1, $2, 'control', $3)",
        [
            id.into(),
            after.into(),
            (ends_at + Duration::minutes(5)).into(),
        ],
    ))
    .await
    .expect("exposure between the planned end and the completion");
    let exposed = service
        .exposed_by_variant(project_id, &completed, ends_at + Duration::minutes(20))
        .await
        .expect("count");
    assert_eq!(exposed.get("control"), Some(&1));
}

async fn scalar_i32(db: &DatabaseConnection, sql: &str, value: i32) -> i32 {
    db.query_one(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        sql,
        [value.into()],
    ))
    .await
    .expect("query")
    .expect("row")
    .try_get::<i32>("", "n")
    .expect("n")
}

/// Another environment of the project, with no flag override.
async fn add_environment(db: &DatabaseConnection, project_id: i32, name: &str) -> i32 {
    temps_entities::environments::ActiveModel {
        project_id: Set(project_id),
        name: Set(name.to_string()),
        slug: Set(format!("p{project_id}-{name}")),
        subdomain: Set(format!("p{project_id}-{name}.temps.localhost")),
        host: Set("localhost".to_string()),
        upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("environment")
    .id
}

#[tokio::test]
async fn serving_the_control_covers_environments_that_serve_the_default() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let real = Arc::new(FlagService::new(db.clone()));
    let (project_id, experiment_id, service, split) =
        running_experiment(&db, "stop-defaults", real.clone()).await;
    let ruled = real
        .get(project_id, "checkout-button")
        .await
        .unwrap()
        .environments[0]
        .environment_id;
    // The default is the test variant, so an environment without an
    // override, or with its override switched off, serves the test.
    real.update(
        project_id,
        "checkout-button",
        temps_flags::services::flag_service::UpdateFlag {
            default_value: Some(serde_json::json!("test")),
            ..Default::default()
        },
    )
    .await
    .expect("default");
    let bare = add_environment(db.as_ref(), project_id, "staging").await;
    let switched_off = add_environment(db.as_ref(), project_id, "preview").await;
    real.set_environment_value(
        project_id,
        "checkout-button",
        switched_off,
        temps_flags::services::flag_service::SetEnvironmentValue {
            value: Some(Some(serde_json::json!("test"))),
            enabled: Some(false),
        },
    )
    .await
    .expect("disabled override");

    let stopped = service
        .end(
            project_id,
            experiment_id,
            StopIntent {
                outcome: ExperimentStatus::Stopped,
                reason: Some("Error rate up".into()),
                serve_control: true,
                by: None,
            },
            Utc::now(),
        )
        .await
        .expect("stop");

    let context = temps_flags::eval::EvalContext {
        key: Some("visitor-1".into()),
        ..Default::default()
    };
    for environment_id in [ruled, bare, switched_off] {
        let served = real
            .evaluate_for_console(project_id, "checkout-button", environment_id, &context)
            .await
            .expect("evaluate");
        assert_eq!(
            served.value,
            serde_json::json!("control"),
            "environment {environment_id} serves the control"
        );
    }
    let mut replaced = stopped.replaced_rules.unwrap_or_default();
    replaced.sort_by_key(|r| r.environment_id);
    assert_eq!(
        replaced,
        vec![
            ReplacedEnvironment {
                environment_id: ruled,
                rules: split,
                value_json: None,
                enabled: Some(true),
            },
            ReplacedEnvironment {
                environment_id: bare,
                rules: vec![],
                value_json: None,
                enabled: None,
            },
            ReplacedEnvironment {
                environment_id: switched_off,
                rules: vec![],
                value_json: Some("\"test\"".into()),
                enabled: Some(false),
            },
        ]
    );
}

/// The flag service, but the first `set_environment_value` after `pause`
/// is armed waits until `resume`: a stop paused past its claim.
struct PausingFlags {
    inner: Arc<FlagService>,
    pause: std::sync::atomic::AtomicBool,
    reached: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[async_trait]
impl super::flags::ExperimentFlags for PausingFlags {
    async fn get(
        &self,
        project_id: i32,
        key: &str,
    ) -> Result<temps_flags::services::flag_service::FlagWithEnvironments, temps_flags::FlagError>
    {
        self.inner.get(project_id, key).await
    }

    async fn update(
        &self,
        project_id: i32,
        key: &str,
        request: temps_flags::services::flag_service::UpdateFlag,
    ) -> Result<(), temps_flags::FlagError> {
        super::flags::ExperimentFlags::update(self.inner.as_ref(), project_id, key, request).await
    }

    async fn set_rules(
        &self,
        project_id: i32,
        key: &str,
        environment_id: i32,
        request: SetRules,
    ) -> Result<(), temps_flags::FlagError> {
        super::flags::ExperimentFlags::set_rules(
            self.inner.as_ref(),
            project_id,
            key,
            environment_id,
            request,
        )
        .await
    }

    async fn set_environment_value(
        &self,
        project_id: i32,
        key: &str,
        environment_id: i32,
        request: temps_flags::services::flag_service::SetEnvironmentValue,
    ) -> Result<(), temps_flags::FlagError> {
        if self.pause.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.reached.notify_one();
            self.resume.notified().await;
        }
        super::flags::ExperimentFlags::set_environment_value(
            self.inner.as_ref(),
            project_id,
            key,
            environment_id,
            request,
        )
        .await
    }
}

#[tokio::test]
async fn a_stop_that_lost_its_claim_changes_nothing_more() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let real = Arc::new(FlagService::new(db.clone()));
    let pausing = Arc::new(PausingFlags {
        inner: real.clone(),
        pause: std::sync::atomic::AtomicBool::new(false),
        reached: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
    });
    let (project_id, experiment_id, service, _split) =
        running_experiment(&db, "stop-takeover", pausing.clone()).await;
    let now = Utc::now();
    let intent = |reason: &str| StopIntent {
        outcome: ExperimentStatus::Stopped,
        reason: Some(reason.into()),
        serve_control: true,
        by: None,
    };

    // The first stop claims the experiment, then stalls past its claim.
    pausing
        .pause
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let first = {
        let service = service.clone();
        let intent = intent("First");
        tokio::spawn(async move {
            service
                .end(
                    project_id,
                    experiment_id,
                    intent,
                    now - Duration::seconds(super::service::STOP_CLAIM_SECS + 60),
                )
                .await
        })
    };
    pausing.reached.notified().await;

    // A second stop takes the expired claim over and finishes.
    let second = service
        .end(project_id, experiment_id, intent("Second"), now)
        .await
        .expect("the takeover finishes the stop");
    assert_eq!(second.status, ExperimentStatus::Stopped);
    // Newer work on the flag after the stop: another experiment raised its
    // rate.
    super::flags::ExperimentFlags::update(
        real.as_ref(),
        project_id,
        "checkout-button",
        temps_flags::services::flag_service::UpdateFlag {
            exposure_sample_rate: Some(0.7),
            ..Default::default()
        },
    )
    .await
    .expect("raise");

    // The first stop wakes up and finds it no longer holds the claim.
    pausing.resume.notify_one();
    let error = first
        .await
        .expect("join")
        .expect_err("the first stop lost its claim");
    assert!(
        matches!(error, crate::error::InsightsError::Conflict { .. }),
        "{error}"
    );
    let flag = real.get(project_id, "checkout-button").await.unwrap();
    assert_eq!(
        flag.flag.exposure_sample_rate, 0.7,
        "the newer rate is not restored over"
    );
    let after = service.get(project_id, experiment_id).await.unwrap();
    assert_eq!(after.status, ExperimentStatus::Stopped);
    // The takeover resumed the stop as the first request started it.
    assert_eq!(after.stop_reason.as_deref(), Some("First"));
}

#[tokio::test]
async fn a_cookieless_project_cannot_create_or_start_an_experiment() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let real = Arc::new(FlagService::new(db.clone()));
    let (project_id, running_id, service, _split) =
        running_experiment(&db, "exp-cookieless", real.clone()).await;
    let goal = service
        .get(project_id, running_id)
        .await
        .unwrap()
        .primary_goal_id;
    let request = || CreateExperimentRequest {
        name: "Second look".into(),
        hypothesis: None,
        flag_key: "checkout-button".into(),
        control_variant: "control".into(),
        variants: None,
        primary_goal_id: goal,
        primary_funnel_id: None,
        secondary_goal_ids: None,
        exposure_sample_rate: None,
        planned_days: Some(7),
    };
    let draft = service
        .create(project_id, request(), None, Utc::now())
        .await
        .expect("a draft while the project keeps visitors");
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE projects SET analytics_identity_mode = 'cookieless' WHERE id = $1",
        [project_id.into()],
    ))
    .await
    .expect("switch to cookieless");

    let refused = |result: Result<ExperimentResponse, crate::error::InsightsError>| {
        matches!(
            result,
            Err(crate::error::InsightsError::CookielessProject {
                feature: "Experiments",
                ..
            })
        )
    };
    assert!(refused(
        service
            .create(project_id, request(), None, Utc::now())
            .await
    ));
    assert!(refused(
        service.start(project_id, draft.id, Utc::now()).await
    ));
    let after = service.get(project_id, draft.id).await.unwrap();
    assert_eq!(after.status, ExperimentStatus::Draft);
}

#[tokio::test]
async fn a_flag_cannot_be_archived_while_its_experiment_runs() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let real = Arc::new(FlagService::new(db.clone()));
    let (project_id, experiment_id, service, _split) =
        running_experiment(&db, "archive-running", real.clone()).await;

    let error = real
        .archive(project_id, "checkout-button")
        .await
        .expect_err("the experiment is running");
    assert!(
        matches!(
            &error,
            temps_flags::FlagError::RunningExperiment { experiment_id: id, .. } if *id == experiment_id
        ),
        "{error}"
    );
    assert!(error.to_string().contains("stop the experiment"), "{error}");
    let flag = real.get(project_id, "checkout-button").await.unwrap().flag;
    assert!(flag.archived_at.is_none(), "still live");

    service
        .end(
            project_id,
            experiment_id,
            StopIntent {
                outcome: ExperimentStatus::Stopped,
                reason: Some("Done".into()),
                serve_control: false,
                by: None,
            },
            Utc::now(),
        )
        .await
        .expect("stop");
    let archived = real
        .archive(project_id, "checkout-button")
        .await
        .expect("archived once the experiment stopped");
    assert!(archived.archived_at.is_some());
}

#[tokio::test]
async fn a_stopped_experiment_runs_again_as_a_new_draft() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let real = Arc::new(FlagService::new(db.clone()));
    let (project_id, experiment_id, service, _split) =
        running_experiment(&db, "run-again", real.clone()).await;
    let conflict = |result: Result<DuplicateExperimentResponse, crate::error::InsightsError>| {
        matches!(result, Err(crate::error::InsightsError::Conflict { .. }))
    };
    // Running: refused.
    assert!(conflict(
        service
            .duplicate(project_id, experiment_id, None, Utc::now())
            .await
    ));
    // Unknown: 404 naming the id.
    let missing = service
        .duplicate(project_id, 987_654, None, Utc::now())
        .await
        .expect_err("no such experiment");
    assert!(
        matches!(&missing, crate::error::InsightsError::ResourceNotFound { id, .. } if id == "987654"),
        "{missing}"
    );

    // A secondary goal that will be deleted before the copy.
    let goals = AnalyticsGoalService::new(db.clone());
    let secondary = goals
        .create(
            project_id,
            AnalyticsGoalInput {
                name: "Upgrade".into(),
                kind: AnalyticsGoalKind::Event,
                event_name: Some("upgrade".into()),
                event_filter: vec![],
                page_path: None,
                revenue_property: None,
                revenue_currency: None,
            },
        )
        .await
        .expect("goal")
        .id;
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE experiments SET secondary_goal_ids = ARRAY[$1]::int[], \
             hypothesis = 'Green converts more' WHERE id = $2",
        [secondary.into(), experiment_id.into()],
    ))
    .await
    .expect("secondary goal");

    // Stopping (a stop that did not finish): refused.
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE experiments SET status = 'stopping' WHERE id = $1",
        [experiment_id.into()],
    ))
    .await
    .expect("stopping");
    assert!(conflict(
        service
            .duplicate(project_id, experiment_id, None, Utc::now())
            .await
    ));
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE experiments SET status = 'running' WHERE id = $1",
        [experiment_id.into()],
    ))
    .await
    .expect("running again");
    let original = service
        .end(
            project_id,
            experiment_id,
            StopIntent {
                outcome: ExperimentStatus::Stopped,
                reason: Some("Error rate up".into()),
                serve_control: false,
                by: None,
            },
            Utc::now(),
        )
        .await
        .expect("stop");
    goals
        .delete(project_id, secondary)
        .await
        .expect("delete goal");

    let copy = service
        .duplicate(project_id, experiment_id, None, Utc::now())
        .await
        .expect("run again");
    let draft = &copy.experiment;
    assert_ne!(draft.id, experiment_id);
    assert_eq!(draft.status, ExperimentStatus::Draft);
    assert_eq!(draft.name, "Checkout button (2)");
    assert_eq!(draft.hypothesis.as_deref(), Some("Green converts more"));
    assert_eq!(
        (&draft.flag_key, &draft.control_variant, &draft.variants),
        (
            &original.flag_key,
            &original.control_variant,
            &original.variants
        )
    );
    assert_eq!(draft.primary_goal_id, original.primary_goal_id);
    assert_eq!(
        (draft.exposure_sample_rate, draft.planned_days),
        (original.exposure_sample_rate, original.planned_days)
    );
    assert!(
        draft.secondary_goal_ids.is_empty(),
        "the deleted goal is left out"
    );
    assert_eq!(
        copy.needs_fixing,
        vec![format!(
            "Secondary goal {secondary} was deleted and was left out"
        )]
    );
    assert!(draft.started_at.is_none() && draft.stopped_at.is_none());

    // A draft is not run again; the copy of the copy is "(3)".
    assert!(conflict(
        service
            .duplicate(project_id, draft.id, None, Utc::now())
            .await
    ));
    let original_still = service.get(project_id, experiment_id).await.unwrap();
    assert_eq!(original_still.status, ExperimentStatus::Stopped);
}

type Interposed = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Runs one write right after a start has read the flag, the way a write
/// that commits between the start's reads and its own write would.
struct InterposingFlags {
    inner: Arc<FlagService>,
    after_get: Mutex<Option<Interposed>>,
}

impl InterposingFlags {
    fn new(inner: Arc<FlagService>) -> Self {
        Self {
            inner,
            after_get: Mutex::new(None),
        }
    }

    /// Run `write` after the next flag read, once.
    fn arm(&self, write: impl std::future::Future<Output = ()> + Send + 'static) {
        *self.after_get.lock().unwrap() = Some(Box::pin(write));
    }
}

#[async_trait]
impl super::flags::ExperimentFlags for InterposingFlags {
    async fn get(
        &self,
        project_id: i32,
        key: &str,
    ) -> Result<temps_flags::services::flag_service::FlagWithEnvironments, temps_flags::FlagError>
    {
        let read = self.inner.get(project_id, key).await?;
        let write = self.after_get.lock().unwrap().take();
        if let Some(write) = write {
            write.await;
        }
        Ok(read)
    }

    async fn update(
        &self,
        project_id: i32,
        key: &str,
        request: temps_flags::services::flag_service::UpdateFlag,
    ) -> Result<(), temps_flags::FlagError> {
        super::flags::ExperimentFlags::update(self.inner.as_ref(), project_id, key, request).await
    }

    async fn set_rules(
        &self,
        project_id: i32,
        key: &str,
        environment_id: i32,
        request: SetRules,
    ) -> Result<(), temps_flags::FlagError> {
        super::flags::ExperimentFlags::set_rules(
            self.inner.as_ref(),
            project_id,
            key,
            environment_id,
            request,
        )
        .await
    }

    async fn set_environment_value(
        &self,
        project_id: i32,
        key: &str,
        environment_id: i32,
        request: temps_flags::services::flag_service::SetEnvironmentValue,
    ) -> Result<(), temps_flags::FlagError> {
        super::flags::ExperimentFlags::set_environment_value(
            self.inner.as_ref(),
            project_id,
            key,
            environment_id,
            request,
        )
        .await
    }
}

#[tokio::test]
async fn a_flag_archived_while_its_experiment_starts_does_not_run_it() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let real = Arc::new(FlagService::new(db.clone()));
    let flags = Arc::new(InterposingFlags::new(real.clone()));
    let (project_id, experiment_id, service, _split) =
        running_experiment(&db, "archive-race", flags.clone()).await;
    service
        .end(
            project_id,
            experiment_id,
            StopIntent {
                outcome: ExperimentStatus::Stopped,
                reason: Some("Done".into()),
                serve_control: false,
                by: None,
            },
            Utc::now(),
        )
        .await
        .expect("stop");
    let draft = service
        .duplicate(project_id, experiment_id, None, Utc::now())
        .await
        .expect("copy")
        .experiment;

    // The start reads the flag live; the archive commits before it writes.
    let archiving = real.clone();
    flags.arm(async move {
        archiving
            .archive(project_id, "checkout-button")
            .await
            .expect("archive");
    });
    let error = service
        .start(project_id, draft.id, Utc::now())
        .await
        .expect_err("the flag was archived under the start");
    assert!(
        matches!(&error, crate::error::InsightsError::Conflict { message, .. } if message.contains("was archived")),
        "{error}"
    );
    let flag = real.get(project_id, "checkout-button").await.unwrap().flag;
    assert!(flag.archived_at.is_some(), "the archive stands");
    let stored = temps_entities::experiments::Entity::find_by_id(draft.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.status, "draft",
        "an archived flag runs no experiment"
    );
}

/// A draft edited after a start read it does not run with the settings the
/// edit replaced: the start fails, and the edit stands.
#[tokio::test]
async fn a_draft_edited_while_it_starts_is_not_started_with_its_old_settings() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let real = Arc::new(FlagService::new(db.clone()));
    let flags = Arc::new(InterposingFlags::new(real.clone()));
    let (project_id, experiment_id, service, _split) =
        running_experiment(&db, "edit-race", flags.clone()).await;
    service
        .end(
            project_id,
            experiment_id,
            StopIntent {
                outcome: ExperimentStatus::Stopped,
                reason: Some("Done".into()),
                serve_control: false,
                by: None,
            },
            Utc::now(),
        )
        .await
        .expect("stop");
    let draft = service
        .duplicate(project_id, experiment_id, None, Utc::now())
        .await
        .expect("copy")
        .experiment;
    let rate_before = real
        .get(project_id, "checkout-button")
        .await
        .unwrap()
        .flag
        .exposure_sample_rate;

    // The start has read the draft; an edit to its rate and length commits
    // before the start writes.
    let editing = service.clone();
    let draft_id = draft.id;
    flags.arm(async move {
        editing
            .update(
                project_id,
                draft_id,
                UpdateExperimentRequest {
                    exposure_sample_rate: Some(0.9),
                    planned_days: Some(30),
                    ..Default::default()
                },
                Utc::now(),
            )
            .await
            .expect("edit");
    });
    let error = service
        .start(project_id, draft.id, Utc::now())
        .await
        .expect_err("the draft was edited under the start");
    assert!(
        matches!(&error, crate::error::InsightsError::Conflict { message, .. } if message.contains("was edited")),
        "{error}"
    );
    let stored = temps_entities::experiments::Entity::find_by_id(draft.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "draft", "the start did not run");
    assert_eq!(stored.exposure_sample_rate, 0.9, "the edit stands");
    assert_eq!(stored.planned_days, 30, "the edit stands");
    assert!(stored.ends_at.is_none(), "no end from the old length");
    let rate_after = real
        .get(project_id, "checkout-button")
        .await
        .unwrap()
        .flag
        .exposure_sample_rate;
    assert_eq!(rate_after, rate_before, "the flag's rate was not raised");

    // Started again, it runs with the edited settings.
    let started = service
        .start(project_id, draft.id, Utc::now())
        .await
        .expect("start the edited draft");
    assert_eq!(started.planned_days, 30);
    assert_eq!(started.exposure_sample_rate, 0.9);
}

#[tokio::test]
async fn a_threshold_update_does_not_undo_a_concurrent_auto_stop_change() {
    use sea_orm::TransactionTrait;
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let real: Arc<dyn super::flags::ExperimentFlags> = Arc::new(FlagService::new(db.clone()));
    let (project_id, _, service, _) = running_experiment(&db, "safety-race", real).await;
    let settings = |auto_stop, min| UpdateExperimentSafetySettingsRequest {
        auto_stop,
        min_exposed_per_variant: min,
        ..Default::default()
    };
    service
        .update_safety_settings(project_id, settings(Some(true), None), None, Utc::now())
        .await
        .expect("enable auto-stop");

    // An operator's request turning auto-stop off is mid-write: it holds
    // the project's settings lock and has not committed.
    let operator = db.begin().await.expect("begin");
    for sql in [
        format!(
            "SELECT pg_advisory_xact_lock({}, {project_id})",
            super::safety::SETTINGS_LOCK_CLASS
        ),
        format!(
            "UPDATE experiment_safety_settings SET auto_stop = false WHERE project_id = {project_id}"
        ),
    ] {
        operator
            .execute_unprepared(&sql)
            .await
            .expect("operator write");
    }
    // Meanwhile another caller changes only the minimum exposure.
    let threshold = tokio::spawn({
        let service = service.clone();
        async move {
            service
                .update_safety_settings(project_id, settings(None, Some(250)), None, Utc::now())
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    operator.commit().await.expect("commit");
    let (_, after) = threshold.await.expect("join").expect("threshold update");
    assert_eq!(
        (after.auto_stop, after.min_exposed_per_variant),
        (false, 250),
        "the threshold update keeps the operator's auto_stop"
    );
}
