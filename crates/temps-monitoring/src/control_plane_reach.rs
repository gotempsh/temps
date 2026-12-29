// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Can deployed containers reach this Temps instance?
//!
//! Every deployment is given `TEMPS_API_URL`, and its telemetry and error
//! reports go to the same address unless a public ingress URL is set. When containers cannot reach it, apps
//! keep serving traffic and everything they send to Temps is lost in
//! silence. This module checks it two ways and raises one instance-wide
//! alarm (`control_plane_unreachable`):
//!
//! 1. **The address itself** ([`temps_core::workload_api_address`]): unset,
//!    or a name for "this machine". Certain, needs no network, and is
//!    reported before the first deployment so the console can say so during
//!    setup.
//! 2. **A connection from inside a container's network**: opened from the
//!    network namespace of one running app container on this machine, the
//!    path every container on the bridge takes. One container stands for
//!    the bridge, so a pass costs one name lookup and one connection
//!    whatever the number of deployments.
//!
//! Bounds: one pass every five minutes (every minute while failing), a
//! five-second lookup, three seconds per connection and at most
//! [`MAX_TARGETS`] addresses. Only the control plane's own containers are
//! probed; a worker's are covered by the address check alone.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use temps_core::workload_api_address::{WorkloadApiAddress, WORKLOAD_API_ADDRESS_SETUP_PATH};
use temps_deployer::control_plane_reach::ContainerConnect;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};
use utoipa::ToSchema;

use crate::alarm_service::{AlarmError, AlarmService, AlarmSeverity, AlarmType, FireAlarmRequest};

/// Pass interval while containers reach Temps, or nothing can be checked.
const HEALTHY_INTERVAL: Duration = Duration::from_secs(300);
/// Pass interval while they do not, so a fix is noticed quickly.
const FAILING_INTERVAL: Duration = Duration::from_secs(60);
/// Wait after start before the first pass: containers are still coming up.
const START_DELAY: Duration = Duration::from_secs(45);
/// Failed connections in a row before the alarm: one lost packet or a
/// restart of the proxy is not an outage.
const FAILURES_BEFORE_ALARM: u32 = 2;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Addresses of the name tried per pass.
pub const MAX_TARGETS: usize = 4;

/// The name Docker gives the machine inside a container. Only containers know
/// it: what it stands for is asked of Docker, never of this machine's
/// resolver.
const DOCKER_HOST_NAME: &str = "host.docker.internal";

const ALARM_TITLE: &str = "Deployed containers cannot reach Temps";
/// `metadata.cause` of an alarm raised for the address itself.
const CAUSE_ADDRESS: &str = "address";
/// `metadata.cause` of an alarm raised for a connection that did not open.
const CAUSE_CONNECTION: &str = "connection";

/// Where connections are tried from: the app network of this machine.
#[async_trait]
pub trait ContainerVantage: Send + Sync {
    /// Name of one running container on the app network, when there is one.
    async fn running_container(&self) -> Option<String>;
    /// What [`DOCKER_HOST_NAME`] stands for inside those containers.
    async fn docker_host(&self) -> Option<IpAddr>;
    /// Try `targets` from inside that container's network.
    async fn connect(&self, targets: &[SocketAddr], timeout: Duration) -> ContainerConnect;
}

/// The app network of the local Docker daemon.
pub struct DockerVantage {
    docker: Arc<temps_core::DockerHandle>,
}

impl DockerVantage {
    pub fn new(docker: Arc<temps_core::DockerHandle>) -> Self {
        Self { docker }
    }
}

#[async_trait]
impl ContainerVantage for DockerVantage {
    async fn running_container(&self) -> Option<String> {
        temps_deployer::control_plane_reach::running_container(
            &self.docker,
            &temps_core::NETWORK_NAME,
        )
        .await
    }

    async fn docker_host(&self) -> Option<IpAddr> {
        temps_deployer::control_plane_reach::docker_host_gateway(&self.docker).await
    }

