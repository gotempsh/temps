// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The forwarding worker: decrypts each DSN's target, rewrites the envelope
//! header and sends it, a few at a time. Runs in the background only.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use chrono::Utc;
use tokio::sync::{mpsc, Mutex, Semaphore};
use url::Url;

use super::{parse_forward_dsn, rewrite_envelope_dsn, ForwardJob, ForwardTarget, FORWARDED_HEADER};

/// Envelopes being sent at once.
pub const FORWARD_CONCURRENCY: usize = 4;
/// Longest one send may take.
pub const FORWARD_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a decrypted, checked target is reused before it is checked
/// again (its domain re-resolved).
const TARGET_TTL: Duration = Duration::from_secs(300);

/// Sends one envelope to a target.
#[async_trait::async_trait]
pub trait ForwardTransport: Send + Sync {
    /// Check that the target may be reached (its host resolves to public
    /// addresses only). Called when a target is first used and every
    /// [`TARGET_TTL`] after.
    async fn check_target(&self, target: &ForwardTarget) -> Result<(), String>;
    /// POST the envelope; `Ok` with the status the target answered.
    async fn send(&self, url: &Url, auth: &str, body: Bytes) -> Result<u16, String>;
}

/// The transport used in production: `reqwest`, with a timeout, no
/// redirects, and a DNS check of the target's host.
pub struct ReqwestForwardTransport {
    client: reqwest::Client,
}

impl ReqwestForwardTransport {
    pub fn new() -> Result<Self, String> {
        let client = temps_core::http_client::client_builder()
            .timeout(FORWARD_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("temps-forwarder/1.0")
            .build()
            .map_err(|error| format!("building the forwarding HTTP client failed: {error}"))?;
        Ok(Self { client })
    }
}

#[async_trait::async_trait]
impl ForwardTransport for ReqwestForwardTransport {
    async fn check_target(&self, target: &ForwardTarget) -> Result<(), String> {
        if let Some(url::Host::Domain(domain)) = target.envelope_url.host() {
            temps_core::url_validation::validate_domain_async(domain)
                .await
                .map_err(|error| format!("{domain} is not allowed: {error}"))?;
        }
        Ok(())
    }

    async fn send(&self, url: &Url, auth: &str, body: Bytes) -> Result<u16, String> {
        let response = self
            .client
            .post(url.clone())
            .header("content-type", "application/x-sentry-envelope")
            .header("x-sentry-auth", auth)
            .header(FORWARDED_HEADER, "1")
            .body(body)
            .send()
            .await
            .map_err(|error| {
                format!(
                    "sending to {} failed: {error}",
                    url.host_str().unwrap_or("")
                )
            })?;
        Ok(response.status().as_u16())
    }
}

/// A target ready to send to.
struct CachedTarget {
    ciphertext: Arc<str>,
    target: ForwardTarget,
    checked_at: Instant,
}

/// Drains the forwarding queue.
pub struct ForwardWorker {
    rx: mpsc::Receiver<ForwardJob>,
    inflight: Arc<AtomicUsize>,
    encryption: Arc<temps_core::EncryptionService>,
    transport: Arc<dyn ForwardTransport>,
    targets: Arc<Mutex<HashMap<i32, CachedTarget>>>,
}

impl ForwardWorker {
    pub fn new(
        rx: mpsc::Receiver<ForwardJob>,
        inflight: Arc<AtomicUsize>,
        encryption: Arc<temps_core::EncryptionService>,
        transport: Arc<dyn ForwardTransport>,
    ) -> Self {
        Self {
            rx,
            inflight,
            encryption,
            transport,
            targets: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Run until the forwarder is dropped.
    pub async fn run(mut self) {
        let permits = Arc::new(Semaphore::new(FORWARD_CONCURRENCY));
        while let Some(job) = self.rx.recv().await {
            let Ok(permit) = permits.clone().acquire_owned().await else {
                break;
            };
            let context = Arc::new(WorkerContext {
                inflight: self.inflight.clone(),
                encryption: self.encryption.clone(),
                transport: self.transport.clone(),
                targets: self.targets.clone(),
            });
            tokio::spawn(async move {
                context.forward(job).await;
                drop(permit);
            });
        }
    }

    /// Forward everything queued now, one at a time; for tests.
    #[cfg(test)]
    pub(crate) async fn drain(&mut self) -> usize {
        let context = WorkerContext {
            inflight: self.inflight.clone(),
            encryption: self.encryption.clone(),
            transport: self.transport.clone(),
            targets: self.targets.clone(),
        };
        let mut handled = 0;
        while let Ok(job) = self.rx.try_recv() {
            context.forward(job).await;
            handled += 1;
        }
        handled
    }
}

struct WorkerContext {
    inflight: Arc<AtomicUsize>,
    encryption: Arc<temps_core::EncryptionService>,
    transport: Arc<dyn ForwardTransport>,
    targets: Arc<Mutex<HashMap<i32, CachedTarget>>>,
}

impl WorkerContext {
    async fn forward(&self, job: ForwardJob) {
        let size = job.body.len();
        let outcome = self.send(&job).await;
        self.inflight.fetch_sub(size, Ordering::AcqRel);
        match outcome {
            Ok(()) => job.stats.record_success(Utc::now()),
            Err(error) => {
                tracing::warn!(dsn_id = job.dsn_id, %error, "Forwarding an envelope failed");
                job.stats.record_failure(Utc::now(), error);
            }
        }
    }

    async fn target(&self, job: &ForwardJob) -> Result<ForwardTarget, String> {
        {
            let targets = self.targets.lock().await;
            if let Some(cached) = targets.get(&job.dsn_id) {
                if cached.ciphertext == job.encrypted_target
                    && cached.checked_at.elapsed() < TARGET_TTL
                {
                    return Ok(cached.target.clone());
                }
            }
        }
        let dsn = self
            .encryption
            .decrypt_string(&job.encrypted_target)
            .map_err(|error| format!("the stored forward DSN cannot be decrypted: {error}"))?;
        let target = parse_forward_dsn(&dsn).map_err(|error| error.to_string())?;
        self.transport.check_target(&target).await?;
        self.targets.lock().await.insert(
            job.dsn_id,
            CachedTarget {
                ciphertext: job.encrypted_target.clone(),
                target: target.clone(),
                checked_at: Instant::now(),
            },
        );
        Ok(target)
    }

    async fn send(&self, job: &ForwardJob) -> Result<(), String> {
        let target = self.target(job).await?;
        let body =
            rewrite_envelope_dsn(&job.body, &target.dsn).map_err(|error| error.to_string())?;
        let status = self
            .transport
            .send(&target.envelope_url, &target.auth_header(), body)
            .await?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(format!("{} answered HTTP {status}", target.host))
        }
    }
}
