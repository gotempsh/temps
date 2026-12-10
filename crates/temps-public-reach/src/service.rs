// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Does the internet reach this instance on ports 80 and 443?
//!
//! A measurement issues one one-time challenge per port in the store the
//! proxy answers from (`temps_core::public_reach`), asks the configured
//! observer to connect back, and records the per-port outcome with its
//! time. Whatever stops the observer from measuring (not configured, down,
//! rate limited, refusing this server's outgoing address) is recorded as
//! **unmeasured**, never as reachable or blocked.

use std::net::IpAddr;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use temps_config::ConfigService;
use temps_core::public_reach::ReachChallenges;
use tokio::sync::RwLock;
use tracing::{info, warn};
use url::Url;
use utoipa::ToSchema;

use crate::client::{ObserverClient, Unmeasured};
use crate::error::PublicReachError;
use crate::protocol::{MeasureRequest, MeasureResponse, PortChallenge, PortOutcome, ALLOWED_PORTS};

/// Where the console configures the observer and shows the result.
pub const PUBLIC_REACH_SETUP_PATH: &str = "/settings#public-reach";

/// Whether one port was measured, and how it went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PortReachState {
    /// The observer reached this server on the port and got its nonce back.
    Reachable,
    /// The observer measured the port and did not reach this server.
    NotReachable,
    /// The port could not be measured.
    Unmeasured,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PortReach {
    pub port: u16,
    pub state: PortReachState,
    /// What the observer saw, when it measured.
    pub outcome: Option<PortOutcome>,
    /// What this means for visitors, in a sentence.
    pub detail: String,
}

/// One measurement. Never contains an address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PublicReachMeasurement {
    pub measured_at: DateTime<Utc>,
    /// `false` when the observer gave no per-port answer; `reason` says why.
    pub measured: bool,
    pub reason: Option<String>,
    pub ports: Vec<PortReach>,
}

/// The capability: whether public reachability can be measured here, why
/// not, where to set it up, and the latest measurement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PublicReachStatus {
    pub configured: bool,
    pub reason: Option<String>,
    pub setup_path: Option<String>,
    /// The configured observer, when there is one.
    pub observer_url: Option<String>,
    /// The latest measurement since this server started, when there is one.
    pub last_measurement: Option<PublicReachMeasurement>,
}

/// The observer, behind a trait so the service is tested without one.
#[async_trait]
pub trait Observe: Send + Sync {
    async fn measure(
        &self,
        observer: &Url,
        request: &MeasureRequest,
    ) -> Result<MeasureResponse, Unmeasured>;
}

#[async_trait]
impl Observe for ObserverClient {
    async fn measure(
        &self,
        observer: &Url,
        request: &MeasureRequest,
    ) -> Result<MeasureResponse, Unmeasured> {
        ObserverClient::measure(self, observer, request).await
    }
}

/// The settings this service reads and writes, behind a trait for tests.
#[async_trait]
pub trait ReachSettings: Send + Sync {
    async fn observer_url(&self) -> Result<Option<String>, PublicReachError>;
    async fn external_url(&self) -> Result<Option<String>, PublicReachError>;
    /// Store `url` and return the URL it replaced, read under the same
    /// lock as the write.
    async fn set_observer_url(
        &self,
        url: Option<String>,
    ) -> Result<Option<String>, PublicReachError>;
}

#[async_trait]
impl ReachSettings for ConfigService {
    async fn observer_url(&self) -> Result<Option<String>, PublicReachError> {
        self.get_settings()
            .await
            .map(|settings| settings.reach_observer_url)
            .map_err(|source| PublicReachError::Settings {
                operation: "read",
                source,
            })
    }

    async fn external_url(&self) -> Result<Option<String>, PublicReachError> {
        self.get_settings()
            .await
            .map(|settings| settings.external_url)
            .map_err(|source| PublicReachError::Settings {
                operation: "read",
                source,
            })
    }

    async fn set_observer_url(
        &self,
        url: Option<String>,
    ) -> Result<Option<String>, PublicReachError> {
        self.set_reach_observer_url(url)
            .await
            .map_err(|source| PublicReachError::Settings {
                operation: "save",
                source,
            })
    }
}

