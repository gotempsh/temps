// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Budget held for requests whose cost is not known yet.
//!
//! What a request cost is only known once it ends, so a monthly budget checked
//! against recorded spend alone admits any number of requests at once. Each
//! admitted request therefore holds its estimated cost until its usage row is
//! written, and the next one is checked against recorded spend plus everything
//! held.
//!
//! The ledger is three integers per project with a budget, in memory, touched
//! under a short lock with no I/O. It is per process, like the rate limit.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::Value;

/// Output tokens held for a request that declares no maximum.
const DEFAULT_OUTPUT_TOKENS: i64 = 4_096;
/// Most output tokens held for one reply: a client that always declares its
/// model's maximum must still be able to run a few requests at once.
const MAX_OUTPUT_TOKENS: i64 = 16_384;
/// Most replies (`n`) counted for one request.
const MAX_REPLIES: i64 = 128;
/// Most input tokens held for one request.
const MAX_INPUT_TOKENS: i64 = 1_000_000;
/// Tokens counted for an inline file or image, whose base64 length says
/// nothing about how many tokens it is.
const INLINE_FILE_TOKENS: i64 = 2_000;
/// Deepest JSON nesting sized.
const MAX_DEPTH: usize = 64;

/// What a request is expected to use, sized from its body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExpectedTokens {
    pub input: i64,
    pub output: i64,
}

impl ExpectedTokens {
    /// Size a chat completion, Responses or embeddings request body.
    /// `generates` is false for embeddings, which have no output.
    pub(crate) fn of_request(body: &Value, generates: bool) -> Self {
        let replies = positive(body, "n").unwrap_or(1).min(MAX_REPLIES);
        // A provider enforces whichever of these it reads, so the largest one
        // declared is the ceiling.
        let declared = ["max_tokens", "max_completion_tokens", "max_output_tokens"]
            .into_iter()
            .filter_map(|field| positive(body, field))
            .max();
        let output = if generates {
            declared
                .unwrap_or(DEFAULT_OUTPUT_TOKENS)
                .min(MAX_OUTPUT_TOKENS)
                .saturating_mul(replies)
        } else {
            0
        };
        Self {
            input: text_tokens(body, 0).min(MAX_INPUT_TOKENS),
            output,
        }
    }
}

fn positive(body: &Value, field: &str) -> Option<i64> {
    body.get(field)?.as_i64().filter(|value| *value > 0)
}

/// About four bytes a token, counting only text.
fn text_tokens(value: &Value, depth: usize) -> i64 {
    if depth > MAX_DEPTH {
        return 0;
    }
    match value {
        Value::String(text) if text.starts_with("data:") => INLINE_FILE_TOKENS,
        Value::String(text) => i64::try_from(text.len().div_ceil(4)).unwrap_or(i64::MAX),
        Value::Array(items) => items.iter().fold(0_i64, |total, item| {
            total.saturating_add(text_tokens(item, depth + 1))
        }),
        // An Anthropic base64 image or document source.
        Value::Object(fields)
            if fields.get("type").and_then(Value::as_str) == Some("base64")
                && fields.contains_key("data") =>
        {
            INLINE_FILE_TOKENS
        }
        Value::Object(fields) => fields.iter().fold(0_i64, |total, (name, item)| {
            // Raw base64 parts: Responses files and chat audio.
            let tokens = match name.as_str() {
                "file_data" | "input_audio" => INLINE_FILE_TOKENS,
                _ => text_tokens(item, depth + 1),
            };
            total.saturating_add(tokens)
        }),
        Value::Null | Value::Bool(_) | Value::Number(_) => 1,
    }
}

/// What is known of one project's spend this month, in microcents.
#[derive(Debug, Default)]
struct ProjectSpend {
    /// Spend in the usage rows, as last read.
    recorded: i64,
    /// Estimates of requests still running.
    reserved: i64,
    /// Actual cost of requests that ended since `recorded` was read.
    settled: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// The budget is spent, going by the usage rows.
    Spent { used: i64 },
    /// What the usage rows leave is held by requests running, or finished
    /// since the rows were read. Those may already be in the rows, so this is
    /// settled by the next read, never by waiting for the month to end.
    Held { used: i64, held: i64 },
}

