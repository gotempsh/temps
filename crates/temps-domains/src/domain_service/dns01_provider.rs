// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The DNS provider client an automated DNS-01 challenge uses: every call is
//! bounded by a timeout, and a call that failed before the provider could
//! apply it (rate limited, connection refused) is retried with backoff.
//!
//! A provider that says how long it rate limits a call
//! ([`DnsError::RateLimitedFor`]) gets that long before the next attempt,
//! up to [`THROTTLE_WAIT_BUDGET`] for the call; a longer wait fails the call
//! at once.
//!
//! A create that timed out or lost its connection is not retried: the
//! provider may have created the record, and a second one would either be a
//! record the order's cleanup receipt does not name or be refused as a
//! duplicate, which reads as "never written" and drops the receipt entry of
//! the one that was. Deletes, listings and updates are idempotent and are
//! retried after a timeout or a lost connection too.

use std::future::Future;
use std::time::Duration;

use async_trait::async_trait;
use temps_core::retry::RetryConfig;
use temps_dns::errors::DnsError;
use temps_dns::providers::{
    DnsProvider, DnsProviderCapabilities, DnsProviderType, DnsRecord, DnsRecordRequest,
    DnsRecordType, DnsZone,
};
use tracing::warn;

/// Longest a single provider API call may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Longest one call waits, all of its attempts together, for rate limits
/// whose length the provider states. deSEC's per-minute limits ask for up to
/// 60 seconds, so this covers one full window and a shorter wait after it;
/// its hourly and daily limits ask for more and fail the call at once.
///
/// The wait is spent between attempts: no provider request is open during
/// it, so neither the per-call timeout nor a provider's record lock runs.
const THROTTLE_WAIT_BUDGET: Duration = Duration::from_secs(90);

/// One attempt's failure: the provider's error, or no answer in time.
enum Attempt {
    Failed(DnsError),
    TimedOut,
}

impl std::fmt::Display for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(error) => error.fmt(f),
            Self::TimedOut => f.write_str("no answer in time"),
        }
    }
}

/// Whether a failed provider call may be sent again. `idempotent` calls can
/// also be repeated after a timeout or a dropped connection: a provider
/// reports a request whose response was lost as `ConnectionFailed` too, so
/// it may have been applied.
fn is_transient(attempt: &Attempt, idempotent: bool) -> bool {
    match attempt {
        Attempt::TimedOut | Attempt::Failed(DnsError::ConnectionFailed(_)) => idempotent,
        Attempt::Failed(DnsError::RateLimited(_) | DnsError::RateLimitedFor { .. }) => true,
        Attempt::Failed(DnsError::Request(error)) => {
            error.is_connect() || (idempotent && error.is_timeout())
        }
        Attempt::Failed(_) => false,
    }
}

/// Whether a failed deSEC TXT create wrote nothing, for two failures that
/// cannot be vouched for across providers: deSEC throttled it, or the
/// connection to deSEC was never made.
///
/// It holds for the deSEC client because every request it makes before the
/// write is a read, deSEC applies nothing of a write it throttles, and a
/// request whose connection was never made was not sent. These are the two
/// failures after which [`is_transient`] lets a create be repeated, so the
/// last attempt failing this way means no attempt wrote. A timeout or a lost
/// response is neither, and keeps its cleanup receipt entry.
pub(crate) fn desec_create_wrote_nothing(provider_type: DnsProviderType, error: &DnsError) -> bool {
    provider_type == DnsProviderType::DeSec
        && match error {
            DnsError::RateLimited(_) | DnsError::RateLimitedFor { .. } => true,
            DnsError::Request(source) => source.is_connect(),
            _ => false,
        }
}

/// A provider client whose calls are bounded and retried; see the module docs.
pub(crate) struct BoundedDnsProvider {
    inner: Box<dyn DnsProvider>,
    provider_name: String,
    call_timeout: Duration,
    retry: RetryConfig,
    throttle_wait_budget: Duration,
}

impl BoundedDnsProvider {
    pub(crate) fn new(inner: Box<dyn DnsProvider>, provider_name: &str) -> Self {
        Self {
            inner,
            provider_name: provider_name.to_string(),
            call_timeout: CALL_TIMEOUT,
            retry: RetryConfig::new(3)
                .with_base_delay(Duration::from_secs(2))
                .with_max_delay(Duration::from_secs(10)),
            throttle_wait_budget: THROTTLE_WAIT_BUDGET,
        }
    }

