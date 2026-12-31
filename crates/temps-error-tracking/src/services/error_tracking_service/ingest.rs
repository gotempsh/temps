// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Storing error events: one at a time, or a batch from the spool.
//!
//! An event is prepared (symbolicated, fingerprinted) before it is stored
//! and finished (ownership, regression, alerts) after. A batch prepares its
//! events concurrently, stores them in one transaction, and finishes them
//! with what it already read: a group is loaded once per batch and a
//! project's alert rules once. Each event's rules are evaluated against the
//! group as it was when that event arrived, so a batch alerts as the same
//! events one at a time would.

use std::collections::{HashMap, HashSet};

use futures::StreamExt;
use temps_entities::{error_alert_rules, error_groups};

use super::ErrorTrackingService;
use crate::services::error_alert_service::{EvaluatedEvent, LaterInBatch};
use crate::services::error_ingestion_service::{
    keyed_hex, BatchFailure, IngestedError, PreparedEvent,
};
use crate::services::types::{CreateErrorEventData, ErrorIngestReceipt, ErrorTrackingError};

/// Events of a batch prepared at once. Symbolication reads a release's
/// source map index and, rarely, a map: a few connections at most.
const PREPARE_CONCURRENCY: usize = 8;

/// What finishing an event needs to know about it, taken before it is
/// stored (storing consumes the event).
pub(super) struct EventFacts {
    project_id: i32,
    environment_id: Option<i32>,
    has_user_context: bool,
    /// The event carries a visitor, which `new_user` rules count.
    has_visitor: bool,
    release: Option<String>,
    /// The event's level, for rules that filter on it. Always set: `None`
    /// is how rules recognise a status change, which `min_level` skips.
    level: Option<String>,
}

/// What finishing the events of one batch has already read or done.
#[derive(Default)]
pub(super) struct FinishMemo {
    groups: HashMap<i32, Option<error_groups::Model>>,
    rules: HashMap<i32, Option<Vec<error_alert_rules::Model>>>,
    /// (rule, group) pairs that fired in this batch and cannot fire again
    /// in it: a new_issue rule fires once per group, and a rule with a
    /// cooldown is in it now. A rule without a cooldown is evaluated again.
    spent: HashSet<(i32, i32)>,
}

/// The events of an event's group stored after it in the batch.
#[derive(Clone, Default)]
pub(super) struct Later {
    /// In every environment.
    all: LaterInBatch,
    /// In the event's own environment, for the rules limited to it.
    in_environment: LaterInBatch,
}

/// For each event, the events of its group stored after it in the batch.
fn later_in_batch<'a>(
    stored: impl DoubleEndedIterator<Item = (&'a EventFacts, Option<&'a IngestedError>)>,
) -> Vec<Later> {
    let mut seen: HashMap<i32, LaterInBatch> = HashMap::new();
    let mut seen_in_environment: HashMap<(i32, i32), LaterInBatch> = HashMap::new();
    let mut later: Vec<Later> = stored
        .rev()
        .map(|(facts, outcome)| {
            let Some(outcome) = outcome.filter(|outcome| outcome.inserted) else {
                return Later::default();
            };
            let count = |after: &mut LaterInBatch| {
                let this = after.clone();
                after.events += 1;
                if facts.has_visitor {
                    after.visitor_events += 1;
                    after.visitor_event_ids.extend(outcome.event_id);
                }
                if facts.has_user_context {
                    after.user_event_ids.extend(outcome.event_id);
                }
                this
            };
            Later {
                all: count(seen.entry(outcome.group_id).or_default()),
                in_environment: facts
                    .environment_id
                    .map(|environment_id| {
                        count(
                            seen_in_environment
                                .entry((outcome.group_id, environment_id))
                                .or_default(),
                        )
                    })
                    .unwrap_or_default(),
            }
        })
        .collect();
    later.reverse();
    later
}

/// An event's level, for rules that filter on it: an event without one is
/// an error, as SDKs treat it.
fn event_level(error_data: &CreateErrorEventData) -> String {
    error_data
        .raw_sentry_event
        .as_ref()
        .and_then(|event| event.get("level"))
        .and_then(|level| level.as_str())
        .unwrap_or("error")
        .to_string()
}

