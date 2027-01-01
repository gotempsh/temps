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

use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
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
    /// The most one request is ever held for.
    pub(crate) const LARGEST: Self = Self {
        input: MAX_INPUT_TOKENS,
        output: MAX_OUTPUT_TOKENS,
    };

    /// Size a chat completion, Responses or embeddings request body.
    /// `generates` is false for embeddings, which have no output.
    pub(crate) fn of_request(body: &Value, generates: bool) -> Self {
        let replies = positive(body, "n").unwrap_or(1).min(MAX_REPLIES);
        // A provider enforces whichever of these it reads, so the largest one
        // declared is the ceiling.
        let declared = DECLARED_OUTPUT_FIELDS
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

/// Fields read from the top level of a request body.
const DECLARED_OUTPUT_FIELDS: [&str; 3] =
    ["max_tokens", "max_completion_tokens", "max_output_tokens"];

impl ExpectedTokens {
    /// Size a request body the way [`Self::of_request`] does, reading the
    /// bytes without building them: a large body of many small values would
    /// otherwise become a tree many times its size. `None` when the body is
    /// not JSON.
    pub(crate) fn of_json(body: &[u8], generates: bool) -> Option<Self> {
        let mut top = TopLevel::default();
        let mut deserializer = serde_json::Deserializer::from_slice(body);
        let input = Size {
            depth: 0,
            top: Some(&mut top),
        }
        .deserialize(&mut deserializer)
        .ok()?;
        deserializer.end().ok()?;
        let positive = |value: Option<i64>| value.filter(|value| *value > 0);
        let replies = positive(top.n).unwrap_or(1).min(MAX_REPLIES);
        let declared = top.declared.into_iter().filter_map(positive).max();
        let output = if generates {
            declared
                .unwrap_or(DEFAULT_OUTPUT_TOKENS)
                .min(MAX_OUTPUT_TOKENS)
                .saturating_mul(replies)
        } else {
            0
        };
        Some(Self {
            input: input.min(MAX_INPUT_TOKENS),
            output,
        })
    }
}

/// The top-level integers [`ExpectedTokens::of_request`] reads.
#[derive(Default)]
struct TopLevel {
    n: Option<i64>,
    declared: [Option<i64>; 3],
}

/// Counts the tokens of one JSON value as [`text_tokens`] does, without
/// building it. `top` is set only for the request object itself.
struct Size<'a> {
    depth: usize,
    top: Option<&'a mut TopLevel>,
}

impl Size<'_> {
    fn nested(depth: usize) -> Size<'static> {
        Size { depth, top: None }
    }

    /// Below the deepest level sized, a value is read but counts nothing.
    fn counted(&self, tokens: i64) -> i64 {
        if self.depth > MAX_DEPTH {
            0
        } else {
            tokens
        }
    }
}