pub struct PublicReachService {
    settings: Arc<dyn ReachSettings>,
    observer: Arc<dyn Observe>,
    /// `None` when the proxy runs in another process: nothing here can
    /// answer the observer.
    challenges: Option<Arc<ReachChallenges>>,
    recorded: RwLock<Recorded>,
}

/// The last measurement and the observer configuration it belongs to.
#[derive(Default)]
struct Recorded {
    /// Bumped whenever the observer changes. A measurement started under an
    /// earlier generation is discarded when it finishes, so an answer from
    /// the old observer cannot reappear under the new configuration.
    generation: u64,
    last: Option<PublicReachMeasurement>,
    /// The observer URL `last` was measured with.
    observer: Option<String>,
}

/// What an observer change replaced, for the audit log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObserverChange {
    pub previous: Option<String>,
    pub current: Option<String>,
}

/// `raw` without any user name or password, for error messages: a URL
/// refused for carrying credentials must not echo them back.
pub fn redacted_url(raw: &str) -> String {
    match Url::parse(raw.trim()) {
        Ok(mut url) => {
            if !url.username().is_empty() || url.password().is_some() {
                // Both only fail for URLs that cannot have credentials.
                let _ = url.set_username("");
                let _ = url.set_password(None);
            }
            url.to_string()
        }
        Err(_) => "(not a URL)".to_string(),
    }
}

