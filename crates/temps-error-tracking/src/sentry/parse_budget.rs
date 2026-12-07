// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The memory the Sentry error routes may hold for bodies they are reading,
//! decompressing and parsing.
//!
//! Error events are acknowledged once they are in the durable spool, which
//! bounds what is waiting to be written (bytes on disk, free disk, bytes in
//! the writer's queue). What is left to bound on the request path is the
//! memory of requests still being parsed. That is a byte budget, not a
//! count of requests: a burst of small envelopes, the usual case, fits by
//! the thousand, while a few envelopes at the size limit fill it.
//!
//! Every request is charged before its body is buffered, from the length
//! it declares, and a gzip body is charged again as it inflates, a chunk at
//! a time and before the chunk is read. A request the budget cannot hold is
//! answered 503 with `Retry-After: 1`, and the SDK keeps the event.

use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The bytes all requests being parsed may hold together: 64 MiB.
pub const SENTRY_PARSE_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// What one byte of body costs while it is parsed: the body, its decoded
/// copy and the JSON tree built from it, estimated at four times its size.
pub const PARSE_MEMORY_FACTOR: usize = 4;

/// The least a request is charged, for its headers and parser state, so the
/// budget also bounds how many requests are parsed at once (4,096).
pub const MIN_REQUEST_CHARGE: usize = 16 * 1024;

/// The budget is counted in KiB, so the semaphore stays well inside `u32`.
const UNIT: usize = 1024;

/// Bytes a gzip body is inflated by between two charges.
const INFLATE_CHUNK: usize = 64 * 1024;

/// The request could not be held: the budget is spent by requests already
/// being parsed.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error(
    "Sentry ingest parse budget of {budget_bytes} bytes is spent; {requested_bytes} more \
     bytes cannot be held now"
)]
pub struct ParseBudgetExhausted {
    pub budget_bytes: usize,
    pub requested_bytes: usize,
}

/// Why a body could not be inflated.
#[derive(Debug, thiserror::Error)]
pub enum InflateError {
    #[error("Failed to decompress gzip data: {0}")]
    Corrupt(std::io::Error),
    #[error("Decompressed data exceeds maximum allowed size of {limit} bytes")]
    TooLarge { limit: usize },
    #[error(transparent)]
    Budget(#[from] ParseBudgetExhausted),
}

/// Why a request body could not be read into the budget.
#[derive(Debug, thiserror::Error)]
pub enum ReadBodyError {
    #[error("Request body exceeds the {limit}-byte limit")]
    TooLarge { limit: usize },
    #[error("Failed to read the request body after {received_bytes} bytes: {reason}")]
    Read {
        received_bytes: usize,
        reason: String,
    },
    #[error(transparent)]
    Budget(#[from] ParseBudgetExhausted),
}

/// The shared budget. Cloning shares it.
#[derive(Clone, Debug)]
pub struct ParseBudget {
    semaphore: Arc<Semaphore>,
    budget_bytes: usize,
    /// Requests refused since the server started, each answered 503. A
    /// request ends at its first refusal, so each is counted once.
    refused: Arc<AtomicU64>,
}

impl Default for ParseBudget {
    fn default() -> Self {
        Self::new(SENTRY_PARSE_BUDGET_BYTES)
    }
}

impl ParseBudget {
    pub fn new(budget_bytes: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(budget_bytes.div_ceil(UNIT))),
            budget_bytes,
            refused: Arc::default(),
        }
    }

    /// The charge for a body of `declared_bytes`, before it is read.
    pub fn charge_for(declared_bytes: usize) -> usize {
        declared_bytes
            .saturating_mul(PARSE_MEMORY_FACTOR)
            .max(MIN_REQUEST_CHARGE)
    }

    /// Admit a request whose body is at most `declared_bytes`, or refuse it
    /// without waiting.
    pub fn try_admit(&self, declared_bytes: usize) -> Result<ParsePermit, ParseBudgetExhausted> {
        let charged = Self::charge_for(declared_bytes);
        let permit = self.try_take(charged)?;
        Ok(ParsePermit {
            permit,
            budget: self.clone(),
            charged,
        })
    }