    #[cfg(test)]
    fn with_limits(mut self, call_timeout: Duration, retry: RetryConfig) -> Self {
        self.call_timeout = call_timeout;
        self.retry = retry;
        self
    }

    async fn call<T, F, Fut>(
        &self,
        operation: &'static str,
        zone: &str,
        idempotent: bool,
        call: F,
    ) -> Result<T, DnsError>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<T, DnsError>>,
    {
        let max_attempts = self.retry.max_attempts.max(1);
        let mut throttle_waited = Duration::ZERO;
        let mut attempt: u32 = 0;
        loop {
            let failure = match tokio::time::timeout(self.call_timeout, call()).await {
                Ok(Ok(value)) => return Ok(value),
                Ok(Err(error)) => Attempt::Failed(error),
                Err(_) => Attempt::TimedOut,
            };
            if attempt + 1 >= max_attempts || !is_transient(&failure, idempotent) {
                return Err(self.failed(failure, operation, zone));
            }
            let delay = match &failure {
                // The provider said when it takes the request again: sooner
                // is throttled again, so the usual backoff does not apply.
                Attempt::Failed(DnsError::RateLimitedFor { retry_after, .. }) => {
                    if throttle_waited.saturating_add(*retry_after) > self.throttle_wait_budget {
                        return Err(self.throttled_too_long(
                            failure,
                            operation,
                            zone,
                            throttle_waited,
                        ));
                    }
                    throttle_waited += *retry_after;
                    *retry_after
                }
                _ => self.retry.compute_delay(attempt),
            };
            warn!(
                provider = %self.provider_name,
                operation,
                zone,
                attempt = attempt + 1,
                max_attempts,
                retry_in_ms = delay.as_millis() as u64,
                "DNS provider call failed; retrying: {failure}"
            );
            tokio::time::sleep(delay).await;
            attempt += 1;
        }
    }

    /// The error of a call that is not attempted again.
    fn failed(&self, failure: Attempt, operation: &'static str, zone: &str) -> DnsError {
        match failure {
            Attempt::Failed(error) => error,
            Attempt::TimedOut => DnsError::ConnectionFailed(format!(
                "DNS provider {} did not answer {operation} for zone {zone} within {}s",
                self.provider_name,
                self.call_timeout.as_secs()
            )),
        }
    }

    /// The error of a call whose provider asks for a longer wait than the
    /// call has left. It keeps the delay, and says how long that is.
    fn throttled_too_long(
        &self,
        failure: Attempt,
        operation: &'static str,
        zone: &str,
        waited: Duration,
    ) -> DnsError {
        match failure {
            Attempt::Failed(DnsError::RateLimitedFor {
                retry_after,
                message,
            }) => DnsError::RateLimitedFor {
                retry_after,
                message: format!(
                    "DNS provider {} rate limits {operation} for zone {zone} for another {} seconds, and a certificate step waits at most {} seconds for it ({} already waited); nothing was sent again, try again after that delay: {message}",
                    self.provider_name,
                    retry_after.as_secs_f64().ceil(),
                    self.throttle_wait_budget.as_secs(),
                    waited.as_secs()
                ),
            },
            other => self.failed(other, operation, zone),
        }
    }
}

#[async_trait]
impl DnsProvider for BoundedDnsProvider {
    fn provider_type(&self) -> DnsProviderType {
        self.inner.provider_type()
    }

    fn capabilities(&self) -> DnsProviderCapabilities {
        self.inner.capabilities()
    }

    fn lossless_per_record_writes(&self) -> bool {
        self.inner.lossless_per_record_writes()
    }

    fn zone_access_check_confirms_writes(&self) -> bool {
        self.inner.zone_access_check_confirms_writes()
    }

    async fn test_connection(&self) -> Result<bool, DnsError> {
        self.call("a connection test", "-", true, || {
            self.inner.test_connection()
        })
        .await
    }

    async fn list_zones(&self) -> Result<Vec<DnsZone>, DnsError> {
        self.call("a zone listing", "-", true, || self.inner.list_zones())
            .await
    }

    async fn get_zone(&self, domain: &str) -> Result<Option<DnsZone>, DnsError> {
        self.call("a zone lookup", domain, true, || {
            self.inner.get_zone(domain)
        })
        .await
    }

    async fn check_zone_access(&self, domain: &str) -> Result<(), DnsError> {
        self.call("a zone access check", domain, true, || {
            self.inner.check_zone_access(domain)
        })
        .await
    }

