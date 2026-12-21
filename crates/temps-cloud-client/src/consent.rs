// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The consent in force when a span actually leaves (ADR-040 §10).
//!
//! A span is projected under the consent in force when it is captured, then
//! may wait: in the Cloud-primary outbox, in the mirror's in-memory spool, or
//! in the mirror's pending batch persisted across restarts. What the operator
//! withdraws meanwhile must not leave with it: an attribute key removed from
//! the allowlist, or the project's fidelity lowered below `queryable`. So
//! every shipping path reads the projects' consent *now* and applies it to
//! what it is about to send.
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

/// Reads the projects' current Cloud consent.
#[async_trait::async_trait]
pub trait ConsentReprojector: Send + Sync {
    /// The consent of each of `project_ids` right now. Every id asked about
    /// should be answered; a project that is below `queryable`, deleted or
    /// gone is answered [`ProjectConsent::MeteredOnly`]. An id left out is
    /// treated the same way.
    async fn current_consent(
        &self,
        project_ids: &[i32],
    ) -> Result<AttributeConsent, ConsentLookupError>;
}

/// What one project allows to leave right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectConsent {
    /// `queryable` fidelity: the span may leave as projected, with only these
    /// attribute keys.
    Queryable { allowed_keys: BTreeSet<String> },
    /// Below `queryable`, deleted or gone: only the metered shape may leave
    /// (pseudonymous ids, a neutral name, timing, nothing else).
    MeteredOnly,
}

/// Each project's consent at one moment.
#[derive(Debug, Clone, Default)]
pub struct AttributeConsent {
    projects: HashMap<i32, ProjectConsent>,
}

impl AttributeConsent {
    pub fn new(projects: HashMap<i32, ProjectConsent>) -> Self {
        Self { projects }
    }

    /// Whether this answer says anything about `project_id`.
    pub fn covers(&self, project_id: i32) -> bool {
        self.projects.contains_key(&project_id)
    }

    /// Whether `project_id` may still send queryable spans: it was answered,
    /// and answered `Queryable`.
    pub fn allows_queryable(&self, project_id: i32) -> bool {
        matches!(
            self.projects.get(&project_id),
            Some(ProjectConsent::Queryable { .. })
        )
    }

    /// Add the answers of a later lookup.
    pub fn extend(&mut self, other: AttributeConsent) {
        self.projects.extend(other.projects);
    }