    async fn connect(&self, targets: &[SocketAddr], timeout: Duration) -> ContainerConnect {
        temps_deployer::control_plane_reach::connect_from_container(
            &self.docker,
            &temps_core::NETWORK_NAME,
            targets,
            timeout,
        )
        .await
    }
}

/// Where containers are told to call Temps, from the instance settings.
#[async_trait]
pub trait ApiAddressSource: Send + Sync {
    async fn address(&self) -> Result<WorkloadApiAddress, String>;
}

#[async_trait]
impl ApiAddressSource for temps_config::ConfigService {
    async fn address(&self) -> Result<WorkloadApiAddress, String> {
        self.workload_api_address()
            .await
            .map_err(|error| error.to_string())
    }
}

/// Name lookup, as this machine resolves it.
#[async_trait]
pub trait HostLookup: Send + Sync {
    async fn lookup(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String>;
}

/// The system resolver.
pub struct SystemLookup;

#[async_trait]
impl HostLookup for SystemLookup {
    async fn lookup(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
        match tokio::time::timeout(LOOKUP_TIMEOUT, tokio::net::lookup_host((host, port))).await {
            Ok(Ok(addresses)) => Ok(addresses.collect()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err(format!(
                "no answer within {} seconds",
                LOOKUP_TIMEOUT.as_secs()
            )),
        }
    }
}

/// The alarm this monitor owns.
#[async_trait]
pub trait ReachAlarm: Send + Sync {
    /// The open alarm with what it was raised about, when one is open.
    async fn open(&self) -> Result<Option<OpenReachAlarm>, AlarmError>;
    async fn raise(
        &self,
        cause: &str,
        message: String,
        detail: serde_json::Value,
    ) -> Result<(), AlarmError>;
    async fn clear(&self) -> Result<(), AlarmError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenReachAlarm {
    pub id: i32,
    /// `metadata.cause`: which check raised it.
    pub cause: Option<String>,
    /// `metadata.api_url`: the address it was raised about.
    pub api_url: Option<String>,
    /// `metadata.error`: what the failed connection said.
    pub error: Option<String>,
    pub fired_at: DateTime<Utc>,
}

impl OpenReachAlarm {
    /// Whether this alarm says what is wrong now: its reason and fix are
    /// about one cause and one address.
    fn is_about(&self, cause: &str, api_url: &str) -> bool {
        self.cause.as_deref() == Some(cause) && self.api_url.as_deref() == Some(api_url)
    }

    /// Whether it was raised because this machine could not look up
    /// [`DOCKER_HOST_NAME`], as earlier versions did. That says nothing
    /// about containers, so such an alarm never described a fault.
    fn is_about_a_name_only_containers_know(&self) -> bool {
        self.error
            .as_deref()
            .is_some_and(|error| error.starts_with(&format!("{DOCKER_HOST_NAME} does not resolve")))
    }
}

#[async_trait]
impl ReachAlarm for AlarmService {
    async fn open(&self) -> Result<Option<OpenReachAlarm>, AlarmError> {
        Ok(self
            .open_system_alarm(AlarmType::ControlPlaneUnreachable)
            .await?
            .map(|alarm| {
                let text = |key: &str| {
                    alarm
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.get(key))
                        .and_then(|value| value.as_str())
                        .map(str::to_string)
                };
                OpenReachAlarm {
                    id: alarm.id,
                    cause: text("cause"),
                    api_url: text("api_url"),
                    error: text("error"),
                    fired_at: alarm.fired_at.with_timezone(&Utc),
                }
            }))
    }

    async fn raise(
        &self,
        cause: &str,
        message: String,
        detail: serde_json::Value,
    ) -> Result<(), AlarmError> {
        let mut metadata = serde_json::json!({ "cause": cause });
        if let (Some(target), Some(extra)) = (metadata.as_object_mut(), detail.as_object()) {
            target.extend(extra.clone());
        }
        self.fire_alarm(FireAlarmRequest {
            project_id: None,
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: AlarmType::ControlPlaneUnreachable,
            severity: AlarmSeverity::Warning,
            title: ALARM_TITLE.to_string(),
            message,
            metadata: Some(metadata),
        })
        .await
        .map(|_| ())
    }