impl ErrorTrackingService {
    /// Store a batch of events, in order, and say what became of each.
    ///
    /// An `Err` is a failure of the whole batch (the database is unreachable,
    /// the batch lost a race): nothing of it was stored but what a retry
    /// recognises as a duplicate. An event's own failure is its entry.
    pub async fn process_error_events_batch(
        &self,
        events: Vec<CreateErrorEventData>,
    ) -> Result<Vec<Result<ErrorIngestReceipt, ErrorTrackingError>>, ErrorTrackingError> {
        let prepared: Vec<(PreparedEvent, EventFacts)> = futures::stream::iter(events)
            .map(|event| self.prepare_event(event))
            .buffered(PREPARE_CONCURRENCY)
            .collect()
            .await;
        let (prepared, facts): (Vec<_>, Vec<_>) = prepared.into_iter().unzip();
        let mut memo = FinishMemo::default();
        let outcomes = match self.ingestion.process_batch(prepared).await {
            Ok(outcomes) => outcomes,
            Err(failure) => {
                let BatchFailure { committed, error } = *failure;
                // Events committed before the failure are duplicates on the
                // retry, which never finishes them: finish them now.
                let committed: Vec<_> = committed
                    .into_iter()
                    .filter_map(|(index, outcome)| Some((facts.get(index)?, outcome)))
                    .collect();
                let later = later_in_batch(
                    committed
                        .iter()
                        .map(|(facts, outcome)| (*facts, Some(outcome))),
                );
                for ((facts, outcome), later) in committed.into_iter().zip(later) {
                    self.finish_event(facts, outcome, later, &mut memo).await;
                }
                return Err(error);
            }
        };
        let later = later_in_batch(
            facts
                .iter()
                .zip(&outcomes)
                .map(|(facts, outcome)| (facts, outcome.as_ref().ok())),
        );
        let mut receipts = Vec::with_capacity(outcomes.len());
        for ((facts, outcome), later) in facts.iter().zip(outcomes).zip(later) {
            receipts.push(match outcome {
                Ok(outcome) => Ok(self.finish_event(facts, outcome, later, &mut memo).await),
                Err(error) => Err(error),
            });
        }
        Ok(receipts)
    }

    /// Symbolicate and fingerprint an event.
    pub(super) async fn prepare_event(
        &self,
        error_data: CreateErrorEventData,
    ) -> (PreparedEvent, EventFacts) {
        let mut error_data = error_data.without_nul();
        // Artifact availability and symbolication admission must never change
        // the identity of the same SDK-submitted stack.
        let submitted_fingerprint = match error_data.grouping_key.as_deref() {
            Some(key) => Some((keyed_hex(&format!("group:{key}")), None)),
            None => (error_data.source.as_deref() == Some("sentry"))
                .then(|| self.ingestion.generate_fingerprint_versions(&error_data)),
        };
        if let Some(sm_service) = self.source_map_service.get() {
            if let Err(e) = sm_service.symbolicate_error_event(&mut error_data).await {
                tracing::warn!(
                    "Source map symbolication failed (continuing without): {}",
                    e
                );
            }
        }
        let (fingerprint, previous_fingerprint) = submitted_fingerprint
            .unwrap_or_else(|| self.ingestion.generate_fingerprint_versions(&error_data));
        let facts = EventFacts {
            project_id: error_data.project_id,
            environment_id: error_data.environment_id,
            has_user_context: error_data.user_id.is_some()
                || error_data.user_email.is_some()
                || error_data.visitor_id.is_some(),
            has_visitor: error_data.visitor_id.is_some(),
            release: error_data.release_version.clone(),
            level: Some(event_level(&error_data)),
        };
        let event = PreparedEvent {
            data: error_data,
            fingerprint,
            previous_fingerprint,
        };
        (event, facts)
    }