    async fn list_records(&self, domain: &str) -> Result<Vec<DnsRecord>, DnsError> {
        self.call("a record listing", domain, true, || {
            self.inner.list_records(domain)
        })
        .await
    }

    async fn get_record(
        &self,
        domain: &str,
        name: &str,
        record_type: DnsRecordType,
    ) -> Result<Option<DnsRecord>, DnsError> {
        self.call("a record lookup", domain, true, || {
            self.inner.get_record(domain, name, record_type)
        })
        .await
    }

    async fn get_records(
        &self,
        domain: &str,
        name: &str,
        record_type: DnsRecordType,
    ) -> Result<Vec<DnsRecord>, DnsError> {
        self.call("a record lookup", domain, true, || {
            self.inner.get_records(domain, name, record_type)
        })
        .await
    }

    async fn create_record(
        &self,
        domain: &str,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        self.call("a record creation", domain, false, || {
            self.inner.create_record(domain, request.clone())
        })
        .await
    }

    async fn update_record(
        &self,
        domain: &str,
        record_id: &str,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        self.call("a record update", domain, true, || {
            self.inner.update_record(domain, record_id, request.clone())
        })
        .await
    }

    async fn delete_record(&self, domain: &str, record_id: &str) -> Result<(), DnsError> {
        self.call("a record deletion", domain, true, || {
            self.inner.delete_record(domain, record_id)
        })
        .await
    }

    async fn delete_exact_record(&self, domain: &str, record: &DnsRecord) -> Result<(), DnsError> {
        self.call("a record deletion", domain, true, || {
            self.inner.delete_exact_record(domain, record)
        })
        .await
    }