    fn try_take(&self, bytes: usize) -> Result<OwnedSemaphorePermit, ParseBudgetExhausted> {
        let units = u32::try_from(bytes.div_ceil(UNIT)).unwrap_or(u32::MAX);
        self.semaphore
            .clone()
            .try_acquire_many_owned(units)
            .map_err(|_| {
                self.refused.fetch_add(1, Ordering::Relaxed);
                ParseBudgetExhausted {
                    budget_bytes: self.budget_bytes,
                    requested_bytes: bytes,
                }
            })
    }

    /// Requests refused because the budget was spent, since the server
    /// started.
    pub fn refused_requests(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// The budget's size in bytes.
    pub fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }

    /// Bytes not charged to any request.
    pub fn available_bytes(&self) -> usize {
        self.semaphore.available_permits() * UNIT
    }
}

/// One request's share of the budget, returned when it is dropped.
#[derive(Debug)]
pub struct ParsePermit {
    permit: OwnedSemaphorePermit,
    budget: ParseBudget,
    charged: usize,
}

impl ParsePermit {
    /// Bytes charged to this request so far.
    pub fn charged_bytes(&self) -> usize {
        self.charged
    }

    /// Make the request's charge at least `bytes`.
    pub fn try_cover(&mut self, bytes: usize) -> Result<(), ParseBudgetExhausted> {
        if bytes <= self.charged {
            return Ok(());
        }
        let more = self.budget.try_take(bytes - self.charged)?;
        self.permit.merge(more);
        self.charged = bytes;
        Ok(())
    }

    /// Read a request body of at most `limit` bytes from `frames`, charging
    /// each frame to this request before it is kept, so a body that never
    /// declared its length is charged for what it is.
    pub async fn read_body<S, E>(
        &mut self,
        mut frames: S,
        limit: usize,
    ) -> Result<Vec<u8>, ReadBodyError>
    where
        S: futures::Stream<Item = Result<axum::body::Bytes, E>> + Unpin,
        E: std::fmt::Display,
    {
        use futures::StreamExt;
        let mut body = Vec::new();
        while let Some(frame) = frames.next().await {
            let frame = frame.map_err(|error| ReadBodyError::Read {
                received_bytes: body.len(),
                reason: error.to_string(),
            })?;
            let len = body.len() + frame.len();
            if len > limit {
                return Err(ReadBodyError::TooLarge { limit });
            }
            self.try_cover(
                len.saturating_mul(PARSE_MEMORY_FACTOR)
                    .max(MIN_REQUEST_CHARGE),
            )?;
            body.extend_from_slice(&frame);
        }
        Ok(body)
    }