    async fn clear(&self) -> Result<(), AlarmError> {
        self.resolve_system_alarms(AlarmType::ControlPlaneUnreachable)
            .await
            .map(|_| ())
    }
}

/// Whether containers reach Temps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ControlPlaneReachState {
    /// A connection from inside a container's network opened.
    Reachable,
    /// The address cannot work from a container, or a connection from
    /// inside one did not open.
    NotReachable,
    /// Not checked: nothing is running to check from, or Temps cannot enter
    /// a container's network on this machine. `reason` says which.
    Unknown,
}

/// Which of the two checks found containers cannot reach Temps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ControlPlaneReachCause {
    /// The address itself cannot work from a container: changing the
    /// external URL fixes it.
    Address,
    /// The address is usable and a connection to it did not open: the
    /// network path (name resolution, firewall, proxy) is what to look at.
    Connection,
}

/// What the console, the CLI and an agent are told.
///
/// It never names the container a connection was tried from: anyone who can
/// read deployments sees this, and that container may belong to a project
/// they cannot. The alarm, which only an administrator reads, names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ControlPlaneReachStatus {
    /// What every deployment receives as `TEMPS_API_URL`.
    #[schema(example = "https://temps.example.com/api")]
    pub api_url: String,
    pub state: ControlPlaneReachState,
    /// Why, when `state` is `not_reachable`.
    pub cause: Option<ControlPlaneReachCause>,
    /// One or two sentences: what was found.
    #[schema(
        example = "A connection from inside a running container to temps.example.com:443 opened."
    )]
    pub reason: String,
    /// What to do, when something is wrong.
    pub fix: Option<String>,
    /// Console path of the page that fixes it.
    #[schema(example = "/settings")]
    pub setup_path: Option<String>,
    /// When a connection was last tried. `None` before the first pass and
    /// for a problem with the address itself, which needs no connection.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub checked_at: Option<DateTime<Utc>>,
    /// The open alarm about it, when one is.
    pub alarm_id: Option<i32>,
    /// Since when that alarm has been open.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub since: Option<DateTime<Utc>>,
}

/// What one pass found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Finding {
    /// The address cannot work; `affected` is a running container, if any.
    Address {
        affected: Option<String>,
    },
    Connected {
        container: String,
    },
    Failed {
        container: Option<String>,
        error: String,
    },
    NoContainer,
    Unverified {
        container: String,
        reason: String,
    },
}

#[derive(Debug, Clone)]
struct Observed {
    address: WorkloadApiAddress,
    finding: Finding,
    at: DateTime<Utc>,
}

/// Checks whether containers reach Temps, keeps the last answer and owns
/// the alarm. One per control plane.
pub struct ControlPlaneReach {
    api_address: Arc<dyn ApiAddressSource>,
    vantage: Arc<dyn ContainerVantage>,
    lookup: Arc<dyn HostLookup>,
    alarm: Arc<dyn ReachAlarm>,
    last: RwLock<Option<Observed>>,
    failures: RwLock<u32>,
}

impl ControlPlaneReach {
    pub fn new(
        api_address: Arc<dyn ApiAddressSource>,
        vantage: Arc<dyn ContainerVantage>,
        lookup: Arc<dyn HostLookup>,
        alarm: Arc<dyn ReachAlarm>,
    ) -> Self {
        Self {
            api_address,
            vantage,
            lookup,
            alarm,
            last: RwLock::new(None),
            failures: RwLock::new(0),
        }
    }

    /// Run passes until the process exits.
    pub async fn run(self: Arc<Self>) {
        tokio::time::sleep(START_DELAY).await;
        loop {
            let failing = self.check_once().await;
            tokio::time::sleep(if failing {
                FAILING_INTERVAL
            } else {
                HEALTHY_INTERVAL
            })
            .await;
        }
    }