    async fn remove_record(
        &self,
        domain: &str,
        name: &str,
        record_type: DnsRecordType,
    ) -> Result<(), DnsError> {
        self.call("a record removal", domain, true, || {
            self.inner.remove_record(domain, name, record_type)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use temps_dns::providers::DnsRecordContent;

    /// Fails `create_record`/`delete_record` with `fail` (or hangs) for the
    /// first `failures` calls, then succeeds.
    struct Flaky {
        calls: Arc<AtomicUsize>,
        failures: usize,
        fail: fn() -> Option<DnsError>,
    }

    impl Flaky {
        async fn attempt(&self) -> Result<(), DnsError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call < self.failures {
                match (self.fail)() {
                    Some(error) => return Err(error),
                    None => std::future::pending::<()>().await,
                }
            }
            Ok(())
        }
    }

    fn record() -> DnsRecord {
        DnsRecord {
            id: Some("record-1".into()),
            zone: "example.com".into(),
            name: "_acme-challenge".into(),
            fqdn: "_acme-challenge.example.com".into(),
            content: DnsRecordContent::TXT {
                content: "proof".into(),
            },
            ttl: 120,
            proxied: false,
            metadata: Default::default(),
        }
    }

    #[async_trait]
    impl DnsProvider for Flaky {
        fn provider_type(&self) -> DnsProviderType {
            DnsProviderType::Cloudflare
        }
        fn capabilities(&self) -> DnsProviderCapabilities {
            DnsProviderCapabilities::default()
        }
        async fn test_connection(&self) -> Result<bool, DnsError> {
            Ok(true)
        }
        async fn list_zones(&self) -> Result<Vec<DnsZone>, DnsError> {
            Ok(vec![])
        }
        async fn get_zone(&self, _: &str) -> Result<Option<DnsZone>, DnsError> {
            Ok(None)
        }
        async fn list_records(&self, _: &str) -> Result<Vec<DnsRecord>, DnsError> {
            Ok(vec![])
        }
        async fn get_record(
            &self,
            _: &str,
            _: &str,
            _: DnsRecordType,
        ) -> Result<Option<DnsRecord>, DnsError> {
            Ok(None)
        }
        async fn create_record(&self, _: &str, _: DnsRecordRequest) -> Result<DnsRecord, DnsError> {
            self.attempt().await.map(|()| record())
        }
        async fn update_record(
            &self,
            _: &str,
            _: &str,
            _: DnsRecordRequest,
        ) -> Result<DnsRecord, DnsError> {
            Ok(record())
        }
        async fn delete_record(&self, _: &str, _: &str) -> Result<(), DnsError> {
            self.attempt().await
        }
    }

    fn bounded(
        failures: usize,
        fail: fn() -> Option<DnsError>,
    ) -> (BoundedDnsProvider, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = BoundedDnsProvider::new(
            Box::new(Flaky {
                calls: calls.clone(),
                failures,
                fail,
            }),
            "example-dns",
        )
        .with_limits(
            Duration::from_millis(50),
            RetryConfig::new(3)
                .with_base_delay(Duration::from_millis(1))
                .with_max_delay(Duration::from_millis(2)),
        );
        (provider, calls)
    }

    fn txt() -> DnsRecordRequest {
        DnsRecordRequest {
            name: "_acme-challenge".into(),
            content: DnsRecordContent::TXT {
                content: "proof".into(),
            },
            ttl: Some(120),
            proxied: false,
        }
    }

    /// The deSEC client answers "rate limited" or "never connected" only
    /// while nothing of the create was written: every request before its
    /// write is a read, and deSEC applies nothing of a write it throttles.
    /// That holds for deSEC's client, so other providers keep the entry.
    #[tokio::test]
    async fn a_desec_create_that_never_reached_the_zone_wrote_nothing() {
        let closed_port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        // No proxy from the environment: through one, the request would reach
        // the proxy and come back as an answer, not as a refused connection.
        let never_connected = DnsError::Request(
            reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .expect("a plain HTTP client builds")
                .get(format!("http://127.0.0.1:{closed_port}/"))
                .send()
                .await
                .expect_err("nothing listens there"),
        );
        let throttled = DnsError::RateLimited("retry after 60 seconds".to_string());

        for error in [never_connected, throttled] {
            assert!(desec_create_wrote_nothing(DnsProviderType::DeSec, &error));
            assert!(!desec_create_wrote_nothing(
                DnsProviderType::Cloudflare,
                &error
            ));
            // A create is repeated after these failures, and only these.
            assert!(is_transient(&Attempt::Failed(error), false));
        }
        for uncertain in [
            DnsError::ApiError("gateway timeout".to_string()),
            DnsError::ConnectionFailed("no answer in time".to_string()),
        ] {
            assert!(!desec_create_wrote_nothing(
                DnsProviderType::DeSec,
                &uncertain
            ));
        }
    }

    #[tokio::test]
    async fn a_rate_limited_create_is_retried() {
        let (provider, calls) = bounded(2, || Some(DnsError::RateLimited("slow down".into())));
        provider.create_record("example.com", txt()).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    /// deSEC throttles writes to a zone for up to a minute and says for how
    /// long. The next attempt is made after that wait, not after the usual
    /// backoff of a few seconds, which would only be throttled again.
    #[tokio::test(start_paused = true)]
    async fn a_create_rate_limited_for_20_seconds_succeeds_on_the_second_attempt() {
        /// Throttles every create made in its first 20 seconds.
        struct ThrottledAtFirst {
            open_at: tokio::time::Instant,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl DnsProvider for ThrottledAtFirst {
            fn provider_type(&self) -> DnsProviderType {
                DnsProviderType::DeSec
            }
            fn capabilities(&self) -> DnsProviderCapabilities {
                DnsProviderCapabilities::default()
            }
            async fn test_connection(&self) -> Result<bool, DnsError> {
                Ok(true)
            }
            async fn list_zones(&self) -> Result<Vec<DnsZone>, DnsError> {
                Ok(vec![])
            }
            async fn get_zone(&self, _: &str) -> Result<Option<DnsZone>, DnsError> {
                Ok(None)
            }
            async fn list_records(&self, _: &str) -> Result<Vec<DnsRecord>, DnsError> {
                Ok(vec![])
            }
            async fn get_record(
                &self,
                _: &str,
                _: &str,
                _: DnsRecordType,
            ) -> Result<Option<DnsRecord>, DnsError> {
                Ok(None)
            }
            async fn create_record(
                &self,
                _: &str,
                _: DnsRecordRequest,
            ) -> Result<DnsRecord, DnsError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let left = self
                    .open_at
                    .saturating_duration_since(tokio::time::Instant::now());
                if left.is_zero() {
                    return Ok(record());
                }
                Err(DnsError::RateLimitedFor {
                    retry_after: left,
                    message: format!("retry after {} seconds", left.as_secs()),
                })
            }
            async fn update_record(
                &self,
                _: &str,
                _: &str,
                _: DnsRecordRequest,
            ) -> Result<DnsRecord, DnsError> {
                Ok(record())
            }
            async fn delete_record(&self, _: &str, _: &str) -> Result<(), DnsError> {
                Ok(())
            }
        }

        let started = tokio::time::Instant::now();
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = BoundedDnsProvider::new(
            Box::new(ThrottledAtFirst {
                open_at: started + Duration::from_secs(20),
                calls: calls.clone(),
            }),
            "example-dns",
        );

        provider
            .create_record("example.com", txt())
            .await
            .expect("the attempt made after the wait deSEC asked for is not throttled");

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(started.elapsed(), Duration::from_secs(20));
    }

    /// deSEC's hourly and daily limits ask for a wait no certificate step
    /// can sit through. The call fails at once, says how long, and is not
    /// sent again.
    #[tokio::test(start_paused = true)]
    async fn a_rate_limit_longer_than_the_wait_budget_fails_at_once_with_the_delay() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = BoundedDnsProvider::new(
            Box::new(Flaky {
                calls: calls.clone(),
                failures: 10,
                fail: || {
                    Some(DnsError::RateLimitedFor {
                        retry_after: Duration::from_secs(3600),
                        message: "hourly limit reached".into(),
                    })
                },
            }),
            "example-dns",
        );
        let started = tokio::time::Instant::now();

        let error = provider
            .create_record("example.com", txt())
            .await
            .expect_err("an hour is longer than the call waits");

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(
            matches!(&error, DnsError::RateLimitedFor { retry_after, message }
                if *retry_after == Duration::from_secs(3600)
                    && message.contains("3600 seconds")
                    && message.contains("example-dns")
                    && message.contains("hourly limit reached")),
            "{error:?}"
        );
        // Nothing was written, so nothing is left to clean up.
        assert!(desec_create_wrote_nothing(DnsProviderType::DeSec, &error));
    }

    /// The waits of one call add up against the budget: a second full
    /// window after a first one is not waited for.
    #[tokio::test(start_paused = true)]
    async fn rate_limit_waits_of_one_call_share_the_budget() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = BoundedDnsProvider::new(
            Box::new(Flaky {
                calls: calls.clone(),
                failures: 10,
                fail: || {
                    Some(DnsError::RateLimitedFor {
                        retry_after: Duration::from_secs(60),
                        message: "minute limit reached".into(),
                    })
                },
            }),
            "example-dns",
        );
        let started = tokio::time::Instant::now();

        let error = provider
            .create_record("example.com", txt())
            .await
            .expect_err("the provider keeps throttling");

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(started.elapsed(), Duration::from_secs(60));
        assert!(
            matches!(&error, DnsError::RateLimitedFor { message, .. }
                if message.contains("60 already waited")),
            "{error:?}"
        );
    }

    /// A rate limit without a stated delay, as other providers report it,
    /// is retried on the usual backoff.
    #[tokio::test(start_paused = true)]
    async fn a_rate_limit_without_a_delay_keeps_the_usual_backoff() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = BoundedDnsProvider::new(
            Box::new(Flaky {
                calls: calls.clone(),
                failures: 2,
                fail: || Some(DnsError::RateLimited("slow down".into())),
            }),
            "example-dns",
        );
        let started = tokio::time::Instant::now();

        provider.create_record("example.com", txt()).await.unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(started.elapsed(), Duration::from_secs(2 + 4));
    }

