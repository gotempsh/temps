// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Waiting, at start, for a key provider that is away.
//!
//! A provider that restarts together with this server, or a short network
//! failure, must not take the server down. One that stays away must, with a
//! message that says so: the keys are only there. An answer that waiting cannot
//! change is returned at once.

use std::future::Future;
use std::time::Duration;

use temps_core::key_provider::KeyProviderError;
use tokio::time::Instant;
use tracing::{info, warn};

use crate::data_keys::DataKeyError;
use crate::key_provider_file::KeyProviderFileError;

/// How long a server waits for its key provider when it starts.
pub const KEY_PROVIDER_STARTUP_WAIT: Duration = Duration::from_secs(120);

const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

/// The provider stayed away.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "Key provider '{provider}' did not become available within {waited_seconds} seconds \
     ({attempts} attempts), so Temps did not start. The last attempt: {last}.\n\n\
     It holds the key that opens this installation's data keys, and Temps does not use another one \
     instead. Check that the provider runs, is unsealed and can be reached from this machine \
     (`temps doctor` checks it), then start Temps again."
)]
pub struct KeyProviderAway {
    pub provider: String,
    pub waited_seconds: u64,
    pub attempts: u32,
    pub last: String,
}

#[derive(Debug, thiserror::Error)]
pub enum WaitError<E: std::error::Error + 'static> {
    /// Waiting would not have changed it.
    #[error(transparent)]
    Failed(E),
    #[error(transparent)]
    Away(KeyProviderAway),
}

/// An error that can come from a key provider.
pub trait FromKeyProvider: std::error::Error + 'static {
    fn provider_error(&self) -> Option<&KeyProviderError>;
}

impl FromKeyProvider for DataKeyError {
    fn provider_error(&self) -> Option<&KeyProviderError> {
        DataKeyError::provider_error(self)
    }
}

impl FromKeyProvider for KeyProviderFileError {
    fn provider_error(&self) -> Option<&KeyProviderError> {
        KeyProviderFileError::provider_error(self)
    }
}

/// One start's patience, shared by everything it asks the provider for.
#[derive(Debug)]
pub struct KeyProviderWait {
    limit: Duration,
    deadline: Option<Instant>,
}

impl KeyProviderWait {
    pub fn new(limit: Duration) -> Self {
        Self {
            limit,
            deadline: None,
        }
    }

    /// Run `call` until it succeeds, fails for good, or the time is up. The
    /// time starts with the first failure.
    pub async fn run<T, E, F>(
        &mut self,
        provider: &str,
        mut call: impl FnMut() -> F,
    ) -> Result<T, WaitError<E>>
    where
        E: FromKeyProvider,
        F: Future<Output = Result<T, E>>,
    {
        let mut pause = FIRST_PAUSE;
        let mut attempts = 0;
        loop {
            attempts += 1;
            let error = match call().await {
                Ok(value) => {
                    if attempts > 1 {
                        info!(
                            key_provider = provider,
                            attempts, "The key provider answered"
                        );
                    }
                    return Ok(value);
                }
                Err(error) => error,
            };
            let Some(KeyProviderError::Unavailable { reason, .. }) = error.provider_error() else {
                return Err(WaitError::Failed(error));
            };
            let deadline = *self
                .deadline
                .get_or_insert_with(|| Instant::now() + self.limit);
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(WaitError::Away(KeyProviderAway {
                    provider: provider.to_string(),
                    waited_seconds: self.limit.as_secs(),
                    attempts,
                    last: reason.clone(),
                }));
            }
            let next = pause.min(left);
            warn!(
                key_provider = provider,
                attempt = attempts,
                reason = %reason,
                next_attempt_in_seconds = next.as_secs(),
                giving_up_in_seconds = left.as_secs(),
                "Waiting for the key provider, which holds the key that opens the data keys"
            );
            tokio::time::sleep(next).await;
            pause = (pause * 2).min(LONGEST_PAUSE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn failure(source: KeyProviderError) -> KeyProviderFileError {
        KeyProviderFileError::Build {
            path: "/srv/temps/key-provider.toml".into(),
            name: "example".to_string(),
            source: Box::new(source),
        }
    }

    fn away() -> KeyProviderFileError {
        failure(KeyProviderError::Unavailable {
            provider: "example".to_string(),
            reason: "connection refused".to_string(),
        })
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_that_comes_back_is_waited_for() {
        let calls = Cell::new(0);
        let start = Instant::now();
        let answer = KeyProviderWait::new(KEY_PROVIDER_STARTUP_WAIT)
            .run("example", || {
                calls.set(calls.get() + 1);
                let call = calls.get();
                async move {
                    if call < 5 {
                        Err(away())
                    } else {
                        Ok("key")
                    }
                }
            })
            .await
            .expect("it came back");
        assert_eq!((answer, calls.get()), ("key", 5));
        // 1 + 2 + 4 + 8: the pauses grow.
        assert_eq!(start.elapsed(), Duration::from_secs(15));
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_that_stays_away_stops_the_start_after_the_limit() {
        let start = Instant::now();
        let error = KeyProviderWait::new(KEY_PROVIDER_STARTUP_WAIT)
            .run("example", || async { Err::<(), _>(away()) })
            .await
            .unwrap_err();
        assert_eq!(start.elapsed(), KEY_PROVIDER_STARTUP_WAIT);
        let WaitError::Away(gone) = &error else {
            panic!("{error}");
        };
        assert_eq!((gone.waited_seconds, gone.attempts), (120, 9));
        let message = error.to_string();
        for part in [
            "'example'",
            "120 seconds",
            "connection refused",
            "temps doctor",
        ] {
            assert!(message.contains(part), "{message}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_stops_the_start_at_once() {
        let start = Instant::now();
        let error = KeyProviderWait::new(KEY_PROVIDER_STARTUP_WAIT)
            .run("example", || async {
                Err::<(), _>(failure(KeyProviderError::Refused {
                    provider: "example".to_string(),
                    reason: "the credential is not accepted".to_string(),
                }))
            })
            .await
            .unwrap_err();
        assert!(matches!(error, WaitError::Failed(_)), "{error}");
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn everything_one_start_asks_for_shares_the_same_time() {
        let mut wait = KeyProviderWait::new(KEY_PROVIDER_STARTUP_WAIT);
        let start = Instant::now();
        for _ in 0..2 {
            let error = wait
                .run("example", || async { Err::<(), _>(away()) })
                .await
                .unwrap_err();
            assert!(matches!(error, WaitError::Away(_)), "{error}");
        }
        assert_eq!(start.elapsed(), KEY_PROVIDER_STARTUP_WAIT);
    }
}