    /// One pass. Returns whether containers currently cannot reach Temps.
    pub async fn check_once(&self) -> bool {
        let address = match self.api_address.address().await {
            Ok(address) => address,
            Err(error) => {
                warn!(%error, "Could not read the external URL to check whether containers reach Temps");
                return false;
            }
        };
        // A failure counted against another address says nothing about
        // this one.
        let changed = (self.last.read().await.as_ref()).is_some_and(|last| last.address != address);
        if changed {
            *self.failures.write().await = 0;
        }
        let finding = self.observe(&address).await;
        let failing = self.apply(&address, &finding).await;
        *self.last.write().await = Some(Observed {
            address,
            finding,
            at: Utc::now(),
        });
        failing
    }

    async fn observe(&self, address: &WorkloadApiAddress) -> Finding {
        if address.problem.is_some() {
            return Finding::Address {
                affected: self.vantage.running_container().await,
            };
        }
        let Some((host, port)) = address.endpoint.as_ref() else {
            return Finding::Address { affected: None };
        };
        if host.eq_ignore_ascii_case(DOCKER_HOST_NAME) {
            return match self.vantage.docker_host().await {
                Some(gateway) => self.connect(&[SocketAddr::new(gateway, *port)]).await,
                None => match self.vantage.running_container().await {
                    Some(container) => Finding::Unverified {
                        container,
                        reason: format!("Docker does not say what {DOCKER_HOST_NAME} stands for"),
                    },
                    None => Finding::NoContainer,
                },
            };
        }
        let mut targets = match self.lookup.lookup(host, *port).await {
            Ok(targets) if !targets.is_empty() => targets,
            Ok(_) => {
                return Finding::Failed {
                    container: self.vantage.running_container().await,
                    error: format!("{host} resolves to no address"),
                }
            }
            Err(error) => {
                return Finding::Failed {
                    container: self.vantage.running_container().await,
                    error: format!("{host} does not resolve: {error}"),
                }
            }
        };
        targets.truncate(MAX_TARGETS);
        self.connect(&targets).await
    }

    async fn connect(&self, targets: &[SocketAddr]) -> Finding {
        match self.vantage.connect(targets, CONNECT_TIMEOUT).await {
            ContainerConnect::Connected { container } => Finding::Connected { container },
            ContainerConnect::Failed { container, error } => Finding::Failed {
                container: Some(container),
                error,
            },
            ContainerConnect::NoContainer => Finding::NoContainer,
            ContainerConnect::Unverified { container, reason } => {
                Finding::Unverified { container, reason }
            }
        }
    }