/// Spend of every project with a budget that used the gateway. One small entry
/// per project, so its size is bounded by the number of projects.
#[derive(Debug, Default)]
pub(crate) struct SpendLedger {
    projects: Mutex<HashMap<i32, ProjectSpend>>,
}

impl SpendLedger {
    fn lock(&self) -> MutexGuard<'_, HashMap<i32, ProjectSpend>> {
        // A poisoned lock only means another thread panicked mid-update of
        // three integers; they are still usable.
        self.projects.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Called before recorded spend is read: the settled cost the read will
    /// include, to be handed to [`Self::finish_read`].
    pub(crate) fn begin_read(&self, project_id: i32) -> i64 {
        self.lock()
            .get(&project_id)
            .map_or(0, |spend| spend.settled)
    }

    /// Store the spend that was read. A request settling during the read stays
    /// counted until the next one, so spend is never understated.
    pub(crate) fn finish_read(&self, project_id: i32, recorded: i64, included: i64) {
        let mut projects = self.lock();
        let spend = projects.entry(project_id).or_default();
        spend.recorded = recorded;
        spend.settled = spend.settled.saturating_sub(included).max(0);
    }

    /// Hold `estimate` for one request, unless the budget is spent or held. The
    /// last request admitted may cost more than what is left.
    pub(crate) fn reserve(
        self: &Arc<Self>,
        project_id: i32,
        budget: i64,
        estimate: i64,
    ) -> Result<BudgetReservation, Refused> {
        let estimate = estimate.max(0);
        let mut projects = self.lock();
        let spend = projects.entry(project_id).or_default();
        let used = spend.recorded;
        if used >= budget {
            return Err(Refused::Spent { used });
        }
        let held = spend.reserved.saturating_add(spend.settled);
        if used.saturating_add(held) >= budget {
            return Err(Refused::Held { used, held });
        }
        spend.reserved = spend.reserved.saturating_add(estimate);
        Ok(BudgetReservation {
            ledger: self.clone(),
            project_id,
            amount: estimate,
        })
    }
}

/// Part of a project's budget held for a running request. Dropping it releases
/// the hold; [`Self::settle`] first records what the request cost.
#[derive(Debug)]
pub(crate) struct BudgetReservation {
    ledger: Arc<SpendLedger>,
    project_id: i32,
    amount: i64,
}

impl BudgetReservation {
    /// The request's usage row is written and cost `cost_microcents`.
    pub(crate) fn settle(self, cost_microcents: i64) {
        let mut projects = self.ledger.lock();
        let spend = projects.entry(self.project_id).or_default();
        spend.settled = spend.settled.saturating_add(cost_microcents.max(0));
        // The lock is released here, before `self` drops and takes it again.
    }
}

