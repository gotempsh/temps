// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The scheduling labels a node's heartbeat asks for (ADR-124): a node keeps the
//! labels it joined with until an operator approves others.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::Value;
use temps_core::node_labels::{MAX_LABELS, MAX_NAME_LEN, MAX_PREFIX_LEN, MAX_VALUE_LEN};

/// One label a node added, removed or changed.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NodeLabelChange {
    pub key: String,
    /// Left out when the node did not carry the label before, so it is never
    /// mistaken for a label whose value is null.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<serde_json::Value>,
    /// Left out when the node no longer carries the label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<serde_json::Value>,
}

/// Most label changes in one audit entry: a node carries at most this many
/// labels, and what a heartbeat reports is not validated.
pub const MAX_LABEL_CHANGES: usize = MAX_LABELS;

/// Longest key recorded: the longest valid one, so no two valid keys are
/// recorded as the same.
const MAX_KEY_LEN: usize = MAX_PREFIX_LEN + 1 + MAX_NAME_LEN;

/// What a node changed in its labels.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NodeLabelChanges {
    /// Sorted by key; at most [`MAX_LABEL_CHANGES`].
    pub changes: Vec<NodeLabelChange>,
    /// Changed labels left out of `changes`.
    pub omitted: usize,
}

fn bounded(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// A label value small enough to record. Its JSON type is kept, so `"true"`
/// and `true` stay apart; a nested value is recorded as bounded text.
fn bounded_value(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(bounded(text, MAX_VALUE_LEN)),
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        Value::Array(_) | Value::Object(_) => {
            Value::String(bounded(&value.to_string(), MAX_VALUE_LEN))
        }
    }
}

/// How `after` differs from `before`, bounded in entries and in text.
pub fn node_label_changes(before: &Value, after: &Value) -> NodeLabelChanges {
    let keys: BTreeSet<&String> = [before, after]
        .into_iter()
        .filter_map(Value::as_object)
        .flat_map(serde_json::Map::keys)
        .collect();
    let mut changed = keys
        .into_iter()
        .filter(|key| before.get(key.as_str()) != after.get(key.as_str()));
    let changes = changed
        .by_ref()
        .take(MAX_LABEL_CHANGES)
        .map(|key| NodeLabelChange {
            key: bounded(key, MAX_KEY_LEN),
            from: before.get(key.as_str()).map(bounded_value),
            to: after.get(key.as_str()).map(bounded_value),
        })
        .collect();
    NodeLabelChanges {
        changes,
        omitted: changed.count(),
    }
}

/// What a heartbeat's labels mean for the node that reported them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum LabelReport {
    /// The node reports the labels it has.
    Current,
    /// It asks for labels it was not already waiting for.
    Requested(NodeLabelChanges),
    /// It still asks for the labels waiting for an operator.
    Waiting,
    /// It reports labels an operator could not approve, for the reason given.
    Refused(String),
}

/// Compare what a node reports with the labels it has (`labels`) and the ones
/// it is already waiting for (`waiting`).
pub(crate) fn label_report(
    labels: &Value,
    waiting: Option<&Value>,
    reported: &Value,
) -> LabelReport {
    if reported == labels {
        return LabelReport::Current;
    }
    if let Err(reason) = check_reported(reported) {
        return LabelReport::Refused(reason);
    }
    if waiting == Some(reported) {
        return LabelReport::Waiting;
    }
    LabelReport::Requested(node_label_changes(labels, reported))
}

/// Characters that make text read as something else: an operator approves
/// what they see. Controls, separators, and Unicode's Default_Ignorable_Code_Point,
/// which renders as nothing.
fn is_unreadable(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{034F}'
                | '\u{061C}'
                | '\u{115F}'..='\u{1160}'
                | '\u{17B4}'..='\u{17B5}'
                | '\u{180B}'..='\u{180F}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{3164}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}'
                | '\u{FFA0}'
                | '\u{FFF0}'..='\u{FFFB}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0000}'..='\u{E0FFF}'
        )
}