    /// The span as it may leave now, or `None` when it may not leave at all.
    ///
    /// A project at `queryable` keeps only the attribute keys it allows now.
    /// Any other project, an unknown one (`None`: recorded without one, or
    /// read from a batch persisted before project ids were kept) or one this
    /// answer does not cover is reduced to the metered shape: the same record
    /// the metered projection builds at capture time. A span captured at
    /// `queryable` has real trace and span ids, so they are pseudonymised
    /// with `pseudonymize`; if that fails the span is dropped rather than sent
    /// with real ids. Only ever removes.
    pub fn apply(
        &self,
        project_id: Option<i32>,
        mut span: SpanRecord,
        pseudonymize: &dyn Fn(&'static str, &str) -> Option<String>,
    ) -> Option<SpanRecord> {
        match project_id.and_then(|id| self.projects.get(&id)) {
            Some(ProjectConsent::Queryable { allowed_keys }) => {
                span.attributes.retain(|key, _| allowed_keys.contains(key));
                Some(span)
            }
            Some(ProjectConsent::MeteredOnly) | None => metered_shape(span, pseudonymize),
        }
    }
}

/// `span` reduced to what the metered projection ships. A record that already
/// has that shape (captured at metered, ids already pseudonymised) is kept as
/// it is; pseudonymising its ids again would give them a second, different
/// pseudonym.
fn metered_shape(
    span: SpanRecord,
    pseudonymize: &dyn Fn(&'static str, &str) -> Option<String>,
) -> Option<SpanRecord> {
    let metered = |trace_id: String, span_id: String| SpanRecord {
        trace_id,
        span_id,
        name: "span".to_string(),
        ts_millis: span.ts_millis,
        duration_ms: span.duration_ms,
        ..Default::default()
    };
    let already_metered = metered(span.trace_id.clone(), span.span_id.clone());
    if span == already_metered {
        return Some(span);
    }
    Some(metered(
        pseudonymize("trace", &span.trace_id)?,
        pseudonymize("span", &span.span_id)?,
    ))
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

    fn queryable_span(attributes: &[(&str, &str)]) -> SpanRecord {
        SpanRecord {
            trace_id: "4bf92f3577b34da6a3ce929d0e0e4736".into(),
            span_id: "00f067aa0ba902b7".into(),
            name: "GET /orders/{id}".into(),
            ts_millis: 1_700_000_000_000,
            duration_ms: 12.5,
            attributes: attributes
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            project_ref: "project-pseudonym".into(),
            service_name: Some("orders".into()),
            span_kind: Some("SERVER".into()),
            status_code: Some("OK".into()),
            parent_span_id: Some("53995c3f42cd8ad8".into()),
            environment: Some("production".into()),
        }
    }

    fn pseudonym(domain: &'static str, value: &str) -> Option<String> {
        Some(format!("{domain}-pseudonym-of-{value}"))
    }

    fn queryable(project_id: i32, keys: &[&str]) -> AttributeConsent {
        AttributeConsent::new(HashMap::from([(
            project_id,
            ProjectConsent::Queryable {
                allowed_keys: keys.iter().map(|key| key.to_string()).collect(),
            },
        )]))
    }

    #[test]
    fn only_the_keys_a_project_allows_now_are_kept() {
        let consent = queryable(7, &["gen_ai.request.model"]);
        let kept = consent
            .apply(
                Some(7),
                queryable_span(&[("url.path", "/orders/42"), ("gen_ai.request.model", "m-1")]),
                &pseudonym,
            )
            .expect("a queryable project's span still leaves");
        assert_eq!(
            kept.attributes.keys().collect::<Vec<_>>(),
            vec!["gen_ai.request.model"]
        );
        assert_eq!(kept.name, "GET /orders/{id}", "nothing else changes");
        assert_eq!(kept.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
    }

    #[test]
    fn a_span_of_a_project_no_longer_queryable_leaves_in_the_metered_shape() {
        // ADR-040 §10: lowering fidelity must reach what is already buffered.
        // Removing attributes alone would still send the name, the real ids,
        // the service, the environment and the project pseudonym.
        let consent = AttributeConsent::new(HashMap::from([(7, ProjectConsent::MeteredOnly)]));
        let shipped = consent
            .apply(
                Some(7),
                queryable_span(&[("url.path", "/orders/42")]),
                &pseudonym,
            )
            .expect("the metered shape still leaves");
        assert_eq!(
            shipped,
            SpanRecord {
                trace_id: "trace-pseudonym-of-4bf92f3577b34da6a3ce929d0e0e4736".into(),
                span_id: "span-pseudonym-of-00f067aa0ba902b7".into(),
                name: "span".into(),
                ts_millis: 1_700_000_000_000,
                duration_ms: 12.5,
                ..Default::default()
            }
        );
    }

    #[test]
    fn a_span_of_an_unknown_or_unanswered_project_leaves_in_the_metered_shape() {
        let consent = queryable(7, &["url.path"]);
        for project_id in [None, Some(8)] {
            let shipped = consent
                .apply(
                    project_id,
                    queryable_span(&[("url.path", "/orders/42")]),
                    &pseudonym,
                )
                .expect("the metered shape still leaves");
            assert_eq!(shipped.name, "span");
            assert!(shipped.attributes.is_empty());
            assert!(shipped.project_ref.is_empty());
            assert_eq!(shipped.service_name, None);
            assert_eq!(shipped.parent_span_id, None);
        }
    }

    #[test]
    fn a_span_already_in_the_metered_shape_is_not_pseudonymised_twice() {
        let metered = SpanRecord {
            trace_id: "trace-pseudonym".into(),
            span_id: "span-pseudonym".into(),
            name: "span".into(),
            ts_millis: 1,
            duration_ms: 1.0,
            ..Default::default()
        };
        let consent = AttributeConsent::default();
        assert_eq!(
            consent.apply(Some(7), metered.clone(), &pseudonym),
            Some(metered)
        );
    }

    #[test]
    fn a_span_whose_ids_cannot_be_pseudonymised_is_not_sent() {
        let consent = AttributeConsent::default();
        assert_eq!(
            consent.apply(Some(7), queryable_span(&[]), &|_, _| None),
            None,
            "real ids must never leave under a metered-only consent"
        );
    }

    #[test]
    fn a_later_lookup_extends_what_is_covered() {
        let mut consent = queryable(7, &[]);
        assert!(consent.covers(7));
        assert!(!consent.covers(8));
        consent.extend(AttributeConsent::new(HashMap::from([(
            8,
            ProjectConsent::MeteredOnly,
        )])));
        assert!(consent.covers(8));
    }
}