impl Drop for BudgetReservation {
    fn drop(&mut self) {
        let mut projects = self.ledger.lock();
        if let Some(spend) = projects.get_mut(&self.project_id) {
            spend.reserved = spend.reserved.saturating_sub(self.amount).max(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn concurrent_requests_cannot_hold_more_than_the_budget_and_one_request() {
        let ledger = Arc::new(SpendLedger::default());
        ledger.finish_read(1, 0, 0);
        let held: Vec<_> = (0..30)
            .filter_map(|_| ledger.reserve(1, 100, 40).ok())
            .collect();
        // 0, 40 and 80 held are below 100; 120 is not.
        assert_eq!(held.len(), 3);
        assert_eq!(
            ledger.reserve(1, 100, 40).unwrap_err(),
            Refused::Held { used: 0, held: 120 }
        );
        // Another project is untouched.
        assert!(ledger.reserve(2, 100, 40).is_ok());
    }

    #[test]
    fn a_dropped_reservation_frees_the_budget() {
        let ledger = Arc::new(SpendLedger::default());
        let held = ledger.reserve(1, 100, 100).unwrap();
        assert!(ledger.reserve(1, 100, 1).is_err());
        drop(held);
        assert!(ledger.reserve(1, 100, 1).is_ok());
    }

    #[test]
    fn a_settled_request_counts_before_spend_is_read_again_and_once_after() {
        let ledger = Arc::new(SpendLedger::default());
        ledger.reserve(1, 100, 10).unwrap().settle(90);
        assert!(ledger.reserve(1, 100, 1).is_ok());
        ledger.reserve(1, 100, 10).unwrap().settle(10);
        assert_eq!(
            ledger.reserve(1, 100, 1).unwrap_err(),
            Refused::Held { used: 0, held: 100 }
        );

        // The read includes both, so neither is counted twice.
        let included = ledger.begin_read(1);
        ledger.finish_read(1, 100, included);
        assert_eq!(
            ledger.reserve(1, 100, 1).unwrap_err(),
            Refused::Spent { used: 100 }
        );
        assert_eq!(
            ledger.reserve(1, 101, 1).map(|_| ()),
            Ok(()),
            "100 used of 101"
        );
    }

    /// The read may or may not include it, so it stays counted, and a budget
    /// that is only full because of it is held, not spent for the month.
    #[test]
    fn a_request_settling_during_a_read_stays_counted_until_the_next() {
        let ledger = Arc::new(SpendLedger::default());
        let running = ledger.reserve(1, 100, 10).unwrap();
        let included = ledger.begin_read(1);
        running.settle(60);
        ledger.finish_read(1, 60, included);
        assert_eq!(
            ledger.reserve(1, 100, 1).unwrap_err(),
            Refused::Held { used: 60, held: 60 }
        );

        let included = ledger.begin_read(1);
        ledger.finish_read(1, 60, included);
        assert!(ledger.reserve(1, 100, 1).is_ok(), "60 used of 100");
    }

    #[test]
    fn one_request_is_admitted_however_little_is_left() {
        let ledger = Arc::new(SpendLedger::default());
        ledger.finish_read(1, 99, 0);
        let held = ledger.reserve(1, 100, 1_000_000).unwrap();
        assert!(matches!(
            ledger.reserve(1, 100, 1),
            Err(Refused::Held { used: 99, .. })
        ));
        drop(held);
    }

    #[test]
    fn a_request_is_sized_from_its_text_and_declared_output() {
        let body = json!({
            "model": "m",
            "messages": [{"role": "user", "content": "x".repeat(4_000)}],
            "max_tokens": 10,
            "max_completion_tokens": 500,
            "n": 3
        });
        let expected = ExpectedTokens::of_request(&body, true);
        assert_eq!(expected.output, 1_500);
        assert!((1_000..1_020).contains(&expected.input), "{expected:?}");
        assert_eq!(ExpectedTokens::of_request(&body, false).output, 0);
    }

    #[test]
    fn output_is_assumed_when_undeclared_and_bounded_when_huge() {
        let output = |body: Value| ExpectedTokens::of_request(&body, true).output;
        assert_eq!(output(json!({})), DEFAULT_OUTPUT_TOKENS);
        assert_eq!(output(json!({"max_tokens": -1})), DEFAULT_OUTPUT_TOKENS);
        assert_eq!(output(json!({"max_tokens": 0})), DEFAULT_OUTPUT_TOKENS);
        assert_eq!(
            output(json!({"max_output_tokens": i64::MAX})),
            MAX_OUTPUT_TOKENS
        );
        assert_eq!(output(json!({"max_tokens": 1, "n": i64::MAX})), MAX_REPLIES);
    }

    #[test]
    fn inline_files_are_not_sized_by_their_base64() {
        let data = "A".repeat(4_000_000);
        let expected = ExpectedTokens::of_request(
            &json!({"messages": [{"content": [
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{data}")}},
                {"type": "input_file", "file_data": data.clone()},
                {"type": "input_audio", "input_audio": {"data": data, "format": "wav"}}
            ]}]}),
            true,
        );
        assert!((6_000..6_100).contains(&expected.input), "{expected:?}");
    }

    #[test]
    fn anthropic_base64_sources_are_sized_as_inline_files() {
        let data = "A".repeat(4_000_000);
        let expected = ExpectedTokens::of_request(
            &json!({"model": "claude-opus-5-5", "max_tokens": 100, "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data.clone()}},
                {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": data}},
                {"type": "text", "text": "describe"}
            ]}]}),
            true,
        );
        assert!((4_000..4_100).contains(&expected.input), "{expected:?}");
        assert_eq!(expected.output, 100);
    }

    #[test]
    fn deep_json_is_sized_without_exhausting_the_stack() {
        let mut body = json!("x");
        for _ in 0..100 {
            body = json!([body]);
        }
        assert_eq!(ExpectedTokens::of_request(&body, false).input, 0);
    }
}