    /// Inflate a gzip `body`, charging the decoded bytes to this request a
    /// chunk at a time before the chunk is read, and refusing a body that
    /// decodes past `limit` bytes.
    pub fn inflate_gzip(&mut self, body: &[u8], limit: usize) -> Result<Vec<u8>, InflateError> {
        let mut decoder = flate2::read::MultiGzDecoder::new(body).take(limit as u64 + 1);
        let mut decoded = Vec::new();
        let mut chunk = vec![0_u8; INFLATE_CHUNK];
        loop {
            let next = (decoded.len() + INFLATE_CHUNK).min(limit + 1);
            self.try_cover(
                (body.len() + next)
                    .saturating_mul(PARSE_MEMORY_FACTOR)
                    .max(MIN_REQUEST_CHARGE),
            )?;
            let read = decoder.read(&mut chunk).map_err(InflateError::Corrupt)?;
            if read == 0 {
                break;
            }
            decoded.extend_from_slice(&chunk[..read]);
            if decoded.len() > limit {
                return Err(InflateError::TooLarge { limit });
            }
        }
        Ok(decoded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn thousands_of_small_envelopes_fit_and_a_full_budget_refuses_without_waiting() {
        let budget = ParseBudget::new(SENTRY_PARSE_BUDGET_BYTES);
        let held: Vec<_> = (0..4096)
            .map(|_| budget.try_admit(2 * 1024).expect("a small envelope fits"))
            .collect();
        assert_eq!(budget.available_bytes(), 0);
        assert_eq!(budget.refused_requests(), 0);
        let refused = budget.try_admit(2 * 1024).unwrap_err();
        assert_eq!(refused.budget_bytes, SENTRY_PARSE_BUDGET_BYTES);
        assert_eq!(budget.refused_requests(), 1, "a refusal is counted");
        drop(held);
        assert_eq!(budget.available_bytes(), SENTRY_PARSE_BUDGET_BYTES);
    }

    #[test]
    fn a_large_body_is_charged_for_what_parsing_it_holds() {
        let budget = ParseBudget::new(SENTRY_PARSE_BUDGET_BYTES);
        let large = budget.try_admit(2 * 1024 * 1024).unwrap();
        assert_eq!(large.charged_bytes(), 8 * 1024 * 1024);
        assert_eq!(
            budget.available_bytes(),
            SENTRY_PARSE_BUDGET_BYTES - 8 * 1024 * 1024
        );
    }

    #[test]
    fn inflating_charges_the_decoded_bytes_and_returns_them_when_done() {
        let budget = ParseBudget::new(SENTRY_PARSE_BUDGET_BYTES);
        let plain = vec![b'a'; 1024 * 1024];
        let body = gzip(&plain);
        let mut permit = budget.try_admit(body.len()).unwrap();
        let decoded = permit.inflate_gzip(&body, 10 * 1024 * 1024).unwrap();
        assert_eq!(decoded, plain);
        assert!(permit.charged_bytes() >= plain.len() * PARSE_MEMORY_FACTOR);
        drop(permit);
        assert_eq!(budget.available_bytes(), SENTRY_PARSE_BUDGET_BYTES);
    }

    #[test]
    fn a_bomb_is_refused_by_the_budget_before_it_is_inflated() {
        // A small budget, and a body that inflates far past it.
        let budget = ParseBudget::new(1024 * 1024);
        let body = gzip(&vec![0_u8; 8 * 1024 * 1024]);
        let mut permit = budget.try_admit(body.len()).unwrap();
        let error = permit.inflate_gzip(&body, 10 * 1024 * 1024).unwrap_err();
        assert!(matches!(error, InflateError::Budget(_)), "{error}");
        assert_eq!(budget.refused_requests(), 1, "a clone shares the count");
        drop(permit);
        assert_eq!(budget.available_bytes(), 1024 * 1024);
    }

    #[test]
    fn a_body_past_the_decoded_limit_is_too_large() {
        let budget = ParseBudget::new(SENTRY_PARSE_BUDGET_BYTES);
        let body = gzip(&vec![0_u8; 300 * 1024]);
        let mut permit = budget.try_admit(body.len()).unwrap();
        let error = permit.inflate_gzip(&body, 256 * 1024).unwrap_err();
        assert!(matches!(error, InflateError::TooLarge { limit } if limit == 256 * 1024));
    }

    fn frames(
        sizes: &[usize],
    ) -> impl futures::Stream<Item = Result<axum::body::Bytes, String>> + Unpin {
        futures::stream::iter(
            sizes
                .iter()
                .map(|size| Ok(axum::body::Bytes::from(vec![b'x'; *size])))
                .collect::<Vec<_>>(),
        )
    }

    #[tokio::test]
    async fn a_body_without_a_declared_length_is_charged_for_what_it_is() {
        let budget = ParseBudget::new(SENTRY_PARSE_BUDGET_BYTES);
        let mut permit = budget.try_admit(0).unwrap();
        let body = permit
            .read_body(frames(&[1024, 1024]), 2 * 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(body.len(), 2048);
        // The least charge, not the size limit.
        assert_eq!(permit.charged_bytes(), MIN_REQUEST_CHARGE);
    }

    #[tokio::test]
    async fn a_body_is_refused_past_its_limit_or_the_budget() {
        let budget = ParseBudget::new(256 * 1024);
        let mut permit = budget.try_admit(0).unwrap();
        let too_large = permit.read_body(frames(&[600, 600]), 1000).await;
        assert!(matches!(
            too_large,
            Err(ReadBodyError::TooLarge { limit: 1000 })
        ));
        let mut permit = budget.try_admit(0).unwrap();
        let spent = permit
            .read_body(frames(&[64 * 1024, 64 * 1024]), 1024 * 1024)
            .await;
        assert!(matches!(spent, Err(ReadBodyError::Budget(_))), "{spent:?}");
    }

    #[test]
    fn the_largest_envelope_fits_an_empty_budget() {
        // 2 MiB of gzip that inflates to the 10 MiB limit is admitted when
        // nothing else is parsed, so a maximal envelope is never refused
        // for good.
        let worst = (2 + 10) * 1024 * 1024 * PARSE_MEMORY_FACTOR;
        assert!(worst <= SENTRY_PARSE_BUDGET_BYTES, "{worst}");
    }
}
