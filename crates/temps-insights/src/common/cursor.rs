// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Opaque keyset cursors for time-ordered lists that merge several sources.
//!
//! An item's position is `(at, rank, id)`: its time, the rank of its kind
//! (so two sources with the same timestamp still have a fixed order) and its
//! id within the source. Lists are newest first, so the next page is every
//! item strictly before the last one returned.

use base64::Engine;
use chrono::{DateTime, Utc};

use crate::error::InsightsError;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    pub at: DateTime<Utc>,
    pub rank: u8,
    pub id: i64,
}

impl Position {
    pub fn encode(&self) -> String {
        let raw = format!("{}:{}:{}", self.at.timestamp_micros(), self.rank, self.id);
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
    }

    pub fn decode(project_id: i32, cursor: &str) -> Result<Self, InsightsError> {
        let invalid = |reason: &str| InsightsError::InvalidCursor {
            project_id,
            reason: reason.to_string(),
        };
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(cursor.as_bytes())
            .map_err(|_| invalid("not a cursor this API returned"))?;
        let text = String::from_utf8(bytes).map_err(|_| invalid("not UTF-8"))?;
        let mut parts = text.splitn(3, ':');
        let micros: i64 = parts
            .next()
            .and_then(|p| p.parse().ok())
            .ok_or_else(|| invalid("missing time"))?;
        let rank: u8 = parts
            .next()
            .and_then(|p| p.parse().ok())
            .ok_or_else(|| invalid("missing kind"))?;
        let id: i64 = parts
            .next()
            .and_then(|p| p.parse().ok())
            .ok_or_else(|| invalid("missing id"))?;
        let at = DateTime::<Utc>::from_timestamp_micros(micros)
            .ok_or_else(|| invalid("time out of range"))?;
        Ok(Self { at, rank, id })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_round_trips_and_garbage_is_a_typed_error() {
        let position = Position {
            at: DateTime::<Utc>::from_timestamp_micros(1_780_000_000_123_456).unwrap(),
            rank: 3,
            id: 42,
        };
        assert_eq!(Position::decode(1, &position.encode()).unwrap(), position);
        assert!(matches!(
            Position::decode(7, "!!!"),
            Err(InsightsError::InvalidCursor { project_id: 7, .. })
        ));
    }
}