    #[tokio::test]
    async fn a_timed_out_create_is_not_repeated() {
        let (provider, calls) = bounded(1, || None);
        let error = provider
            .create_record("example.com", txt())
            .await
            .unwrap_err();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let message = error.to_string();
        assert!(message.contains("example-dns"), "{message}");
        assert!(message.contains("record creation"), "{message}");
        assert!(message.contains("example.com"), "{message}");
    }

    /// A lost connection may come after the provider applied the create; a
    /// retry would then be refused as a duplicate and the record forgotten.
    #[tokio::test]
    async fn a_create_whose_connection_failed_is_not_repeated() {
        let (provider, calls) = bounded(1, || {
            Some(DnsError::ConnectionFailed("connection reset".into()))
        });
        assert!(matches!(
            provider.create_record("example.com", txt()).await,
            Err(DnsError::ConnectionFailed(_))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_timed_out_delete_is_repeated() {
        let (provider, calls) = bounded(1, || None);
        provider
            .delete_record("example.com", "record-1")
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_rejected_call_is_not_retried() {
        let (provider, calls) = bounded(5, || {
            Some(DnsError::PermissionDenied("token lacks zone".into()))
        });
        assert!(matches!(
            provider.create_record("example.com", txt()).await,
            Err(DnsError::PermissionDenied(_))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retries_stop_after_the_last_attempt() {
        let (provider, calls) = bounded(10, || Some(DnsError::ConnectionFailed("refused".into())));
        assert!(provider
            .delete_record("example.com", "record-1")
            .await
            .is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}