/// Refuse labels an operator could not read and approve: the node is not
/// trusted to keep them small.
fn check_reported(reported: &Value) -> Result<(), String> {
    let labels = reported
        .as_object()
        .ok_or_else(|| "labels are not an object".to_string())?;
    if labels.len() > MAX_LABELS {
        return Err(format!("{} labels; the most is {MAX_LABELS}", labels.len()));
    }
    for (key, value) in labels {
        if key.chars().count() > MAX_KEY_LEN {
            return Err(format!("a key is longer than {MAX_KEY_LEN} characters"));
        }
        // Strings only, as `temps agent labels` writes them: a number would
        // not come back from a browser as it was sent.
        let Value::String(text) = value else {
            return Err("a value is not a string".to_string());
        };
        if text.chars().count() > MAX_VALUE_LEN {
            return Err(format!("a value is longer than {MAX_VALUE_LEN} characters"));
        }
        if key.chars().chain(text.chars()).any(is_unreadable) {
            return Err("a key or value has a control or invisible character".to_string());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn labels_that_do_not_read_as_what_they_are_are_refused() {
        for reported in [
            json!({ "region": "eu\nrole=edge" }),
            json!({ "region": "eu\u{1b}[2K" }),
            json!({ "region": "\u{202e}ue" }),
            json!({ "tier\u{200b}": "a" }),
            json!({ "region": "eu\u{34f}" }),
            json!({ "tier\u{34f}": "a" }),
            json!({ "region": "eu\u{3164}" }),
            json!({ "region": "eu\u{e0041}" }),
        ] {
            assert!(
                matches!(
                    label_report(&json!({}), None, &reported),
                    LabelReport::Refused(reason) if reason.contains("invisible")
                ),
                "{reported}"
            );
        }
        assert!(matches!(
            label_report(&json!({}), None, &json!({ "region": "España 東京" })),
            LabelReport::Requested(_)
        ));
    }

    #[test]
    fn label_changes_name_what_was_added_removed_and_changed() {
        let found = node_label_changes(
            &json!({ "gpu": "true", "region": "eu", "zone": "a" }),
            &json!({ "region": "us", "temps.sh/role": "dedicated", "zone": "a" }),
        );
        let change = |key: &str, from: Option<&str>, to: Option<&str>| NodeLabelChange {
            key: key.to_string(),
            from: from.map(Value::from),
            to: to.map(Value::from),
        };
        assert_eq!(
            found,
            NodeLabelChanges {
                changes: vec![
                    change("gpu", Some("true"), None),
                    change("region", Some("eu"), Some("us")),
                    change("temps.sh/role", None, Some("dedicated")),
                ],
                omitted: 0,
            }
        );
    }

    #[test]
    fn unchanged_labels_and_labels_that_are_not_an_object_are_no_change() {
        let labels = json!({ "region": "eu" });
        let none = NodeLabelChanges::default();
        assert_eq!(node_label_changes(&labels, &labels), none);
        assert_eq!(node_label_changes(&json!({}), &json!("x")), none);
        assert_eq!(node_label_changes(&json!(null), &json!([1])), none);
    }

    #[test]
    fn a_value_that_only_changes_type_is_recorded_as_a_change() {
        let found = node_label_changes(&json!({ "gpu": "true" }), &json!({ "gpu": true }));
        assert_eq!(found.changes[0].from, Some(json!("true")));
        assert_eq!(found.changes[0].to, Some(json!(true)));
    }

    #[test]
    fn a_null_label_is_not_recorded_as_an_absent_one() {
        let recorded = |before, after| {
            serde_json::to_value(&node_label_changes(&before, &after).changes[0]).unwrap()
        };
        assert_eq!(
            recorded(json!({}), json!({ "gpu": null })),
            json!({ "key": "gpu", "to": null })
        );
        assert_eq!(
            recorded(json!({ "gpu": null }), json!({})),
            json!({ "key": "gpu", "from": null })
        );
    }

    #[test]
    fn the_longest_valid_keys_stay_apart() {
        let prefix = "p".repeat(MAX_PREFIX_LEN);
        let key = |last: &str| format!("{prefix}/{}{last}", "n".repeat(MAX_NAME_LEN - 1));
        let (a, b) = (key("a"), key("b"));
        let found = node_label_changes(&json!({}), &json!({ a.clone(): "1", b.clone(): "2" }));
        assert_eq!(
            found.changes.iter().map(|c| &c.key).collect::<Vec<_>>(),
            [&a, &b]
        );
    }

    /// Heartbeat labels are not validated, so what is recorded is bounded.
    #[test]
    fn label_changes_are_bounded() {
        let many: serde_json::Map<String, Value> = (0..1_000)
            .map(|i| {
                let value = match i % 2 {
                    0 => json!("v".repeat(1_000)),
                    _ => json!(["v".repeat(1_000)]),
                };
                (format!("{i:04}{}", "k".repeat(1_000)), value)
            })
            .collect();
        let found = node_label_changes(&json!({}), &many.into());
        assert_eq!(found.changes.len(), MAX_LABEL_CHANGES);
        assert_eq!(found.omitted, 1_000 - MAX_LABEL_CHANGES);
        assert!(found.changes.iter().all(|change| {
            change.key.chars().count() <= MAX_KEY_LEN
                && change
                    .to
                    .as_ref()
                    .and_then(Value::as_str)
                    .is_some_and(|to| to.chars().count() <= MAX_VALUE_LEN)
        }));
    }

    #[test]
    fn a_node_asks_for_labels_once_and_stops_by_reporting_the_ones_it_has() {
        let labels = json!({ "region": "eu" });
        let wanted = json!({ "region": "us" });
        assert_eq!(label_report(&labels, None, &labels), LabelReport::Current);
        assert_eq!(
            label_report(&labels, Some(&wanted), &labels),
            LabelReport::Current
        );
        assert_eq!(
            label_report(&labels, None, &wanted),
            LabelReport::Requested(node_label_changes(&labels, &wanted))
        );
        assert_eq!(
            label_report(&labels, Some(&wanted), &wanted),
            LabelReport::Waiting
        );
        let other = json!({ "region": "us", "gpu": "true" });
        assert_eq!(
            label_report(&labels, Some(&wanted), &other),
            LabelReport::Requested(node_label_changes(&labels, &other))
        );
    }

    #[test]
    fn labels_an_operator_could_not_approve_are_refused() {
        let many: serde_json::Map<String, Value> = (0..=MAX_LABELS)
            .map(|i| (format!("k{i}"), json!("v")))
            .collect();
        for reported in [
            json!("x"),
            json!(null),
            Value::Object(many),
            json!({ "k".repeat(MAX_KEY_LEN + 1): "v" }),
            json!({ "k": "v".repeat(MAX_VALUE_LEN + 1) }),
            json!({ "k": ["v"] }),
            json!({ "k": null }),
            json!({ "k": true }),
            // A browser reads these back as 1 and 9007199254740992.
            json!({ "k": 1.0 }),
            json!({ "k": 9_007_199_254_740_993_u64 }),
        ] {
            assert!(
                matches!(
                    label_report(&json!({}), None, &reported),
                    LabelReport::Refused(_)
                ),
                "{reported}"
            );
        }
        // A node that already carries such labels is left alone.
        let legacy = json!({ "k": ["v"] });
        assert_eq!(label_report(&legacy, None, &legacy), LabelReport::Current);
    }
}
