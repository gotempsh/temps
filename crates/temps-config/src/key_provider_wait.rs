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
use temps_core::retry::RetryConfig;
use tokio::time::Instant;
use tracing::{info, warn};

use crate::data_keys::DataKeyError;
use crate::key_provider_file::KeyProviderFileError;

/// How long a server waits for its key provider when it starts.
pub const KEY_PROVIDER_STARTUP_WAIT: Duration = Duration::from_secs(120);

const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);
/// What the last attempt has at least. With less left, none is made, except the
/// first one of a step: an answer that came late leaves time for what follows.
const LAST_ATTEMPT: Duration = Duration::from_secs(5);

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

/// One start's patience, shared by everything it asks the provider for. What
/// happens in between, such as migrations, does not use it up.
#[derive(Debug)]
pub struct KeyProviderWait {
    limit: Duration,
    left: Duration,
    /// Its pauses. How long to go on is up to `left` and not to a number of
    /// attempts.
    backoff: RetryConfig,
}

impl KeyProviderWait {
    pub fn new(limit: Duration) -> Self {
        Self {
            limit,
            left: limit,
            backoff: RetryConfig::new(u32::MAX)
                .with_base_delay(FIRST_PAUSE)
                .with_max_delay(LONGEST_PAUSE),
        }
    }

    /// Run `call` until it succeeds, fails for good, or the time is up. An
    /// attempt still running then is given up.
    pub async fn run<T, E, F>(
        &mut self,
        provider: &str,
        call: impl FnMut() -> F,
    ) -> Result<T, WaitError<E>>
    where
        E: FromKeyProvider,
        F: Future<Output = Result<T, E>>,
    {
        let started = Instant::now();
        let deadline = started + self.left.max(LAST_ATTEMPT);
        let result = self.run_until(deadline, provider, call).await;
        self.left = self.left.saturating_sub(started.elapsed());
        result.map_err(|error| match error {
            Stopped::Failed(error) => WaitError::Failed(error),
            Stopped::Away { attempts, last } => WaitError::Away(KeyProviderAway {
                provider: provider.to_string(),
                waited_seconds: (self.limit - self.left).as_secs(),
                attempts,
                last,
            }),
        })
    }

    async fn run_until<T, E, F>(
        &self,
        deadline: Instant,
        provider: &str,
        mut call: impl FnMut() -> F,
    ) -> Result<T, Stopped<E>>
    where
        E: FromKeyProvider,
        F: Future<Output = Result<T, E>>,
    {
        let mut attempts = 0;
        let mut last = "it did not answer in time".to_string();
        loop {
            attempts += 1;
            let Ok(answer) = tokio::time::timeout_at(deadline, call()).await else {
                return Err(Stopped::Away { attempts, last });
            };
            let error = match answer {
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
                return Err(Stopped::Failed(error));
            };
            last.clone_from(reason);
            let left = deadline.saturating_duration_since(Instant::now());
            if left <= LAST_ATTEMPT {
                return Err(Stopped::Away { attempts, last });
            }
            let next = self
                .backoff
                .compute_delay(attempts - 1)
                .min(left - LAST_ATTEMPT);
            warn!(
                key_provider = provider,
                attempt = attempts,
                reason = %reason,
                next_attempt_in_seconds = next.as_secs(),
                giving_up_in_seconds = left.as_secs(),
                "Waiting for the key provider, which holds the key that opens the data keys"
            );
            tokio::time::sleep(next).await;
        }
    }
}

enum Stopped<E> {
    Failed(E),
    Away { attempts: u32, last: String },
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
        // With less than five seconds left, no attempt is started.
        assert_eq!(start.elapsed(), KEY_PROVIDER_STARTUP_WAIT - LAST_ATTEMPT);
        let WaitError::Away(gone) = &error else {
            panic!("{error}");
        };
        assert_eq!((gone.waited_seconds, gone.attempts), (115, 9));
        let message = error.to_string();
        for part in [
            "'example'",
            "115 seconds",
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
            // Migrations in between take the time they need.
            tokio::time::sleep(Duration::from_secs(600)).await;
        }
        assert_eq!(
            start.elapsed(),
            KEY_PROVIDER_STARTUP_WAIT - LAST_ATTEMPT + Duration::from_secs(1200)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn what_follows_an_answer_just_in_time_can_still_be_done() {
        let mut wait = KeyProviderWait::new(KEY_PROVIDER_STARTUP_WAIT);
        for needs in [KEY_PROVIDER_STARTUP_WAIT, LAST_ATTEMPT] {
            wait.run("example", || async move {
                tokio::time::sleep(needs - Duration::from_millis(1)).await;
                Ok::<_, KeyProviderFileError>(())
            })
            .await
            .expect("it was in time");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_after_the_limit_comes_too_late() {
        // Each attempt gives up on its own after 30 seconds, as a provider's do.
        let start = Instant::now();
        let error = KeyProviderWait::new(KEY_PROVIDER_STARTUP_WAIT)
            .run("example", || async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Err::<(), _>(away())
            })
            .await
            .unwrap_err();
        assert_eq!(start.elapsed(), KEY_PROVIDER_STARTUP_WAIT);
        assert!(
            matches!(&error, WaitError::Away(gone) if gone.attempts == 4 && gone.last == "connection refused"),
            "{error}"
        );

        let start = Instant::now();
        let error = KeyProviderWait::new(KEY_PROVIDER_STARTUP_WAIT)
            .run("example", || async {
                tokio::time::sleep(KEY_PROVIDER_STARTUP_WAIT * 2).await;
                Ok::<_, KeyProviderFileError>(())
            })
            .await
            .unwrap_err();
        assert_eq!(start.elapsed(), KEY_PROVIDER_STARTUP_WAIT);
        assert!(
            error.to_string().contains("did not answer in time"),
            "{error}"
        );
    }
}