    /// Assign, announce and alert for a stored event.
    pub(super) async fn finish_event(
        &self,
        facts: &EventFacts,
        outcome: IngestedError,
        later: Later,
        memo: &mut FinishMemo,
    ) -> ErrorIngestReceipt {
        let project_id = facts.project_id;
        let group_id = outcome.group_id;
        // An ownership rule matched the event that created the group
        // (ADR 111, D5): assign it, unless someone already did.
        if let Some(owner) = outcome.owner.as_ref() {
            if let Err(error) = self
                .source_control
                .ownership
                .assign_matched(project_id, group_id, owner)
                .await
            {
                tracing::warn!(project_id, group_id, %error, "Ownership rules could not assign a new error group");
            }
        }
        if !outcome.inserted {
            return ErrorIngestReceipt {
                group_id,
                stored: false,
            };
        }
        let stored = ErrorIngestReceipt {
            group_id,
            stored: true,
        };
        // A group that stays ignored (its ignore conditions are not met yet,
        // ADR 111 D1.3) or stays resolved is silent: counting the event is
        // all that happens. Alerts and the regression announcement are for
        // groups that are open after this event.
        if outcome.current_status == "ignored" || outcome.current_status == "resolved" {
            return stored;
        }
        let reopened = outcome.previous_status != outcome.current_status;
        let pre_ingestion_status = if reopened {
            outcome.previous_status
        } else {
            outcome.current_status
        };

        let group = match memo.groups.get(&group_id) {
            Some(group) => group.clone(),
            None => {
                let group = self.load_group(group_id).await;
                memo.groups.insert(group_id, group.clone());
                group
            }
        };
        // Alert rules are evaluated fire-and-forget: they never fail ingestion.
        let Some(group) = group else {
            return stored;
        };
        let is_new_group = outcome.created;
        let event = EvaluatedEvent {
            has_user_context: facts.has_user_context,
            level: facts.level.as_deref(),
            environment_id: facts.environment_id,
            reached_environment: outcome.reached_environment,
            later: later.all,
            later_in_environment: later.in_environment,
        };
        let is_regression =
            reopened && (pre_ingestion_status == "resolved" || pre_ingestion_status == "ignored");
        tracing::debug!(
            "Evaluating alert rules for group {} (project={}, is_new={}, is_regression={})",
            group_id,
            group.project_id,
            is_new_group,
            is_regression
        );
        // Ingestion reopens regressions in the same transaction as the event
        // and count, so concurrent requests cannot each claim one.
        if is_new_group || is_regression {
            self.announce_group_opened(&group, is_regression).await;
        }
        if is_regression {
            self.record_regression(
                project_id,
                group_id,
                &pre_ingestion_status,
                facts.release.clone(),
            )
            .await;
        }

        let rules = match memo.rules.get(&group.project_id) {
            Some(rules) => rules.clone(),
            None => {
                let rules = self.alerts.enabled_rules(group.project_id).await;
                memo.rules.insert(group.project_id, rules.clone());
                rules
            }
        };
        let Some(rules) = rules.map(|rules| {
            rules
                .into_iter()
                .filter(|rule| !memo.spent.contains(&(rule.id, group_id)))
                .collect::<Vec<_>>()
        }) else {
            return stored;
        };
        if rules.is_empty() {
            return stored;
        }
        let notifications = if is_new_group {
            self.alerts
                .evaluate_new_group_with_rules(&rules, &group, &event)
                .await
        } else {
            self.alerts
                .evaluate_event_added_with_rules(&rules, &group, &pre_ingestion_status, &event)
                .await
        };
        for notification in &notifications {
            // Rule names are unique within a project.
            if let Some(rule) = rules
                .iter()
                .find(|rule| rule.name == notification.rule_name)
            {
                if rule.cooldown_minutes > 0
                    || rule.trigger_type
                        == crate::services::error_alert_service::AlertTriggerType::NewIssue.as_str()
                {
                    memo.spent.insert((rule.id, group_id));
                }
            }
        }
        let enriched = self.enrich_notifications(notifications, project_id).await;
        self.send_alert_notifications(enriched).await;
        stored
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::error_alert_service::event_meets_level;

    /// A batch alerts as the same events one at a time would: each event
    /// is evaluated against the group as it was when it arrived.
    mod batched_alerts {
        use std::sync::Arc;

        use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        use crate::services::error_alert_service::{ErrorAlertService, RuleActions};
        use crate::services::error_tracking_service::ErrorTrackingService;
        use crate::services::group_workflow::tests::create_project;
        use crate::services::types::CreateErrorEventData;

        async fn database(test: &str) -> Option<TestDatabase> {
            match TestDatabase::with_migrations().await {
                Ok(db) => Some(db),
                Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                    eprintln!("Skipping {test}: {error}");
                    None
                }
                Err(error) => panic!("{test} database setup failed: {error}"),
            }
        }

        fn event(project_id: i32, n: usize, level: &str) -> CreateErrorEventData {
            CreateErrorEventData {
                source: Some("sentry".into()),
                exception_type: Some("TypeError".into()),
                exception_value: Some("cart total is undefined".into()),
                raw_sentry_event: Some(serde_json::json!({
                    "event_id": format!("{n:032x}"),
                    "level": level,
                })),
                project_id,
                ..Default::default()
            }
        }

        async fn rule(
            db: &Arc<DatabaseConnection>,
            project: i32,
            trigger: &str,
            config: serde_json::Value,
            cooldown_minutes: i32,
            actions: RuleActions,
        ) -> i32 {
            ErrorAlertService::new(db.clone())
                .create_rule(
                    project,
                    format!("{trigger} rule"),
                    trigger.into(),
                    config,
                    None,
                    None,
                    "High".into(),
                    cooldown_minutes,
                    true,
                    actions,
                )
                .await
                .expect("create rule")
                .id
        }

        async fn fires(db: &DatabaseConnection, rule_id: i32) -> i64 {
            db.query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT count(*) AS n FROM error_alert_fires WHERE rule_id = $1",
                [rule_id.into()],
            ))
            .await
            .expect("count fires")
            .expect("row")
            .try_get::<i64>("", "n")
            .expect("n")
        }

        async fn visitor(db: &DatabaseConnection, project: i32, name: &str) -> i32 {
            db.query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO visitor (visitor_id, project_id, first_seen, last_seen, \
                                      is_crawler, has_activity) \
                 VALUES ($1, $2, now(), now(), false, true) RETURNING id",
                [name.into(), project.into()],
            ))
            .await
            .expect("insert visitor")
            .expect("row")
            .try_get::<i32>("", "id")
            .expect("id")
        }

        /// A fatal event, then an info event, create a group: in order, the
        /// fatal one found one event and the info one is below the level,
        /// so a "fatal, at least two events" rule does not fire.
        #[tokio::test]
        async fn count_and_level_are_those_of_the_same_event() {
            let Some(test_db) = database("batched count and level").await else {
                return;
            };
            let db = test_db.connection_arc();
            let project = create_project(db.as_ref()).await;
            let rule_id = rule(
                &db,
                project,
                "new_issue",
                serde_json::json!({}),
                30,
                RuleActions {
                    open_issue: false,
                    min_event_count: Some(2),
                    min_level: Some("fatal".into()),
                },
            )
            .await;
            let tracking = ErrorTrackingService::new(db.clone());
            let receipts = tracking
                .process_error_events_batch(vec![
                    event(project, 1, "fatal"),
                    event(project, 2, "info"),
                ])
                .await
                .expect("batch");
            assert!(
                receipts.iter().all(|receipt| receipt.is_ok()),
                "{receipts:?}"
            );
            assert_eq!(fires(db.as_ref(), rule_id).await, 0);
        }

        /// The first two events with a visitor of an existing group arrive
        /// in one batch: the first is the group's first affected user.
        #[tokio::test]
        async fn the_first_user_of_a_batch_is_a_new_user() {
            let Some(test_db) = database("batched new user").await else {
                return;
            };
            let db = test_db.connection_arc();
            let project = create_project(db.as_ref()).await;
            let rule_id = rule(
                &db,
                project,
                "new_user",
                serde_json::json!({}),
                30,
                RuleActions::default(),
            )
            .await;
            let tracking = ErrorTrackingService::new(db.clone());
            tracking
                .process_error_event_with_receipt(event(project, 1, "error"))
                .await
                .expect("group");
            let (ana, bo) = (
                visitor(db.as_ref(), project, "ana").await,
                visitor(db.as_ref(), project, "bo").await,
            );
            let with = |n, visitor_id| CreateErrorEventData {
                visitor_id: Some(visitor_id),
                ..event(project, n, "error")
            };
            tracking
                .process_error_events_batch(vec![with(2, ana), with(3, bo)])
                .await
                .expect("batch");
            assert_eq!(fires(db.as_ref(), rule_id).await, 1);
        }

        /// A fatal event from one user, then an info event from a second,
        /// arrive in one batch: when the fatal one arrived the group had one
        /// user, and the info one is below the level, so a "fatal, two
        /// users" rule does not fire. A later fatal event finds both users.
        #[tokio::test]
        async fn a_user_count_counts_only_the_users_seen_up_to_the_event() {
            let Some(test_db) = database("batched user count").await else {
                return;
            };
            let db = test_db.connection_arc();
            let project = create_project(db.as_ref()).await;
            let rule_id = rule(
                &db,
                project,
                "user_count",
                serde_json::json!({ "count": 2 }),
                0,
                RuleActions {
                    min_level: Some("fatal".into()),
                    ..RuleActions::default()
                },
            )
            .await;
            let tracking = ErrorTrackingService::new(db.clone());
            tracking
                .process_error_event_with_receipt(event(project, 1, "error"))
                .await
                .expect("group");
            let (ana, bo) = (
                visitor(db.as_ref(), project, "ana").await,
                visitor(db.as_ref(), project, "bo").await,
            );
            let with = |n, level, visitor_id| CreateErrorEventData {
                visitor_id: Some(visitor_id),
                ..event(project, n, level)
            };
            tracking
                .process_error_events_batch(vec![with(2, "fatal", ana), with(3, "info", bo)])
                .await
                .expect("batch");
            assert_eq!(fires(db.as_ref(), rule_id).await, 0);

            tracking
                .process_error_events_batch(vec![with(4, "fatal", ana)])
                .await
                .expect("second batch");
            assert_eq!(fires(db.as_ref(), rule_id).await, 1);
        }

        /// A rule without a cooldown fires for every matching event, however
        /// the events were batched.
        #[tokio::test]
        async fn a_rule_without_a_cooldown_fires_for_each_event_of_a_batch() {
            let Some(test_db) = database("batched zero cooldown").await else {
                return;
            };
            let db = test_db.connection_arc();
            let project = create_project(db.as_ref()).await;
            let rule_id = rule(
                &db,
                project,
                "frequency",
                serde_json::json!({ "count": 1, "window_minutes": 60 }),
                0,
                RuleActions::default(),
            )
            .await;
            let tracking = ErrorTrackingService::new(db.clone());
            tracking
                .process_error_event_with_receipt(event(project, 1, "error"))
                .await
                .expect("group");
            tracking
                .process_error_events_batch(vec![
                    event(project, 2, "error"),
                    event(project, 3, "error"),
                ])
                .await
                .expect("batch");
            assert_eq!(fires(db.as_ref(), rule_id).await, 2);
        }
    }

    #[test]
    fn an_event_without_a_level_is_an_error_for_level_filters() {
        let without = CreateErrorEventData {
            raw_sentry_event: Some(serde_json::json!({ "event_id": "a" })),
            ..Default::default()
        };
        assert_eq!(event_level(&without), "error");
        assert_eq!(event_level(&CreateErrorEventData::default()), "error");
        // A rule that wants fatal events does not fire for it.
        assert!(!event_meets_level(
            Some("fatal"),
            Some(&event_level(&without))
        ));
        assert!(event_meets_level(
            Some("warning"),
            Some(&event_level(&without))
        ));

        let fatal = CreateErrorEventData {
            raw_sentry_event: Some(serde_json::json!({ "level": "fatal" })),
            ..Default::default()
        };
        assert_eq!(event_level(&fatal), "fatal");
        assert!(event_meets_level(Some("fatal"), Some(&event_level(&fatal))));
    }
}