    /// Raise or clear the alarm for `finding`. Returns whether it is failing.
    async fn apply(&self, address: &WorkloadApiAddress, finding: &Finding) -> bool {
        let open = match self.alarm.open().await {
            Ok(open) => open,
            Err(error) => {
                warn!(%error, "Could not read the control-plane reach alarm");
                None
            }
        };
        let open = match open {
            Some(alarm) if alarm.is_about_a_name_only_containers_know() => {
                self.clear().await;
                None
            }
            open => open,
        };
        match finding {
            Finding::Address { affected } => {
                *self.failures.write().await = 0;
                let open = self.current_alarm(open, CAUSE_ADDRESS, address).await;
                // Before anything is deployed nobody is affected: the
                // console says so during setup, and nobody is paged.
                if let (Some(container), None) = (affected, &open) {
                    let message = format!(
                        "{}\n\n{}",
                        address.problem_reason().unwrap_or_default(),
                        address.problem_fix().unwrap_or_default()
                    );
                    self.raise(
                        CAUSE_ADDRESS,
                        message,
                        serde_json::json!({ "api_url": address.api_url, "container": container }),
                    )
                    .await;
                }
                true
            }
            Finding::Connected { container } => {
                *self.failures.write().await = 0;
                if open.is_some() {
                    self.clear().await;
                    info!(api_url = %address.api_url, probed_from = %container, "Deployed containers can reach Temps again");
                }
                false
            }
            Finding::Failed { container, error } => {
                let failures = {
                    let mut failures = self.failures.write().await;
                    *failures = failures.saturating_add(1);
                    *failures
                };
                let open = self.current_alarm(open, CAUSE_CONNECTION, address).await;
                // With nothing running nobody is affected yet.
                if let (Some(container), None, true) =
                    (container, &open, failures >= FAILURES_BEFORE_ALARM)
                {
                    let message = format!(
                        "{}\n\n{}",
                        connection_reason(address, Some(&format!("container {container}")), error),
                        connection_fix(address)
                    );
                    self.raise(
                        CAUSE_CONNECTION,
                        message,
                        serde_json::json!({
                            "api_url": address.api_url,
                            "container": container,
                            "error": error,
                        }),
                    )
                    .await;
                }
                true
            }
            Finding::NoContainer | Finding::Unverified { .. } => {
                // Nothing was tried, so a connection alarm stays as it is.
                // An alarm about an address that has since been corrected
                // is over whatever can be probed here.
                if open
                    .as_ref()
                    .is_some_and(|alarm| alarm.cause.as_deref() == Some(CAUSE_ADDRESS))
                {
                    self.clear().await;
                }
                debug!(api_url = %address.api_url, ?finding, "Could not check from inside a container whether Temps is reachable");
                false
            }
        }
    }

    /// `open` when it is about `cause` and this address. An alarm raised for
    /// another cause or another address is resolved, so what is wrong now is
    /// raised with its own reason and fix instead of hiding behind it.
    async fn current_alarm(
        &self,
        open: Option<OpenReachAlarm>,
        cause: &str,
        address: &WorkloadApiAddress,
    ) -> Option<OpenReachAlarm> {
        let open = open?;
        if open.is_about(cause, &address.api_url) {
            return Some(open);
        }
        self.clear().await;
        None
    }

    async fn raise(&self, cause: &str, message: String, detail: serde_json::Value) {
        match self.alarm.raise(cause, message, detail).await {
            Ok(()) => warn!(cause, "Deployed containers cannot reach Temps"),
            Err(error) => {
                warn!(%error, cause, "Could not raise the control-plane reach alarm")
            }
        }
    }

    async fn clear(&self) {
        if let Err(error) = self.alarm.clear().await {
            warn!(%error, "Could not resolve the control-plane reach alarm");
        }
    }

    /// What is known now. Before the first pass, and whenever the external
    /// URL changed since, the address is judged afresh so a setting that was
    /// just corrected (or broken) is reported at once.
    pub async fn status(&self) -> Result<ControlPlaneReachStatus, ControlPlaneReachError> {
        let address = self
            .api_address
            .address()
            .await
            .map_err(|reason| ControlPlaneReachError::Settings { reason })?;
        let open = match self.alarm.open().await {
            Ok(open) => open,
            Err(error) => {
                warn!(%error, "Could not read the control-plane reach alarm");
                None
            }
        };
        let last = self.last.read().await.clone();
        let observed = last.filter(|observed| observed.address == address);
        let mut status = describe(&address, observed.as_ref());
        // Only the alarm raised about this cause and this address belongs
        // to what is reported here; an older one is replaced on the next pass.
        let cause = match status.cause {
            Some(ControlPlaneReachCause::Address) => Some(CAUSE_ADDRESS),
            Some(ControlPlaneReachCause::Connection) => Some(CAUSE_CONNECTION),
            None => None,
        };
        if let Some(alarm) =
            open.filter(|alarm| cause.is_some_and(|cause| alarm.is_about(cause, &status.api_url)))
        {
            status.alarm_id = Some(alarm.id);
            status.since = Some(alarm.fired_at);
        }
        Ok(status)
    }
}

