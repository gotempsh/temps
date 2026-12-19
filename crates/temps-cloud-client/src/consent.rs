// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The attribute consent in force when a span actually leaves (ADR-040 §10).
//!
//! A span is projected under the consent in force when it is captured, then
//! may wait: in the Cloud-primary outbox, in the mirror's in-memory spool, or
//! in the mirror's pending batch persisted across restarts. An attribute key
//! the operator removes meanwhile must not leave with it. So every shipping
//! path reads the projects' consent *now* and applies it to what it is about
//! to send.
//!
//! The consent lives on the project row, which this crate does not read; the
//! host implements [`ConsentReprojector`]. Applying it is here, once, so the
//! outbox and the mirror cannot drift apart.

use std::collections::{BTreeSet, HashMap};

use temps_cloud_protocol::SpanRecord;

/// Why the current consent of some projects could not be read. Nothing is
/// sent on a consent that could not be checked.
#[derive(Debug, thiserror::Error)]
#[error(
    "Could not read the current Temps Cloud telemetry consent of projects \
     {project_ids:?}, so their queued spans were not sent this cycle: {reason}"
)]
pub struct ConsentLookupError {
    pub project_ids: Vec<i32>,
    pub reason: String,
}

/// Reads the projects' current Cloud attribute consent.
#[async_trait::async_trait]
pub trait ConsentReprojector: Send + Sync {
    /// The attribute keys each of `project_ids` allows to leave right now. A
    /// project below `queryable` fidelity, or one that no longer exists,
    /// allows none and may be absent from the answer.
    async fn current_consent(
        &self,
        project_ids: &[i32],
    ) -> Result<AttributeConsent, ConsentLookupError>;
}

/// Each project's allowed attribute keys at one moment.
#[derive(Debug, Clone, Default)]
pub struct AttributeConsent {
    allowed: HashMap<i32, BTreeSet<String>>,
}

impl AttributeConsent {
    pub fn new(allowed: HashMap<i32, BTreeSet<String>>) -> Self {
        Self { allowed }
    }

    /// Keep only the attributes `project_id` allows now. Every attribute is
    /// consent-gated (the allowlist is default-deny), so a span whose project
    /// is unknown (`None`: recorded without one, or read from a batch
    /// persisted before project ids were kept) or not in the answer keeps
    /// none. Only ever removes.
    pub fn apply(&self, project_id: Option<i32>, span: &mut SpanRecord) {
        match project_id.and_then(|id| self.allowed.get(&id)) {
            Some(keys) => span.attributes.retain(|key, _| keys.contains(key)),
            None => span.attributes.clear(),
        }
    }
}

/// The distinct known project ids among `project_ids`, for one lookup.
pub(crate) fn distinct_projects(project_ids: impl IntoIterator<Item = Option<i32>>) -> Vec<i32> {
    let mut ids: Vec<i32> = project_ids.into_iter().flatten().collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(attributes: &[(&str, &str)]) -> SpanRecord {
        SpanRecord {
            attributes: attributes
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn only_the_keys_a_project_allows_now_are_kept() {
        let consent = AttributeConsent::new(HashMap::from([(
            7,
            BTreeSet::from(["gen_ai.request.model".to_string()]),
        )]));
        let mut kept = span(&[("url.path", "/orders/42"), ("gen_ai.request.model", "m-1")]);
        consent.apply(Some(7), &mut kept);
        assert_eq!(
            kept.attributes.keys().collect::<Vec<_>>(),
            vec!["gen_ai.request.model"]
        );
    }

    #[test]
    fn a_span_of_an_unknown_or_unanswered_project_keeps_no_attributes() {
        let consent = AttributeConsent::new(HashMap::from([(
            7,
            BTreeSet::from(["url.path".to_string()]),
        )]));
        let mut unknown = span(&[("url.path", "/orders/42")]);
        consent.apply(None, &mut unknown);
        assert!(unknown.attributes.is_empty());
        let mut unanswered = span(&[("url.path", "/orders/42")]);
        consent.apply(Some(8), &mut unanswered);
        assert!(unanswered.attributes.is_empty());
    }
}
