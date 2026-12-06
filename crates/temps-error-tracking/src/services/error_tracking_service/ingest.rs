// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Storing error events: one at a time, or a batch from the spool.
//!
//! An event is prepared (symbolicated, fingerprinted) before it is stored
//! and finished (ownership, regression, alerts) after. A batch prepares its
//! events concurrently, stores them in one transaction, and finishes them
//! with what it already read: a group is loaded once per batch, a project's
//! alert rules once, and an evaluation the same inputs already had in this
//! batch is not repeated.

use std::collections::{HashMap, HashSet};

use futures::StreamExt;
use temps_entities::{error_alert_rules, error_groups};

use super::ErrorTrackingService;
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
    has_user_context: bool,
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
    /// (group, new group, status before, user context, level) already
    /// evaluated: rules fire once per cooldown, so the same inputs again
    /// cannot fire anything new.
    evaluated: HashSet<(i32, bool, String, bool, Option<String>)>,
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
                for (index, outcome) in committed {
                    if let Some(facts) = facts.get(index) {
                        self.finish_event(facts, outcome, &mut memo).await;
                    }
                }
                return Err(error);
            }
        };
        let mut receipts = Vec::with_capacity(outcomes.len());
        for (facts, outcome) in facts.iter().zip(outcomes) {
            receipts.push(match outcome {
                Ok(outcome) => Ok(self.finish_event(facts, outcome, &mut memo).await),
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
            has_user_context: error_data.user_id.is_some()
                || error_data.user_email.is_some()
                || error_data.visitor_id.is_some(),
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

        let evaluation = (
            group_id,
            is_new_group,
            pre_ingestion_status.clone(),
            facts.has_user_context,
            facts.level.clone(),
        );
        if !memo.evaluated.insert(evaluation) {
            return stored;
        }
        let rules = match memo.rules.get(&group.project_id) {
            Some(rules) => rules.clone(),
            None => {
                let rules = self.alerts.enabled_rules(group.project_id).await;
                memo.rules.insert(group.project_id, rules.clone());
                rules
            }
        };
        let Some(rules) = rules.filter(|rules| !rules.is_empty()) else {
            return stored;
        };
        let notifications = if is_new_group {
            self.alerts
                .evaluate_new_group_with_rules(
                    &rules,
                    &group,
                    facts.has_user_context,
                    facts.level.as_deref(),
                )
                .await
        } else {
            self.alerts
                .evaluate_event_added_with_rules(
                    &rules,
                    &group,
                    facts.has_user_context,
                    &pre_ingestion_status,
                    facts.level.as_deref(),
                )
                .await
        };
        let enriched = self.enrich_notifications(notifications, project_id).await;
        self.send_alert_notifications(enriched).await;
        stored
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::error_alert_service::event_meets_level;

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
