// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Flag exposures for running experiments (ADR-126 D7, amending ADR-110 D2).
//!
//! The browser SDK reports a `flag_exposure` analytics event when it reads a
//! flag marked for exposure recording. Event ingest lives in
//! `temps-analytics-events` and experiments in `temps-insights`, which do
//! not depend on each other, so ingest hands each exposure to this trait and
//! `temps-insights` registers the implementation.
//!
//! This is the ingest hot path: [`FlagExposureSink::offer`] is synchronous
//! and must not block, allocate for an exposure no experiment wants, or do
//! I/O. The implementation keeps the running experiments in memory and
//! queues accepted exposures on a bounded channel, dropping (and counting)
//! what does not fit.

use chrono::{DateTime, Utc};

/// The analytics event name the SDK records an exposure under.
pub const FLAG_EXPOSURE_EVENT: &str = "flag_exposure";

/// One subject seeing one variant of a flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlagExposure<'a> {
    pub project_id: i32,
    /// The `visitor` row id. `None` when the event was stored without a
    /// visitor: such an exposure cannot be attributed, and a running
    /// experiment counts it as lost.
    pub visitor_id: Option<i32>,
    pub flag_key: &'a str,
    pub variant: &'a str,
    pub at: DateTime<Utc>,
}

pub trait FlagExposureSink: Send + Sync {
    /// Offer an exposure. Never blocks; an exposure for a flag in no running
    /// experiment is ignored without allocating.
    fn offer(&self, exposure: FlagExposure<'_>);
}

/// The flag key and variant of a `flag_exposure` event's data, when it is
/// one and carries both as strings.
pub fn exposure_fields<'a>(
    event_name: &str,
    data: Option<&'a serde_json::Value>,
) -> Option<(&'a str, &'a str)> {
    if event_name != FLAG_EXPOSURE_EVENT {
        return None;
    }
    let data = data?;
    let flag_key = data.get("flag_key")?.as_str()?;
    let variant = data.get("variant")?.as_str()?;
    (!flag_key.is_empty() && !variant.is_empty()).then_some((flag_key, variant))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_flag_exposure_with_both_fields_is_read() {
        let data =
            serde_json::json!({"flag_key": "checkout", "variant": "test", "reason": "SPLIT"});
        assert_eq!(
            exposure_fields("flag_exposure", Some(&data)),
            Some(("checkout", "test"))
        );
        assert_eq!(exposure_fields("page_view", Some(&data)), None);
        assert_eq!(exposure_fields("flag_exposure", None), None);
        let missing = serde_json::json!({"flag_key": "checkout"});
        assert_eq!(exposure_fields("flag_exposure", Some(&missing)), None);
        let empty = serde_json::json!({"flag_key": "", "variant": "test"});
        assert_eq!(exposure_fields("flag_exposure", Some(&empty)), None);
        let number = serde_json::json!({"flag_key": "checkout", "variant": 1});
        assert_eq!(exposure_fields("flag_exposure", Some(&number)), None);
    }
}