fn describe(address: &WorkloadApiAddress, observed: Option<&Observed>) -> ControlPlaneReachStatus {
    let mut status = ControlPlaneReachStatus {
        api_url: address.api_url.clone(),
        state: ControlPlaneReachState::Unknown,
        cause: None,
        reason: String::new(),
        fix: None,
        setup_path: None,
        checked_at: None,
        alarm_id: None,
        since: None,
    };
    if let Some(reason) = address.problem_reason() {
        status.state = ControlPlaneReachState::NotReachable;
        status.cause = Some(ControlPlaneReachCause::Address);
        status.reason = reason;
        status.fix = address.problem_fix().map(str::to_string);
        status.setup_path = Some(WORKLOAD_API_ADDRESS_SETUP_PATH.to_string());
        return status;
    }
    let endpoint = address
        .endpoint
        .as_ref()
        .map(|(host, port)| format!("{host}:{port}"))
        .unwrap_or_default();
    let Some(observed) = observed else {
        status.reason = format!(
            "Not checked yet. Temps tries a connection to {endpoint} from inside a running \
             container every few minutes."
        );
        return status;
    };
    match &observed.finding {
        Finding::Connected { .. } => {
            status.state = ControlPlaneReachState::Reachable;
            status.reason =
                format!("A connection from inside a running container to {endpoint} opened.");
            status.checked_at = Some(observed.at);
        }
        Finding::Failed { container, error } => {
            status.state = ControlPlaneReachState::NotReachable;
            status.cause = Some(ControlPlaneReachCause::Connection);
            status.reason = connection_reason(
                address,
                container.as_ref().map(|_| "a running container"),
                error,
            );
            status.fix = Some(connection_fix(address));
            status.setup_path = Some(WORKLOAD_API_ADDRESS_SETUP_PATH.to_string());
            status.checked_at = Some(observed.at);
        }
        Finding::NoContainer => {
            status.reason = format!(
                "Not checked: no deployed container is running on this machine to try \
                 {endpoint} from. The address itself looks usable."
            );
        }
        Finding::Unverified { reason, .. } => {
            status.reason = format!(
                "Not checked: Temps cannot try {endpoint} from inside a container on this \
                 machine ({reason}). The address itself looks usable."
            );
        }
        // The address was wrong on that pass and is fine now.
        Finding::Address { .. } => {
            status.reason = format!(
                "Not checked yet since the external URL changed. Temps tries a connection to \
                 {endpoint} from inside a running container every few minutes."
            );
        }
    }
    status
}

/// `tried_from` is where the connection was tried ("container shop-1", "a
/// running container"); `None` when nothing was running to try from.
fn connection_reason(
    address: &WorkloadApiAddress,
    tried_from: Option<&str>,
    error: &str,
) -> String {
    let api_url = &address.api_url;
    match tried_from {
        Some(tried_from) => format!(
            "Containers are given TEMPS_API_URL={api_url}, and a connection to it from inside \
             {tried_from} did not open ({error}). Calls to the Temps API, telemetry and error \
             reports from deployed apps are not arriving."
        ),
        None => format!(
            "Containers are given TEMPS_API_URL={api_url}, which cannot be connected to \
             ({error}). Calls to the Temps API, telemetry and error reports from deployed apps \
             will not arrive."
        ),
    }
}

fn connection_fix(address: &WorkloadApiAddress) -> String {
    let endpoint = address
        .endpoint
        .as_ref()
        .map(|(host, port)| format!("{host}:{port}"))
        .unwrap_or_else(|| address.api_url.clone());
    format!(
        "Check that {endpoint} resolves to this machine from inside the Docker network and \
         that the host firewall lets the app bridge reach that port. If this instance is only \
         reachable from outside, set the external URL under Settings to an address containers \
         can reach, then redeploy the apps that need it."
    )
}

#[derive(Debug, thiserror::Error)]
pub enum ControlPlaneReachError {
    #[error("Could not read the external URL of this Temps instance: {reason}")]
    Settings { reason: String },
}

pub mod handlers;

#[cfg(test)]
mod tests;