/// Check an observer URL: `https`, no credentials, query or fragment, and a
/// host that is a name or a public address. Returns it normalised.
pub fn validate_observer_url(raw: &str) -> Result<String, PublicReachError> {
    let invalid = |reason: &str| PublicReachError::InvalidObserverUrl {
        url: redacted_url(raw),
        reason: reason.to_string(),
    };
    let trimmed = raw.trim();
    let url = Url::parse(trimmed).map_err(|error| invalid(&error.to_string()))?;
    if url.scheme() != "https" {
        return Err(invalid(
            "it must use https, so its answers cannot be altered on the way",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid("it must not contain credentials"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(invalid("it must not have a query or fragment"));
    }
    let host = url
        .host_str()
        .ok_or_else(|| invalid("it has no host"))?
        .trim_matches(|c| c == '[' || c == ']');
    // A hostname is checked again, against every address it resolves to,
    // each time the instance contacts the observer (`ObserverClient`).
    if let Ok(ip) = host.parse::<IpAddr>() {
        crate::client::public_address(ip).map_err(|reason| invalid(&reason))?;
    } else if host.eq_ignore_ascii_case("localhost") || host.ends_with(".localhost") {
        return Err(invalid(
            "it must be reachable on the internet, not this machine",
        ));
    }
    Ok(url.to_string())
}

/// The console host, when the external URL names one (not an address):
/// sent so the proxy presents the certificate a visitor would get.
fn server_name(external_url: Option<&str>) -> Option<String> {
    let url = Url::parse(external_url?).ok()?;
    match url.host()? {
        url::Host::Domain(name) => Some(name.to_ascii_lowercase()),
        url::Host::Ipv4(_) | url::Host::Ipv6(_) => None,
    }
}

fn port_detail(port: u16, outcome: PortOutcome) -> String {
    let use_of = if port == 443 {
        "visitors cannot open HTTPS addresses served by this server"
    } else {
        "Let's Encrypt HTTP-01 validation and HTTP-to-HTTPS redirects cannot work"
    };
    match outcome {
        PortOutcome::Reachable => format!("The internet reaches this server on port {port}."),
        PortOutcome::Refused => format!(
            "Connections to port {port} were refused: {use_of}. Open the port in the firewall \
             and any cloud security group."
        ),
        PortOutcome::TimedOut => format!(
            "Nothing answered on port {port} in time: {use_of}. A firewall, security group or \
             router is probably dropping the traffic."
        ),
        PortOutcome::WrongAnswer => format!(
            "Something other than this Temps answered on port {port}: another server or a \
             port forward to a different machine holds it."
        ),
        PortOutcome::TlsFailed => format!(
            "A connection to port {port} opened but the TLS handshake failed: something other \
             than this Temps may hold the port."
        ),
        PortOutcome::PeerMismatch => format!(
            "The observer's connection to port {port} reached a different address than it \
             dialled, so the result is not trusted."
        ),
        PortOutcome::ObserverFailed => format!(
            "The observer could not attempt a connection to port {port} on its own side; \
             measure again later."
        ),
    }
}

fn port_reach(port: u16, outcome: PortOutcome) -> PortReach {
    let state = match outcome {
        PortOutcome::Reachable => PortReachState::Reachable,
        PortOutcome::Refused
        | PortOutcome::TimedOut
        | PortOutcome::WrongAnswer
        | PortOutcome::TlsFailed => PortReachState::NotReachable,
        // An untrusted result, or one the observer could not attempt, is
        // no result.
        PortOutcome::PeerMismatch | PortOutcome::ObserverFailed => PortReachState::Unmeasured,
    };
    PortReach {
        port,
        state,
        outcome: Some(outcome),
        detail: port_detail(port, outcome),
    }
}

fn unmeasured(at: DateTime<Utc>, reason: String) -> PublicReachMeasurement {
    PublicReachMeasurement {
        measured_at: at,
        measured: false,
        ports: ALLOWED_PORTS
            .iter()
            .map(|port| PortReach {
                port: *port,
                state: PortReachState::Unmeasured,
                outcome: None,
                detail: reason.clone(),
            })
            .collect(),
        reason: Some(reason),
    }
}

impl PublicReachService {
    pub fn new(
        settings: Arc<dyn ReachSettings>,
        observer: Arc<dyn Observe>,
        challenges: Option<Arc<ReachChallenges>>,
    ) -> Self {
        Self {
            settings,
            observer,
            challenges,
            recorded: RwLock::new(Recorded::default()),
        }
    }

    pub async fn status(&self) -> Result<PublicReachStatus, PublicReachError> {
        let observer_url = self.settings.observer_url().await?;
        let (configured, reason) = match (&observer_url, &self.challenges) {
            (None, _) => (false, Some(PublicReachError::NotConfigured.to_string())),
            (Some(_), None) => (false, Some(PublicReachError::ProxyNotInProcess.to_string())),
            (Some(_), Some(_)) => (true, None),
        };
        // Only a result measured with the observer shown, so a change racing
        // this read never pairs one observer with another's result.
        let last_measurement = {
            let recorded = self.recorded.read().await;
            recorded
                .last
                .clone()
                .filter(|_| recorded.observer == observer_url)
        };
        Ok(PublicReachStatus {
            configured,
            reason,
            setup_path: (!configured).then(|| PUBLIC_REACH_SETUP_PATH.to_string()),
            observer_url,
            last_measurement,
        })
    }

    /// Validate and store the observer URL, or clear it with `None`.
    pub async fn set_observer_url(
        &self,
        url: Option<&str>,
    ) -> Result<ObserverChange, PublicReachError> {
        let normalised = match url.map(str::trim).filter(|url| !url.is_empty()) {
            Some(raw) => Some(validate_observer_url(raw)?),
            None => None,
        };
        let previous = self.settings.set_observer_url(normalised.clone()).await?;
        // A result measured against another observer no longer describes
        // the configuration, and one still in flight must not be recorded.
        let mut recorded = self.recorded.write().await;
        recorded.generation = recorded.generation.wrapping_add(1);
        recorded.last = None;
        recorded.observer = None;
        drop(recorded);
        Ok(ObserverChange {
            previous,
            current: normalised,
        })
    }

    /// Measure now and record the result.
    pub async fn measure(&self) -> Result<PublicReachMeasurement, PublicReachError> {
        let started_at = Utc::now();
        // Read before the observer URL: if the observer changes after this,
        // the generation moves on and this result is not recorded.
        let generation = self.recorded.read().await.generation;
        let observer_url = self
            .settings
            .observer_url()
            .await?
            .ok_or(PublicReachError::NotConfigured)?;
        let challenges = self
            .challenges
            .as_ref()
            .ok_or(PublicReachError::ProxyNotInProcess)?;
        let observer =
            Url::parse(&observer_url).map_err(|error| PublicReachError::InvalidObserverUrl {
                url: observer_url.clone(),
                reason: error.to_string(),
            })?;
        let server_name = server_name(self.settings.external_url().await?.as_deref());

        // Held until the observer has answered; dropping them withdraws
        // whatever it did not read.
        let issued = ALLOWED_PORTS
            .iter()
            .map(|port| challenges.issue().map(|challenge| (*port, challenge)))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| PublicReachError::Busy { source })?;
        let request = MeasureRequest {
            challenges: issued
                .iter()
                .map(|(port, challenge)| PortChallenge {
                    port: *port,
                    token: challenge.token().to_string(),
                    nonce: challenge.nonce().to_string(),
                })
                .collect(),
            server_name,
        };

        let measurement = match self.observer.measure(&observer, &request).await {
            Ok(response) => {
                let ports: Vec<PortReach> = ALLOWED_PORTS
                    .iter()
                    .map(|port| {
                        response
                            .ports
                            .iter()
                            .find(|result| result.port == *port)
                            .map(|result| port_reach(*port, result.outcome))
                            .unwrap_or_else(|| PortReach {
                                port: *port,
                                state: PortReachState::Unmeasured,
                                outcome: None,
                                detail: format!("The observer returned no result for port {port}."),
                            })
                    })
                    .collect();
                info!(
                    ports = ?ports.iter().map(|p| (p.port, p.state)).collect::<Vec<_>>(),
                    "Public reachability measured"
                );
                // Measured only if at least one port has a usable result.
                let measured = ports
                    .iter()
                    .any(|port| port.state != PortReachState::Unmeasured);
                PublicReachMeasurement {
                    measured_at: started_at,
                    measured,
                    reason: (!measured).then(|| {
                        "The observer answered, but with no usable result for any port.".to_string()
                    }),
                    ports,
                }
            }
            Err(why) => {
                let reason = why.describe();
                warn!(reason = %reason, "Public reachability could not be measured");
                unmeasured(started_at, reason)
            }
        };
        drop(issued);
        self.record(generation, &observer_url, measurement.clone())
            .await;
        Ok(measurement)
    }

    /// Keep `measurement` unless a measurement started later is already
    /// recorded: measurements can finish out of order.
    async fn record(&self, generation: u64, observer: &str, measurement: PublicReachMeasurement) {
        let mut recorded = self.recorded.write().await;
        if recorded.generation != generation {
            info!("Discarded a reachability measurement started before the observer changed");
            return;
        }
        let newer_recorded = recorded
            .last
            .as_ref()
            .is_some_and(|current| current.measured_at > measurement.measured_at);
        if !newer_recorded {
            recorded.last = Some(measurement);
            recorded.observer = Some(observer.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::PortResult;
    use std::sync::Mutex;
    use temps_core::public_reach::REACH_CHALLENGE_PREFIX;

    #[derive(Default)]
    struct FakeSettings {
        observer: Mutex<Option<String>>,
        external: Option<String>,
    }

    #[async_trait]
    impl ReachSettings for FakeSettings {
        async fn observer_url(&self) -> Result<Option<String>, PublicReachError> {
            Ok(self.observer.lock().unwrap().clone())
        }
        async fn external_url(&self) -> Result<Option<String>, PublicReachError> {
            Ok(self.external.clone())
        }
        async fn set_observer_url(
            &self,
            url: Option<String>,
        ) -> Result<Option<String>, PublicReachError> {
            Ok(std::mem::replace(&mut *self.observer.lock().unwrap(), url))
        }
    }

    /// Answers like an observer would, after reading the challenges from
    /// the store the way the proxy does.
    struct FakeObserver {
        store: Arc<ReachChallenges>,
        answer: Box<dyn Fn() -> Result<Vec<PortResult>, Unmeasured> + Send + Sync>,
        seen: Mutex<Option<MeasureRequest>>,
        answers_read: Mutex<Vec<Option<String>>>,
    }

    #[async_trait]
    impl Observe for FakeObserver {
        async fn measure(
            &self,
            _observer: &Url,
            request: &MeasureRequest,
        ) -> Result<MeasureResponse, Unmeasured> {
            *self.seen.lock().unwrap() = Some(request.clone());
            for challenge in &request.challenges {
                let answer = self
                    .store
                    .answer(&format!("{REACH_CHALLENGE_PREFIX}{}", challenge.token));
                self.answers_read.lock().unwrap().push(answer);
            }
            (self.answer)().map(|ports| MeasureResponse { ports })
        }
    }

    fn service(
        observer_url: Option<&str>,
        answer: impl Fn() -> Result<Vec<PortResult>, Unmeasured> + Send + Sync + 'static,
    ) -> (PublicReachService, Arc<FakeObserver>, Arc<ReachChallenges>) {
        let store = ReachChallenges::new();
        let observer = Arc::new(FakeObserver {
            store: store.clone(),
            answer: Box::new(answer),
            seen: Mutex::new(None),
            answers_read: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(FakeSettings {
            observer: Mutex::new(observer_url.map(str::to_string)),
            external: Some("https://console.example.com".into()),
        });
        (
            PublicReachService::new(settings, observer.clone(), Some(store.clone())),
            observer,
            store,
        )
    }

    fn both(outcome_80: PortOutcome, outcome_443: PortOutcome) -> Vec<PortResult> {
        vec![
            PortResult {
                port: 80,
                outcome: outcome_80,
            },
            PortResult {
                port: 443,
                outcome: outcome_443,
            },
        ]
    }

    #[tokio::test]
    async fn a_measurement_records_each_port_and_leaves_no_challenge_behind() {
        let (service, observer, store) = service(Some("https://observer.example.com"), || {
            Ok(both(PortOutcome::Reachable, PortOutcome::TimedOut))
        });
        let measurement = service.measure().await.unwrap();
        assert!(measurement.measured);
        assert_eq!(measurement.ports[0].state, PortReachState::Reachable);
        assert_eq!(measurement.ports[1].state, PortReachState::NotReachable);
        assert_eq!(store.pending(), 0);

        let request = observer.seen.lock().unwrap().clone().unwrap();
        assert_eq!(request.server_name.as_deref(), Some("console.example.com"));
        let ports: Vec<u16> = request.challenges.iter().map(|c| c.port).collect();
        assert_eq!(ports, vec![80, 443]);
        // The proxy answered each token with that port's own nonce, once.
        let read = observer.answers_read.lock().unwrap().clone();
        for (challenge, answer) in request.challenges.iter().zip(read) {
            assert_eq!(answer.as_deref(), Some(challenge.nonce.as_str()));
        }

        let status = service.status().await.unwrap();
        assert!(status.configured);
        assert_eq!(status.last_measurement, Some(measurement));
    }

    #[tokio::test]
    async fn an_unavailable_or_rate_limited_observer_is_unmeasured() {
        for why in [
            Unmeasured::Unavailable("the connection failed".into()),
            Unmeasured::RateLimited {
                retry_after_secs: Some(60),
            },
            Unmeasured::OriginRefused("it came through a CDN".into()),
        ] {
            let expected = why.describe();
            let (service, _, store) = service(Some("https://observer.example.com"), move || {
                Err(why.clone())
            });
            let measurement = service.measure().await.unwrap();
            assert!(!measurement.measured);
            assert_eq!(measurement.reason.as_deref(), Some(expected.as_str()));
            assert!(measurement
                .ports
                .iter()
                .all(|port| port.state == PortReachState::Unmeasured && port.outcome.is_none()));
            assert_eq!(store.pending(), 0, "challenges are withdrawn");
        }
    }

    #[tokio::test]
    async fn a_missing_port_or_untrusted_result_is_unmeasured_not_blocked() {
        let (untrusted, _, _) = service(Some("https://observer.example.com"), || {
            Ok(vec![PortResult {
                port: 80,
                outcome: PortOutcome::PeerMismatch,
            }])
        });
        let measurement = untrusted.measure().await.unwrap();
        assert_eq!(measurement.ports[0].state, PortReachState::Unmeasured);
        assert_eq!(measurement.ports[1].state, PortReachState::Unmeasured);
        // With no usable port the whole measurement is unmeasured, with a reason.
        assert!(!measurement.measured);
        assert!(measurement.reason.unwrap().contains("no usable result"));

        // One usable port is enough for a measurement.
        let (one_port, _, _) = service(Some("https://observer.example.com"), || {
            Ok(both(PortOutcome::ObserverFailed, PortOutcome::Refused))
        });
        let measurement = one_port.measure().await.unwrap();
        assert!(measurement.measured);
        assert_eq!(measurement.reason, None);
        assert_eq!(measurement.ports[0].state, PortReachState::Unmeasured);
    }

    /// Answers only once released, so a test can change the observer while
    /// a measurement is in flight.
    struct GatedObserver {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl Observe for GatedObserver {
        async fn measure(
            &self,
            _observer: &Url,
            _request: &MeasureRequest,
        ) -> Result<MeasureResponse, Unmeasured> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(MeasureResponse {
                ports: both(PortOutcome::Reachable, PortOutcome::Reachable),
            })
        }
    }

    #[tokio::test]
    async fn a_measurement_in_flight_when_the_observer_changes_is_not_recorded() {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let settings = Arc::new(FakeSettings {
            observer: Mutex::new(Some("https://observer-a.example.com".into())),
            external: None,
        });
        let service = Arc::new(PublicReachService::new(
            settings,
            Arc::new(GatedObserver {
                started: started.clone(),
                release: release.clone(),
            }),
            Some(ReachChallenges::new()),
        ));
        let in_flight = tokio::spawn({
            let service = service.clone();
            async move { service.measure().await }
        });
        started.notified().await;
        service
            .set_observer_url(Some("https://observer-b.example.com"))
            .await
            .unwrap();
        release.notify_one();
        let answered = in_flight.await.unwrap().unwrap();
        assert!(answered.measured, "the caller still sees its own answer");
        assert_eq!(
            service.status().await.unwrap().last_measurement,
            None,
            "observer A's answer is not recorded under observer B"
        );
    }

    #[tokio::test]
    async fn without_an_observer_nothing_is_measured_and_setup_is_offered() {
        let (service, observer, _) = service(None, || Ok(Vec::new()));
        assert!(matches!(
            service.measure().await,
            Err(PublicReachError::NotConfigured)
        ));
        assert!(observer.seen.lock().unwrap().is_none());
        let status = service.status().await.unwrap();
        assert!(!status.configured);
        assert_eq!(status.setup_path.as_deref(), Some(PUBLIC_REACH_SETUP_PATH));
        assert_eq!(
            status.reason,
            Some(PublicReachError::NotConfigured.to_string())
        );
    }

    #[tokio::test]
    async fn a_split_proxy_cannot_measure_and_says_so() {
        let settings = Arc::new(FakeSettings {
            observer: Mutex::new(Some("https://observer.example.com".into())),
            external: None,
        });
        let observer = Arc::new(FakeObserver {
            store: ReachChallenges::new(),
            answer: Box::new(|| Ok(Vec::new())),
            seen: Mutex::new(None),
            answers_read: Mutex::new(Vec::new()),
        });
        let service = PublicReachService::new(settings, observer, None);
        assert!(matches!(
            service.measure().await,
            Err(PublicReachError::ProxyNotInProcess)
        ));
        let status = service.status().await.unwrap();
        assert!(!status.configured);
        assert!(status.reason.unwrap().contains("proxy"));
    }

    #[tokio::test]
    async fn an_older_measurement_never_replaces_a_newer_one() {
        let (service, _, _) = service(Some("https://observer.example.com"), || {
            Ok(both(PortOutcome::Reachable, PortOutcome::Reachable))
        });
        let newer = service.measure().await.unwrap();
        let mut older = newer.clone();
        older.measured_at = newer.measured_at - chrono::Duration::seconds(30);
        older.measured = false;
        service
            .record(0, "https://observer.example.com", older)
            .await;
        assert_eq!(
            service.status().await.unwrap().last_measurement,
            Some(newer)
        );
    }

    #[tokio::test]
    async fn changing_the_observer_validates_it_and_forgets_the_old_result() {
        let (service, _, _) = service(Some("https://observer.example.com"), || {
            Ok(both(PortOutcome::Reachable, PortOutcome::Reachable))
        });
        service.measure().await.unwrap();
        assert!(matches!(
            service
                .set_observer_url(Some("http://observer.example.com"))
                .await,
            Err(PublicReachError::InvalidObserverUrl { .. })
        ));
        let change = service
            .set_observer_url(Some(" https://other.example.com/base/ "))
            .await
            .unwrap();
        assert_eq!(
            change,
            ObserverChange {
                previous: Some("https://observer.example.com".to_string()),
                current: Some("https://other.example.com/base/".to_string()),
            }
        );
        assert_eq!(service.status().await.unwrap().last_measurement, None);
        assert_eq!(
            service.set_observer_url(None).await.unwrap(),
            ObserverChange {
                previous: Some("https://other.example.com/base/".to_string()),
                current: None,
            }
        );
        assert!(!service.status().await.unwrap().configured);
    }

    #[test]
    fn observer_urls_must_be_public_https() {
        for bad in [
            "http://observer.example.com",
            "https://user:pass@observer.example.com",
            "https://observer.example.com/?x=1",
            "https://10.0.0.1/",
            "https://127.0.0.1/",
            "https://[::1]/",
            "https://169.254.169.254/",
            "https://localhost/",
            "not a url",
        ] {
            assert!(validate_observer_url(bad).is_err(), "{bad} must be refused");
        }
        assert_eq!(
            validate_observer_url("https://observer.example.com").unwrap(),
            "https://observer.example.com/"
        );
    }

    #[test]
    fn only_a_console_hostname_is_sent_as_the_server_name() {
        assert_eq!(
            server_name(Some("https://Console.Example.com:8443/x")).as_deref(),
            Some("console.example.com")
        );
        assert_eq!(server_name(Some("http://11.22.33.44/")), None);
        assert_eq!(server_name(Some("http://[2a01:4f9::1]/")), None);
        assert_eq!(server_name(None), None);
    }

    #[test]
    fn measurements_serialize_without_addresses() {
        let measurement = PublicReachMeasurement {
            measured_at: Utc::now(),
            measured: true,
            reason: None,
            ports: vec![port_reach(80, PortOutcome::Refused)],
        };
        let text = serde_json::to_string(&measurement).unwrap();
        assert!(text.contains(r#""state":"not_reachable""#));
        assert!(text.contains(r#""outcome":"refused""#));
        assert!(text.contains('Z'), "ISO 8601 with Z: {text}");
    }

    #[test]
    fn a_refused_url_never_echoes_its_credentials() {
        let error =
            validate_observer_url("https://admin:hunter2@observer.example.com/").unwrap_err();
        let text = error.to_string();
        assert!(
            !text.contains("hunter2") && !text.contains("admin"),
            "{text}"
        );
        assert!(text.contains("https://observer.example.com/"), "{text}");
    }

    #[tokio::test]
    async fn a_result_is_shown_only_with_the_observer_it_was_measured_with() {
        let (service, _, _) = service(Some("https://observer.example.com"), || {
            Ok(both(PortOutcome::Reachable, PortOutcome::Reachable))
        });
        let measured = service.measure().await.unwrap();
        assert_eq!(
            service.status().await.unwrap().last_measurement,
            Some(measured)
        );
        // The stored observer changes behind the service's back (as a
        // racing change would look to a reader): the old result is hidden.
        service
            .settings
            .set_observer_url(Some("https://other.example.com".into()))
            .await
            .unwrap();
        assert_eq!(service.status().await.unwrap().last_measurement, None);
    }
}