impl<'de> DeserializeSeed<'de> for Size<'_> {
    type Value = i64;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<i64, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Size<'_> {
    type Value = i64;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<i64, E> {
        Ok(self.counted(1))
    }

    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<i64, E> {
        Ok(self.counted(1))
    }

    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<i64, E> {
        Ok(self.counted(1))
    }

    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<i64, E> {
        Ok(self.counted(1))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<i64, E> {
        Ok(self.counted(1))
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<i64, E> {
        let tokens = if text.starts_with("data:") {
            INLINE_FILE_TOKENS
        } else {
            i64::try_from(text.len().div_ceil(4)).unwrap_or(i64::MAX)
        };
        Ok(self.counted(tokens))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<i64, A::Error> {
        let mut total = 0_i64;
        while let Some(tokens) = seq.next_element_seed(Size::nested(self.depth + 1))? {
            total = total.saturating_add(tokens);
        }
        Ok(self.counted(total))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<i64, A::Error> {
        let depth = self.depth;
        let mut top = self.top;
        let mut others = 0_i64;
        let mut data: Option<i64> = None;
        let mut base64_source = false;
        while let Some(key) = map.next_key_seed(KeyName)? {
            let tokens = match key {
                Key::Type => {
                    let (tokens, is_base64) =
                        map.next_value_seed(TypeValue { depth: depth + 1 })?;
                    base64_source = is_base64;
                    tokens
                }
                Key::Data => {
                    data = Some(map.next_value_seed(Size::nested(depth + 1))?);
                    0
                }
                Key::InlineFile => {
                    map.next_value::<IgnoredAny>()?;
                    INLINE_FILE_TOKENS
                }
                Key::Top(slot) => {
                    let (tokens, value) = map.next_value_seed(Integer { depth: depth + 1 })?;
                    if let Some(top) = top.as_deref_mut() {
                        match slot {
                            TopField::N => top.n = value,
                            TopField::Declared(index) => top.declared[index] = value,
                        }
                    }
                    tokens
                }
                Key::Other => map.next_value_seed(Size::nested(depth + 1))?,
            };
            others = others.saturating_add(tokens);
        }
        let data = match data {
            Some(_) if base64_source => INLINE_FILE_TOKENS,
            Some(tokens) => tokens,
            None => 0,
        };
        Ok(Size::nested(depth).counted(others.saturating_add(data)))
    }
}

enum TopField {
    N,
    Declared(usize),
}

enum Key {
    Type,
    Data,
    InlineFile,
    Top(TopField),
    Other,
}

/// Classifies an object key without allocating it.
struct KeyName;

impl<'de> DeserializeSeed<'de> for KeyName {
    type Value = Key;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Key, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for KeyName {
    type Value = Key;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an object key")
    }

    fn visit_str<E: serde::de::Error>(self, key: &str) -> Result<Key, E> {
        Ok(match key {
            "type" => Key::Type,
            "data" => Key::Data,
            "file_data" | "input_audio" => Key::InlineFile,
            "n" => Key::Top(TopField::N),
            _ => DECLARED_OUTPUT_FIELDS
                .iter()
                .position(|field| *field == key)
                .map_or(Key::Other, |index| Key::Top(TopField::Declared(index))),
        })
    }
}

/// A `type` value: its tokens, and whether it marks a base64 source.
struct TypeValue {
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for TypeValue {
    type Value = (i64, bool);

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(i64, bool), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for TypeValue {
    type Value = (i64, bool);

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<(i64, bool), E> {
        Ok((Size::nested(self.depth).visit_bool(value)?, false))
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<(i64, bool), E> {
        Ok((Size::nested(self.depth).visit_i64(value)?, false))
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<(i64, bool), E> {
        Ok((Size::nested(self.depth).visit_u64(value)?, false))
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<(i64, bool), E> {
        Ok((Size::nested(self.depth).visit_f64(value)?, false))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<(i64, bool), E> {
        Ok((Size::nested(self.depth).visit_unit()?, false))
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<(i64, bool), E> {
        Ok((
            Size::nested(self.depth).visit_str(value)?,
            value == "base64",
        ))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<(i64, bool), A::Error> {
        Ok((Size::nested(self.depth).visit_seq(seq)?, false))
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<(i64, bool), A::Error> {
        Ok((Size::nested(self.depth).visit_map(map)?, false))
    }
}

/// A top-level count: its tokens, and its value when it is an integer that
/// fits in an `i64` (what `Value::as_i64` answers).
struct Integer {
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for Integer {
    type Value = (i64, Option<i64>);

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Integer {
    type Value = (i64, Option<i64>);

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
        Ok((Size::nested(self.depth).visit_bool(value)?, None))
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok((Size::nested(self.depth).visit_i64(value)?, Some(value)))
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok((
            Size::nested(self.depth).visit_u64(value)?,
            i64::try_from(value).ok(),
        ))
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
        Ok((Size::nested(self.depth).visit_f64(value)?, None))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok((Size::nested(self.depth).visit_unit()?, None))
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok((Size::nested(self.depth).visit_str(value)?, None))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        Ok((Size::nested(self.depth).visit_seq(seq)?, None))
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        Ok((Size::nested(self.depth).visit_map(map)?, None))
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
        Value::Object(fields) => {
            // An Anthropic base64 image or document source: its `data` is
            // counted as an inline file, anything else beside it as text.
            let base64_source = fields.get("type").and_then(Value::as_str) == Some("base64");
            fields.iter().fold(0_i64, |total, (name, item)| {
                let tokens = match name.as_str() {
                    // Raw base64 parts: Responses files and chat audio.
                    "file_data" | "input_audio" => INLINE_FILE_TOKENS,
                    "data" if base64_source => INLINE_FILE_TOKENS,
                    _ => text_tokens(item, depth + 1),
                };
                total.saturating_add(tokens)
            })
        }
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
    /// Cost of requests whose usage row could not be written, in
    /// `unrecorded_month`. No read of the rows will include it, so it is
    /// counted as spent until that month ends.
    unrecorded: i64,
    unrecorded_month: i32,
    /// Usage rows of this project waiting to be written, of requests made in
    /// `unrecorded_month`. While any wait, the rows read are known to be short
    /// of what was spent that month, so no new request is admitted on the
    /// operator's money until they are written or the month ends.
    awaiting_rows: usize,
}

impl ProjectSpend {
    /// The unrecorded spend that counts in `month`.
    fn unrecorded_in(&self, month: i32) -> i64 {
        if self.unrecorded_month == month {
            self.unrecorded
        } else {
            0
        }
    }

    /// The waiting rows that pause requests in `month`: a row of an earlier
    /// month says nothing about what is left of this month's budget.
    fn awaiting_rows_in(&self, month: i32) -> usize {
        if self.unrecorded_month == month {
            self.awaiting_rows
        } else {
            0
        }
    }

    /// Start counting unrecorded spend of `month`, forgetting an earlier
    /// month's: its rows no longer bear on the budget.
    fn enter_month(&mut self, month: i32) {
        if self.unrecorded_month != month {
            self.unrecorded = 0;
            self.awaiting_rows = 0;
            self.unrecorded_month = month;
        }
    }
}

/// Months since year 0, to tell one UTC month from another.
fn month_index(now: chrono::DateTime<chrono::Utc>) -> i32 {
    use chrono::Datelike;
    now.year()
        .saturating_mul(12)
        .saturating_add(now.month0() as i32)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// The budget is spent, going by the usage rows.
    Spent { used: i64 },
    /// What the usage rows leave is held by requests running, or finished
    /// since the rows were read. Those may already be in the rows, so this is
    /// settled by the next read, never by waiting for the month to end.
    Held { used: i64, held: i64 },
    /// Usage of finished requests could not be written yet, so the rows do
    /// not show what was spent. Paid requests wait until they do.
    Unrecorded { awaiting_rows: usize },
}

/// Spend of every project with a budget that used the gateway. One small entry
/// per project, so its size is bounded by the number of projects.
#[derive(Debug, Default)]
pub struct SpendLedger {
    projects: Mutex<HashMap<i32, ProjectSpend>>,
}

impl SpendLedger {
    fn lock(&self) -> MutexGuard<'_, HashMap<i32, ProjectSpend>> {
        // A poisoned lock only means another thread panicked mid-update of
        // three integers; they are still usable.
        self.projects.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Usage rows of a project's paid requests waiting to be written.
    pub(crate) fn awaiting_rows_of(&self, project_id: i32) -> usize {
        let month = month_index(chrono::Utc::now());
        self.lock()
            .get(&project_id)
            .map_or(0, |spend| spend.awaiting_rows_in(month))
    }

    /// A project's spend that no usage row records yet, in microcents.
    pub(crate) fn unrecorded_of(&self, project_id: i32) -> i64 {
        let month = month_index(chrono::Utc::now());
        self.lock()
            .get(&project_id)
            .map_or(0, |spend| spend.unrecorded_in(month))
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
        self.reserve_at(project_id, budget, estimate, chrono::Utc::now())
    }

    fn reserve_at(
        self: &Arc<Self>,
        project_id: i32,
        budget: i64,
        estimate: i64,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<BudgetReservation, Refused> {
        let estimate = estimate.max(0);
        let month = month_index(now);
        let mut projects = self.lock();
        let spend = projects.entry(project_id).or_default();
        let awaiting_rows = spend.awaiting_rows_in(month);
        if awaiting_rows > 0 {
            return Err(Refused::Unrecorded { awaiting_rows });
        }
        let used = spend.recorded.saturating_add(spend.unrecorded_in(month));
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

#[cfg(test)]
impl SpendLedger {
    /// A project's `(recorded, reserved, settled)` spend, in microcents.
    pub(crate) fn spend_of(&self, project_id: i32) -> (i64, i64, i64) {
        self.lock().get(&project_id).map_or((0, 0, 0), |spend| {
            (spend.recorded, spend.reserved, spend.settled)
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

    /// The request, recorded at `at`, cost `cost_microcents` but its usage
    /// row could not be written yet. No read of the rows includes it, so it
    /// counts as spent, and the project's paid requests wait, until the
    /// returned handle says the row was written. Dropped unwritten, the cost
    /// stays counted for the rest of the month, so the project cannot spend it
    /// twice.
    pub(crate) fn keep_unrecorded_at(
        self,
        cost_microcents: i64,
        at: chrono::DateTime<chrono::Utc>,
    ) -> UnrecordedSpend {
        self.ledger.unrecorded(self.project_id, cost_microcents, at)
        // The hold is released when `self` drops, after the cost is counted.
    }

    #[cfg(test)]
    pub(crate) fn keep_unrecorded(self, cost_microcents: i64) -> UnrecordedSpend {
        self.keep_unrecorded_at(cost_microcents, chrono::Utc::now())
    }
}

impl SpendLedger {
    /// Count `cost_microcents` of a usage row recorded at `at` that waits to
    /// be written: what [`BudgetReservation::keep_unrecorded_at`] does, what
    /// an operator-funded request that held no budget is counted as, and what
    /// a row kept across a restart is counted as again. A row of an earlier
    /// month no longer bears on the budget, so it neither counts nor pauses
    /// the project's requests.
    pub(crate) fn unrecorded(
        self: &Arc<Self>,
        project_id: i32,
        cost_microcents: i64,
        at: chrono::DateTime<chrono::Utc>,
    ) -> UnrecordedSpend {
        self.unrecorded_as_of(project_id, cost_microcents, at, chrono::Utc::now())
    }

    fn unrecorded_as_of(
        self: &Arc<Self>,
        project_id: i32,
        cost_microcents: i64,
        at: chrono::DateTime<chrono::Utc>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> UnrecordedSpend {
        let cost = cost_microcents.max(0);
        let month = month_index(at);
        let this_month = month == month_index(now);
        if this_month {
            let mut projects = self.lock();
            let spend = projects.entry(project_id).or_default();
            spend.enter_month(month);
            spend.unrecorded = spend.unrecorded.saturating_add(cost);
            spend.awaiting_rows = spend.awaiting_rows.saturating_add(1);
        }
        UnrecordedSpend {
            ledger: self.clone(),
            project_id,
            amount: cost,
            month,
            counted: this_month,
            written: false,
        }
    }
}

/// The cost of a request whose usage row waits to be written. See
/// [`BudgetReservation::keep_unrecorded_at`].
#[derive(Debug)]
pub(crate) struct UnrecordedSpend {
    ledger: Arc<SpendLedger>,
    project_id: i32,
    amount: i64,
    month: i32,
    /// Whether the cost was counted: only a row of the current month is.
    counted: bool,
    written: bool,
}

impl UnrecordedSpend {
    /// The row was written at `cost_microcents`: the next read of the rows
    /// includes it, so it stops counting apart and paid requests resume.
    pub(crate) fn written(self, cost_microcents: i64) {
        self.written_at(cost_microcents, chrono::Utc::now());
    }

    fn written_at(mut self, cost_microcents: i64, now: chrono::DateTime<chrono::Utc>) {
        self.written = true;
        if !self.counted {
            return;
        }
        let mut projects = self.ledger.lock();
        let spend = projects.entry(self.project_id).or_default();
        if spend.unrecorded_month != self.month {
            // Another month is counted now, which this row is no part of.
            return;
        }
        spend.unrecorded = spend.unrecorded.saturating_sub(self.amount).max(0);
        spend.awaiting_rows = spend.awaiting_rows.saturating_sub(1);
        if self.month == month_index(now) {
            // Until the next read of this month's rows, which includes it.
            spend.settled = spend.settled.saturating_add(cost_microcents.max(0));
        }
    }
}

impl Drop for UnrecordedSpend {
    fn drop(&mut self) {
        if self.written || !self.counted {
            return;
        }
        // Given up on: the cost stays counted as spent for the month, but no
        // longer pauses the project's requests.
        let mut projects = self.ledger.lock();
        if let Some(spend) = projects.get_mut(&self.project_id) {
            if spend.unrecorded_month == self.month {
                spend.awaiting_rows = spend.awaiting_rows.saturating_sub(1);
            }
        }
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
    fn spend_that_no_row_records_survives_every_read_of_the_rows() {
        let ledger = Arc::new(SpendLedger::default());
        ledger.finish_read(1, 0, 0);
        let unrecorded = ledger.reserve(1, 1_000, 10).unwrap().keep_unrecorded(100);
        assert_eq!(ledger.spend_of(1), (0, 0, 0), "the hold is released");
        assert_eq!(ledger.unrecorded_of(1), 100);
        // While the row waits, the project's paid requests wait too.
        assert_eq!(
            ledger.reserve(1, 1_000, 10).unwrap_err(),
            Refused::Unrecorded { awaiting_rows: 1 }
        );
        // Another project is untouched.
        assert!(ledger.reserve(2, 100, 10).is_ok());
        // Given up on, it no longer pauses the project, but a read of the
        // rows cannot include it, so it stays spent.
        drop(unrecorded);
        let included = ledger.begin_read(1);
        ledger.finish_read(1, 0, included);
        assert_eq!(
            ledger.reserve(1, 100, 10).unwrap_err(),
            Refused::Spent { used: 100 }
        );
    }

    #[test]
    fn a_kept_row_of_an_earlier_month_neither_counts_nor_pauses_requests() {
        let ledger = Arc::new(SpendLedger::default());
        ledger.finish_read(1, 0, 0);
        let last_month = chrono::Utc::now() - chrono::Duration::days(40);
        let kept = ledger.unrecorded(1, 500, last_month);
        assert_eq!(ledger.unrecorded_of(1), 0);
        assert_eq!(ledger.awaiting_rows_of(1), 0);
        assert!(ledger.reserve(1, 100, 10).is_ok());
        kept.written(500);
        assert_eq!(
            ledger.spend_of(1).2,
            0,
            "last month's row is not this month's spend"
        );
        // One of this month pauses them until written.
        let kept = ledger.unrecorded(1, 50, chrono::Utc::now());
        assert_eq!(ledger.awaiting_rows_of(1), 1);
        kept.written(50);
        assert_eq!(ledger.awaiting_rows_of(1), 0);
    }

    #[test]
    fn a_written_row_moves_its_cost_into_the_next_read_and_resumes_requests() {
        let ledger = Arc::new(SpendLedger::default());
        ledger.finish_read(1, 0, 0);
        let unrecorded = ledger.reserve(1, 1_000, 10).unwrap().keep_unrecorded(100);
        unrecorded.written(100);
        assert_eq!(ledger.unrecorded_of(1), 0);
        assert_eq!(
            ledger.spend_of(1),
            (0, 0, 100),
            "settled until the next read"
        );
        assert!(ledger.reserve(1, 1_000, 10).is_ok());
        // The next read has the row, and the settled cost is not counted twice.
        let included = ledger.begin_read(1);
        ledger.finish_read(1, 100, included);
        assert_eq!(ledger.spend_of(1), (100, 0, 0));
    }

    #[test]
    fn unrecorded_spend_of_an_earlier_month_no_longer_counts() {
        let ledger = Arc::new(SpendLedger::default());
        ledger.lock().insert(
            1,
            ProjectSpend {
                unrecorded: 100,
                unrecorded_month: month_index(chrono::Utc::now()) - 1,
                ..ProjectSpend::default()
            },
        );
        assert!(ledger.reserve(1, 100, 10).is_ok());
    }

    /// A row still waiting when the month ends stops pausing the project: the
    /// new month's budget has nothing to do with it. Written or given up on
    /// later, it leaves the new month's count alone.
    #[test]
    fn rows_waiting_at_the_end_of_a_month_stop_pausing_requests() {
        use chrono::TimeZone as _;
        let ledger = Arc::new(SpendLedger::default());
        let december = chrono::Utc
            .with_ymd_and_hms(2026, 12, 31, 23, 59, 59)
            .unwrap();
        let january = december + chrono::Duration::seconds(1);
        let written_late = ledger.unrecorded_as_of(1, 100, december, december);
        let given_up_late = ledger.unrecorded_as_of(1, 100, december, december);
        assert_eq!(
            ledger.reserve_at(1, 1_000, 10, december).unwrap_err(),
            Refused::Unrecorded { awaiting_rows: 2 }
        );
        assert!(ledger.reserve_at(1, 1_000, 10, january).is_ok());

        // A January row pauses January, by itself.
        let waiting = ledger.unrecorded_as_of(1, 40, january, january);
        written_late.written_at(100, january);
        drop(given_up_late);
        assert_eq!(
            ledger.reserve_at(1, 1_000, 10, january).unwrap_err(),
            Refused::Unrecorded { awaiting_rows: 1 }
        );
        assert_eq!(ledger.spend_of(1).2, 0, "December's cost is not January's");
        waiting.written_at(40, january);
        assert_eq!(ledger.spend_of(1).2, 40);
        assert!(ledger.reserve_at(1, 1_000, 10, january).is_ok());
    }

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
    fn only_the_data_of_a_base64_source_is_sized_as_a_file() {
        // Tool data shaped like a source keeps its other fields counted.
        let payload = "p".repeat(400_000);
        let expected = ExpectedTokens::of_request(
            &json!({"messages": [{"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "n",
                "input": {"type": "base64", "data": "ok", "payload": payload}}]}]}),
            true,
        );
        assert!(expected.input > 100_000, "{expected:?}");
    }

    #[test]
    fn sizing_the_bytes_matches_sizing_the_tree() {
        // Deeper than the 64 levels sized, within the 128 the parser reads.
        let mut deep = json!("deep text here");
        for _ in 0..40 {
            deep = json!({"k": [deep, 7]});
        }
        let bodies = [
            json!({"model": "m", "max_tokens": 100, "n": 3, "messages": [{"role": "user", "content": "hello there"}]}),
            json!({"max_tokens": -5, "max_completion_tokens": 50000, "max_output_tokens": 70, "n": 1000}),
            json!({"max_tokens": 1.5, "n": "2", "messages": []}),
            json!({"max_tokens": u64::MAX, "messages": [null, true, 1, -1, 2.5, "x"]}),
            json!({"messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QUJD".repeat(5000)}},
                {"type": "image", "source": {"data": "QUJD", "type": "base64"}},
                {"type": "document", "source": {"type": "url", "url": "https://example.com/a.pdf", "data": "not a file"}},
                {"type": "text", "text": "data:image/png;base64,AAAA"},
                {"type": {"nested": "base64"}, "data": "kept as text"},
                {"type": "base64", "data": {"deep": ["a", "b"]}, "payload": "counted"}
            ]}]}),
            json!({"input": [{"type": "input_file", "file_data": "QUJD".repeat(100)}, {"input_audio": {"data": "x"}}]}),
            json!({"messages": [{"max_tokens": 9, "n": 9, "content": "nested counts are not top-level"}]}),
            deep,
            json!("just a string"),
            json!([1, 2, 3]),
        ];
        for body in bodies {
            let bytes = serde_json::to_vec(&body).unwrap();
            for generates in [true, false] {
                assert_eq!(
                    ExpectedTokens::of_json(&bytes, generates),
                    Some(ExpectedTokens::of_request(&body, generates)),
                    "{body}"
                );
            }
        }
    }

    #[test]
    fn sizing_the_bytes_refuses_what_is_not_json() {
        assert_eq!(ExpectedTokens::of_json(b"{\"model\": ", true), None);
        assert_eq!(ExpectedTokens::of_json(b"{} trailing", true), None);
    }

    #[test]
    fn a_large_body_of_small_values_is_sized_from_its_bytes() {
        // A body of millions of tiny values would be a tree many times its
        // size; read as bytes it is counted without one.
        let mut body = String::from(r#"{"max_tokens":10,"messages":["#);
        body.push_str(&vec!["0"; 2_000_000].join(","));
        body.push_str("]}");
        let expected = ExpectedTokens::of_json(body.as_bytes(), true).unwrap();
        assert_eq!(expected.input, 2_000_000.min(MAX_INPUT_TOKENS));
        assert_eq!(expected.output, 10);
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
