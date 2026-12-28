// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    EntityTrait, QueryFilter, QueryOrder, QuerySelect, Select, Set, Statement, TransactionTrait,
};
use std::net::SocketAddr;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use temps_config::ConfigService;
use temps_core::environment_address::{
    https_url, AddressKind, EnvironmentAddress, EnvironmentAddressSlot, EnvironmentAddresses,
};
use temps_core::log_transitions::{FailureLog, KeyedFailureLatch};
use temps_core::probe_auth::ResponseSource;
use temps_core::uptime_monitor_ip_access::{
    local_probe_destination, monitor_source_address, UptimeMonitorIpAccess,
    UptimeMonitorIpAccessSlot,
};
use temps_core::{
    Job, JobQueue, JobReceiver, QueueError, SavedStatusCheck, StatusCheckCompletedJob,
};
use temps_entities::{
    cloudflare_access_providers, deployment_containers, deployments, environment_domains,
    environments, project_custom_domains, projects, status_checks, status_monitors,
};
use tokio::time::{sleep, timeout};
use tracing::{debug, error, info, warn};

use super::checks::{MonitorCheckKind, TargetChecks};
use super::http_verdict::{classify, gate_in_front_of_an_outage, judge_gate, Answerer, Gate};
use super::types::{
    normalize_check_interval_seconds, stored_accepted_statuses, validate_check_path,
    StatusPageError,
};
use temps_core::environment_address::UNVERIFIED_CHECK_STATUS as UNVERIFIED_STATUS;
use temps_uptime_probe::spec::AcceptedStatuses;

/// Grace period before the scheduler runs its first health check cycle.
///
/// In split mode (`temps proxy` + `temps serve --role=console`) these are
/// independent OS processes with no startup handshake between them, and even
/// in single-process mode the proxy's listener setup (route/project-change
/// listeners, admin gate, DB connections) can still be in flight when the
/// console's plugins finish registering. A check that fires the instant this
/// scheduler starts races the proxy socket bind: `check_monitor` gets a
/// connection-refused, which is treated as a definitive "container is down"
/// and reported as `major_outage` with no retry (see the `is_connect()`
/// branch below). This delay absorbs that boot window so the first cycle
/// observes the platform in its normal running state; every cycle after the
/// first runs on the regular interval.
const STARTUP_GRACE_PERIOD: Duration = Duration::from_secs(20);

/// How often the scheduler looks for monitors that have come due.
///
/// This is the *sweep* cadence, not the per-monitor check cadence — each
/// monitor is probed on its own `check_interval_seconds`. The sweep only has
/// to be fine-grained enough that a monitor is not checked much later than it
/// asked for; at 15s a 30s monitor drifts by at most half an interval. The
/// sweep itself is a single indexed query that usually returns nothing, so
/// running it four times a minute costs far less than the old design, which
/// probed every active monitor once a minute.
const SCHEDULER_SWEEP_INTERVAL: Duration = Duration::from_secs(15);

/// How far past a sweep's instant a monitor may still be due and be probed
/// by that sweep.
///
/// Monitors are only ever probed on a sweep tick. A sweep's instant is its
/// tick's *scheduled* time ([`HealthCheckService::scheduled_wall_time`]), and
/// a claim stamps `next_check_at = instant + interval`, so for an interval
/// that is a multiple of the sweep the stamp lands exactly on a later tick.
/// Reading the clock when the sweep happened to start instead put the stamp a
/// few milliseconds (or, on a busy host, seconds) past that tick, and a strict
/// `next_check_at <= now` then left the row a whole
/// [`SCHEDULER_SWEEP_INTERVAL`] longer: a 30s monitor probed every 45s and a
/// 60s one every 75s.
///
/// What is left to absorb is only the drift between the wall clock and the
/// monotonic clock the ticks run on (an NTP slew, at most milliseconds over a
/// few minutes). The tolerance stays below one second on purpose:
/// `check_interval_seconds` is whole seconds, so an interval that is not a
/// multiple of the sweep (31s, 46s) always falls at least a second away from
/// the tick before it and is never pulled onto it. Multiples of the sweep run
/// exactly on it; any other interval runs at the next tick after it, never an
/// earlier one.
const SCHEDULER_DUE_TOLERANCE_MS: i64 = 500;

// Above zero for clock drift, below the one-second granularity of
// `check_interval_seconds`: see the doc above.
const _: () = assert!(SCHEDULER_DUE_TOLERANCE_MS > 0 && SCHEDULER_DUE_TOLERANCE_MS < 1_000);

const MAX_RETRIES: u32 = 3;
const INITIAL_DELAY_MS: u64 = 100;
const MAX_DELAY_MS: u64 = 2000;

#[derive(Debug, thiserror::Error)]
enum ProbeSendError {
    #[error("request failed after {attempts} attempts: {source}")]
    Request {
        attempts: u32,
        #[source]
        source: reqwest::Error,
    },
    #[error("request timed out after {attempts} attempts")]
    Timeout { attempts: u32 },
}

fn authenticated_probe_request(
    client: &reqwest::Client,
    url: &str,
    key: Option<&str>,
) -> reqwest::RequestBuilder {
    let request = client.get(url);
    let Some((key, host)) = key.zip(
        reqwest::Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned)),
    ) else {
        return request;
    };
    request
        .header(
            temps_core::probe_auth::HEADER,
            temps_core::probe_auth::sign(key, &host, temps_core::probe_auth::now()),
        )
        .header("cache-control", "no-cache, no-store")
}

async fn send_with_timeout_retries(
    client: &reqwest::Client,
    url: &str,
    request_timeout: Duration,
    probe_key: Option<&str>,
) -> Result<(reqwest::Response, u32), ProbeSendError> {
    for attempt in 0..=MAX_RETRIES {
        if attempt > 0 {
            let delay = std::cmp::min(INITIAL_DELAY_MS * (2_u64.pow(attempt - 1)), MAX_DELAY_MS);
            sleep(Duration::from_millis(delay)).await;
        }

        match timeout(
            request_timeout,
            authenticated_probe_request(client, url, probe_key).send(),
        )
        .await
        {
            Ok(Ok(response)) => return Ok((response, attempt + 1)),
            Ok(Err(source)) if source.is_timeout() && attempt < MAX_RETRIES => continue,
            Ok(Err(source)) => {
                return Err(ProbeSendError::Request {
                    attempts: attempt + 1,
                    source,
                });
            }
            Err(_) if attempt < MAX_RETRIES => continue,
            Err(_) => {
                return Err(ProbeSendError::Timeout {
                    attempts: attempt + 1,
                });
            }
        }
    }

    Err(ProbeSendError::Timeout {
        attempts: MAX_RETRIES + 1,
    })
}

fn probe_url(
    public_url: &str,
    monitor_type: &str,
    check_path: Option<&str>,
) -> Result<String, StatusPageError> {
    let base = public_url.trim_end_matches('/');
    match check_path {
        Some(path) => {
            validate_check_path(path)?;
            if path == "/" {
                Ok(base.to_string())
            } else {
                Ok(format!("{base}{path}"))
            }
        }
        None if monitor_type == "health" => Ok(format!("{base}/health")),
        None => Ok(public_url.to_string()),
    }
}

/// Turn a proxy bind address into an address the console process can connect
/// to. Wildcard addresses describe where a listener binds, but are not valid
/// destinations, so retain the configured address family and use its loopback
/// address instead.
///
/// The same resolution decides which address the proxy sees the probe come
/// from (see [`temps_core::uptime_monitor_ip_access`]).
fn local_proxy_destination(listener: &str) -> Result<SocketAddr, StatusPageError> {
    local_probe_destination(listener).map_err(|error| {
        StatusPageError::InvalidRequest(format!(
            "Configured proxy listener '{listener}' is not a socket address: {error}"
        ))
    })
}

/// The URL a probe through the local proxy requests: `logical_url` on the
/// listener's port.
///
/// The client pins the hostname to the listener with `resolve`, but reqwest
/// dials the port written in the URL over the pinned one. A generated address
/// can carry a port the proxy does not listen on (it copies the port of the
/// console's external URL), and the probe would then dial a closed port on
/// loopback and report a running app as down. The hostname, and so the route
/// the proxy picks, is unchanged.
fn local_proxy_request_url(logical_url: &str, listener: &str) -> Result<String, StatusPageError> {
    let destination = local_proxy_destination(listener)?;
    let mut url = reqwest::Url::parse(logical_url).map_err(|error| {
        StatusPageError::InvalidRequest(format!(
            "Generated deployment URL '{logical_url}' is invalid: {error}"
        ))
    })?;
    url.set_port(Some(destination.port())).map_err(|()| {
        StatusPageError::InvalidRequest(format!(
            "Generated deployment URL '{logical_url}' cannot take the port of proxy listener '{listener}'"
        ))
    })?;
    Ok(url.into())
}

/// What a check can look up beyond the database. Each part is empty in a
/// binary without the plugin that provides it, and the check then behaves
/// as it did before that plugin existed.
#[derive(Clone, Default)]
pub(crate) struct ProbeLookups {
    /// ADR 068 D4: which address to probe.
    addresses: Option<Arc<dyn EnvironmentAddresses>>,
    /// Whether the project's own IP access policy refuses the monitor.
    ip_access: Option<Arc<dyn UptimeMonitorIpAccess>>,
    /// Roots the local HTTPS follow-up trusts besides the system's. Always
    /// empty outside tests, which serve it with a self-signed certificate.
    tls_roots: Vec<reqwest::Certificate>,
}

impl ProbeLookups {
    #[cfg(test)]
    fn with_addresses(addresses: Arc<dyn EnvironmentAddresses>) -> Self {
        Self {
            addresses: Some(addresses),
            ..Self::default()
        }
    }
}

/// The explanation for a 403 a managed probe got through the local proxy,
/// when the cause is the project's own IP access policy refusing the address
/// the probe connected from (`listener`'s). `None` when the policy lets that
/// address in, so the 403 came from the app (or from something this cannot
/// see), and when the policy cannot be read: the bare status is reported then.
async fn ip_access_refusal(
    ip_access: Option<&Arc<dyn UptimeMonitorIpAccess>>,
    monitor_id: i32,
    project_id: i32,
    environment_id: i32,
    listener: &str,
) -> Option<String> {
    let ip_access = ip_access?;
    let source = monitor_source_address(listener)?;
    match ip_access
        .monitor_block(project_id, environment_id, &[source])
        .await
    {
        Ok(block) => block.map(|block| block.message),
        Err(error) => {
            warn!(
                monitor_id,
                project_id,
                environment_id,
                %error,
                "Could not tell whether the IP access policy refused the monitor; reporting the bare status"
            );
            None
        }
    }
}

/// Build a client whose URL, Host header, and TLS identity remain the public
/// deployment hostname while the TCP connection is pinned to the local proxy.
/// Disabling inherited proxy settings is essential: otherwise HTTP_PROXY can
/// bypass the pinned resolver and send an internal availability probe outside
/// the installation.
fn local_proxy_client(
    logical_url: &str,
    listener: &str,
) -> Result<reqwest::Client, StatusPageError> {
    local_proxy_client_with_roots(logical_url, listener, &[])
}

fn local_proxy_client_with_roots(
    logical_url: &str,
    listener: &str,
    additional_roots: &[reqwest::Certificate],
) -> Result<reqwest::Client, StatusPageError> {
    let url = reqwest::Url::parse(logical_url).map_err(|error| {
        StatusPageError::InvalidRequest(format!(
            "Generated deployment URL '{logical_url}' is invalid: {error}"
        ))
    })?;
    let hostname = url.host_str().ok_or_else(|| {
        StatusPageError::InvalidRequest(format!(
            "Generated deployment URL '{logical_url}' has no hostname"
        ))
    })?;
    let destination = local_proxy_destination(listener)?;

    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("Temps-Status-Monitor/1.0")
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve(hostname, destination);
    for root in additional_roots {
        builder = builder.add_root_certificate(root.clone());
    }
    builder
        .build()
        .map_err(|source| StatusPageError::HttpClientBuild { source })
}

use super::outbound::{pinned_public_client, PublicProbeTarget};

/// A client for a probe of `url`, pinned to its validated public addresses
/// (see [`pinned_public_client`]).
async fn public_probe_target(url: &str) -> Result<PublicProbeTarget, StatusPageError> {
    pinned_public_client(url, Duration::from_secs(30), "Temps-Status-Monitor/1.0").await
}

/// The URL a managed monitor asks this machine's own proxy for: the
/// environment's generated host over plain HTTP, whatever scheme and port
/// `generated_url` gives visitors.
///
/// A managed monitor answers "does the app answer?", so nothing a visitor
/// needs to get in may decide it: not the console URL the generated address
/// copies its scheme and port from, not DNS, not a certificate, not a CDN.
/// Whether visitors can get in is reachability's question (ADR 064), shown
/// beside this one.
fn managed_probe_base(generated_url: &str) -> Result<String, StatusPageError> {
    let url = reqwest::Url::parse(generated_url).map_err(|error| {
        StatusPageError::InvalidRequest(format!(
            "Generated deployment URL '{generated_url}' is invalid: {error}"
        ))
    })?;
    let host = url.host_str().ok_or_else(|| {
        StatusPageError::InvalidRequest(format!(
            "Generated deployment URL '{generated_url}' has no hostname"
        ))
    })?;
    Ok(format!("http://{host}"))
}

/// Whether a managed monitor asks this machine's own proxy, which is the rule,
/// rather than the address visitors use.
///
/// The exception is an app whose containers run on a worker and that has a
/// public address (a custom domain, a tunnel host, or its generated host
/// when that one is reachable), or whose address could not be told just
/// now: a control plane that cannot route to that worker would call a
/// healthy app Down, so it keeps asking at the address as before.
/// (Without an address, the worker's own runtime health answers: ADR-096.)
fn managed_probes_locally(is_managed: bool, on_worker: bool, has_public_primary: bool) -> bool {
    is_managed && !(on_worker && has_public_primary)
}

/// The listener a probe through the local proxy uses when it is not a managed
/// one: the one its URL's scheme names. A managed probe never asks; it starts
/// at the HTTP listener.
fn local_listener_for_url<'a>(
    logical_url: &str,
    http_listener: &'a str,
    tls_listener: Option<&'a str>,
) -> Option<&'a str> {
    if logical_url.starts_with("https://") {
        tls_listener
    } else {
        Some(http_listener)
    }
}

const PROXY_HTTPS_REDIRECT_HEADER: &str = "x-temps-proxy-https-redirect";
const PROXY_PROBE_CAPABILITY_HEADER: &str = "x-temps-proxy-probe-capable";

/// Where a probe's answer came from, which decides what in it is evidence
/// of the gate (ADR 065 D10).
#[derive(Debug, Clone, Copy)]
enum ProbeOrigin<'a> {
    /// Through this server's own proxy, which drops `x-temps-gate` from
    /// every app response: the header can only be the gate's.
    LocalProxy,
    /// Straight to the public address. Anything may answer there, so the
    /// header proves nothing; only a redirect to the sign-in of the
    /// Cloudflare Access team the address is bound to counts.
    Direct { access_team: Option<&'a str> },
}

/// Whether the sign-in of a signed-in address answered (ADR 065 D10): the
/// address is up, but the app's own health is out of the monitor's sight.
///
/// Through the local proxy, only an answer that is the gate doing its job
/// counts: the Temps sign-in or a Cloudflare Access refusal at the origin.
/// `unavailable` means the gate itself cannot run, so the address is down,
/// and an unknown value is not trusted either.
fn sign_in_answered(
    origin: ProbeOrigin<'_>,
    status: u16,
    gate_header: Option<&str>,
    location: Option<&str>,
) -> bool {
    match origin {
        ProbeOrigin::LocalProxy => gate_header.is_some_and(|value| {
            value.eq_ignore_ascii_case(temps_core::gate::GATE_SIGN_IN)
                || value.eq_ignore_ascii_case(temps_core::gate::GATE_ACCESS)
        }),
        ProbeOrigin::Direct { access_team } => {
            matches!(status, 302 | 303)
                && access_team
                    .is_some_and(|team| temps_core::gate_access::is_team_sign_in(location, team))
        }
    }
}

/// [`sign_in_answered`] for an answer that came through this server's own proxy:
/// the first answer of a local probe, and the answer to its HTTPS follow-up,
/// where a Cloudflare Access refusal at the origin shows up when the address
/// forces HTTPS.
fn local_sign_in_answered(response: &reqwest::Response) -> bool {
    sign_in_answered(
        ProbeOrigin::LocalProxy,
        response.status().as_u16(),
        response
            .headers()
            .get(temps_core::gate::GATE_HEADER)
            .and_then(|value| value.to_str().ok()),
        response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok()),
    )
}

/// The team of the Cloudflare Access account the address a direct probe
/// asked for is bound to, looked up only when the answer redirects to some
/// Access sign-in: every other direct answer needs no lookup.
async fn direct_access_team(
    db: &DatabaseConnection,
    monitor_id: i32,
    url: &str,
    status: u16,
    location: Option<&str>,
) -> Option<String> {
    if !matches!(status, 302 | 303)
        || !location.is_some_and(|l| l.contains(temps_core::gate_access::TEAM_DOMAIN_SUFFIX))
    {
        return None;
    }
    let host = reqwest::Url::parse(url)
        .ok()?
        .host_str()?
        .to_ascii_lowercase();
    match access_team_of_host(db, &host).await {
        Ok(team) => team,
        Err(error) => {
            warn!(
                monitor_id,
                host = %host,
                %error,
                "Could not read the Cloudflare Access account of the probed address"
            );
            None
        }
    }
}

/// The team domain of the Cloudflare Access account `host` is bound to, when
/// it is a signed-in address behind Access.
async fn access_team_of_host(
    db: &DatabaseConnection,
    host: &str,
) -> Result<Option<String>, sea_orm::DbErr> {
    use temps_entities::audience::{GATE_CLOUDFLARE_ACCESS, SIGNED_IN};
    let custom = project_custom_domains::Entity::find()
        .filter(project_custom_domains::Column::Domain.eq(host))
        .filter(project_custom_domains::Column::Audience.eq(SIGNED_IN))
        .filter(project_custom_domains::Column::Gate.eq(GATE_CLOUDFLARE_ACCESS))
        .one(db)
        .await?
        .and_then(|d| d.gate_access_provider_id);
    let provider_id = match custom {
        Some(id) => Some(id),
        None => environment_domains::Entity::find()
            .filter(environment_domains::Column::Domain.eq(host))
            .filter(environment_domains::Column::Audience.eq(SIGNED_IN))
            .filter(environment_domains::Column::Gate.eq(GATE_CLOUDFLARE_ACCESS))
            .one(db)
            .await?
            .and_then(|d| d.gate_access_provider_id),
    };
    let Some(provider_id) = provider_id else {
        return Ok(None);
    };
    Ok(cloudflare_access_providers::Entity::find_by_id(provider_id)
        .one(db)
        .await?
        .map(|p| p.team_domain))
}

fn proxy_supports_probe_markers(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(PROXY_PROBE_CAPABILITY_HEADER)
        .and_then(|value| value.to_str().ok())
        == Some("1")
}

/// Whether the proxy says that nothing runs behind the gate that answered.
fn says_no_backend(response: &reqwest::Response) -> bool {
    response_source(response).and_then(ResponseSource::parse) == Some(ResponseSource::NoBackend)
}

/// Whether a direct answer could be Temps' own password page or sign-in. A
/// guess that only decides whether to ask the proxy: its word is what counts.
fn may_be_a_gate(environment: &environments::Model, response: &reqwest::Response) -> bool {
    let has_password_page = environment
        .deployment_config
        .as_ref()
        .and_then(|config| config.security.as_ref())
        .and_then(|security| security.password_protection.as_ref())
        .is_some_and(|password| password.enabled);
    has_password_page
        || (response.status().is_redirection()
            && response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|location| location.contains(SIGN_IN_PAGE_PATH)))
}

/// Whether a direct answer must be confirmed not to be Temps': an error status,
/// or what may be Temps' own sign-in or password page, says something about the
/// application only then. Whether the list accepts it changes nothing, since a
/// refusal by Temps is no failure either. A 5xx that is not accepted is an
/// outage whoever answered.
fn needs_confirmation(code: u16, is_accepted: bool, may_be_a_gate: bool) -> bool {
    match code {
        0..=399 => may_be_a_gate,
        400..=499 => true,
        _ => is_accepted,
    }
}

/// The console page the proxy sends a visitor to for an environment that
/// requires a sign-in (`login_redirect_url` in `temps-proxy`).
const SIGN_IN_PAGE_PATH: &str = "/ingress/login?";

/// Why the application of `probe`'s deployment is down, when the runtime
/// probes of every one of its containers say so and say it now. An answer with
/// an unexpected status is not such a case: that application is alive.
async fn runtime_outage(
    db: &DatabaseConnection,
    probe: &MonitorProbeSnapshot,
) -> Option<&'static str> {
    let statement = Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        r#"
        SELECT MIN(a.reason) AS reason
        FROM runtime_health_revisions r
        JOIN runtime_health_environments h ON h.environment_id = r.environment_id
            AND h.enabled AND NOT h.paused
        JOIN environments e ON e.id = r.environment_id AND NOT e.sleeping
        JOIN deployment_containers c ON c.deployment_id = r.deployment_id
            AND c.deleted_at IS NULL
        LEFT JOIN runtime_health_assignments a ON a.container_record_id = c.id
            AND a.revision_id = r.id AND a.retired_at IS NULL
            AND a.node_id IS NOT DISTINCT FROM c.node_id
            AND a.valid_until > NOW() AND a.lease_until > NOW()
        WHERE r.deployment_id = $1
        HAVING COUNT(*) > 0 AND COUNT(*) = COUNT(*) FILTER (
            WHERE a.state = 'unhealthy'
              AND a.reason IN ('not_running', 'connection_failed', 'probe_timeout'))
        "#,
        [probe.deployment_id.into()],
    );
    match db.query_one(statement).await {
        Ok(row) => match row?.try_get::<String>("", "reason").ok()?.as_str() {
            "not_running" => Some("its container is not running"),
            "connection_failed" => Some("its container refuses connections on its port"),
            _ => Some("its container does not answer its health check in time"),
        },
        Err(error) => {
            warn!(
                monitor_id = probe.monitor_id,
                deployment_id = probe.deployment_id,
                %error,
                "Could not read the runtime health of the application behind a sign-in or \
                 password page"
            );
            None
        }
    }
}

/// Who the proxy says answered, on an answer to a signed probe.
fn response_source(response: &reqwest::Response) -> Option<&str> {
    response
        .headers()
        .get(temps_core::probe_auth::RESPONSE_SOURCE_HEADER)
        // Present but unreadable is not "no marker".
        .map(|value| value.to_str().unwrap_or_default())
}

/// Ask a public address once more, signed, whether Temps itself answered it.
///
/// Anything may be in front of a public address, so only "Temps answered"
/// can be learned here, never "the application did": an address that does
/// not lead to this installation's proxy, or a request that fails, leaves
/// the answer as it was. The credential proves nothing but the right to this
/// marker, is bound to the host and expires in seconds.
async fn confirm_direct_answer(client: &reqwest::Client, url: &str, key: &str) -> Answerer {
    let answer = timeout(
        Duration::from_secs(10),
        authenticated_probe_request(client, url, Some(key)).send(),
    )
    .await;
    let source = match &answer {
        Ok(Ok(response)) => response_source(response),
        Ok(Err(_)) | Err(_) => None,
    };
    match source.map(|source| Answerer::of_local_probe(Some(source), true)) {
        Some(Answerer::Temps(source)) => Answerer::Temps(source),
        _ => Answerer::Unproven,
    }
}

fn same_host_https_redirect(requested_url: &str, response: &reqwest::Response) -> Option<String> {
    if !response.status().is_redirection() {
        return None;
    }
    let requested = reqwest::Url::parse(requested_url).ok()?;
    if requested.scheme() != "http" {
        return None;
    }
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)?
        .to_str()
        .ok()?;
    let target = requested.join(location).ok()?;
    (target.scheme() == "https"
        && target.host_str() == requested.host_str()
        && target.port_or_known_default() == Some(443))
    .then(|| target.to_string())
}

fn proxy_https_redirect(requested_url: &str, response: &reqwest::Response) -> Option<String> {
    (response
        .headers()
        .get(PROXY_HTTPS_REDIRECT_HEADER)
        .and_then(|value| value.to_str().ok())
        == Some("1"))
    .then(|| same_host_https_redirect(requested_url, response))
    .flatten()
}

fn local_https_follow_up_url(
    requested_url: &str,
    response: &reqwest::Response,
) -> Option<(String, bool)> {
    proxy_https_redirect(requested_url, response)
        .map(|url| (url, false))
        .or_else(|| {
            (!proxy_supports_probe_markers(response))
                .then(|| same_host_https_redirect(requested_url, response))
                .flatten()
                .map(|url| (url, true))
        })
}

fn https_follow_up_failure_status(legacy_ambiguous_redirect: bool) -> &'static str {
    if legacy_ambiguous_redirect {
        UNVERIFIED_STATUS
    } else {
        "major_outage"
    }
}

/// What one check of an environment monitor found, as it is recorded.
#[derive(Debug, Clone)]
struct CheckOutcome {
    status: String,
    response_time_ms: Option<i32>,
    message: Option<String>,
    /// The application's own status code, when it was the one to answer.
    http_status: Option<u16>,
}

impl CheckOutcome {
    fn new(status: &str, response_time_ms: Option<i32>, message: Option<String>) -> Self {
        Self {
            status: status.to_string(),
            response_time_ms,
            message,
            http_status: None,
        }
    }

    /// Temps could not check the application, so this is neither up nor down:
    /// it counts in no uptime figure and opens or closes no incident.
    fn unverified(reason: String) -> Self {
        Self::new(UNVERIFIED_STATUS, None, Some(reason))
    }
}

#[derive(Clone)]
struct MonitorProbeSnapshot {
    monitor_id: i32,
    deployment_id: i32,
    monitor_updated_at: temps_core::UtcDateTime,
    /// What the probe checked, saved with its result.
    checked_subject: i64,
}

/// Service for performing health checks on monitored environments
/// Monitors whose most recent recorded check was not `operational`, keyed by
/// monitor ID.
///
/// The monitored application is the user's workload: it being down is the
/// outcome the monitor exists to record (in `status_checks`, outages and
/// notifications), not a Temps fault. The server log gets one WARN when a
/// monitor starts failing, an hourly reminder while it stays down, and an
/// INFO when it recovers — not a line on every check of every down monitor.
///
/// Process-wide because probes run in detached tasks that do not carry the
/// service instance. Only failing monitors are stored, so it is bounded by
/// the number of monitors.
pub(super) fn clear_monitor_log_state(monitor_id: i32) {
    MONITOR_DOWN.record_success(&monitor_id);
    MONITOR_UNVERIFIED.record_success(&monitor_id);
    MONITOR_CHECK_ERRORS.record_success(&monitor_id);
}

static MONITOR_DOWN: LazyLock<KeyedFailureLatch<i32>> = LazyLock::new(KeyedFailureLatch::default);

/// Monitors whose latest check could not verify the application.
static MONITOR_UNVERIFIED: LazyLock<KeyedFailureLatch<i32>> =
    LazyLock::new(KeyedFailureLatch::default);

/// Monitors whose check could not run at all (see [`report_check_error`]).
static MONITOR_CHECK_ERRORS: LazyLock<KeyedFailureLatch<i32>> =
    LazyLock::new(KeyedFailureLatch::default);

/// Whole-sweep failures (the due-monitor query itself failed).
static SWEEP_FAILURES: temps_core::log_transitions::FailureLatch =
    temps_core::log_transitions::FailureLatch::new(
        temps_core::log_transitions::DEFAULT_REMINDER_INTERVAL,
    );

/// Record the outcome of a persisted check for the server log.
fn report_check_outcome(
    latch: &KeyedFailureLatch<i32>,
    monitor_id: i32,
    status: &str,
    error_message: Option<&str>,
) -> Option<FailureLog> {
    if status == NO_ADDRESS_STATUS {
        // Nothing was probed (ADR 068 D4): neither a failure nor a recovery.
        return None;
    }
    if status == UNVERIFIED_STATUS {
        // Neither here: it says nothing about the application.
        if MONITOR_UNVERIFIED
            .record_failure_bounded(monitor_id, 4096)
            .should_log()
        {
            warn!(
                monitor_id,
                reason = error_message.unwrap_or("none"),
                "Monitor check could not verify the monitored application"
            );
        }
        return None;
    }
    MONITOR_UNVERIFIED.record_success(&monitor_id);
    if status == "operational" {
        if let Some(failures) = latch.record_success(&monitor_id) {
            info!(
                monitor_id,
                previous_failed_checks = failures,
                "Monitor is operational again"
            );
        }
        return None;
    }
    let outcome = latch.record_failure_bounded(monitor_id, 4096);
    let error_message = error_message.unwrap_or("none");
    match outcome {
        FailureLog::Started => warn!(
            monitor_id,
            status,
            error_message,
            "Monitor check is failing; the monitored application is not healthy"
        ),
        FailureLog::Reminder { consecutive } => warn!(
            monitor_id,
            status,
            error_message,
            consecutive_failed_checks = consecutive,
            "Monitor is still failing"
        ),
        FailureLog::Suppressed { consecutive } => debug!(
            monitor_id,
            status,
            error_message,
            consecutive_failed_checks = consecutive,
            "Monitor check is still failing"
        ),
    }
    Some(outcome)
}

/// Log a check that could not run. A monitor without an environment, or
/// whose environment is gone, is a configuration state of that monitor
/// (WARN); anything else is a Temps fault (ERROR). Either way it is logged
/// once per monitor until a check runs again, not on every interval.
fn report_check_error(
    latch: &KeyedFailureLatch<i32>,
    monitor_id: i32,
    error: &StatusPageError,
) -> FailureLog {
    let outcome = latch.record_failure_bounded(monitor_id, 4096);
    let is_configuration = matches!(
        error,
        StatusPageError::NotFound | StatusPageError::InvalidRequest(_)
    );
    match (outcome.should_log(), is_configuration) {
        (true, true) => warn!(
            monitor_id,
            consecutive_failures = outcome.consecutive(),
            "Monitor cannot be checked: {}",
            error
        ),
        (true, false) => error!(
            monitor_id,
            consecutive_failures = outcome.consecutive(),
            "Health check failed: {:?}",
            error
        ),
        (false, _) => debug!(
            monitor_id,
            consecutive_failures = outcome.consecutive(),
            "Health check failed: {:?}",
            error
        ),
    }
    outcome
}

/// Target checks for tests: a fixed key and the network prober.
#[cfg(test)]
pub(crate) fn test_target_checks() -> Arc<TargetChecks> {
    Arc::new(TargetChecks::new(
        Arc::new(temps_core::EncryptionService::new_from_password(
            "health-check-tests",
        )),
        Arc::new(super::checks::NetworkProber),
        Arc::new(super::checks::NoNodeLocations),
    ))
}

pub struct HealthCheckService {
    db: Arc<DatabaseConnection>,
    http_client: reqwest::Client,
    config_service: Arc<ConfigService>,
    job_queue: Arc<dyn JobQueue>,
    /// ADR 068 D4: which address to probe, if any. Empty without the
    /// ingress plugin, where every monitor probes as before.
    environment_addresses: Option<Arc<EnvironmentAddressSlot>>,
    /// Explains a managed check the project's own IP access policy refuses.
    /// Filled by the proxy plugin; empty without it.
    monitor_ip_access: Option<Arc<UptimeMonitorIpAccessSlot>>,
    /// Probes of monitors for targets outside Temps (ADR 108 D3, D4).
    target_checks: Arc<TargetChecks>,
}

/// What a monitor records when its environment has no address anyone can
/// reach (ADR 068 D4): it does not probe, and it is never `down`.
pub const NO_ADDRESS_STATUS: &str = temps_core::environment_address::NO_ADDRESS_CHECK_STATUS;
pub const NO_ADDRESS_MESSAGE: &str = "Nothing to check: nobody can reach this environment yet";

/// The URL a monitor probes for the environment's primary address, and
/// whether it is a public address to dial (not the local proxy). `None`
/// keeps today's URL: the generated host, a private address, or no answer.
fn primary_probe_url(address: Option<&EnvironmentAddress>) -> Option<String> {
    let primary = address?.primary.as_ref()?;
    match primary.kind {
        AddressKind::CustomDomain | AddressKind::TunnelHost => Some(https_url(&primary.address)),
        AddressKind::Generated | AddressKind::Private => None,
    }
}

/// Whether the primary address is one the public opens: a custom domain, a
/// tunnel host, or the generated host when that is the reachable one. An
/// address only a private network can open is not.
fn has_public_primary(address: Option<&EnvironmentAddress>) -> bool {
    address
        .and_then(|address| address.primary.as_ref())
        .is_some_and(|primary| primary.kind != AddressKind::Private)
}

/// Why the URL a monitor probes could not be told. Formatted only where the
/// check is recorded and logged.
#[derive(Debug, thiserror::Error)]
enum ProbeUrlError {
    #[error("{0:?}")]
    Config(temps_config::ConfigServiceError),
    #[error(transparent)]
    Probe(#[from] StatusPageError),
}

/// Only a settled absence of ingress permits substituting runtime health.
/// A broken configured route or an unavailable reachability provider keeps
/// the external check authoritative. Local installations keep proxy checks.
fn use_worker_health(no_address: bool, has_worker: bool) -> bool {
    no_address && has_worker
}

impl HealthCheckService {
    /// Create a new HealthCheckService with mandatory ConfigService and JobQueue
    pub fn new(
        db: Arc<DatabaseConnection>,
        config_service: Arc<ConfigService>,
        job_queue: Arc<dyn JobQueue>,
        target_checks: Arc<TargetChecks>,
    ) -> Result<Self, StatusPageError> {
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent("Temps-Status-Monitor/1.0")
            // The application controls redirect targets. Following them would
            // turn periodic monitoring into a blind SSRF primitive against
            // loopback/private/link-local services, and would also prevent us
            // from classifying the original 3xx as a healthy app response.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|source| StatusPageError::HttpClientBuild { source })?;

        Ok(Self {
            db,
            http_client,
            config_service,
            job_queue,
            environment_addresses: None,
            monitor_ip_access: None,
            target_checks,
        })
    }

    /// Probe each environment's primary address (ADR 068 D4).
    pub fn with_environment_addresses(mut self, slot: Arc<EnvironmentAddressSlot>) -> Self {
        self.environment_addresses = Some(slot);
        self
    }

    /// Explain checks the project's own IP access policy refuses.
    pub fn with_monitor_ip_access(mut self, slot: Arc<UptimeMonitorIpAccessSlot>) -> Self {
        self.monitor_ip_access = Some(slot);
        self
    }

    fn lookups(&self) -> ProbeLookups {
        ProbeLookups {
            addresses: self.environment_addresses.as_ref().and_then(|s| s.get()),
            ip_access: self.monitor_ip_access.as_ref().and_then(|s| s.get()),
            tls_roots: Vec::new(),
        }
    }

    /// Resolve a monitor's configured interval into the value the scheduler
    /// actually uses.
    ///
    /// Shares [`normalize_check_interval_seconds`] with the write boundary in
    /// `MonitorService::create_monitor`, so a stored row and the scheduler can
    /// never disagree about what "every N seconds" means. This remains a
    /// second line of defence for rows written before that validation existed
    /// (or by a migration/import).
    fn effective_check_interval_secs(check_interval_seconds: i32) -> i64 {
        i64::from(normalize_check_interval_seconds(check_interval_seconds))
    }

    /// Select the active monitors that are due at `now`.
    ///
    /// `next_check_at IS NULL` means the monitor has never been scheduled
    /// (rows predating the due column, or freshly created ones), so it is
    /// treated as due — nothing needs a backfill to start being checked.
    fn due_monitors_query(now: temps_core::UtcDateTime) -> Select<status_monitors::Entity> {
        status_monitors::Entity::find()
            .filter(status_monitors::Column::IsActive.eq(true))
            .filter(
                Condition::any()
                    .add(status_monitors::Column::NextCheckAt.is_null())
                    .add(status_monitors::Column::NextCheckAt.lte(Self::due_cutoff(now))),
            )
    }

    /// The newest `next_check_at` a sweep at `now` still counts as due.
    ///
    /// See [`SCHEDULER_DUE_TOLERANCE_MS`]: it absorbs clock drift between a
    /// sweep's instant and the stamps earlier sweeps wrote, nothing more.
    fn due_cutoff(now: temps_core::UtcDateTime) -> temps_core::UtcDateTime {
        now + chrono::Duration::milliseconds(SCHEDULER_DUE_TOLERANCE_MS)
    }

    /// Stamp the monitor's next due time unconditionally.
    ///
    /// Used by the paths that probe a single known monitor outside the sweep
    /// (`check_monitors_for_environment`, the `MonitorCreated` reaction):
    /// there is no competing claimant there, but the probe still consumes the
    /// monitor's slot and must push the due time out.
    ///
    /// Deliberately written through `update_many` + `col_expr` rather than an
    /// `ActiveModel` save: `ActiveModelBehavior::before_save` bumps
    /// `updated_at`, and `persist_check_if_current` uses `updated_at` as the
    /// monitor's concurrency token. Saving an ActiveModel here would make
    /// every check invalidate its own result.
    ///
    /// Called *before* the probe runs so that a probe which panics, times out
    /// or exits early (paused deployment, missing environment) still yields
    /// the slot instead of being re-selected by the very next sweep.
    async fn schedule_next_check(db: &DatabaseConnection, monitor: &status_monitors::Model) {
        let interval = Self::effective_check_interval_secs(monitor.check_interval_seconds);
        let next_check_at = Utc::now() + chrono::Duration::seconds(interval);

        if let Err(error) = status_monitors::Entity::update_many()
            .col_expr(
                status_monitors::Column::NextCheckAt,
                Expr::value(next_check_at),
            )
            .filter(status_monitors::Column::Id.eq(monitor.id))
            .exec(db)
            .await
        {
            // Non-fatal: the monitor stays due and is retried next sweep.
            warn!(
                monitor_id = monitor.id,
                interval_secs = interval,
                error = %error,
                "Failed to stamp next_check_at for monitor; it will be re-selected next sweep"
            );
        }
    }

    /// Atomically claim a due monitor's slot.
    ///
    /// The sweep runs every [`SCHEDULER_SWEEP_INTERVAL`] and each cycle is
    /// spawned without awaiting the previous one, so two sweeps can overlap
    /// whenever a cycle takes longer than the sweep interval (easy: probes are
    /// bounded to 10 at a time and each can take up to 4 HTTP attempts with
    /// backoff). Stamping inside the probe therefore left the un-dispatched
    /// tail of a large due set unstamped and the next sweep probed it again.
    ///
    /// The fix is a compare-and-swap: the `UPDATE` carries the exact
    /// `next_check_at` value this sweep observed as a predicate, so the first
    /// sweep to reach a row wins (`rows_affected == 1`) and every other
    /// claimant sees `rows_affected == 0` and skips the monitor. Claiming
    /// happens for the whole selected set **before** any probe is dispatched,
    /// which is what makes the window airtight rather than merely smaller.
    ///
    /// Same `update_many` + `col_expr` shape as `schedule_next_check`, and for
    /// the same reason: `updated_at` is the OCC token `persist_check_if_current`
    /// reads, so an `ActiveModel` save here would invalidate every probe.
    ///
    /// `sweep_now` is the instant the sweep's due query used, **not** a fresh
    /// clock reading: the next due time has to be measured from the moment
    /// the monitor was observed to be due, or the claim loop's own cost (one
    /// `UPDATE` per due row, sequentially) is added to every interval and the
    /// monitor slips a whole sweep. See [`SCHEDULER_DUE_TOLERANCE_MS`].
    ///
    /// Returns `true` when this caller owns the probe for this slot.
    async fn claim_due_monitor(
        db: &DatabaseConnection,
        monitor: &status_monitors::Model,
        sweep_now: temps_core::UtcDateTime,
    ) -> bool {
        let interval = Self::effective_check_interval_secs(monitor.check_interval_seconds);
        let next_check_at = sweep_now + chrono::Duration::seconds(interval);

        // CAS predicate on the observed value. NULL needs its own arm because
        // `= NULL` is never true in SQL.
        let observed = match monitor.next_check_at {
            Some(observed) => status_monitors::Column::NextCheckAt.eq(observed),
            None => status_monitors::Column::NextCheckAt.is_null(),
        };

        match status_monitors::Entity::update_many()
            .col_expr(
                status_monitors::Column::NextCheckAt,
                Expr::value(next_check_at),
            )
            .filter(status_monitors::Column::Id.eq(monitor.id))
            // The due time is computed from the interval this sweep read. An
            // interval change in between clears `next_check_at`, which can
            // still match an observed NULL, so the interval is part of the
            // compare-and-swap too: on a mismatch the row stays due and the
            // next sweep claims it with the current interval.
            .filter(
                status_monitors::Column::CheckIntervalSeconds.eq(monitor.check_interval_seconds),
            )
            // `updated_at` too: an edit that is undone before the claim (an
            // interval changed and changed back) restores the interval and the
            // NULL due time, but not `updated_at`. The result writers compare
            // `updated_at` with this snapshot and would discard the probe, so
            // a claim on it would only push the next check a whole interval
            // out. On a mismatch the row stays due for the next sweep.
            .filter(status_monitors::Column::UpdatedAt.eq(monitor.updated_at))
            .filter(observed)
            .exec(db)
            .await
        {
            Ok(result) if result.rows_affected == 1 => true,
            Ok(_) => {
                debug!(
                    monitor_id = monitor.id,
                    "Monitor already claimed by an overlapping sweep; skipping"
                );
                false
            }
            Err(error) => {
                // Non-fatal: the monitor stays due and is retried next sweep.
                // Not probing is the safe choice — probing without a stamp is
                // exactly the duplicate-probe bug this guards against.
                warn!(
                    monitor_id = monitor.id,
                    interval_secs = interval,
                    error = %error,
                    "Failed to claim monitor slot; it will be re-selected next sweep"
                );
                false
            }
        }
    }

    /// Run health checks for every monitor that is due now.
    ///
    /// The scheduler calls [`run_checks_due_at`](Self::run_checks_due_at)
    /// with its tick's scheduled time instead; this is for one-off sweeps.
    pub async fn run_all_checks(&self) -> Result<(), StatusPageError> {
        self.run_checks_due_at(Utc::now()).await
    }

    /// The wall-clock time `tick` was scheduled for.
    ///
    /// `tokio::time::Interval::tick` returns the instant the tick was due,
    /// on a fixed grid, however late the task got to run. Measuring every
    /// sweep from that grid rather than from whenever it started keeps the
    /// stamps it writes aligned with later ticks, so start-up jitter (or a
    /// busy host) cannot push a monitor a whole sweep late. See
    /// [`SCHEDULER_DUE_TOLERANCE_MS`].
    fn scheduled_wall_time(tick: tokio::time::Instant) -> temps_core::UtcDateTime {
        let late_by = tokio::time::Instant::now().saturating_duration_since(tick);
        Utc::now() - chrono::Duration::from_std(late_by).unwrap_or_default()
    }

    /// Run health checks for every monitor due at `sweep_now`.
    ///
    /// `sweep_now` is the one instant the whole sweep uses: the due query and
    /// every claim it makes must agree on it, otherwise each claim stamps the
    /// time its own `UPDATE` ran and the monitor drifts a sweep later on every
    /// cycle (see [`SCHEDULER_DUE_TOLERANCE_MS`]).
    pub(crate) async fn run_checks_due_at(
        &self,
        sweep_now: temps_core::UtcDateTime,
    ) -> Result<(), StatusPageError> {
        debug!("Starting health check cycle");

        // Single query: join monitors with environments to skip on-demand ones.
        // Health checks go through the proxy, which resets the idle timer and
        // would prevent scale-to-zero from ever triggering.
        let monitors_with_envs = Self::due_monitors_query(sweep_now)
            .find_also_related(environments::Entity)
            .all(self.db.as_ref())
            .await?;

        let total_monitors = monitors_with_envs.len();
        debug!("Found {} due monitors to check", total_monitors);

        // Claim every selected row *before* dispatching any probe.
        //
        // On-demand environments are claimed too even though they are never
        // probed (a health check through the proxy resets the idle timer and
        // would defeat scale-to-zero). Filtering them out without stamping
        // left them permanently due, so the sweep re-fetched the entire
        // on-demand set four times a minute — the exact full-scan cost this
        // change exists to remove. Stamping them costs one write per interval
        // and keeps them out of the next sweep's result set.
        let mut claimed_with_envs = Vec::with_capacity(monitors_with_envs.len());
        for (monitor, env) in monitors_with_envs {
            if Self::claim_due_monitor(self.db.as_ref(), &monitor, sweep_now).await {
                claimed_with_envs.push((monitor, env));
            }
        }

        let claimed_monitors = claimed_with_envs.len();
        let filtered_monitors: Vec<_> = Self::filter_on_demand_monitors(claimed_with_envs);

        debug!(
            "Running checks for {} monitors ({} skipped as on-demand, {} claimed by another sweep)",
            filtered_monitors.len(),
            claimed_monitors - filtered_monitors.len(),
            total_monitors - claimed_monitors
        );

        // Run checks concurrently with a limit
        let semaphore = Arc::new(tokio::sync::Semaphore::new(10)); // Limit concurrent checks
        let mut tasks = Vec::new();

        for monitor in filtered_monitors {
            let db = self.db.clone();
            let config_service = self.config_service.clone();
            let job_queue = self.job_queue.clone();
            let lookups = self.lookups();
            let target_checks = self.target_checks.clone();
            let permit = match semaphore.clone().acquire_owned().await {
                Ok(permit) => permit,
                Err(error) => {
                    error!(
                        ?error,
                        "Health-check concurrency limiter closed unexpectedly"
                    );
                    break;
                }
            };

            let monitor_id = monitor.id;
            let task = tokio::spawn(async move {
                let _permit = permit; // Hold permit until task completes
                match Self::check_any(
                    db,
                    config_service,
                    monitor,
                    job_queue,
                    lookups,
                    target_checks,
                )
                .await
                {
                    Ok(()) => {
                        if MONITOR_CHECK_ERRORS.record_success(&monitor_id).is_some() {
                            info!(monitor_id, "Monitor can be checked again");
                        }
                    }
                    Err(e) => {
                        report_check_error(&MONITOR_CHECK_ERRORS, monitor_id, &e);
                    }
                }
            });

            tasks.push(task);
        }

        // Wait for all checks to complete
        for task in tasks {
            if let Err(e) = task.await {
                error!("Task failed: {:?}", e);
            }
        }

        debug!("Health check cycle completed");
        Ok(())
    }

    /// Recompute all active monitors for one deployed environment.
    ///
    /// Deployment success calls this after updating the monitor's health path,
    /// avoiding up to a minute of stale Down/Unknown state while preserving the
    /// periodic scheduler's scale-to-zero exclusion for on-demand environments.
    pub async fn check_monitors_for_environment(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<usize, StatusPageError> {
        let monitors_with_envs = status_monitors::Entity::find()
            .filter(status_monitors::Column::ProjectId.eq(project_id))
            .filter(status_monitors::Column::EnvironmentId.eq(Some(environment_id)))
            .filter(status_monitors::Column::IsActive.eq(true))
            .find_also_related(environments::Entity)
            .all(self.db.as_ref())
            .await?;
        let monitors = Self::filter_on_demand_monitors(monitors_with_envs);
        let monitor_count = monitors.len();

        for monitor in monitors {
            // Out-of-band probe: no sweep is racing for this row, but the
            // probe still consumes the monitor's slot, so push the due time
            // out before running it.
            Self::schedule_next_check(self.db.as_ref(), &monitor).await;
            Self::check_monitor_with(
                self.db.clone(),
                self.config_service.clone(),
                monitor,
                self.job_queue.clone(),
                self.lookups(),
            )
            .await?;
        }

        Ok(monitor_count)
    }

    /// Check `monitor`, whichever kind it is.
    async fn check_any(
        db: Arc<DatabaseConnection>,
        config_service: Arc<ConfigService>,
        monitor: status_monitors::Model,
        job_queue: Arc<dyn JobQueue>,
        lookups: ProbeLookups,
        target_checks: Arc<TargetChecks>,
    ) -> Result<(), StatusPageError> {
        if MonitorCheckKind::from_stored(&monitor.check_kind) == MonitorCheckKind::Environment {
            return Self::check_monitor_with(db, config_service, monitor, job_queue, lookups).await;
        }
        Self::check_target_monitor(&db, &monitor, &job_queue, &target_checks).await
    }

    /// Probe a monitor for a target outside Temps and record the outcome,
    /// unless the monitor changed, was paused or deleted meanwhile.
    async fn check_target_monitor(
        db: &Arc<DatabaseConnection>,
        monitor: &status_monitors::Model,
        job_queue: &Arc<dyn JobQueue>,
        target_checks: &TargetChecks,
    ) -> Result<(), StatusPageError> {
        let super::checks::CheckResult { outcome, locations } = target_checks.run(monitor).await?;
        let status = outcome.status.stored().to_string();
        let check = status_checks::ActiveModel {
            monitor_id: Set(monitor.id),
            status: Set(status.clone()),
            response_time_ms: Set(outcome.response_time_ms),
            checked_at: Set(Utc::now()),
            error_message: Set(outcome.message.clone()),
            checked_subject: Set(Some(monitor.checked_subject())),
            ..Default::default()
        };
        let txn = db.begin().await?;
        let current = status_monitors::Entity::find_by_id(monitor.id)
            .lock_exclusive()
            .one(&txn)
            .await?;
        if current.is_none_or(|row| !row.is_active || row.updated_at != monitor.updated_at) {
            debug!(
                monitor_id = monitor.id,
                "Discarded a target check: the monitor changed while it ran"
            );
            return Ok(());
        }
        let saved = check.insert(&txn).await?;
        if let Some(locations) = locations {
            let json = serde_json::to_value(&locations).map_err(|error| {
                StatusPageError::InvalidRequest(format!(
                    "location results of monitor {} could not be encoded: {error}",
                    monitor.id
                ))
            })?;
            // Not through the active model: that would move `updated_at`,
            // which tells the scheduler the monitor was edited.
            status_monitors::Entity::update_many()
                .col_expr(status_monitors::Column::LocationResults, Expr::value(json))
                .filter(status_monitors::Column::Id.eq(monitor.id))
                .exec(&txn)
                .await?;
        }
        txn.commit().await?;
        report_check_outcome(
            &MONITOR_DOWN,
            monitor.id,
            &status,
            outcome.message.as_deref(),
        );
        let job = Job::StatusCheckCompleted(StatusCheckCompletedJob {
            monitor_id: monitor.id,
            status,
            error_message: outcome.message,
            check: Some(SavedStatusCheck {
                id: saved.id,
                checked_at: saved.checked_at,
            }),
        });
        if let Err(e) = job_queue.send(job).await {
            error!(
                "Failed to emit StatusCheckCompleted job for monitor {}: {:?}",
                monitor.id, e
            );
        }
        Ok(())
    }

    /// Check a single monitor, without knowing environment addresses.
    #[cfg(test)]
    async fn check_monitor(
        db: Arc<DatabaseConnection>,
        config_service: Arc<ConfigService>,
        monitor: status_monitors::Model,
        job_queue: Arc<dyn JobQueue>,
    ) -> Result<(), StatusPageError> {
        Self::check_monitor_with(
            db,
            config_service,
            monitor,
            job_queue,
            ProbeLookups::default(),
        )
        .await
    }

    /// Check a single monitor
    async fn check_monitor_with(
        db: Arc<DatabaseConnection>,
        config_service: Arc<ConfigService>,
        monitor: status_monitors::Model,
        job_queue: Arc<dyn JobQueue>,
        lookups: ProbeLookups,
    ) -> Result<(), StatusPageError> {
        let ProbeLookups {
            addresses,
            ip_access,
            tls_roots,
        } = lookups;
        // NOTE: the monitor's slot is claimed by the *caller*, before this is
        // dispatched — `run_all_checks` via `claim_due_monitor` (a CAS that
        // also decides who probes), the single-monitor paths via
        // `schedule_next_check`. Stamping here instead would have to happen
        // after the probe was already in flight, which is what allowed two
        // overlapping sweeps to probe the same monitor.
        //
        // The stamp is unconditional on the caller side so that every early
        // return below (no environment, no current deployment, paused
        // deployment) still yields the slot instead of leaving `next_check_at`
        // in the past and being re-selected on every single sweep.

        // Check if environment_id is set
        // Logged (once per monitor) by the caller.
        let env_id = monitor.environment_id.ok_or_else(|| {
            StatusPageError::InvalidRequest(format!("monitor {} has no environment_id", monitor.id))
        })?;

        debug!("Checking monitor {} for environment {}", monitor.id, env_id);

        // Get the environment to find its deployment URL
        let environment = environments::Entity::find_by_id(env_id)
            .one(db.as_ref())
            .await?
            .ok_or_else(|| StatusPageError::NotFound)?;
        let Some(current_deployment_id) = environment.current_deployment_id else {
            // A never-deployed environment is a normal state, and this runs on
            // every sweep for each of its monitors.
            debug!(
                "Skipping monitor {}: environment {} has no current deployment",
                monitor.id, env_id
            );
            return Ok(());
        };

        // Skip monitors whose deployment was intentionally paused by the
        // user. This is a live read (not a value cached earlier in the
        // caller) so it also covers the immediate check fired right after a
        // monitor is created, and it can't be stale relative to
        // `pause_deployment`, which persists `state = "paused"` before it
        // stops any containers. This is only the cheap early exit — it
        // avoids the HTTP round trip in the common case, but a pause can
        // still land *during* the request below (which may take several
        // seconds across retries), so `record_check` re-checks live again
        // right before persisting any outcome.
        let deployment = deployments::Entity::find_by_id(current_deployment_id)
            .one(db.as_ref())
            .await?;
        let Some(deployment) = deployment else {
            return Ok(());
        };
        if deployment.state == "paused" {
            debug!(
                "Skipping monitor {} for paused deployment {}",
                monitor.id, current_deployment_id
            );
            return Ok(());
        }
        let probe = MonitorProbeSnapshot {
            monitor_id: monitor.id,
            deployment_id: current_deployment_id,
            monitor_updated_at: monitor.updated_at,
            checked_subject: monitor.checked_subject(),
        };

        // ADR-096: without configured ingress, remote workloads use their
        // existing worker runtime observations. Everything this machine runs
        // is asked through its own proxy, so a broken route cannot make it
        // Down; reachability (ADR-064) announces the route instead.
        let address = match &addresses {
            Some(addresses) => match addresses.address(environment.project_id, env_id).await {
                Ok(address) => Some(address),
                Err(error) => {
                    warn!(
                        monitor_id = monitor.id,
                        environment_id = env_id,
                        %error,
                        "Could not tell the primary address; probing the generated URL"
                    );
                    None
                }
            },
            // Not there yet: the first sweep after a start can run before
            // the address provider is registered.
            None => None,
        };
        // Nothing settled either way: the lookup failed, there is nobody to
        // ask yet, or the address is still being checked.
        let address_unknown = address
            .as_ref()
            .is_none_or(|address| address.primary.is_none() && !address.has_no_address());
        let no_address = address
            .as_ref()
            .is_some_and(EnvironmentAddress::has_no_address);
        let primary_url = primary_probe_url(address.as_ref());
        // An address Temps could not tell just now may be a public one: an
        // app on a worker is then asked at its generated URL, as it was
        // before, rather than through a proxy that may have no route to it.
        let public_primary = has_public_primary(address.as_ref()) || address_unknown;
        let has_worker = if no_address || (monitor.is_managed && public_primary) {
            deployment_containers::Entity::find()
                .filter(deployment_containers::Column::DeploymentId.eq(current_deployment_id))
                .filter(deployment_containers::Column::DeletedAt.is_null())
                .filter(deployment_containers::Column::NodeId.is_not_null())
                .one(db.as_ref())
                .await?
                .is_some()
        } else {
            false
        };
        if use_worker_health(no_address, has_worker) {
            // Runtime probes already run on the owning worker (ADR-053).
            // Keep external uptime neutral; readers use fresh runtime state,
            // never copy a worker observation into external uptime history.
            return Self::record_check(
                &db,
                probe,
                CheckOutcome::new(
                    NO_ADDRESS_STATUS,
                    None,
                    Some(NO_ADDRESS_MESSAGE.to_string()),
                ),
                &job_queue,
            )
            .await;
        }
        if deployment.static_dir_location.is_none()
            && Self::is_portless_deployment(db.as_ref(), current_deployment_id).await?
        {
            debug!(
                monitor_id = monitor.id,
                deployment_id = current_deployment_id,
                "Retiring HTTP monitor for background worker"
            );
            let already_retired = status_checks::Entity::find()
                .filter(status_checks::Column::MonitorId.eq(monitor.id))
                .order_by_desc(status_checks::Column::CheckedAt)
                .order_by_desc(status_checks::Column::Id)
                .one(db.as_ref())
                .await?
                .is_some_and(|check| {
                    check.status == "unknown"
                        && check.error_message.as_deref()
                            == Some("HTTP monitoring does not apply to a background worker")
                });
            if already_retired {
                return Ok(());
            }
            // This is retirement of an inapplicable HTTP monitor, not a successful
            // HTTP check or a runtime worker probe. The outage service rechecks the
            // current deployment and idempotently retires its old incidents/alarms.
            job_queue
                .send(Job::StatusCheckCompleted(StatusCheckCompletedJob {
                    monitor_id: monitor.id,
                    status: "not_applicable".into(),
                    error_message: None,
                    check: None,
                }))
                .await
                .map_err(|error| {
                    StatusPageError::Internal(format!(
                        "Cannot retire HTTP monitor {}: {error}",
                        monitor.id
                    ))
                })?;
            return Ok(());
        }
        let accepted = stored_accepted_statuses(monitor.id, monitor.accepted_statuses.as_ref());

        // A managed monitor asks this machine's own proxy for the generated
        // host over plain HTTP: it says whether the app answers, and never
        // depends on the address visitors use. A monitor created by hand
        // keeps probing the address visitors use: the primary one, else the
        // generated URL.
        let through_local_proxy =
            managed_probes_locally(monitor.is_managed, has_worker, public_primary);
        let public_url: Result<String, ProbeUrlError> = match primary_url {
            Some(url) if !through_local_proxy => Ok(url),
            _ => {
                let generated = config_service
                    .get_deployment_url_by_slug_with_source(&environment.subdomain)
                    .await
                    .map(|(url, _)| url)
                    .map_err(ProbeUrlError::Config);
                if through_local_proxy {
                    generated.and_then(|url| Ok(managed_probe_base(&url)?))
                } else {
                    // An app on a worker whose reachable address is the
                    // generated one: asked at that address, as before.
                    generated
                }
            }
        };
        let health_url = match public_url {
            Ok(public_url) => {
                debug!("Using URL for health check: {}", public_url);
                // Use custom check_path if set, otherwise fall back to monitor_type logic.
                // Defense-in-depth: re-validate the stored path at use time so that any
                // rows written before write-time validation was added (or written by a
                // future migration/import path) cannot inject a manipulated URL.
                let health_url = match probe_url(
                    &public_url,
                    &monitor.monitor_type,
                    monitor.check_path.as_deref(),
                ) {
                    Ok(url) => url,
                    Err(e) => {
                        warn!(
                            monitor_id = monitor.id,
                            error = %e,
                            "Stored check_path failed validation; falling back to default URL"
                        );
                        public_url
                    }
                };
                health_url
            }
            Err(e) => {
                error!(
                    "Failed to get public URL for deployment {}: {}",
                    environment.subdomain, e
                );

                // Record check as failed due to configuration error
                Self::record_check(
                    &db,
                    probe.clone(),
                    CheckOutcome::unverified(format!("Failed to determine public URL: {e}")),
                    &job_queue,
                )
                .await?;

                return Ok(());
            }
        };

        // A monitor created by hand dials the public URL. Its host is
        // re-resolved and validated here, and the client pinned to the
        // validated addresses, so it cannot be steered at an internal
        // address. A deployment hostname that resolves to a non-public address
        // (a LAN or local install whose wildcard DNS points at this server) is
        // served by the Temps proxy anyway, so it is probed through the local
        // listener -- never by dialing the resolved internal address.
        //
        // A probe through the local proxy never resolves a name, so DNS cannot
        // make it Down.
        let mut pinned_public_client = None;
        if !through_local_proxy {
            match public_probe_target(&health_url).await {
                Ok(PublicProbeTarget::Pinned(client)) => pinned_public_client = Some(client),
                Ok(PublicProbeTarget::NonPublic(reason)) => {
                    debug!(
                        monitor_id = monitor.id,
                        logical_url = %health_url,
                        %reason,
                        "Health URL does not resolve to an allowed public address; probing through the local proxy"
                    );
                }
                Ok(PublicProbeTarget::Unresolved(reason)) => {
                    // A name that does not resolve for an environment nobody
                    // was ever given a way into is not an outage: there is
                    // nothing to check yet. Any address that was once set up
                    // keeps the outage.
                    let (status, message) = if no_address {
                        debug!(
                            monitor_id = monitor.id,
                            environment_id = env_id,
                            %reason,
                            "Health URL does not resolve and the environment has no address"
                        );
                        (NO_ADDRESS_STATUS, NO_ADDRESS_MESSAGE.to_string())
                    } else {
                        ("major_outage", format!("DNS resolution failed: {reason}"))
                    };
                    Self::record_check(
                        &db,
                        probe.clone(),
                        CheckOutcome::new(status, None, Some(message)),
                        &job_queue,
                    )
                    .await?;
                    return Ok(());
                }
                Err(error) => {
                    Self::record_check(
                        &db,
                        probe.clone(),
                        CheckOutcome::unverified(format!(
                            "Failed to configure health probe: {error}"
                        )),
                        &job_queue,
                    )
                    .await?;
                    return Ok(());
                }
            }
        }

        // `request_url` is what is sent: `health_url` itself, or for a probe
        // through the local proxy the same URL on the listener's port.
        let (probe_client, request_url, is_local_probe, local_tls_listener, probe_listener) =
            if let Some(client) = pinned_public_client {
                (client, health_url.clone(), false, None, None)
            } else {
                let server_config = config_service.get_server_config();
                // Managed: always the HTTP listener. The proxy lets a signed
                // probe through without its HTTPS redirect; an older proxy
                // that still redirects is followed to the TLS listener below.
                let listener = if through_local_proxy {
                    Some(server_config.address.as_str())
                } else {
                    local_listener_for_url(
                        &health_url,
                        &server_config.address,
                        server_config.tls_address.as_deref(),
                    )
                };
                let Some(listener) = listener else {
                    Self::record_check(
                        &db,
                        probe.clone(),
                        CheckOutcome::unverified(
                            "HTTPS health URL has no configured local TLS proxy listener; \
                             application health is unverified"
                                .to_string(),
                        ),
                        &job_queue,
                    )
                    .await?;
                    return Ok(());
                };
                match local_proxy_client(&health_url, listener).and_then(|client| {
                    local_proxy_request_url(&health_url, listener).map(|url| (client, url))
                }) {
                    Ok((client, request_url)) => {
                        debug!(
                            monitor_id = monitor.id,
                            logical_url = %health_url,
                            %request_url,
                            proxy_listener = %listener,
                            "Routing health check through this machine's own proxy"
                        );
                        (
                            client,
                            request_url,
                            true,
                            server_config.tls_address.clone(),
                            Some(listener.to_string()),
                        )
                    }
                    Err(error) => {
                        error!(
                            monitor_id = monitor.id,
                            logical_url = %health_url,
                            proxy_listener = %listener,
                            error = %error,
                            "Failed to configure local proxy health check"
                        );
                        Self::record_check(
                            &db,
                            probe.clone(),
                            CheckOutcome::unverified(format!(
                                "Failed to configure local proxy probe: {error}"
                            )),
                            &job_queue,
                        )
                        .await?;
                        return Ok(());
                    }
                }
            };

        debug!("Checking URL: {}", health_url);

        // Perform the health check with retry logic
        let start_time = std::time::Instant::now();
        let mut last_error = None;
        let mut total_response_time_ms = 0i32;

        for attempt in 0..=MAX_RETRIES {
            // The listener this attempt's answer comes through: the probe's
            // own, until an HTTPS follow-up below answers through the TLS
            // listener. Reset every attempt, since each one starts again
            // through `probe_client`.
            let mut local_listener = probe_listener.clone();
            if attempt > 0 {
                // Exponential backoff: 100ms, 200ms, 400ms, 800ms (capped at 2000ms)
                let delay =
                    std::cmp::min(INITIAL_DELAY_MS * (2_u64.pow(attempt - 1)), MAX_DELAY_MS);
                debug!(
                    "Retrying health check for monitor {} (attempt {}/{}), waiting {}ms",
                    monitor.id, attempt, MAX_RETRIES, delay
                );
                sleep(Duration::from_millis(delay)).await;
            }

            let check_result = timeout(
                Duration::from_secs(10),
                authenticated_probe_request(
                    &probe_client,
                    &request_url,
                    is_local_probe
                        .then_some(config_service.get_server_config().encryption_key.as_str()),
                )
                .send(),
            )
            .await;

            total_response_time_ms = start_time.elapsed().as_millis() as i32;

            match check_result {
                Ok(Ok(response)) => {
                    // ADR 065 D10: a signed-in address answers with its
                    // gate, never the app, and Temps offers no way past it.
                    let status = response.status().as_u16();
                    let location = response
                        .headers()
                        .get(reqwest::header::LOCATION)
                        .and_then(|value| value.to_str().ok());
                    let gate_header = response
                        .headers()
                        .get(temps_core::gate::GATE_HEADER)
                        .and_then(|value| value.to_str().ok());
                    let access_team = if is_local_probe {
                        None
                    } else {
                        direct_access_team(&db, monitor.id, &health_url, status, location).await
                    };
                    let origin = if is_local_probe {
                        ProbeOrigin::LocalProxy
                    } else {
                        ProbeOrigin::Direct {
                            access_team: access_team.as_deref(),
                        }
                    };
                    // The proxy's word that nothing runs behind the gate
                    // outweighs the gate's own answer.
                    let first_is_sign_in = sign_in_answered(origin, status, gate_header, location)
                        && !says_no_backend(&response);
                    // The HTTP proxy can emit its force-HTTPS redirect before
                    // resolving or contacting the application. Counting that
                    // response as healthy would let a dead upstream look
                    // operational. Follow only this tightly constrained
                    // same-host protocol upgrade through the configured local
                    // TLS listener. All application-controlled cross-host
                    // redirects remain unfollowed.
                    let response = if let Some((https_url, legacy_ambiguous_redirect)) =
                        (is_local_probe && !first_is_sign_in)
                            .then(|| local_https_follow_up_url(&health_url, &response))
                            .flatten()
                    {
                        let Some(tls_listener) = local_tls_listener.as_deref() else {
                            // A proxy-owned redirect is emitted before the app is
                            // contacted. Without a local TLS listener the probe is
                            // therefore inconclusive and must not report a dead app
                            // as operational.
                            let outcome = CheckOutcome::unverified(
                                "Local proxy requires HTTPS, but no local TLS listener is \
                                 configured; application health is unverified"
                                    .to_string(),
                            );
                            return Self::record_check(&db, probe.clone(), outcome, &job_queue)
                                .await;
                        };
                        let tls_client = match local_proxy_client_with_roots(
                            &https_url,
                            tls_listener,
                            &tls_roots,
                        )
                        .and_then(|client| {
                            local_proxy_request_url(&https_url, tls_listener)
                                .map(|url| (client, url))
                        }) {
                            Ok(client) => client,
                            Err(error) => {
                                return Self::record_check(
                                    &db,
                                    probe.clone(),
                                    CheckOutcome::unverified(format!(
                                        "Failed to configure local HTTPS proxy probe: {error}"
                                    )),
                                    &job_queue,
                                )
                                .await;
                            }
                        };
                        let (tls_client, https_request_url) = tls_client;
                        let tls_result = send_with_timeout_retries(
                            &tls_client,
                            &https_request_url,
                            Duration::from_secs(10),
                            Some(&config_service.get_server_config().encryption_key),
                        )
                        .await;
                        total_response_time_ms = start_time.elapsed().as_millis() as i32;
                        match tls_result {
                            Ok((response, tls_attempts)) => {
                                debug!(
                                    monitor_id = monitor.id,
                                    attempts = tls_attempts,
                                    "Local HTTPS proxy follow-up completed"
                                );
                                // The answer that counts came through the
                                // TLS listener, from its address.
                                local_listener = Some(tls_listener.to_string());
                                response
                            }
                            Err(error) => {
                                let status =
                                    https_follow_up_failure_status(legacy_ambiguous_redirect);
                                let outcome = if status == UNVERIFIED_STATUS {
                                    CheckOutcome::unverified(format!(
                                        "Legacy local proxy redirect could not be verified through HTTPS: {error}"
                                    ))
                                } else {
                                    CheckOutcome::new(
                                        status,
                                        Some(total_response_time_ms),
                                        Some(format!("Local HTTPS proxy probe failed: {error}")),
                                    )
                                };
                                return Self::record_check(&db, probe.clone(), outcome, &job_queue)
                                    .await;
                            }
                        }
                    } else {
                        response
                    };

                    let code = response.status().as_u16();
                    // The follow-up came through the local proxy too, so its
                    // gate answer counts the same way as the first one's.
                    let is_sign_in = first_is_sign_in
                        || (is_local_probe
                            && local_sign_in_answered(&response)
                            && !says_no_backend(&response));
                    let answerer = if is_local_probe {
                        Answerer::of_local_probe(
                            response_source(&response),
                            proxy_supports_probe_markers(&response),
                        )
                    } else if !is_sign_in
                        && needs_confirmation(
                            code,
                            accepted.accepts(code),
                            may_be_a_gate(&environment, &response),
                        )
                    {
                        confirm_direct_answer(
                            &probe_client,
                            &health_url,
                            &config_service.get_server_config().encryption_key,
                        )
                        .await
                    } else {
                        Answerer::Unproven
                    };
                    let verdict = if is_sign_in {
                        judge_gate(Gate::SignedInAddress, code, &accepted, attempt + 1)
                    } else {
                        classify(answerer, code, &accepted, attempt + 1)
                    };
                    if verdict.retry && attempt < MAX_RETRIES {
                        last_error = verdict.message;
                        continue;
                    }
                    // A gate answers the same in front of a dead application,
                    // so what the runtime probes know decides too.
                    let verdict = if verdict.gate && verdict.status != "major_outage" {
                        match runtime_outage(&db, &probe).await {
                            Some(reason) => gate_in_front_of_an_outage(reason),
                            None => verdict,
                        }
                    } else {
                        verdict
                    };

                    debug!(
                        "Monitor {} check completed: {} ({}ms, {} attempts)",
                        monitor.id,
                        verdict.status,
                        total_response_time_ms,
                        attempt + 1
                    );

                    // The proxy refuses an address its IP access policy does
                    // not admit with a bare 403 and must keep doing so for
                    // outsiders. A managed probe knows where it connects
                    // from, so it can tell when the refusal is the project's
                    // own list. Only on a 403 the application did not answer,
                    // so a healthy check costs nothing extra.
                    // `local_listener` is set only for a probe that went
                    // through this server's proxy, the one the policy sees.
                    let refusal = match &local_listener {
                        Some(listener)
                            if code == 403
                                && verdict.status == UNVERIFIED_STATUS
                                && answerer != Answerer::Application =>
                        {
                            ip_access_refusal(
                                ip_access.as_ref(),
                                monitor.id,
                                environment.project_id,
                                env_id,
                                listener,
                            )
                            .await
                        }
                        _ => None,
                    };

                    let outcome = if verdict.status == UNVERIFIED_STATUS {
                        CheckOutcome::unverified(refusal.or(verdict.message).unwrap_or_default())
                    } else {
                        CheckOutcome {
                            http_status: verdict.http_status,
                            ..CheckOutcome::new(
                                verdict.status,
                                Some(total_response_time_ms),
                                verdict.message,
                            )
                        }
                    };
                    return Self::record_check(&db, probe.clone(), outcome, &job_queue).await;
                }
                Ok(Err(e)) => {
                    // Only retry on timeouts — connection refused means the container is down,
                    // retrying immediately just generates noise without any chance of success.
                    if e.is_timeout() && attempt < MAX_RETRIES {
                        last_error =
                            Some(format!("Request timeout: {} (attempt {})", e, attempt + 1));
                        continue;
                    }

                    // Non-retryable error or final attempt. The outcome is
                    // logged on state transitions by `record_check`.
                    debug!(
                        "Health check request failed for monitor {} after {} attempts: {:?}",
                        monitor.id,
                        attempt + 1,
                        e
                    );

                    let error_msg = if e.is_connect() {
                        "Connection failed"
                    } else if e.is_timeout() {
                        "Request timeout"
                    } else if e.is_redirect() {
                        "Too many redirects"
                    } else {
                        "Request failed"
                    };

                    return Self::record_check(
                        &db,
                        probe.clone(),
                        CheckOutcome::new(
                            "major_outage",
                            Some(total_response_time_ms),
                            Some(format!(
                                "{}: {} (after {} attempts)",
                                error_msg,
                                e,
                                attempt + 1
                            )),
                        ),
                        &job_queue,
                    )
                    .await;
                }
                Err(_) => {
                    // Timeout - retry
                    if attempt < MAX_RETRIES {
                        last_error =
                            Some(format!("Health check timeout (attempt {})", attempt + 1));
                        continue;
                    }

                    debug!(
                        "Health check timeout for monitor {} after {} attempts",
                        monitor.id,
                        attempt + 1
                    );

                    return Self::record_check(
                        &db,
                        probe.clone(),
                        CheckOutcome::new(
                            "major_outage",
                            Some(10000), // Max timeout
                            Some(format!(
                                "Health check timeout after {} attempts",
                                attempt + 1
                            )),
                        ),
                        &job_queue,
                    )
                    .await;
                }
            }
        }

        // Should not reach here, but handle it gracefully
        error!("Unexpected: exhausted retries for monitor {}", monitor.id);
        Self::record_check(
            &db,
            probe,
            CheckOutcome::new(
                "major_outage",
                Some(total_response_time_ms),
                Some(last_error.unwrap_or_else(|| "Unknown error after retries".to_string())),
            ),
            &job_queue,
        )
        .await
    }

    /// Whether the deployment has containers but none declares a port.
    /// Static deployments are handled by the caller because they need no container.
    pub(super) async fn is_portless_deployment(
        db: &DatabaseConnection,
        deployment_id: i32,
    ) -> Result<bool, sea_orm::DbErr> {
        // One aggregate row, regardless of replica count. Keep stopped workers
        // in this test so HTTP outages are never inferred from a missing port.
        let counts = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .select_only()
            .column_as(deployment_containers::Column::Id.count(), "container_count")
            .column_as(
                deployment_containers::Column::ContainerPort.count(),
                "port_count",
            )
            .into_tuple::<(i64, i64)>()
            .one(db)
            .await?;
        Ok(counts.is_some_and(|(containers, ports)| containers > 0 && ports == 0))
    }

    /// Record a check result in the database with retry logic and emit job for outage detection.
    ///
    /// Re-checks `deployment_id` for a pause live, right before persisting
    /// anything: `check_monitor`'s own paused guard only runs once, before
    /// the HTTP request, but that request (with retries) can take several
    /// seconds — long enough for a pause to land in between. Without this,
    /// an in-flight check that started against a running deployment could
    /// still record a "major_outage" for one that finished pausing seconds
    /// later.
    async fn record_check(
        db: &Arc<DatabaseConnection>,
        probe: MonitorProbeSnapshot,
        outcome: CheckOutcome,
        job_queue: &Arc<dyn JobQueue>,
    ) -> Result<(), StatusPageError> {
        let CheckOutcome {
            status,
            response_time_ms,
            message: error_message,
            http_status,
        } = outcome;
        let check = status_checks::ActiveModel {
            monitor_id: Set(probe.monitor_id),
            status: Set(status.clone()),
            response_time_ms: Set(response_time_ms),
            checked_at: Set(Utc::now()),
            error_message: Set(error_message.clone()),
            http_status: Set(http_status.and_then(|code| i16::try_from(code).ok())),
            checked_subject: Set(Some(probe.checked_subject)),
            ..Default::default()
        };

        // Retry configuration for database operations
        const MAX_DB_RETRIES: u32 = 3;
        const INITIAL_DB_DELAY_MS: u64 = 50;

        let mut last_error = None;

        for attempt in 0..=MAX_DB_RETRIES {
            if attempt > 0 {
                let delay = INITIAL_DB_DELAY_MS * (2_u64.pow(attempt - 1));
                debug!(
                    "Retrying database insert for monitor {} (attempt {}/{}), waiting {}ms",
                    probe.monitor_id, attempt, MAX_DB_RETRIES, delay
                );
                sleep(Duration::from_millis(delay)).await;
            }

            match Self::persist_check_if_current(
                db,
                probe.monitor_id,
                probe.deployment_id,
                probe.monitor_updated_at,
                check.clone(),
            )
            .await
            {
                Ok(None) => {
                    debug!(
                        monitor_id = probe.monitor_id,
                        deployment_id = probe.deployment_id,
                        "Discarded health result because its deployment is no longer current or was paused"
                    );
                    return Ok(());
                }
                Ok(Some(saved)) => {
                    if attempt > 0 {
                        debug!("Database insert succeeded after {} attempts", attempt + 1);
                    }
                    report_check_outcome(
                        &MONITOR_DOWN,
                        probe.monitor_id,
                        &status,
                        error_message.as_deref(),
                    );

                    // CRITICAL: Emit job for outage detection immediately after recording check
                    let job = Job::StatusCheckCompleted(StatusCheckCompletedJob {
                        monitor_id: probe.monitor_id,
                        status: status.clone(),
                        error_message: error_message.clone(),
                        check: Some(saved),
                    });

                    if let Err(e) = job_queue.send(job).await {
                        error!(
                            "Failed to emit StatusCheckCompleted job for monitor {}: {:?}",
                            probe.monitor_id, e
                        );
                        // Don't fail the health check if job emission fails
                    }

                    return Ok(());
                }
                Err(e) => {
                    // Check if it's a transient error that we should retry
                    let should_retry = match &e {
                        sea_orm::DbErr::ConnectionAcquire(_) | sea_orm::DbErr::Conn(_) => true,
                        sea_orm::DbErr::Query(runtime_err) => {
                            let err_str = runtime_err.to_string();
                            err_str.contains("deadlock") || err_str.contains("timeout")
                        }
                        _ => false,
                    };

                    if should_retry && attempt < MAX_DB_RETRIES {
                        warn!(
                            "Database insert failed for monitor {} (attempt {}), will retry: {:?}",
                            probe.monitor_id,
                            attempt + 1,
                            e
                        );
                        last_error = Some(e);
                        continue;
                    }

                    // Non-retryable error or final attempt
                    error!(
                        "Failed to record check for monitor {} after {} attempts: {:?}",
                        probe.monitor_id,
                        attempt + 1,
                        e
                    );
                    return Err(StatusPageError::Database(e));
                }
            }
        }

        // Should not reach here, but handle it
        Err(StatusPageError::Database(last_error.unwrap_or_else(|| {
            sea_orm::DbErr::Custom("Failed after all retry attempts".to_string())
        })))
    }

    /// Commit a result only while the checked deployment is still the
    /// environment's current, unpaused deployment. The environment row lock
    /// gives deployment promotion and this insert one database ordering, and
    /// the monitor lock serializes concurrent probes for the same endpoint.
    /// Returns the saved check, or `None` when nothing was saved.
    async fn persist_check_if_current(
        db: &Arc<DatabaseConnection>,
        monitor_id: i32,
        deployment_id: i32,
        expected_monitor_updated_at: temps_core::UtcDateTime,
        check: status_checks::ActiveModel,
    ) -> Result<Option<SavedStatusCheck>, sea_orm::DbErr> {
        let monitor_snapshot = status_monitors::Entity::find_by_id(monitor_id)
            .one(db.as_ref())
            .await?;
        let Some(environment_id) = monitor_snapshot.and_then(|monitor| monitor.environment_id)
        else {
            return Ok(None);
        };

        let transaction = db.begin().await?;
        let environment = environments::Entity::find_by_id(environment_id)
            .lock_exclusive()
            .one(&transaction)
            .await?;
        let Some(environment) = environment else {
            return Ok(None);
        };
        if environment.current_deployment_id != Some(deployment_id) {
            return Ok(None);
        }

        let deployment = deployments::Entity::find_by_id(deployment_id)
            .lock_exclusive()
            .one(&transaction)
            .await?;
        if deployment
            .as_ref()
            .is_none_or(|model| model.state == "paused")
        {
            return Ok(None);
        }

        let monitor = status_monitors::Entity::find_by_id(monitor_id)
            .lock_exclusive()
            .one(&transaction)
            .await?;
        if monitor.as_ref().and_then(|model| model.environment_id) != Some(environment_id)
            || monitor.as_ref().is_none_or(|model| {
                !model.is_active || model.updated_at != expected_monitor_updated_at
            })
        {
            return Ok(None);
        }

        let saved = check.insert(&transaction).await?;
        transaction.commit().await?;
        Ok(Some(SavedStatusCheck {
            id: saved.id,
            checked_at: saved.checked_at,
        }))
    }

    /// Initialize monitors for all existing environments
    pub async fn initialize_monitors(&self) -> Result<(), StatusPageError> {
        debug!("Initializing monitors for all existing environments");

        // Get all active (non-deleted) environments with their projects
        let environments_with_projects = environments::Entity::find()
            .filter(environments::Column::DeletedAt.is_null())
            .inner_join(projects::Entity)
            .all(self.db.as_ref())
            .await?;

        let monitor_service = super::monitor_service::MonitorService::new(
            self.db.clone(),
            self.config_service.clone(),
        );

        for env in environments_with_projects {
            match monitor_service
                .ensure_monitor_for_environment(env.project_id, env.id, &env.name)
                .await
            {
                Ok(monitor) => {
                    debug!(
                        "Ensured monitor {} for environment {} ({})",
                        monitor.id, env.id, env.name
                    );
                }
                Err(e) => {
                    warn!(
                        "Failed to create monitor for environment {} ({}): {:?}",
                        env.id, env.name, e
                    );
                }
            }
        }

        debug!("Monitor initialization completed");
        Ok(())
    }

    /// Start the periodic health check scheduler with realtime monitor creation handling
    ///
    /// This scheduler:
    /// 1. Initializes monitors for all existing environments at startup
    /// 2. Sweeps every 15 seconds and checks the monitors that are due,
    ///    honouring each monitor's own `check_interval_seconds`
    /// 3. Listens for MonitorCreated events and immediately checks new monitors
    ///
    /// The job_receiver parameter allows the scheduler to react to monitor creation
    /// events in realtime, ensuring new monitors are checked immediately without
    /// waiting for the next scheduled cycle.
    pub async fn start_scheduler(self: Arc<Self>, mut job_receiver: Box<dyn JobReceiver>) {
        debug!("Starting health check scheduler with realtime monitor creation handling");

        // See STARTUP_GRACE_PERIOD: wait out the proxy's boot window before
        // touching any monitor. This also delays `initialize_monitors` below,
        // which prevents the MonitorCreated events it emits for newly-seen
        // environments from triggering an immediate check during the same
        // race window.
        sleep(STARTUP_GRACE_PERIOD).await;

        // Initialize monitors for all environments first
        if let Err(e) = self.initialize_monitors().await {
            error!("Failed to initialize monitors: {:?}", e);
        }

        // Start the periodic check cycle
        let service_for_interval = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(SCHEDULER_SWEEP_INTERVAL);
            loop {
                let tick = interval.tick().await;
                // The tick's scheduled time, not when this task woke up.
                let sweep_now = Self::scheduled_wall_time(tick);
                let service = service_for_interval.clone();
                tokio::spawn(async move {
                    // A failing sweep (database unreachable) repeats every
                    // SCHEDULER_SWEEP_INTERVAL; log it once per outage.
                    match service.run_checks_due_at(sweep_now).await {
                        Ok(()) => {
                            if let Some(failures) = SWEEP_FAILURES.record_success() {
                                info!(
                                    previous_failures = failures,
                                    "Health check cycles recovered"
                                );
                            }
                        }
                        Err(e) => match SWEEP_FAILURES.record_failure() {
                            FailureLog::Started => error!("Health check cycle failed: {:?}", e),
                            FailureLog::Reminder { consecutive } => error!(
                                consecutive_failures = consecutive,
                                "Health check cycles are still failing: {:?}", e
                            ),
                            FailureLog::Suppressed { consecutive } => debug!(
                                consecutive_failures = consecutive,
                                "Health check cycle failed: {:?}", e
                            ),
                        },
                    }
                });
            }
        });

        // Listen for MonitorCreated events and check new monitors immediately
        loop {
            match job_receiver.recv().await {
                Ok(Job::MonitorCreated(job)) => {
                    info!(
                        "Received MonitorCreated event for monitor {} (environment {}), checking immediately",
                        job.monitor_id, job.environment_id
                    );

                    let service = self.clone();
                    tokio::spawn(async move {
                        // Fetch the monitor and check it immediately
                        match status_monitors::Entity::find_by_id(job.monitor_id)
                            .one(service.db.as_ref())
                            .await
                        {
                            Ok(Some(monitor)) => {
                                // Same reasoning as `check_monitors_for_environment`:
                                // claim the slot before probing so the sweep
                                // does not immediately re-probe this monitor.
                                Self::schedule_next_check(service.db.as_ref(), &monitor).await;
                                if let Err(e) = Self::check_any(
                                    service.db.clone(),
                                    service.config_service.clone(),
                                    monitor,
                                    service.job_queue.clone(),
                                    service.lookups(),
                                    service.target_checks.clone(),
                                )
                                .await
                                {
                                    error!(
                                        "Failed to check newly created monitor {}: {:?}",
                                        job.monitor_id, e
                                    );
                                } else {
                                    info!(
                                        "Successfully checked newly created monitor {}",
                                        job.monitor_id
                                    );
                                }
                            }
                            Ok(None) => {
                                warn!(
                                    "Monitor {} not found after MonitorCreated event",
                                    job.monitor_id
                                );
                            }
                            Err(e) => {
                                error!("Failed to fetch monitor {}: {:?}", job.monitor_id, e);
                            }
                        }
                    });
                }
                Ok(_) => {
                    // Ignore other job types
                }
                Err(QueueError::ChannelClosed) => {
                    // Retrying a closed channel would fail (and log) every
                    // second forever. The periodic sweep keeps running; only
                    // the immediate check of newly created monitors stops.
                    error!(
                        "Job queue closed; health check scheduler stops listening for MonitorCreated events"
                    );
                    break;
                }
                Err(e) => {
                    // Lagging behind a burst of unrelated jobs: some
                    // MonitorCreated events may have been skipped, and those
                    // monitors are picked up by the next periodic sweep.
                    warn!("Health check scheduler missed queued jobs: {:?}", e);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    /// Filter out monitors whose environment has on_demand enabled.
    /// Health checks go through the proxy and reset the idle timer,
    /// which would prevent scale-to-zero from ever triggering.
    fn filter_on_demand_monitors(
        monitors_with_envs: Vec<(status_monitors::Model, Option<environments::Model>)>,
    ) -> Vec<status_monitors::Model> {
        monitors_with_envs
            .into_iter()
            .filter(|(monitor, env)| {
                if let Some(env) = env {
                    let is_on_demand = env
                        .deployment_config
                        .as_ref()
                        .map(|dc| dc.on_demand)
                        .unwrap_or(false);
                    if is_on_demand {
                        debug!(
                            "Skipping monitor {} for on-demand environment {} ({})",
                            monitor.id, env.id, env.name
                        );
                        return false;
                    }
                }
                true
            })
            .map(|(monitor, _)| monitor)
            .collect()
    }

    /// Check a specific environment using its deployment URL
    pub async fn check_environment(
        &self,
        environment_id: i32,
    ) -> Result<(String, Option<i32>), StatusPageError> {
        // Get the environment
        let _environment = environments::Entity::find_by_id(environment_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(StatusPageError::NotFound)?;

        // Get the latest deployment
        let deployment = deployments::Entity::find()
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .filter(deployments::Column::State.eq("completed"))
            .one(self.db.as_ref())
            .await?;

        let Some(deployment) = deployment else {
            return Ok(("no_deployment".to_string(), None));
        };

        // Get the deployment container
        let container = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::DeploymentId.eq(deployment.id))
            .one(self.db.as_ref())
            .await?;

        let Some(container) = container else {
            return Ok(("no_container".to_string(), None));
        };

        let Some(container_port) = container.container_port else {
            return Ok(("unknown".to_string(), None));
        };
        // Construct the check URL
        let check_url = format!("http://{}:{}/", container.container_name, container_port);

        // Perform the check
        let start_time = std::time::Instant::now();
        let check_result = timeout(
            Duration::from_secs(10),
            self.http_client.get(&check_url).send(),
        )
        .await;

        let response_time_ms = start_time.elapsed().as_millis() as i32;

        match check_result {
            Ok(Ok(response)) => {
                let verdict = classify(
                    Answerer::Application,
                    response.status().as_u16(),
                    &AcceptedStatuses::default(),
                    1,
                );
                Ok((verdict.status.to_string(), Some(response_time_ms)))
            }
            Ok(Err(_)) => Ok(("major_outage".to_string(), Some(response_time_ms))),
            Err(_) => Ok(("major_outage".to_string(), Some(10000))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gated_answer_is_reported_behind_sign_in() {
        let local = |header| sign_in_answered(ProbeOrigin::LocalProxy, 302, header, None);
        assert!(local(Some("sign-in")));
        assert!(sign_in_answered(
            ProbeOrigin::LocalProxy,
            403,
            Some("access"),
            None
        ));
        assert!(!local(None));
    }

    /// A gate that cannot run is an outage, not "behind sign-in", and a
    /// value the gate never sends is not taken for it.
    #[test]
    fn an_unavailable_gate_is_not_reported_behind_sign_in() {
        let local = |header| sign_in_answered(ProbeOrigin::LocalProxy, 503, header, None);
        assert!(!local(Some(temps_core::gate::GATE_UNAVAILABLE)));
        assert!(!local(Some("anything-else")));
        assert!(!local(Some("")));
    }

    /// A direct probe reaches whatever answers at the public address, so a
    /// gate header there proves nothing: an app failing with
    /// `x-temps-gate: access` stays an outage.
    #[test]
    fn a_direct_probe_does_not_trust_the_gate_header() {
        let direct = ProbeOrigin::Direct {
            access_team: Some("team.cloudflareaccess.com"),
        };
        for header in ["access", "sign-in"] {
            assert!(!sign_in_answered(direct, 503, Some(header), None));
            assert!(!sign_in_answered(direct, 403, Some(header), None));
        }
        assert_eq!(
            classify(Answerer::Unproven, 503, &AcceptedStatuses::default(), 1).status,
            "major_outage"
        );
    }

    /// Directly, only a redirect to the sign-in of the address's own Access
    /// team is the gate.
    #[test]
    fn a_direct_probe_recognises_its_own_access_sign_in() {
        let own = "https://team.cloudflareaccess.com/cdn-cgi/access/login/app.example.com";
        let other = "https://other.cloudflareaccess.com/cdn-cgi/access/login/app.example.com";
        let direct = ProbeOrigin::Direct {
            access_team: Some("team.cloudflareaccess.com"),
        };
        assert!(sign_in_answered(direct, 302, None, Some(own)));
        assert!(sign_in_answered(direct, 303, None, Some(own)));
        assert!(!sign_in_answered(direct, 302, None, Some(other)));
        assert!(!sign_in_answered(direct, 200, None, Some(own)));
        assert!(!sign_in_answered(
            direct,
            302,
            None,
            Some("http://team.cloudflareaccess.com/")
        ));
        let unbound = ProbeOrigin::Direct { access_team: None };
        assert!(!sign_in_answered(unbound, 302, Some("access"), Some(own)));
    }

    #[test]
    fn down_monitor_is_logged_on_transitions_only() {
        let latch = KeyedFailureLatch::default();

        assert_eq!(report_check_outcome(&latch, 5, "operational", None), None);
        assert_eq!(
            report_check_outcome(&latch, 5, "major_outage", Some("Connection failed")),
            Some(FailureLog::Started)
        );
        // Every further check while the app stays down is quiet.
        for _ in 0..30 {
            let outcome =
                report_check_outcome(&latch, 5, "major_outage", Some("Connection failed"))
                    .expect("a failing check reports an outcome");
            assert!(!outcome.should_log());
        }
        // Recovery re-arms it.
        assert_eq!(report_check_outcome(&latch, 5, "operational", None), None);
        assert!(!latch.is_failing(&5));
        assert_eq!(
            report_check_outcome(&latch, 5, "degraded", Some("HTTP 404")),
            Some(FailureLog::Started)
        );
    }

    #[test]
    fn monitor_check_errors_are_logged_once_per_monitor() {
        let latch = KeyedFailureLatch::default();
        let missing_env = StatusPageError::InvalidRequest("monitor 9 has no environment_id".into());

        assert_eq!(
            report_check_error(&latch, 9, &missing_env),
            FailureLog::Started
        );
        assert!(!report_check_error(&latch, 9, &missing_env).should_log());
        assert_eq!(
            report_check_error(&latch, 10, &StatusPageError::NotFound),
            FailureLog::Started
        );
    }
    use std::io::BufReader;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn spawn_test_tls_server(hostname: &str) -> (SocketAddr, reqwest::Certificate) {
        spawn_test_tls_server_answering(
            hostname,
            b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
        )
        .await
    }

    /// A TLS server for `hostname` that answers one `GET /ready` with
    /// `response`.
    async fn spawn_test_tls_server_answering(
        hostname: &str,
        response: &'static [u8],
    ) -> (SocketAddr, reqwest::Certificate) {
        let (acceptor, root) = test_tls_acceptor(hostname);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test TLS listener");
        let address = listener.local_addr().expect("read TLS listener address");
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept TLS probe");
            // A caller that does not trust this test certificate must reject
            // the handshake. That is an expected path in the certificate
            // validation regression below, rather than a server panic.
            let Ok(mut stream) = acceptor.accept(stream).await else {
                return;
            };
            let mut request = [0_u8; 2048];
            let size = stream.read(&mut request).await.expect("read HTTPS probe");
            assert!(
                String::from_utf8_lossy(&request[..size]).starts_with("GET /ready HTTP/1.1\r\n")
            );
            stream
                .write_all(response)
                .await
                .expect("write HTTPS response");
        });
        (address, root)
    }

    /// A TLS acceptor with a self-signed certificate for `hostname`, and the
    /// root a client needs to trust it.
    fn test_tls_acceptor(hostname: &str) -> (tokio_rustls::TlsAcceptor, reqwest::Certificate) {
        temps_core::tls_provider::install_default();
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec![hostname.to_string()])
                .expect("generate test TLS certificate");
        let cert_pem = cert.pem();
        let key_pem = signing_key.serialize_pem();
        let cert_chain = rustls_pemfile::certs(&mut BufReader::new(cert_pem.as_bytes()))
            .collect::<Result<Vec<_>, _>>()
            .expect("parse test certificate");
        let key = rustls_pemfile::private_key(&mut BufReader::new(key_pem.as_bytes()))
            .expect("parse test private key")
            .expect("test private key is present");
        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(cert_chain, key)
            .expect("build test TLS server config");
        (
            tokio_rustls::TlsAcceptor::from(Arc::new(server_config)),
            reqwest::Certificate::from_pem(cert_pem.as_bytes()).expect("parse reqwest test root"),
        )
    }

    /// The probe host is re-validated at probe time: a hostname or literal
    /// that is (or resolves to) an internal address must never get a direct
    /// client, while a public literal gets a pinned one.
    #[tokio::test]
    async fn public_probe_target_refuses_internal_destinations() {
        for url in [
            "http://127.0.0.1:8080/health",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.5/",
            "http://[::1]:8080/",
            "http://localhost:8080/health",
        ] {
            match public_probe_target(url).await {
                Ok(PublicProbeTarget::NonPublic(_)) => {}
                Ok(PublicProbeTarget::Pinned(_)) => panic!("{url} must not get a direct client"),
                Ok(PublicProbeTarget::Unresolved(reason)) => {
                    // Only acceptable for the name, on a host without a
                    // resolver entry for it; still never a direct client.
                    assert!(url.contains("localhost"), "{url}: {reason}");
                }
                Err(error) => panic!("{url}: {error}"),
            }
        }
    }

    #[tokio::test]
    async fn public_probe_target_pins_public_literal() {
        assert!(matches!(
            public_probe_target("https://8.8.8.8/health").await,
            Ok(PublicProbeTarget::Pinned(_))
        ));
        assert!(public_probe_target("not a url").await.is_err());
    }

    #[test]
    fn local_proxy_destination_normalizes_wildcard_addresses() {
        assert_eq!(
            local_proxy_destination("0.0.0.0:8087").expect("valid IPv4 listener"),
            "127.0.0.1:8087".parse().expect("valid expected address")
        );
        assert_eq!(
            local_proxy_destination("[::]:9443").expect("valid IPv6 listener"),
            "[::1]:9443".parse().expect("valid expected address")
        );
        assert_eq!(
            local_proxy_destination("192.0.2.10:8181").expect("valid explicit listener"),
            "192.0.2.10:8181".parse().expect("valid expected address")
        );
    }

    #[test]
    fn a_public_primary_is_any_address_the_public_opens() {
        for kind in [
            AddressKind::CustomDomain,
            AddressKind::TunnelHost,
            AddressKind::Generated,
        ] {
            assert!(
                has_public_primary(Some(&settled(Some(("x.example.dev", kind)), None))),
                "{kind:?}"
            );
        }
        assert!(!has_public_primary(Some(&settled(
            Some(("x.example.dev", AddressKind::Private)),
            None
        ))));
        // No reachable address, or none told.
        assert!(!has_public_primary(Some(&settled(None, Some("nothing")))));
        assert!(!has_public_primary(None));
    }

    #[test]
    fn a_managed_monitor_asks_this_machines_own_proxy_whatever_the_address() {
        // Run here: with no address, with a private one, with a public one.
        assert!(managed_probes_locally(true, false, false));
        assert!(managed_probes_locally(true, false, true));
        // On a worker without a public address: here too, as before.
        assert!(managed_probes_locally(true, true, false));
        // On a worker with a public address this machine may have no route
        // to the app, so the address is still what is asked.
        assert!(!managed_probes_locally(true, true, true));
        // A monitor created by hand is never rerouted.
        for on_worker in [false, true] {
            for has_public_primary in [false, true] {
                assert!(!managed_probes_locally(
                    false,
                    on_worker,
                    has_public_primary
                ));
            }
        }
    }

    #[test]
    fn a_managed_probe_asks_for_the_generated_host_over_plain_http() {
        // The scheme and port visitors use come from the console URL. Neither
        // survives: the probe starts at this machine's HTTP listener.
        for (generated, asked) in [
            (
                "https://proj-env-1.localho.st:8443",
                "http://proj-env-1.localho.st",
            ),
            (
                "https://proj-env-1.example.com",
                "http://proj-env-1.example.com",
            ),
            (
                "http://proj-env-1.example.com:8080/",
                "http://proj-env-1.example.com",
            ),
        ] {
            assert_eq!(
                managed_probe_base(generated).expect("a generated URL"),
                asked
            );
        }
        let error = managed_probe_base("not a url").expect_err("not a URL");
        assert!(error.to_string().contains("not a url"), "{error}");
    }

    #[test]
    fn https_local_probe_requires_a_tls_listener() {
        assert_eq!(
            local_listener_for_url(
                "https://environment.example.test/health",
                "127.0.0.1:80",
                None,
            ),
            None
        );
        assert_eq!(
            local_listener_for_url(
                "https://environment.example.test/health",
                "127.0.0.1:80",
                Some("127.0.0.1:443"),
            ),
            Some("127.0.0.1:443")
        );
        assert_eq!(
            local_listener_for_url(
                "http://environment.example.test/health",
                "127.0.0.1:80",
                None,
            ),
            Some("127.0.0.1:80")
        );
    }

    #[tokio::test]
    async fn local_proxy_client_preserves_logical_host_and_custom_path() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local probe listener");
        let destination = listener.local_addr().expect("read listener address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept local probe");
            let mut request = vec![0_u8; 4096];
            let size = stream.read(&mut request).await.expect("read local probe");
            stream
                .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
                .await
                .expect("write local probe response");
            String::from_utf8(request[..size].to_vec()).expect("request is valid HTTP")
        });

        let logical_url = "http://managed-probe.invalid/ready?source=status";
        let client = local_proxy_client(logical_url, &destination.to_string())
            .expect("build pinned local client");
        let response = client
            .get(logical_url)
            .send()
            .await
            .expect("probe reaches local listener");
        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);

        let request = server.await.expect("local probe task completes");
        assert!(
            request.starts_with("GET /ready?source=status HTTP/1.1\r\n"),
            "custom health path must reach the local proxy: {request}"
        );
        assert!(
            request
                .to_ascii_lowercase()
                .contains("\r\nhost: managed-probe.invalid\r\n"),
            "logical environment Host must be preserved: {request}"
        );
    }

    #[test]
    fn local_proxy_request_url_takes_the_listener_port() {
        // The port a generated address copied from the console's URL is
        // replaced; a default port is left implicit.
        assert_eq!(
            local_proxy_request_url(
                "https://api-production.localho.st:8443/healthz",
                "0.0.0.0:443"
            )
            .expect("valid URL and listener"),
            "https://api-production.localho.st/healthz"
        );
        assert_eq!(
            local_proxy_request_url(
                "http://api-production.localho.st:8443/ready?x=1",
                "[::]:8087"
            )
            .expect("valid URL and listener"),
            "http://api-production.localho.st:8087/ready?x=1"
        );
        // A URL with no port gets the listener's when it is not the default.
        assert_eq!(
            local_proxy_request_url("https://app.example.test/", "127.0.0.1:9443")
                .expect("valid URL and listener"),
            "https://app.example.test:9443/"
        );
    }

    #[test]
    fn local_proxy_request_url_names_what_it_could_not_use() {
        let error = local_proxy_request_url("https://app.example.test/", "not-a-listener")
            .expect_err("a listener must be a socket address");
        assert!(error.to_string().contains("not-a-listener"), "{error}");

        let error = local_proxy_request_url("not a url", "127.0.0.1:443")
            .expect_err("the generated URL must parse");
        assert!(error.to_string().contains("not a url"), "{error}");
    }

    #[tokio::test]
    async fn local_probe_reaches_the_listener_when_the_url_names_another_port() {
        // The reported case: the generated address carries the console's
        // port (8443 here, closed) while the proxy listens elsewhere. Pinning
        // the hostname alone dials the URL's port and fails.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local probe listener");
        let destination = listener.local_addr().expect("read listener address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept local probe");
            let mut request = vec![0_u8; 4096];
            let size = stream.read(&mut request).await.expect("read local probe");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .expect("write local probe response");
            String::from_utf8(request[..size].to_vec()).expect("request is valid HTTP")
        });

        let logical_url = "http://api-production.localho.st:8443/healthz";
        let listener_address = destination.to_string();
        let client =
            local_proxy_client(logical_url, &listener_address).expect("build pinned local client");
        let request_url = local_proxy_request_url(logical_url, &listener_address)
            .expect("request URL on the listener port");
        let response = authenticated_probe_request(&client, &request_url, None)
            .send()
            .await
            .expect("probe reaches the proxy listener, not the URL's port");
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        let request = server.await.expect("local probe task completes");
        assert!(
            request.starts_with("GET /healthz HTTP/1.1\r\n"),
            "the health path must reach the proxy: {request}"
        );
        assert!(
            request.to_ascii_lowercase().contains(&format!(
                "\r\nhost: api-production.localho.st:{}\r\n",
                destination.port()
            )),
            "the environment's hostname must reach the proxy so it routes the probe: {request}"
        );
    }

    #[tokio::test]
    async fn local_proxy_client_does_not_follow_application_redirects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local probe listener");
        let destination = listener.local_addr().expect("read listener address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept local probe");
            let mut request = [0_u8; 1024];
            let _size = stream.read(&mut request).await.expect("read local probe");
            stream
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: https://169.254.169.254/latest/meta-data\r\nX-Temps-Proxy-Https-Redirect: 1\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .expect("write redirect response");
        });

        let logical_url = "http://redirecting-probe.invalid/health";
        let client = local_proxy_client(logical_url, &destination.to_string())
            .expect("build pinned local client");
        let response = client
            .get(logical_url)
            .send()
            .await
            .expect("receive original redirect");
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        assert!(
            proxy_https_redirect(logical_url, &response).is_none(),
            "cross-host redirects must never be eligible for the local TLS probe"
        );
        assert_eq!(
            response.url().as_str(),
            logical_url,
            "redirect target must never be requested"
        );
        server.await.expect("local probe task completes");
    }

    #[tokio::test]
    async fn marked_proxy_https_redirect_is_eligible_for_local_tls_probe() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local probe listener");
        let destination = listener.local_addr().expect("read listener address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept local probe");
            let mut request = [0_u8; 1024];
            let _size = stream.read(&mut request).await.expect("read local probe");
            stream
                .write_all(
                    b"HTTP/1.1 301 Moved Permanently\r\nLocation: https://secure-probe.invalid/ready\r\nX-Temps-Proxy-Https-Redirect: 1\r\nX-Temps-Proxy-Probe-Capable: 1\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .expect("write redirect response");
        });

        let logical_url = "http://secure-probe.invalid/ready";
        let response = local_proxy_client(logical_url, &destination.to_string())
            .expect("build pinned local client")
            .get(logical_url)
            .send()
            .await
            .expect("receive HTTPS upgrade redirect");
        assert_eq!(
            proxy_https_redirect(logical_url, &response).as_deref(),
            Some("https://secure-probe.invalid/ready")
        );
        server.await.expect("local probe task completes");
    }

    #[tokio::test]
    async fn unmarked_same_host_application_redirect_remains_operational_without_tls_follow_up() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind application redirect listener");
        let destination = listener.local_addr().expect("read listener address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept application probe");
            let mut request = [0_u8; 1024];
            let _size = stream
                .read(&mut request)
                .await
                .expect("read application probe");
            stream
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: https://application-redirect.invalid/login\r\nX-Temps-Proxy-Probe-Capable: 1\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .expect("write application redirect");
        });
        let logical_url = "http://application-redirect.invalid/health";
        let response = local_proxy_client(logical_url, &destination.to_string())
            .expect("build application probe client")
            .get(logical_url)
            .send()
            .await
            .expect("receive application redirect");

        assert!(proxy_https_redirect(logical_url, &response).is_none());
        assert!(proxy_supports_probe_markers(&response));
        assert!(local_https_follow_up_url(logical_url, &response).is_none());
        let answerer = Answerer::of_local_probe(response_source(&response), true);
        assert_eq!(
            classify(
                answerer,
                response.status().as_u16(),
                &AcceptedStatuses::default(),
                1
            )
            .status,
            "operational"
        );
        server.await.expect("application redirect task completes");
    }

    #[tokio::test]
    async fn old_proxy_same_host_https_redirect_uses_safe_tls_follow_up() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind old proxy listener");
        let destination = listener.local_addr().expect("read listener address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept old proxy probe");
            let mut request = [0_u8; 1024];
            let _ = stream
                .read(&mut request)
                .await
                .expect("read old proxy probe");
            stream
                .write_all(
                    b"HTTP/1.1 301 Moved Permanently\r\nLocation: https://old-proxy.invalid/health\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .expect("write old proxy redirect");
        });
        let logical_url = "http://old-proxy.invalid/health";
        let response = local_proxy_client(logical_url, &destination.to_string())
            .expect("build old proxy client")
            .get(logical_url)
            .send()
            .await
            .expect("receive old proxy redirect");

        assert!(response.status().is_redirection());
        assert!(!proxy_supports_probe_markers(&response));
        assert_eq!(
            local_https_follow_up_url(logical_url, &response),
            Some(("https://old-proxy.invalid/health".to_string(), true))
        );
        assert_eq!(https_follow_up_failure_status(true), UNVERIFIED_STATUS);
        assert_eq!(https_follow_up_failure_status(false), "major_outage");
        server.await.expect("old proxy task completes");
    }

    #[tokio::test]
    async fn local_https_follow_up_pins_host_validates_tls_and_reaches_application_path() {
        let hostname = "secure-probe.invalid";
        let (destination, root) = spawn_test_tls_server(hostname).await;
        let logical_url = format!("https://{hostname}/ready");
        let client = local_proxy_client_with_roots(&logical_url, &destination.to_string(), &[root])
            .expect("build pinned TLS client with test root");

        let (response, attempts) =
            send_with_timeout_retries(&client, &logical_url, Duration::from_secs(1), None)
                .await
                .expect("HTTPS follow-up succeeds");
        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
        assert_eq!(attempts, 1);
        assert_eq!(response.url().host_str(), Some(hostname));
    }

    /// An address that forces HTTPS shows its gate only on the follow-up:
    /// a Cloudflare Access refusal at the origin, marked by the proxy, comes
    /// back over the pinned TLS connection and counts as behind sign-in.
    #[tokio::test]
    async fn gate_answer_on_the_https_follow_up_is_behind_sign_in() {
        let hostname = "gated-probe.invalid";
        let (destination, root) = spawn_test_tls_server_answering(
            hostname,
            b"HTTP/1.1 403 Forbidden\r\nX-Temps-Gate: access\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        let logical_url = format!("https://{hostname}/ready");
        let client = local_proxy_client_with_roots(&logical_url, &destination.to_string(), &[root])
            .expect("build pinned TLS client with test root");

        let (response, _) =
            send_with_timeout_retries(&client, &logical_url, Duration::from_secs(1), None)
                .await
                .expect("HTTPS follow-up succeeds");
        assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);
        assert!(local_sign_in_answered(&response));
    }

    #[tokio::test]
    async fn managed_redirect_tls_certificate_failure_records_outage() {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind HTTP proxy test listener");
        let http_address = http_listener
            .local_addr()
            .expect("read HTTP listener address");
        let initial_config = temps_config::ServerConfig::new(
            http_address.to_string(),
            test_db.database_url.clone(),
            None,
            None,
        )
        .expect("build initial server config");
        let initial_config_service =
            temps_config::ConfigService::new(Arc::new(initial_config), db.clone());
        let subdomain = "tls-follow-up-coverage";
        let (public_url, is_external) = initial_config_service
            .get_deployment_url_by_slug_with_source(subdomain)
            .await
            .expect("resolve generated health URL");
        assert!(!is_external);
        let hostname = reqwest::Url::parse(&public_url)
            .expect("parse generated URL")
            .host_str()
            .expect("generated URL has host")
            .to_string();
        let (tls_address, _untrusted_root) = spawn_test_tls_server(&hostname).await;
        let config = temps_config::ServerConfig::new(
            http_address.to_string(),
            test_db.database_url.clone(),
            Some(tls_address.to_string()),
            None,
        )
        .expect("build split proxy config");
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(config),
            db.clone(),
        ));

        let project = temps_entities::projects::ActiveModel {
            name: Set("TLS Follow-up Test".to_string()),
            repo_name: Set("tls-follow-up".to_string()),
            repo_owner: Set("test-owner".to_string()),
            slug: Set("tls-follow-up".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            directory: Set("/test".to_string()),
            main_branch: Set("main".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert test project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set(subdomain.to_string()),
            host: Set(hostname.clone()),
            upstreams: Set(UpstreamList::default()),
            branch: Set(Some("main".to_string())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert test environment");
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("tls-follow-up-deployment".to_string()),
            state: Set("completed".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert test deployment");
        let mut active_environment: environments::ActiveModel = environment.into();
        active_environment.current_deployment_id = Set(Some(deployment.id));
        let environment = active_environment
            .update(db.as_ref())
            .await
            .expect("select test deployment");
        let monitor = status_monitors::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(Some(environment.id)),
            name: Set("managed TLS health".to_string()),
            monitor_type: Set("web".to_string()),
            check_path: Set(Some("/ready".to_string())),
            check_interval_seconds: Set(60),
            is_active: Set(true),
            is_managed: Set(true),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert managed monitor");

        let redirect_url = format!("https://{hostname}/ready");
        let http_server = tokio::spawn(async move {
            let (mut stream, _) = http_listener.accept().await.expect("accept HTTP probe");
            let mut request = [0_u8; 2048];
            let size = stream.read(&mut request).await.expect("read HTTP probe");
            assert!(String::from_utf8_lossy(&request[..size]).starts_with("GET /ready HTTP/1.1"));
            let response = format!(
                "HTTP/1.1 301 Moved Permanently\r\nLocation: {redirect_url}\r\nX-Temps-Proxy-Https-Redirect: 1\r\nX-Temps-Proxy-Probe-Capable: 1\r\nContent-Length: 0\r\n\r\n"
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("send proxy-owned redirect");
        });
        let job_queue: Arc<dyn temps_core::JobQueue> = Arc::new(NeverJobQueue);
        HealthCheckService::check_monitor(db.clone(), config_service, monitor.clone(), job_queue)
            .await
            .expect("record failed TLS verification");
        http_server.await.expect("proxy redirect was served");

        let checks = status_checks::Entity::find()
            .filter(status_checks::Column::MonitorId.eq(monitor.id))
            .all(db.as_ref())
            .await
            .expect("load recorded checks");
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, "major_outage");
        assert!(checks[0].response_time_ms.is_some());
        assert!(checks[0]
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("Local HTTPS proxy probe failed")));
    }

    #[tokio::test]
    async fn https_follow_up_retries_all_bounded_timeouts() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind timeout listener");
        let destination = listener.local_addr().expect("read timeout address");
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepted_by_server = Arc::clone(&accepted);
        let server = tokio::spawn(async move {
            let mut held_streams = Vec::new();
            for _ in 0..=MAX_RETRIES {
                let (stream, _) = listener.accept().await.expect("accept timed-out probe");
                accepted_by_server.fetch_add(1, Ordering::SeqCst);
                held_streams.push(stream);
            }
            held_streams
        });
        let logical_url = "http://timeout-probe.invalid/ready";
        let client = local_proxy_client(logical_url, &destination.to_string())
            .expect("build pinned timeout client");

        let error =
            send_with_timeout_retries(&client, logical_url, Duration::from_millis(20), None)
                .await
                .expect_err("all attempts should time out");
        assert!(matches!(
            error,
            ProbeSendError::Timeout { attempts } if attempts == MAX_RETRIES + 1
        ));
        server.abort();
        assert_eq!(accepted.load(Ordering::SeqCst), (MAX_RETRIES + 1) as usize);
    }

    #[test]
    fn explicit_root_path_probes_deployment_root_for_health_monitor() {
        assert_eq!(
            probe_url("https://app.example.test/", "health", Some("/"))
                .expect("root is a valid check path"),
            "https://app.example.test"
        );
        assert_eq!(
            probe_url("https://app.example.test/", "health", None)
                .expect("default health path should resolve"),
            "https://app.example.test/health"
        );
    }
    use temps_entities::deployment_config::DeploymentConfig;
    use temps_entities::upstream_config::UpstreamList;

    fn make_monitor(id: i32, env_id: Option<i32>) -> status_monitors::Model {
        status_monitors::Model {
            id,
            project_id: 1,
            environment_id: env_id,
            name: format!("monitor-{}", id),
            monitor_type: "web".to_string(),
            check_path: None,
            check_path_revision: 0,
            check_interval_seconds: 60,
            is_active: true,
            is_managed: false,
            next_check_at: None,
            check_kind: "environment".to_string(),
            target: None,
            check_spec: None,
            request_encrypted: None,
            probe_from_nodes: false,
            location_results: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            accepted_statuses: None,
            failure_threshold: None,
        }
    }

    fn make_env(id: i32, on_demand: bool) -> environments::Model {
        let deployment_config = if on_demand {
            Some(DeploymentConfig {
                on_demand: true,
                idle_timeout_seconds: 60,
                ..Default::default()
            })
        } else {
            Some(DeploymentConfig::default())
        };

        environments::Model {
            id,
            name: format!("env-{}", id),
            slug: format!("env-{}", id),
            subdomain: format!("proj-env-{}", id),
            last_deployment: None,
            host: String::new(),
            upstreams: UpstreamList::default(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            project_id: 1,
            current_deployment_id: Some(1),
            branch: None,
            deleted_at: None,
            deployment_config,
            is_preview: false,
            protected: false,
            sleeping: false,
            attack_mode: None,
            shield_mode: None,
            shield_exempt_paths: Default::default(),
            force_https: None,
            last_activity_at: None,
            ingress_mode: Default::default(),
            egress_recording: false,
            credential_delivery: Default::default(),
            workload_mode: Default::default(),
        }
    }

    #[test]
    fn interval_below_floor_is_clamped() {
        assert_eq!(
            HealthCheckService::effective_check_interval_secs(5),
            i64::from(super::super::types::MIN_CHECK_INTERVAL_SECS)
        );
        assert_eq!(
            HealthCheckService::effective_check_interval_secs(29),
            i64::from(super::super::types::MIN_CHECK_INTERVAL_SECS)
        );
        assert_eq!(
            HealthCheckService::effective_check_interval_secs(-120),
            i64::from(super::super::types::DEFAULT_CHECK_INTERVAL_SECS)
        );
    }

    #[test]
    fn unset_interval_falls_back_to_default() {
        assert_eq!(
            HealthCheckService::effective_check_interval_secs(0),
            i64::from(super::super::types::DEFAULT_CHECK_INTERVAL_SECS)
        );
    }

    #[test]
    fn configured_interval_above_floor_is_preserved() {
        assert_eq!(HealthCheckService::effective_check_interval_secs(30), 30);
        assert_eq!(HealthCheckService::effective_check_interval_secs(600), 600);
    }

    /// The whole point of the due column: the sweep must ask the database for
    /// the monitors whose turn it is, not for every active monitor. A
    /// regression here is invisible at runtime (checks still happen, just far
    /// too often), so the predicate is asserted directly.
    #[test]
    fn due_query_selects_only_active_monitors_that_are_due() {
        use sea_orm::{DbBackend, QueryTrait};

        let sql = HealthCheckService::due_monitors_query(Utc::now())
            .build(DbBackend::Postgres)
            .to_string();

        assert!(
            sql.contains("\"is_active\" = TRUE"),
            "sweep must stay limited to active monitors: {sql}"
        );
        assert!(
            sql.contains("\"next_check_at\" IS NULL"),
            "never-scheduled monitors must be treated as due: {sql}"
        );
        assert!(
            sql.contains("\"next_check_at\" <="),
            "the sweep must filter on the due time in SQL: {sql}"
        );
    }

    #[test]
    fn test_filter_skips_on_demand_monitors() {
        let input = vec![
            (make_monitor(1, Some(10)), Some(make_env(10, true))),
            (make_monitor(2, Some(20)), Some(make_env(20, false))),
        ];

        let result = HealthCheckService::filter_on_demand_monitors(input);

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, 2);
    }

    #[test]
    fn test_filter_keeps_monitors_without_environment() {
        let input = vec![(make_monitor(1, None), None)];

        let result = HealthCheckService::filter_on_demand_monitors(input);

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, 1);
    }

    #[test]
    fn test_filter_keeps_normal_monitors() {
        let input = vec![
            (make_monitor(1, Some(10)), Some(make_env(10, false))),
            (make_monitor(2, Some(20)), Some(make_env(20, false))),
            (make_monitor(3, Some(30)), Some(make_env(30, false))),
        ];

        let result = HealthCheckService::filter_on_demand_monitors(input);

        assert_eq!(result.len(), 3);
    }

    #[test]
    fn test_filter_skips_all_on_demand() {
        let input = vec![
            (make_monitor(1, Some(10)), Some(make_env(10, true))),
            (make_monitor(2, Some(20)), Some(make_env(20, true))),
        ];

        let result = HealthCheckService::filter_on_demand_monitors(input);

        assert!(result.is_empty());
    }

    #[test]
    fn test_filter_keeps_monitor_with_no_deployment_config() {
        let mut env = make_env(10, false);
        env.deployment_config = None;

        let input = vec![(make_monitor(1, Some(10)), Some(env))];

        let result = HealthCheckService::filter_on_demand_monitors(input);

        assert_eq!(result.len(), 1);
    }

    #[test]
    fn test_filter_mixed_on_demand_and_normal() {
        let input = vec![
            (make_monitor(1, Some(10)), Some(make_env(10, true))), // on-demand -> skip
            (make_monitor(2, Some(20)), Some(make_env(20, false))), // normal -> keep
            (make_monitor(3, None), None),                         // no env -> keep
            (make_monitor(4, Some(40)), Some(make_env(40, true))), // on-demand -> skip
            (make_monitor(5, Some(50)), Some(make_env(50, false))), // normal -> keep
        ];

        let result = HealthCheckService::filter_on_demand_monitors(input);

        assert_eq!(result.len(), 3);
        assert_eq!(result[0].id, 2);
        assert_eq!(result[1].id, 3);
        assert_eq!(result[2].id, 5);
    }

    // ── check_monitor: paused-deployment skip ──────────────────────────
    //
    // Regression coverage for the gap Greptile flagged on PR #835: the
    // paused check used to live only in `run_all_checks`'s pre-filter, so
    // the immediate check fired by the `MonitorCreated` job (which calls
    // `check_monitor` directly, bypassing that pre-filter) still reported a
    // freshly-paused deployment as down. The check now lives inside
    // `check_monitor` itself — the single place every caller goes through —
    // and reads deployment state live rather than from a value the caller
    // captured earlier, so it can't be stale relative to
    // `pause_deployment`, which persists `state = "paused"` before it stops
    // any containers.

    struct NeverJobQueue;
    #[async_trait::async_trait]
    impl temps_core::JobQueue for NeverJobQueue {
        async fn send(&self, _job: temps_core::Job) -> Result<(), temps_core::QueueError> {
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            struct NeverReceiver;
            #[async_trait::async_trait]
            impl temps_core::JobReceiver for NeverReceiver {
                async fn recv(&mut self) -> Result<temps_core::Job, temps_core::QueueError> {
                    std::future::pending().await
                }
            }
            Box::new(NeverReceiver)
        }
    }

    fn test_config_service(
        db: &Arc<DatabaseConnection>,
        database_url: &str,
    ) -> Arc<temps_config::ConfigService> {
        let config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            database_url.to_string(),
            None,
            None,
        )
        .expect("failed to build test ServerConfig");
        Arc::new(temps_config::ConfigService::new(
            Arc::new(config),
            db.clone(),
        ))
    }

    fn health_probe_deployment() -> deployments::Model {
        serde_json::from_value(serde_json::json!({
            "id": 1, "project_id": 1, "environment_id": 1,
            "slug": "worker", "state": "completed", "docker_socket_mounted": false,
            "created_at": Utc::now(), "updated_at": Utc::now()
        }))
        .unwrap()
    }

    fn health_probe_counts(
        containers: i64,
        ports: i64,
    ) -> std::collections::BTreeMap<String, sea_orm::Value> {
        std::collections::BTreeMap::from([
            ("container_count".into(), containers.into()),
            ("port_count".into(), ports.into()),
        ])
    }

    #[tokio::test]
    async fn health_probe_portless_monitor_requests_retirement_without_checking_http() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        // Every entry path (periodic, MonitorCreated and DeploymentSucceeded)
        // uses check_monitor. Supplying only these reads also makes any attempt
        // to resolve an HTTP URL or write a status check fail the test.
        for managed in [true, false] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![make_env(1, false)]])
                .append_query_results([vec![health_probe_deployment()]]);
            // With nobody to ask for the address, a managed monitor looks
            // up where the deployment runs.
            let db = if managed {
                db.append_query_results([Vec::<deployment_containers::Model>::new()])
            } else {
                db
            };
            let db = Arc::new(
                db.append_query_results([vec![health_probe_counts(2, 0)]])
                    .append_query_results([Vec::<status_checks::Model>::new()])
                    .into_connection(),
            );
            let config = test_config_service(&db, "postgres://localhost/test");
            let mut monitor = make_monitor(1, Some(1));
            monitor.is_managed = managed;
            let queue: Arc<dyn JobQueue> = Arc::new(RejectHealthProbeJobs);
            HealthCheckService::check_monitor(db.clone(), config, monitor, queue)
                .await
                .unwrap();
            let log = Arc::try_unwrap(db).unwrap().into_transaction_log();
            assert_eq!(log.len(), if managed { 5 } else { 4 });
            let log = format!("{log:?}");
            assert!(!log.contains("INSERT"));
            assert!(
                log.contains("deleted_at"),
                "retired containers must not decide portlessness"
            );
        }
    }

    #[tokio::test]
    async fn health_probe_retired_http_monitor_does_not_repeat_retirement_jobs() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        struct NoJobs;
        #[async_trait::async_trait]
        impl JobQueue for NoJobs {
            async fn send(&self, _: Job) -> Result<(), QueueError> {
                panic!("completed retirement must not be requeued");
            }
            fn subscribe(&self) -> Box<dyn JobReceiver> {
                panic!("not used");
            }
        }
        let now = Utc::now();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![make_env(1, false)]])
                .append_query_results([vec![health_probe_deployment()]])
                .append_query_results([vec![health_probe_counts(1, 0)]])
                .append_query_results([vec![status_checks::Model {
                    id: 1,
                    monitor_id: 1,
                    status: "unknown".into(),
                    checked_at: now,
                    created_at: now,
                    response_time_ms: None,
                    error_message: Some(
                        "HTTP monitoring does not apply to a background worker".into(),
                    ),
                    http_status: None,
                    checked_subject: None,
                }]])
                .into_connection(),
        );
        HealthCheckService::check_monitor(
            db.clone(),
            test_config_service(&db, "postgres://localhost/test"),
            make_monitor(1, Some(1)),
            Arc::new(NoJobs),
        )
        .await
        .unwrap();
    }

    /// An environment whose reachability is settled.
    struct FixedAddress(EnvironmentAddress);

    #[async_trait::async_trait]
    impl EnvironmentAddresses for FixedAddress {
        async fn address(
            &self,
            _project_id: i32,
            _environment_id: i32,
        ) -> Result<EnvironmentAddress, temps_core::environment_address::EnvironmentAddressError>
        {
            Ok(self.0.clone())
        }
        fn cached(&self, _environment_id: i32) -> Option<EnvironmentAddress> {
            Some(self.0.clone())
        }
        async fn deployment_completed(
            &self,
            _project_id: i32,
            _environment_id: i32,
        ) -> Option<temps_core::environment_address::ReachabilityWarning> {
            None
        }
    }

    fn settled(
        primary: Option<(&str, AddressKind)>,
        no_address: Option<&str>,
    ) -> EnvironmentAddress {
        EnvironmentAddress {
            environment_id: 1,
            primary: primary.map(|(address, kind)| {
                temps_core::environment_address::PrimaryAddress {
                    address: address.into(),
                    kind,
                    way_in: None,
                    extent: None,
                    url: None,
                }
            }),
            no_address_reason: no_address.map(str::to_string),
            warning: None,
            reach: None,
        }
    }

    #[test]
    fn the_probe_follows_the_primary_address() {
        // A custom domain or tunnel host is dialled on https.
        assert_eq!(
            primary_probe_url(Some(&settled(
                Some(("app.example.com", AddressKind::CustomDomain)),
                None
            )))
            .as_deref(),
            Some("https://app.example.com")
        );
        assert_eq!(
            primary_probe_url(Some(&settled(
                Some(("app-production.example.org", AddressKind::TunnelHost)),
                None
            )))
            .as_deref(),
            Some("https://app-production.example.org")
        );
        // The generated host and private addresses keep today's URL and
        // routing, as does no answer at all.
        for kind in [AddressKind::Generated, AddressKind::Private] {
            assert_eq!(
                primary_probe_url(Some(&settled(Some(("x.example.dev", kind)), None))),
                None
            );
        }
        assert_eq!(primary_probe_url(None), None);
        assert!(report_check_outcome(
            &KeyedFailureLatch::default(),
            1,
            NO_ADDRESS_STATUS,
            Some(NO_ADDRESS_MESSAGE)
        )
        .is_none());
    }

    struct ExpectStatus(&'static str);
    #[async_trait::async_trait]
    impl JobQueue for ExpectStatus {
        async fn send(&self, job: Job) -> Result<(), QueueError> {
            match job {
                Job::StatusCheckCompleted(job) => assert_eq!(job.status, self.0, "{job:?}"),
                _ => panic!("only the check is emitted"),
            }
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn JobReceiver> {
            panic!("not used")
        }
    }

    fn settings_row(settings: temps_config::AppSettings) -> temps_entities::settings::Model {
        let now = Utc::now();
        temps_entities::settings::Model {
            id: 1,
            data: settings.to_json(),
            created_at: now,
            updated_at: now,
        }
    }

    /// The rows `persist_check_if_current` reads and writes for `status`.
    fn persisted_check(
        db: sea_orm::MockDatabase,
        monitor: &status_monitors::Model,
        status: &str,
    ) -> sea_orm::MockDatabase {
        let now = Utc::now();
        db.append_query_results([vec![monitor.clone()]])
            .append_query_results([vec![make_env(1, false)]])
            .append_query_results([vec![health_probe_deployment()]])
            .append_query_results([vec![monitor.clone()]])
            .append_query_results([vec![status_checks::Model {
                id: 1,
                monitor_id: monitor.id,
                status: status.into(),
                checked_at: now,
                created_at: now,
                response_time_ms: None,
                error_message: None,
                http_status: None,
                checked_subject: None,
            }]])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
    }

    #[tokio::test]
    async fn a_managed_monitor_without_a_public_address_probes_through_the_local_proxy() {
        probe_on_a_local_install(true).await;
    }

    #[tokio::test]
    async fn a_monitor_created_by_hand_without_a_public_address_probes_through_the_local_proxy() {
        // Not managed, so the probe dials the public name first. It resolves
        // to this computer, which is not public, so the probe falls back to
        // the local proxy as before ADR 068 -- never to `no_address`.
        if tokio::net::lookup_host("proj-env-1.localho.st:80")
            .await
            .is_err()
        {
            println!("proj-env-1.localho.st does not resolve here, skipping");
            return;
        }
        probe_on_a_local_install(false).await;
    }

    /// A plain local install: the preview domain is `localho.st`, so nobody
    /// else can reach the app, but Temps' own proxy serves it. The monitor
    /// probes there and reports the app's health, as it did before ADR 068.
    /// Keeps the check a monitor emits, so a test can read its message.
    #[derive(Default)]
    struct CaptureCheck(std::sync::Mutex<Option<StatusCheckCompletedJob>>);
    #[async_trait::async_trait]
    impl JobQueue for CaptureCheck {
        async fn send(&self, job: Job) -> Result<(), QueueError> {
            match job {
                Job::StatusCheckCompleted(job) => {
                    *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(job)
                }
                _ => panic!("only the check is emitted"),
            }
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn JobReceiver> {
            panic!("not used")
        }
    }

    /// Answers like the project's IP access policy, and records the
    /// addresses it was asked about.
    struct FixedIpAccess {
        blocks: bool,
        asked: std::sync::Mutex<Vec<std::net::IpAddr>>,
    }
    #[async_trait::async_trait]
    impl UptimeMonitorIpAccess for FixedIpAccess {
        async fn monitor_block(
            &self,
            project_id: i32,
            environment_id: i32,
            monitor_addresses: &[std::net::IpAddr],
        ) -> Result<
            Option<temps_core::uptime_monitor_ip_access::UptimeMonitorIpBlock>,
            temps_core::uptime_monitor_ip_access::UptimeMonitorIpAccessError,
        > {
            use temps_core::uptime_monitor_ip_access::*;
            self.asked
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .extend_from_slice(monitor_addresses);
            Ok(self.blocks.then(|| {
                UptimeMonitorIpBlock::new(
                    project_id,
                    Some(environment_id),
                    IpAccessPolicyScope::Project,
                    IpAccessMode::Allow,
                    UptimeMonitorBlockReason::NotAllowListed,
                    monitor_addresses,
                    monitor_addresses,
                    Vec::new(),
                )
            }))
        }
    }

    /// A managed check through a local proxy that answers 403, with the
    /// project's IP access policy answering `blocks`. Returns the recorded
    /// check and the addresses the policy was asked about.
    async fn refused_local_probe(blocks: bool) -> (StatusCheckCompletedJob, Vec<std::net::IpAddr>) {
        local_probe_answered("403 Forbidden", "", None, blocks).await
    }

    /// The same, with the proxy answering `status_line` and `headers`, for a
    /// monitor that accepts `accepted`.
    async fn local_probe_answered(
        status_line: &str,
        headers: &str,
        accepted: Option<&[&str]>,
        blocks: bool,
    ) -> (StatusCheckCompletedJob, Vec<std::net::IpAddr>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local proxy listener");
        let proxy_address = listener.local_addr().expect("read proxy address");
        let answer = format!(
            "HTTP/1.1 {status_line}\r\n{headers}Connection: close\r\nContent-Length: 0\r\n\r\n"
        );
        let proxy = tokio::spawn(async move {
            // As often as the check asks: a 5xx is retried.
            loop {
                let (mut stream, _) = listener.accept().await.expect("accept the probe");
                let mut request = [0_u8; 2048];
                let _ = stream.read(&mut request).await.expect("read the probe");
                stream
                    .write_all(answer.as_bytes())
                    .await
                    .expect("answer the probe");
            }
        });
        let outcome =
            run_local_probe_accepting(proxy_address, None, Vec::new(), blocks, accepted, None)
                .await;
        proxy.abort();
        outcome
    }

    /// A managed check answered by a sign-in or password page, in front of an
    /// application the runtime probes report as `runtime_reason`.
    async fn gate_answered(
        status_line: &str,
        headers: &str,
        accepted: Option<&[&str]>,
        runtime_reason: Option<&str>,
    ) -> StatusCheckCompletedJob {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local proxy listener");
        let proxy_address = listener.local_addr().expect("read proxy address");
        let answer = format!(
            "HTTP/1.1 {status_line}\r\n{headers}Connection: close\r\nContent-Length: 0\r\n\r\n"
        );
        let proxy = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.expect("accept the probe");
                let mut request = [0_u8; 2048];
                let _ = stream.read(&mut request).await.expect("read the probe");
                stream
                    .write_all(answer.as_bytes())
                    .await
                    .expect("answer the probe");
            }
        });
        let (check, _) = run_local_probe_accepting(
            proxy_address,
            None,
            Vec::new(),
            false,
            accepted,
            Some(runtime_reason),
        )
        .await;
        proxy.abort();
        check
    }

    /// Run one managed check of `proj-env-1.localho.st` through local proxy
    /// listeners at `http_address` (and `tls_address`, trusted through
    /// `tls_roots`), with the project's IP access policy answering `blocks`.
    async fn run_local_probe(
        http_address: SocketAddr,
        tls_address: Option<SocketAddr>,
        tls_roots: Vec<reqwest::Certificate>,
        blocks: bool,
    ) -> (StatusCheckCompletedJob, Vec<std::net::IpAddr>) {
        run_local_probe_accepting(http_address, tls_address, tls_roots, blocks, None, None).await
    }

    async fn run_local_probe_accepting(
        http_address: SocketAddr,
        tls_address: Option<SocketAddr>,
        tls_roots: Vec<reqwest::Certificate>,
        blocks: bool,
        accepted: Option<&[&str]>,
        // What the runtime probes say when a gate answered and they are asked.
        runtime: Option<Option<&str>>,
    ) -> (StatusCheckCompletedJob, Vec<std::net::IpAddr>) {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let mut monitor = make_monitor(1, Some(1));
        monitor.is_managed = true;
        monitor.accepted_statuses = accepted.map(|patterns| serde_json::json!(patterns));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![make_env(1, false)]])
            .append_query_results([vec![health_probe_deployment()]])
            .append_query_results([Vec::<deployment_containers::Model>::new()])
            .append_query_results([vec![health_probe_counts(1, 1)]])
            .append_query_results([vec![settings_row(temps_config::AppSettings {
                preview_domain: "localho.st".into(),
                external_url: None,
                ..temps_config::AppSettings::default()
            })]]);
        let db = match runtime {
            Some(reason) => {
                let rows: Vec<std::collections::BTreeMap<&str, sea_orm::Value>> = reason
                    .map(|reason| [("reason", reason.into())].into())
                    .into_iter()
                    .collect();
                db.append_query_results([rows])
            }
            None => db,
        };
        let db = Arc::new(persisted_check(db, &monitor, "degraded").into_connection());
        let config = temps_config::ServerConfig::new(
            http_address.to_string(),
            "postgres://localhost/test".to_string(),
            tls_address.map(|address| address.to_string()),
            None,
        )
        .expect("build test ServerConfig");
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(config),
            db.clone(),
        ));
        let addresses: Arc<dyn EnvironmentAddresses> = Arc::new(FixedAddress(settled(
            None,
            Some("proj-env-1.localho.st only resolves to this computer"),
        )));
        let ip_access = Arc::new(FixedIpAccess {
            blocks,
            asked: std::sync::Mutex::new(Vec::new()),
        });
        let queue = Arc::new(CaptureCheck::default());
        HealthCheckService::check_monitor_with(
            db,
            config_service,
            monitor,
            queue.clone(),
            ProbeLookups {
                addresses: Some(addresses),
                ip_access: Some(ip_access.clone()),
                tls_roots,
            },
        )
        .await
        .expect("the check is recorded");
        let check = queue
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .expect("a check was emitted");
        let asked = ip_access
            .asked
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        (check, asked)
    }

    /// The first attempt is upgraded to HTTPS and answered with 503 through
    /// the TLS listener; the retry goes out over HTTP again and gets 403.
    /// That 403 came through the HTTP listener, so the policy is asked about
    /// its address (IPv4 loopback), not the TLS listener's (IPv6 loopback).
    #[tokio::test]
    async fn a_retry_is_explained_by_the_listener_it_went_through() {
        let hostname = "proj-env-1.localho.st";
        let Ok(tls_listener) = tokio::net::TcpListener::bind("[::1]:0").await else {
            println!("IPv6 loopback is not available here, skipping");
            return;
        };
        let tls_address = tls_listener
            .local_addr()
            .expect("read TLS listener address");
        let (acceptor, root) = test_tls_acceptor(hostname);
        let tls = tokio::spawn(async move {
            let (stream, _) = tls_listener
                .accept()
                .await
                .expect("accept the HTTPS follow-up");
            let mut stream = acceptor.accept(stream).await.expect("TLS handshake");
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).await.expect("read the follow-up");
            stream
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .expect("answer the follow-up");
        });

        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind HTTP listener");
        let http_address = http_listener
            .local_addr()
            .expect("read HTTP listener address");
        let http = tokio::spawn(async move {
            // First the proxy's own force-HTTPS redirect, then a refusal.
            for answer in ["redirect", "refuse"] {
                let (mut stream, _) = http_listener.accept().await.expect("accept the probe");
                let mut request = [0_u8; 2048];
                let size = stream.read(&mut request).await.expect("read the probe");
                let request = String::from_utf8_lossy(&request[..size]).to_string();
                let response = if answer == "redirect" {
                    let path = request
                        .split_whitespace()
                        .nth(1)
                        .expect("request line has a path");
                    format!(
                        "HTTP/1.1 301 Moved Permanently\r\nLocation: https://{hostname}{path}\r\n\
                         X-Temps-Proxy-Https-Redirect: 1\r\nX-Temps-Proxy-Probe-Capable: 1\r\n\
                         Connection: close\r\nContent-Length: 0\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                        .to_string()
                };
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("answer the probe");
            }
        });

        let (check, asked) =
            run_local_probe(http_address, Some(tls_address), vec![root], true).await;
        http.await.expect("both HTTP attempts were answered");
        tls.await.expect("the HTTPS follow-up was answered");

        assert_eq!(check.status, UNVERIFIED_STATUS);
        assert_eq!(
            asked,
            vec!["127.0.0.1".parse::<std::net::IpAddr>().expect("ip")],
            "asked about the TLS listener's address instead of the HTTP one"
        );
        let message = check.error_message.expect("a reason is recorded");
        assert!(message.contains("connects from 127.0.0.1"), "{message}");
    }

    #[tokio::test]
    async fn a_check_refused_by_the_projects_ip_list_says_so() {
        let (check, asked) = refused_local_probe(true).await;
        assert_eq!(check.status, UNVERIFIED_STATUS);
        // The policy is asked about the address the probe connected from:
        // the listener's own address, here loopback.
        assert_eq!(
            asked,
            vec!["127.0.0.1".parse::<std::net::IpAddr>().expect("ip")]
        );
        let message = check.error_message.expect("a reason is recorded");
        assert!(
            message.starts_with(
                "Blocked by this project's IP access list: Temps' uptime monitor connects from \
                 127.0.0.1, which the list does not allow"
            ),
            "{message}"
        );
        assert!(message.contains("Add 127.0.0.1/32"), "{message}");
        assert!(!message.contains("(after 1 attempts)"), "{message}");
    }

    const FROM_APP: &str =
        "X-Temps-Proxy-Probe-Capable: 1\r\nX-Temps-Proxy-Response-Source: application\r\n";

    #[tokio::test]
    async fn a_403_the_ip_list_does_not_explain_is_unverified_unless_the_app_sent_it() {
        let (check, asked) = refused_local_probe(false).await;
        assert_eq!(check.status, UNVERIFIED_STATUS);
        assert_eq!(asked.len(), 1);
        let message = check.error_message.expect("a reason is recorded");
        assert!(
            message.starts_with("Temps answered HTTP 403 itself"),
            "{message}"
        );

        // The application's own 403 is its answer, and no access list is
        // asked about it.
        let (check, asked) = local_probe_answered("403 Forbidden", FROM_APP, None, true).await;
        assert_eq!(check.status, "operational");
        assert_eq!(check.error_message.as_deref(), Some("Returning HTTP 403"));
        assert!(asked.is_empty(), "{asked:?}");
    }

    /// The same 404, from the application and from Temps, under the default.
    #[tokio::test]
    async fn only_the_applications_own_4xx_is_healthy() {
        for (status_line, code) in [
            ("401 Unauthorized", 401),
            ("404 Not Found", 404),
            ("429 Too Many Requests", 429),
        ] {
            let (check, _) = local_probe_answered(status_line, FROM_APP, None, false).await;
            assert_eq!(check.status, "operational", "{status_line}");
            assert_eq!(
                check.error_message,
                Some(format!("Returning HTTP {code}")),
                "{status_line}"
            );
        }
        for (source, expected) in [
            ("no-route", "degraded"),
            ("access-rules", UNVERIFIED_STATUS),
            ("rate-limit", UNVERIFIED_STATUS),
            ("shield", UNVERIFIED_STATUS),
            ("something-newer", UNVERIFIED_STATUS),
        ] {
            let headers = format!("X-Temps-Proxy-Response-Source: {source}\r\n");
            let (check, _) = local_probe_answered("404 Not Found", &headers, None, false).await;
            assert_eq!(check.status, expected, "{source}");
            assert!(check.error_message.is_some(), "{source}");
        }
    }

    /// A proxy that does not name the source yet: believed on everything but
    /// a 4xx, and its 5xx is still an outage.
    #[tokio::test]
    async fn an_older_proxy_does_not_turn_a_4xx_healthy_or_failing() {
        let capable = "X-Temps-Proxy-Probe-Capable: 1\r\n";
        for (status_line, expected) in [
            ("200 OK", "operational"),
            ("404 Not Found", UNVERIFIED_STATUS),
            ("503 Service Unavailable", "major_outage"),
        ] {
            let (check, _) = local_probe_answered(status_line, capable, None, false).await;
            assert_eq!(check.status, expected, "{status_line}");
        }
    }

    #[tokio::test]
    async fn a_monitor_accepting_only_200_fails_on_anything_else_and_says_so() {
        let only = Some(&["200"][..]);
        let (check, _) = local_probe_answered("200 OK", FROM_APP, only, false).await;
        assert_eq!(check.status, "operational");
        assert_eq!(check.error_message, None);
        for (status_line, code) in [
            ("204 No Content", 204),
            ("302 Found", 302),
            ("404 Not Found", 404),
        ] {
            let (check, _) = local_probe_answered(status_line, FROM_APP, only, false).await;
            assert_eq!(check.status, "degraded", "{status_line}");
            assert_eq!(
                check.error_message,
                Some(format!("HTTP {code}, expected 200"))
            );
        }
    }

    const PASSWORD_PAGE: &str = "X-Temps-Proxy-Response-Source: password\r\n";
    const SIGN_IN_REDIRECT: &str = "X-Temps-Proxy-Response-Source: sign-in\r\n\
         Location: https://console.example.com/ingress/login?ts=1\r\n";
    const SIGNED_IN_ADDRESS: &str =
        "X-Temps-Gate: sign-in\r\nLocation: https://console.example.com/gate\r\n";

    /// The page Temps puts in front of an application is what its owner asked
    /// for, so it is healthy and says what was not checked.
    #[tokio::test]
    async fn temps_own_sign_in_and_password_pages_are_healthy() {
        for (status_line, headers, note) in [
            (
                "200 OK",
                PASSWORD_PAGE,
                "Temps' password page answered; the application behind it was not checked",
            ),
            (
                "303 See Other",
                SIGN_IN_REDIRECT,
                "Temps' sign-in answered; the application behind it was not checked",
            ),
            (
                "302 Found",
                SIGNED_IN_ADDRESS,
                "Behind sign-in: this address only lets in people who sign in",
            ),
            (
                "403 Forbidden",
                "X-Temps-Gate: access\r\n",
                "Behind sign-in: this address only lets in people who sign in",
            ),
        ] {
            let check = gate_answered(status_line, headers, None, None).await;
            assert_eq!(check.status, "operational", "{headers}");
            let message = check.error_message.expect("the note is recorded");
            assert!(message.starts_with(note), "{message}");
        }
    }

    #[tokio::test]
    async fn a_gate_is_judged_by_the_accepted_list() {
        let only = Some(&["200"][..]);
        let check = gate_answered("200 OK", PASSWORD_PAGE, only, None).await;
        assert_eq!(check.status, "operational");
        for (status_line, headers, message) in [
            (
                "303 See Other",
                SIGN_IN_REDIRECT,
                "HTTP 303 from Temps' sign-in, expected 200",
            ),
            (
                "302 Found",
                SIGNED_IN_ADDRESS,
                "HTTP 302 from the sign-in in front of this address, expected 200",
            ),
        ] {
            let check = gate_answered(status_line, headers, only, None).await;
            assert_eq!(check.status, "degraded", "{headers}");
            assert_eq!(check.error_message.as_deref(), Some(message));
            // A known outage behind it is one whatever the list says.
            let check = gate_answered(status_line, headers, only, Some("not_running")).await;
            assert_eq!(check.status, "major_outage", "{headers}");
        }
    }

    /// A refusal by Temps must be recognised on a check that leaves the server
    /// even when the list does not accept its status.
    #[test]
    fn a_direct_answer_that_may_be_temps_own_is_confirmed() {
        for (code, is_accepted, may_be_a_gate, expected) in [
            (200, true, false, false),
            (200, true, true, true),
            (303, false, true, true),
            (302, true, false, false),
            (403, true, false, true),
            (403, false, false, true),
            (503, false, false, false),
            (503, false, true, false),
            (503, true, false, true),
        ] {
            assert_eq!(
                needs_confirmation(code, is_accepted, may_be_a_gate),
                expected,
                "{code} {is_accepted} {may_be_a_gate}"
            );
        }
    }

    /// The guard: the page in front answers, but Temps knows nothing is alive
    /// behind it, from the route or from the runtime probes.
    #[tokio::test]
    async fn a_gate_in_front_of_a_dead_application_is_an_outage() {
        for (status_line, headers) in [
            ("200 OK", "X-Temps-Proxy-Response-Source: no-backend\r\n"),
            (
                "303 See Other",
                "X-Temps-Proxy-Response-Source: no-backend\r\n",
            ),
            (
                "302 Found",
                "X-Temps-Gate: sign-in\r\nX-Temps-Proxy-Response-Source: no-backend\r\n",
            ),
        ] {
            let (check, _) = local_probe_answered(status_line, headers, None, false).await;
            assert_eq!(check.status, "major_outage", "{headers}");
            let message = check.error_message.expect("a reason");
            assert!(message.contains("no running container"), "{message}");
        }
        for (reason, said) in [
            ("not_running", "its container is not running"),
            ("connection_failed", "refuses connections"),
            ("probe_timeout", "does not answer its health check"),
        ] {
            for (status_line, headers) in [
                ("200 OK", PASSWORD_PAGE),
                ("303 See Other", SIGN_IN_REDIRECT),
                ("302 Found", SIGNED_IN_ADDRESS),
            ] {
                let check = gate_answered(status_line, headers, None, Some(reason)).await;
                assert_eq!(check.status, "major_outage", "{headers} {reason}");
                let message = check.error_message.expect("a reason");
                assert!(message.contains(said), "{message}");
            }
        }
    }

    /// A refusal to show the sign-in or password page is like any refusal.
    #[tokio::test]
    async fn a_gate_that_refuses_the_check_is_unverified() {
        for headers in [PASSWORD_PAGE, SIGN_IN_REDIRECT] {
            let (check, _) = local_probe_answered("403 Forbidden", headers, None, false).await;
            assert_eq!(check.status, UNVERIFIED_STATUS, "{headers}");
        }
    }

    /// Redirects are judged, never followed: an application's 302 to a page
    /// that would answer 200 is still a 302.
    #[tokio::test]
    async fn an_applications_redirect_is_not_followed() {
        let headers = format!("{FROM_APP}Location: /login\r\n");
        for (accepted, expected) in [
            (None, "operational"),
            (Some(&["2xx", "3xx"][..]), "operational"),
            (Some(&["200"][..]), "degraded"),
        ] {
            let (check, _) = local_probe_answered("302 Found", &headers, accepted, false).await;
            assert_eq!(check.status, expected, "{accepted:?}");
        }
    }

    /// The proxy's own upgrade to HTTPS is Temps', not the application's: a
    /// monitor that accepts only 200 judges what answered over HTTPS.
    #[tokio::test]
    async fn only_200_judges_the_answer_behind_the_https_upgrade_of_the_proxy() {
        let hostname = "proj-env-1.localho.st";
        for (status_line, expected) in [("200 OK", "operational"), ("404 Not Found", "degraded")] {
            let tls_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind TLS listener");
            let tls_address = tls_listener.local_addr().expect("TLS address");
            let (acceptor, root) = test_tls_acceptor(hostname);
            let answer = format!(
                "HTTP/1.1 {status_line}\r\n{FROM_APP}Connection: close\r\nContent-Length: 0\r\n\r\n"
            );
            let tls = tokio::spawn(async move {
                let (stream, _) = tls_listener.accept().await.expect("accept the follow-up");
                let mut stream = acceptor.accept(stream).await.expect("TLS handshake");
                let mut request = [0_u8; 2048];
                let _ = stream.read(&mut request).await.expect("read the follow-up");
                stream
                    .write_all(answer.as_bytes())
                    .await
                    .expect("answer the follow-up");
            });
            let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind HTTP listener");
            let http_address = http_listener.local_addr().expect("HTTP address");
            let http = tokio::spawn(async move {
                let (mut stream, _) = http_listener.accept().await.expect("accept the probe");
                let mut request = [0_u8; 2048];
                let size = stream.read(&mut request).await.expect("read the probe");
                let request = String::from_utf8_lossy(&request[..size]).to_string();
                let path = request
                    .split_whitespace()
                    .nth(1)
                    .expect("a path")
                    .to_string();
                let response = format!(
                    "HTTP/1.1 301 Moved Permanently\r\nLocation: https://{hostname}{path}\r\n\
                     X-Temps-Proxy-Https-Redirect: 1\r\nX-Temps-Proxy-Probe-Capable: 1\r\n\
                     Connection: close\r\nContent-Length: 0\r\n\r\n"
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("answer the probe");
            });
            let (check, _) = run_local_probe_accepting(
                http_address,
                Some(tls_address),
                vec![root],
                false,
                Some(&["200"]),
                None,
            )
            .await;
            http.await.expect("the HTTP probe was answered");
            tls.await.expect("the follow-up was answered");
            assert_eq!(check.status, expected, "{status_line}: {check:?}");
        }
    }

    /// Temps' own answers to a probe that went straight to the public
    /// address: one signed question tells them from the application's.
    #[tokio::test]
    async fn a_direct_answer_is_judged_as_temps_only_when_temps_says_so() {
        for (header, expected) in [
            (
                "X-Temps-Proxy-Response-Source: access-rules\r\n",
                Answerer::Temps(Some(temps_core::probe_auth::ResponseSource::AccessRules)),
            ),
            // Nothing in front can claim to be the application.
            (
                "X-Temps-Proxy-Response-Source: application\r\n",
                Answerer::Unproven,
            ),
            ("", Answerer::Unproven),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let address = listener.local_addr().expect("address");
            let answer = format!(
                "HTTP/1.1 403 Forbidden\r\n{header}Connection: close\r\nContent-Length: 0\r\n\r\n"
            );
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut request = [0_u8; 2048];
                let size = stream.read(&mut request).await.expect("read");
                stream.write_all(answer.as_bytes()).await.expect("answer");
                String::from_utf8_lossy(&request[..size]).to_ascii_lowercase()
            });
            let answerer = confirm_direct_answer(
                &reqwest::Client::new(),
                &format!("http://{address}/"),
                "test-key",
            )
            .await;
            assert_eq!(answerer, expected, "{header:?}");
            assert!(server
                .await
                .expect("asked")
                .contains(temps_core::probe_auth::HEADER));
        }
        // Nothing there to ask: the first answer stands.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = closed.local_addr().expect("address");
        drop(closed);
        assert_eq!(
            confirm_direct_answer(
                &reqwest::Client::new(),
                &format!("http://{address}/"),
                "test-key"
            )
            .await,
            Answerer::Unproven
        );
    }

    /// A list that no longer parses must not fail every check of its monitor.
    #[tokio::test]
    async fn an_unreadable_stored_list_falls_back_to_the_default() {
        for stored in [
            serde_json::json!(["nonsense"]),
            serde_json::json!({"a": 1}),
            serde_json::json!("200"),
        ] {
            assert!(stored_accepted_statuses(1, Some(&stored)).is_default());
        }
        assert!(stored_accepted_statuses(1, None).is_default());
    }

    #[test]
    fn an_unverified_check_is_logged_once_and_is_neither_failure_nor_recovery() {
        let latch = KeyedFailureLatch::default();
        // An id no other test uses: the unverified latch is process-wide.
        let id = 990_001;
        report_check_outcome(&latch, id, "major_outage", Some("HTTP 503"));
        assert_eq!(
            report_check_outcome(&latch, id, UNVERIFIED_STATUS, Some("refused")),
            None
        );
        assert!(
            latch.record_success(&id).is_some(),
            "still counted as failing"
        );
        assert!(MONITOR_UNVERIFIED.record_success(&id).is_some());
        report_check_outcome(&latch, id, UNVERIFIED_STATUS, None);
        report_check_outcome(&latch, id, "operational", None);
        assert!(MONITOR_UNVERIFIED.record_success(&id).is_none());
    }

    async fn probe_on_a_local_install(is_managed: bool) {
        let request = probe_answered_by_the_local_proxy(LocalProbe {
            is_managed,
            preview_domain: "localho.st",
            console_url: None,
            address: settled(
                None,
                Some("proj-env-1.localho.st only resolves to this computer"),
            ),
            asks_where_it_runs: true,
        })
        .await;
        assert!(
            request
                .to_ascii_lowercase()
                .contains("host: proj-env-1.localho.st"),
            "{request}"
        );
    }

    /// An install whose app answers this machine's own HTTP listener, and
    /// what reachability says about the address visitors would use.
    struct LocalProbe {
        is_managed: bool,
        preview_domain: &'static str,
        /// The console URL, which the generated address copies its scheme
        /// and port from.
        console_url: Option<&'static str>,
        address: EnvironmentAddress,
        /// Whether the monitor looks up where the deployment runs: it does
        /// with no address, and for a managed monitor with a public one or
        /// one that is not settled.
        asks_where_it_runs: bool,
    }

    /// Runs the check against a local HTTP listener that answers 200 once,
    /// with no TLS listener and no certificate anywhere, and expects it
    /// recorded operational. Returns the request the listener received.
    async fn probe_answered_by_the_local_proxy(install: LocalProbe) -> String {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local proxy listener");
        let proxy_address = listener.local_addr().expect("read proxy address");
        let proxy = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept the probe");
            let mut request = [0_u8; 2048];
            let size = stream.read(&mut request).await.expect("read the probe");
            let request = String::from_utf8_lossy(&request[..size]).to_string();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .expect("answer the probe");
            request
        });
        let mut monitor = make_monitor(1, Some(1));
        monitor.is_managed = install.is_managed;
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![make_env(1, false)]])
            .append_query_results([vec![health_probe_deployment()]]);
        let db = if install.asks_where_it_runs {
            db.append_query_results([Vec::<deployment_containers::Model>::new()])
        } else {
            db
        };
        let db = db
            .append_query_results([vec![health_probe_counts(1, 1)]])
            .append_query_results([vec![settings_row(temps_config::AppSettings {
                preview_domain: install.preview_domain.into(),
                external_url: install.console_url.map(str::to_string),
                ..temps_config::AppSettings::default()
            })]]);
        let db = Arc::new(persisted_check(db, &monitor, "operational").into_connection());
        let config = temps_config::ServerConfig::new(
            proxy_address.to_string(),
            "postgres://localhost/test".to_string(),
            None,
            None,
        )
        .expect("build test ServerConfig");
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(config),
            db.clone(),
        ));
        let addresses: Arc<dyn EnvironmentAddresses> = Arc::new(FixedAddress(install.address));
        HealthCheckService::check_monitor_with(
            db.clone(),
            config_service,
            monitor,
            Arc::new(ExpectStatus("operational")),
            ProbeLookups::with_addresses(addresses),
        )
        .await
        .expect("the check is recorded");
        let request = proxy.await.expect("the local proxy was probed");
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("one owner")
                .into_transaction_log()
        );
        assert!(log.contains("operational"), "{log}");
        assert!(!log.contains(NO_ADDRESS_STATUS), "{log}");
        request
    }

    /// The reported shape: the console is on HTTPS on a port of its own, the
    /// preview domain is `localho.st`, and there is no certificate and no TLS
    /// listener. The generated address is therefore
    /// `https://proj-env-1.localho.st:8443`, which nothing serves. The app
    /// answers this machine's proxy, so it is Up. Before, the probe took its
    /// listener from that URL's scheme and recorded "unverified".
    #[tokio::test]
    async fn an_https_console_on_its_own_port_cannot_make_a_local_app_down() {
        let request = probe_answered_by_the_local_proxy(LocalProbe {
            is_managed: true,
            preview_domain: "localho.st",
            console_url: Some("https://console.example.com:8443"),
            address: settled(
                None,
                Some("proj-env-1.localho.st only resolves to this computer"),
            ),
            asks_where_it_runs: true,
        })
        .await;
        let request = request.to_ascii_lowercase();
        assert!(request.starts_with("get / http/1.1"), "{request}");
        assert!(request.contains("host: proj-env-1.localho.st"), "{request}");
        // With the colon: the signed probe header has the current time in it.
        assert!(!request.contains(":8443"), "{request}");
        // Signed, so the proxy answers with the app, not its HTTPS redirect.
        assert!(
            request.contains(temps_core::probe_auth::HEADER),
            "{request}"
        );
    }

    /// The name visitors use does not resolve at all (`.invalid` never does,
    /// RFC 6761) and nobody was ever given a way in. A managed monitor does
    /// not resolve it: the app answers here, so it is Up. Before, this was
    /// `no_address`, and with a way in that broke, an outage.
    #[tokio::test]
    async fn a_name_that_does_not_resolve_cannot_make_a_managed_monitor_down() {
        for (address, asks_where_it_runs) in [
            // Never given an address.
            (
                settled(
                    None,
                    Some("proj-env-1.apps.example.invalid does not resolve"),
                ),
                true,
            ),
            // A way in was set up and broke: no primary, and no "nothing to
            // check" either. Reachability announces it; the monitor does
            // not. It looks up where the app runs, as the address is not
            // settled, and asks this machine's proxy for one it runs.
            (settled(None, None), true),
        ] {
            let request = probe_answered_by_the_local_proxy(LocalProbe {
                is_managed: true,
                preview_domain: "apps.example.invalid",
                console_url: Some("https://temps.example.invalid"),
                address,
                asks_where_it_runs,
            })
            .await;
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("host: proj-env-1.apps.example.invalid"),
                "{request}"
            );
        }
    }

    /// A custom domain is the primary address and the app runs on this
    /// machine: the domain is not dialled (it does not resolve here, so
    /// dialling it would record an outage). DNS and certificates of the
    /// domain are reachability's to judge.
    #[tokio::test]
    async fn a_managed_monitor_does_not_dial_the_custom_domain_of_an_app_it_runs() {
        let request = probe_answered_by_the_local_proxy(LocalProbe {
            is_managed: true,
            preview_domain: "apps.example.invalid",
            console_url: None,
            address: settled(
                Some(("shop.example.invalid", AddressKind::CustomDomain)),
                None,
            ),
            asks_where_it_runs: true,
        })
        .await;
        let request = request.to_ascii_lowercase();
        assert!(
            request.contains("host: proj-env-1.apps.example.invalid"),
            "{request}"
        );
        assert!(!request.contains("shop.example.invalid"), "{request}");
    }

    /// The same custom domain for an app on a worker: this machine may have
    /// no route to it, so the address is still what is asked, and its broken
    /// DNS is still an outage.
    #[tokio::test]
    async fn an_app_on_a_worker_with_a_public_address_is_still_asked_at_that_address() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let mut monitor = make_monitor(1, Some(1));
        monitor.is_managed = true;
        let on_a_worker: deployment_containers::Model = serde_json::from_value(serde_json::json!({
            "id": 1, "deployment_id": 1, "container_id": "c1", "container_name": "web",
            "health_state": "healthy", "created_at": Utc::now(), "deployed_at": Utc::now(),
            "node_id": 3
        }))
        .expect("a container row");
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![make_env(1, false)]])
            .append_query_results([vec![health_probe_deployment()]])
            .append_query_results([vec![on_a_worker]])
            .append_query_results([vec![health_probe_counts(1, 1)]]);
        let db = Arc::new(persisted_check(db, &monitor, "major_outage").into_connection());
        let addresses: Arc<dyn EnvironmentAddresses> = Arc::new(FixedAddress(settled(
            Some(("shop.example.invalid", AddressKind::CustomDomain)),
            None,
        )));
        let queue = Arc::new(CaptureCheck::default());
        HealthCheckService::check_monitor_with(
            db.clone(),
            test_config_service(&db, "postgres://localhost/test"),
            monitor,
            queue.clone(),
            ProbeLookups::with_addresses(addresses),
        )
        .await
        .expect("the outage is recorded");
        let check = queue
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .expect("a check was emitted");
        assert_eq!(check.status, "major_outage", "{check:?}");
        assert!(
            check
                .error_message
                .as_deref()
                .is_some_and(|message| message.starts_with("DNS resolution failed")),
            "{check:?}"
        );
    }

    /// The same for an app on a worker whose reachable address is the
    /// generated one: it is asked at that address, as before, not through
    /// this machine's proxy.
    #[tokio::test]
    async fn an_app_on_a_worker_with_a_generated_public_address_is_still_asked_at_that_address() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let mut monitor = make_monitor(1, Some(1));
        monitor.is_managed = true;
        let on_a_worker: deployment_containers::Model = serde_json::from_value(serde_json::json!({
            "id": 1, "deployment_id": 1, "container_id": "c1", "container_name": "web",
            "health_state": "healthy", "created_at": Utc::now(), "deployed_at": Utc::now(),
            "node_id": 3
        }))
        .expect("a container row");
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![make_env(1, false)]])
            .append_query_results([vec![health_probe_deployment()]])
            .append_query_results([vec![on_a_worker]])
            .append_query_results([vec![health_probe_counts(1, 1)]])
            .append_query_results([vec![settings_row(temps_config::AppSettings {
                preview_domain: "apps.example.invalid".into(),
                ..temps_config::AppSettings::default()
            })]]);
        let db = Arc::new(persisted_check(db, &monitor, "major_outage").into_connection());
        let addresses: Arc<dyn EnvironmentAddresses> = Arc::new(FixedAddress(settled(
            Some(("shop.apps.example.invalid", AddressKind::Generated)),
            None,
        )));
        let queue = Arc::new(CaptureCheck::default());
        HealthCheckService::check_monitor_with(
            db.clone(),
            test_config_service(&db, "postgres://localhost/test"),
            monitor,
            queue.clone(),
            ProbeLookups::with_addresses(addresses),
        )
        .await
        .expect("the outage is recorded");
        let check = queue
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .expect("a check was emitted");
        // The name was resolved, which a probe through this machine's own
        // proxy never does.
        assert_eq!(check.status, "major_outage", "{check:?}");
        assert!(
            check
                .error_message
                .as_deref()
                .is_some_and(|message| message.starts_with("DNS resolution failed")),
            "{check:?}"
        );
    }

    /// An environment whose address cannot be told just now.
    struct UnknownAddress;

    #[async_trait::async_trait]
    impl EnvironmentAddresses for UnknownAddress {
        async fn address(
            &self,
            project_id: i32,
            environment_id: i32,
        ) -> Result<EnvironmentAddress, temps_core::environment_address::EnvironmentAddressError>
        {
            Err(temps_core::environment_address::EnvironmentAddressError {
                project_id,
                environment_id,
                reason: "the database did not answer".to_string(),
            })
        }
        fn cached(&self, _environment_id: i32) -> Option<EnvironmentAddress> {
            None
        }
        async fn deployment_completed(
            &self,
            _project_id: i32,
            _environment_id: i32,
        ) -> Option<temps_core::environment_address::ReachabilityWarning> {
            None
        }
    }

    /// The address of the environment is not settled for a check: the
    /// lookup fails, the address provider is not registered yet (the first
    /// sweep after a start), or the address is still being checked. None of
    /// them says where the app runs: one on a worker is still asked at its
    /// generated URL, not through this machine's own proxy, which may have
    /// no route to it.
    #[tokio::test]
    async fn an_app_on_a_worker_whose_address_cannot_be_told_is_not_asked_through_the_local_proxy()
    {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let unsettled: [(&str, ProbeLookups); 3] = [
            (
                "the lookup failed",
                ProbeLookups::with_addresses(Arc::new(UnknownAddress)),
            ),
            ("no provider yet", ProbeLookups::default()),
            (
                "still being checked",
                ProbeLookups::with_addresses(Arc::new(FixedAddress(settled(None, None)))),
            ),
        ];
        for (case, lookups) in unsettled {
            let mut monitor = make_monitor(1, Some(1));
            monitor.is_managed = true;
            let on_a_worker: deployment_containers::Model =
                serde_json::from_value(serde_json::json!({
                    "id": 1, "deployment_id": 1, "container_id": "c1", "container_name": "web",
                    "health_state": "healthy", "created_at": Utc::now(), "deployed_at": Utc::now(),
                    "node_id": 3
                }))
                .expect("a container row");
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![make_env(1, false)]])
                .append_query_results([vec![health_probe_deployment()]])
                .append_query_results([vec![on_a_worker]])
                .append_query_results([vec![health_probe_counts(1, 1)]])
                .append_query_results([vec![settings_row(temps_config::AppSettings {
                    preview_domain: "apps.example.invalid".into(),
                    ..temps_config::AppSettings::default()
                })]]);
            let db = Arc::new(persisted_check(db, &monitor, "major_outage").into_connection());
            let queue = Arc::new(CaptureCheck::default());
            HealthCheckService::check_monitor_with(
                db.clone(),
                test_config_service(&db, "postgres://localhost/test"),
                monitor,
                queue.clone(),
                lookups,
            )
            .await
            .expect("the check is recorded");
            let check = queue
                .0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
                .expect("a check was emitted");
            // The name was resolved, which a probe through this machine's
            // own proxy never does.
            assert!(
                check
                    .error_message
                    .as_deref()
                    .is_some_and(|message| message.starts_with("DNS resolution failed")),
                "{case}: {check:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_unresolved_name_with_nothing_set_up_records_no_address() {
        // A monitor created by hand goes where it always went: out over the
        // public internet, whatever the console URL is. The name does not
        // resolve (`.invalid` never does, RFC 6761) and the environment was
        // never given an address, so the failure is `no_address` rather than
        // an outage. (A managed monitor no longer resolves the name at all.)
        use sea_orm::{DatabaseBackend, MockDatabase};
        for external_url in [None, Some("https://temps.example.invalid".to_string())] {
            let is_managed = false;
            let mut monitor = make_monitor(1, Some(1));
            monitor.is_managed = is_managed;
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![make_env(1, false)]])
                .append_query_results([vec![health_probe_deployment()]])
                .append_query_results([Vec::<deployment_containers::Model>::new()])
                .append_query_results([vec![health_probe_counts(1, 1)]])
                .append_query_results([vec![settings_row(temps_config::AppSettings {
                    preview_domain: "apps.example.invalid".into(),
                    external_url,
                    ..temps_config::AppSettings::default()
                })]]);
            let db = Arc::new(persisted_check(db, &monitor, NO_ADDRESS_STATUS).into_connection());
            let addresses: Arc<dyn EnvironmentAddresses> = Arc::new(FixedAddress(settled(
                None,
                Some("proj-env-1.apps.example.invalid does not resolve"),
            )));
            HealthCheckService::check_monitor_with(
                db.clone(),
                test_config_service(&db, "postgres://localhost/test"),
                monitor,
                Arc::new(ExpectStatus(NO_ADDRESS_STATUS)),
                ProbeLookups::with_addresses(addresses),
            )
            .await
            .expect("no_address is recorded");
            let log = format!(
                "{:?}",
                Arc::try_unwrap(db)
                    .expect("one owner")
                    .into_transaction_log()
            );
            assert!(log.contains("no_address"), "managed={is_managed}: {log}");
        }
    }

    #[tokio::test]
    async fn health_probe_of_a_broken_way_in_records_an_outage_not_no_address() {
        // ADR 068 D4, for a monitor created by hand: the primary was a tunnel
        // host and the tunnel is now in error. Reachability gives no primary
        // and no `no_address` reason -- a way in was set up and broke -- so
        // the monitor probes the generated URL as before and records the
        // outage. (A managed monitor asks the local proxy instead: see
        // `a_name_that_does_not_resolve_cannot_make_a_managed_monitor_down`.)
        use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
        struct ExpectOutage;
        #[async_trait::async_trait]
        impl JobQueue for ExpectOutage {
            async fn send(&self, job: Job) -> Result<(), QueueError> {
                match job {
                    Job::StatusCheckCompleted(job) => {
                        assert_eq!(job.status, "major_outage");
                        assert_ne!(job.error_message.as_deref(), Some(NO_ADDRESS_MESSAGE));
                    }
                    _ => panic!("only the outage check is emitted"),
                }
                Ok(())
            }
            fn subscribe(&self) -> Box<dyn JobReceiver> {
                panic!("not used")
            }
        }
        let monitor = make_monitor(1, Some(1));
        let now = Utc::now();
        // `.invalid` never resolves (RFC 6761), so the probe fails without
        // reaching any network.
        let settings = temps_entities::settings::Model {
            id: 1,
            data: temps_config::AppSettings {
                preview_domain: "apps.example.invalid".into(),
                ..temps_config::AppSettings::default()
            }
            .to_json(),
            created_at: now,
            updated_at: now,
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![make_env(1, false)]])
                .append_query_results([vec![health_probe_deployment()]])
                .append_query_results([vec![health_probe_counts(1, 1)]])
                .append_query_results([vec![settings]])
                // persist_check_if_current
                .append_query_results([vec![monitor.clone()]])
                .append_query_results([vec![make_env(1, false)]])
                .append_query_results([vec![health_probe_deployment()]])
                .append_query_results([vec![monitor.clone()]])
                .append_query_results([vec![status_checks::Model {
                    id: 1,
                    monitor_id: 1,
                    status: "major_outage".into(),
                    checked_at: now,
                    created_at: now,
                    response_time_ms: None,
                    error_message: Some("DNS resolution failed".into()),
                    http_status: None,
                    checked_subject: None,
                }]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let addresses: Arc<dyn EnvironmentAddresses> = Arc::new(FixedAddress(settled(None, None)));
        HealthCheckService::check_monitor_with(
            db.clone(),
            test_config_service(&db, "postgres://localhost/test"),
            monitor,
            Arc::new(ExpectOutage),
            ProbeLookups::with_addresses(addresses),
        )
        .await
        .expect("the outage is recorded");
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("one owner")
                .into_transaction_log()
        );
        assert!(log.contains("major_outage"), "{log}");
        assert!(!log.contains(NO_ADDRESS_STATUS), "{log}");
    }

    struct RejectHealthProbeJobs;
    #[async_trait::async_trait]
    impl JobQueue for RejectHealthProbeJobs {
        async fn send(&self, _job: Job) -> Result<(), QueueError> {
            match _job {
                Job::StatusCheckCompleted(job) => assert_eq!(job.status, "not_applicable"),
                _ => panic!("portless HTTP monitoring must only retire its old HTTP state"),
            }
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn JobReceiver> {
            panic!("probe test does not subscribe")
        }
    }

    #[tokio::test]
    async fn health_probe_http_monitor_only_skips_deployments_with_no_declared_ports() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        for (containers, ports, portless) in
            [(2, 0, true), (2, 1, false), (2, 2, false), (0, 0, false)]
        {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![health_probe_counts(containers, ports)]])
                .into_connection();
            assert_eq!(
                HealthCheckService::is_portless_deployment(&db, 1)
                    .await
                    .unwrap(),
                portless
            );
        }
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("probe metadata unavailable".into())])
            .into_connection();
        assert!(HealthCheckService::is_portless_deployment(&db, 1)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_environment_recheck_selects_monitor_and_skips_paused_deployment() {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();

        let project = temps_entities::projects::ActiveModel {
            name: Set("Paused Skip Test".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            slug: Set("paused-skip-test".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            directory: Set("/test".to_string()),
            main_branch: Set("main".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set("paused-skip-test-production".to_string()),
            host: Set("paused-skip-test-production.test.local".to_string()),
            upstreams: Set(UpstreamList::default()),
            branch: Set(Some("main".to_string())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("paused-skip-test-1".to_string()),
            state: Set("paused".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        let mut active_environment: environments::ActiveModel = environment.clone().into();
        active_environment.current_deployment_id = Set(Some(deployment.id));
        let environment = active_environment.update(db.as_ref()).await.unwrap();

        let monitor = status_monitors::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(Some(environment.id)),
            name: Set("production health".to_string()),
            monitor_type: Set("web".to_string()),
            check_interval_seconds: Set(60),
            is_active: Set(true),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        let config_service = test_config_service(&db, &test_db.database_url);
        let job_queue: Arc<dyn temps_core::JobQueue> = Arc::new(NeverJobQueue);
        let health_check_service =
            HealthCheckService::new(db.clone(), config_service, job_queue, test_target_checks())
                .expect("test HTTP client should build");

        // If the paused check were skipped or stale, this would try to hit
        // `paused-skip-test-production.test.local`, which doesn't resolve —
        // the call would still return `Ok(())` (check_monitor treats a
        // failed request as a recorded outage, not an error) but it would
        // insert a `status_checks` row. Assert none was written instead of
        // asserting on the return value, so the test fails loudly if the
        // guard regresses instead of passing for the wrong reason.
        let checked = health_check_service
            .check_monitors_for_environment(project.id, environment.id)
            .await
            .expect("post-deploy environment recheck should succeed");
        assert_eq!(checked, 1, "the environment's active monitor is selected");

        let checks = status_checks::Entity::find()
            .filter(status_checks::Column::MonitorId.eq(monitor.id))
            .all(db.as_ref())
            .await
            .unwrap();
        assert!(
            checks.is_empty(),
            "check_monitor must not perform an HTTP check against a paused deployment"
        );
    }

    /// Regression test for the mid-check race Greptile flagged: `check_monitor`'s
    /// own paused guard only runs once, before the HTTP request — but that
    /// request (with up to 3 retries) can take several seconds, long enough
    /// for a pause to land in between. `record_check` must re-check live,
    /// right before persisting any outcome, regardless of what the caller
    /// observed earlier. Exercise `record_check` directly (rather than the
    /// full `check_monitor`, whose early guard would trivially skip a
    /// deployment that's already paused at entry) so this only passes if the
    /// *late* guard inside `record_check` itself is the one doing the work.
    #[tokio::test]
    async fn test_record_check_skips_paused_deployment_mid_check() {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();

        let project = temps_entities::projects::ActiveModel {
            name: Set("Mid-Check Pause Test".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            slug: Set("mid-check-pause-test".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            directory: Set("/test".to_string()),
            main_branch: Set("main".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set("mid-check-pause-test-production".to_string()),
            host: Set("mid-check-pause-test-production.test.local".to_string()),
            upstreams: Set(UpstreamList::default()),
            branch: Set(Some("main".to_string())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        // Deployment starts NOT paused — modeling "check_monitor's early
        // guard saw a running deployment and proceeded to the HTTP request".
        // It's paused (below) only after that point, simulating the pause
        // landing while the check is in flight.
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("mid-check-pause-test-1".to_string()),
            state: Set("deployed".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        let mut active_environment: environments::ActiveModel = environment.clone().into();
        active_environment.current_deployment_id = Set(Some(deployment.id));
        active_environment.update(db.as_ref()).await.unwrap();

        let monitor = status_monitors::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(Some(environment.id)),
            name: Set("production health".to_string()),
            monitor_type: Set("web".to_string()),
            check_interval_seconds: Set(60),
            is_active: Set(true),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        // Pause lands mid-check, after the (simulated) early guard already
        // passed.
        let mut active_deployment: deployments::ActiveModel = deployment.clone().into();
        active_deployment.state = Set("paused".to_string());
        active_deployment.update(db.as_ref()).await.unwrap();

        let job_queue: Arc<dyn temps_core::JobQueue> = Arc::new(NeverJobQueue);

        let result = HealthCheckService::record_check(
            &db,
            MonitorProbeSnapshot {
                monitor_id: monitor.id,
                deployment_id: deployment.id,
                monitor_updated_at: monitor.updated_at,
                checked_subject: monitor.checked_subject(),
            },
            CheckOutcome::new(
                "major_outage",
                Some(5000),
                Some("Connection failed".to_string()),
            ),
            &job_queue,
        )
        .await;
        assert!(result.is_ok());

        let checks = status_checks::Entity::find()
            .filter(status_checks::Column::MonitorId.eq(monitor.id))
            .all(db.as_ref())
            .await
            .unwrap();
        assert!(
            checks.is_empty(),
            "record_check must not persist a check result for a deployment paused mid-check, \
             even when the caller's own paused guard already passed"
        );
    }

    #[tokio::test]
    async fn test_record_check_discards_result_from_replaced_deployment() {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let project = temps_entities::projects::ActiveModel {
            name: Set("Deployment Replacement Test".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            slug: Set("deployment-replacement-test".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            directory: Set("/test".to_string()),
            main_branch: Set("main".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set("deployment-replacement-test-production".to_string()),
            host: Set("deployment-replacement-test-production.test.local".to_string()),
            upstreams: Set(UpstreamList::default()),
            branch: Set(Some("main".to_string())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let old_deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("replacement-old".to_string()),
            state: Set("deployed".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let current_deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("replacement-current".to_string()),
            state: Set("deployed".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let environment_id = environment.id;
        let mut active_environment: environments::ActiveModel = environment.into();
        active_environment.current_deployment_id = Set(Some(current_deployment.id));
        active_environment.update(db.as_ref()).await.unwrap();
        let monitor = status_monitors::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(Some(environment_id)),
            name: Set("production health".to_string()),
            monitor_type: Set("web".to_string()),
            check_interval_seconds: Set(60),
            is_active: Set(true),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let job_queue: Arc<dyn temps_core::JobQueue> = Arc::new(NeverJobQueue);

        HealthCheckService::record_check(
            &db,
            MonitorProbeSnapshot {
                monitor_id: monitor.id,
                deployment_id: old_deployment.id,
                monitor_updated_at: monitor.updated_at,
                checked_subject: monitor.checked_subject(),
            },
            CheckOutcome::new(
                "major_outage",
                Some(5000),
                Some("stale failure".to_string()),
            ),
            &job_queue,
        )
        .await
        .unwrap();

        let checks = status_checks::Entity::find()
            .filter(status_checks::Column::MonitorId.eq(monitor.id))
            .all(db.as_ref())
            .await
            .unwrap();
        assert!(
            checks.is_empty(),
            "a result started for an older deployment must not become current status"
        );

        let probed_monitor_updated_at = monitor.updated_at;
        let mut changed_monitor: status_monitors::ActiveModel = monitor.clone().into();
        changed_monitor.check_path = Set(Some("/ready".to_string()));
        changed_monitor.update(db.as_ref()).await.unwrap();
        HealthCheckService::record_check(
            &db,
            MonitorProbeSnapshot {
                monitor_id: monitor.id,
                deployment_id: current_deployment.id,
                monitor_updated_at: probed_monitor_updated_at,
                checked_subject: monitor.checked_subject(),
            },
            CheckOutcome::new(
                "major_outage",
                Some(5000),
                Some("result from the old path".to_string()),
            ),
            &job_queue,
        )
        .await
        .unwrap();
        let checks = status_checks::Entity::find()
            .filter(status_checks::Column::MonitorId.eq(monitor.id))
            .all(db.as_ref())
            .await
            .unwrap();
        assert!(
            checks.is_empty(),
            "a result from a monitor path changed mid-probe must be discarded"
        );

        // A result that is saved is reported with its place in the history,
        // so outage detection finds it without searching every partition.
        let monitor = status_monitors::Entity::find_by_id(monitor.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        let captured = Arc::new(CaptureCheck::default());
        let job_queue: Arc<dyn temps_core::JobQueue> = captured.clone();
        HealthCheckService::record_check(
            &db,
            MonitorProbeSnapshot {
                monitor_id: monitor.id,
                deployment_id: current_deployment.id,
                monitor_updated_at: monitor.updated_at,
                checked_subject: monitor.checked_subject(),
            },
            CheckOutcome::new("major_outage", Some(5000), Some("refused".to_string())),
            &job_queue,
        )
        .await
        .unwrap();
        let saved = status_checks::Entity::find()
            .filter(status_checks::Column::MonitorId.eq(monitor.id))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("the current result is saved");
        let reported = captured.0.lock().unwrap().take().expect("a completion");
        assert_eq!(
            reported.check,
            Some(SavedStatusCheck {
                id: saved.id,
                checked_at: saved.checked_at,
            })
        );
    }

    /// Helper: minimal project + environment for the claim tests below.
    async fn seed_project_and_environment(
        db: &Arc<DatabaseConnection>,
        slug: &str,
        on_demand: bool,
    ) -> (temps_entities::projects::Model, environments::Model) {
        let project = temps_entities::projects::ActiveModel {
            name: Set(slug.to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            slug: Set(slug.to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            directory: Set("/test".to_string()),
            main_branch: Set("main".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        let deployment_config = if on_demand {
            Some(temps_entities::deployment_config::DeploymentConfig {
                on_demand: true,
                idle_timeout_seconds: 60,
                ..Default::default()
            })
        } else {
            Some(temps_entities::deployment_config::DeploymentConfig::default())
        };

        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set(format!("{slug}-production")),
            host: Set(format!("{slug}-production.test.local")),
            upstreams: Set(UpstreamList::default()),
            branch: Set(Some("main".to_string())),
            deployment_config: Set(deployment_config),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        (project, environment)
    }

    /// What the runtime probes know outweighs a gate only when all of them say
    /// the containers are dead, and say it now.
    #[tokio::test]
    async fn only_a_fresh_verdict_on_every_container_is_a_runtime_outage() {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) =
            seed_project_and_environment(&db, "runtime-outage-test", false).await;
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("runtime-outage".to_string()),
            state: Set("completed".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let probe = MonitorProbeSnapshot {
            monitor_id: 1,
            deployment_id: deployment.id,
            monitor_updated_at: Utc::now(),
            checked_subject: 0,
        };
        let sql = |statement: String| {
            let db = db.clone();
            async move { db.execute_unprepared(&statement).await.unwrap() }
        };
        assert_eq!(runtime_outage(&db, &probe).await, None, "never probed");

        const REVISION: &str = "00000000-0000-4000-8000-000000000001";
        sql(format!(
            "INSERT INTO runtime_health_revisions \
             (id, deployment_id, environment_id, project_id, configuration) \
             VALUES ('{REVISION}', {}, {}, {}, '{{\"kind\":\"tcp\"}}')",
            deployment.id, environment.id, project.id
        ))
        .await;
        sql(format!(
            "INSERT INTO runtime_health_environments (environment_id, revision_id) \
             VALUES ({}, '{REVISION}')",
            environment.id
        ))
        .await;
        assert_eq!(runtime_outage(&db, &probe).await, None, "no container");
        for name in ["web-1", "web-2"] {
            let container = deployment_containers::ActiveModel {
                deployment_id: Set(deployment.id),
                container_id: Set(name.to_string()),
                container_name: Set(name.to_string()),
                container_port: Set(Some(3000)),
                status: Set(Some("running".to_string())),
                deployed_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            sql(format!(
                "INSERT INTO runtime_health_assignments \
                 (id, revision_id, container_record_id, state, reason, valid_until, lease_until) \
                 VALUES (gen_random_uuid(), '{REVISION}', {}, 'unhealthy', 'not_running', \
                         NOW() + INTERVAL '1 hour', NOW() + INTERVAL '1 hour')",
                container.id
            ))
            .await;
        }
        let dead = Some("its container is not running");
        assert_eq!(runtime_outage(&db, &probe).await, dead);

        for (change, back) in [
            // One replica alive, or not known to be dead.
            (
                "UPDATE runtime_health_assignments SET state = 'healthy' WHERE id = \
                 (SELECT id FROM runtime_health_assignments LIMIT 1)",
                "UPDATE runtime_health_assignments SET state = 'unhealthy'",
            ),
            (
                "UPDATE runtime_health_assignments SET reason = 'http_status_mismatch' WHERE id = \
                 (SELECT id FROM runtime_health_assignments LIMIT 1)",
                "UPDATE runtime_health_assignments SET reason = 'not_running'",
            ),
            (
                "UPDATE runtime_health_assignments SET valid_until = NOW() - INTERVAL '1 second'",
                "UPDATE runtime_health_assignments SET valid_until = NOW() + INTERVAL '1 hour'",
            ),
            (
                "UPDATE runtime_health_environments SET enabled = FALSE",
                "UPDATE runtime_health_environments SET enabled = TRUE",
            ),
            (
                "UPDATE runtime_health_environments SET paused = TRUE",
                "UPDATE runtime_health_environments SET paused = FALSE",
            ),
        ] {
            sql(change.to_string()).await;
            assert_eq!(runtime_outage(&db, &probe).await, None, "{change}");
            sql(back.to_string()).await;
            assert_eq!(runtime_outage(&db, &probe).await, dead, "{back}");
        }
        sql("UPDATE environments SET sleeping = TRUE".to_string()).await;
        assert_eq!(runtime_outage(&db, &probe).await, None, "asleep");
    }

    /// The stamp itself: claiming a monitor pushes `next_check_at` out by the
    /// monitor's **own** interval, so a 600s monitor drops out of the due
    /// query for ten minutes instead of being re-selected by the next sweep.
    #[tokio::test]
    async fn claiming_a_monitor_stamps_its_own_interval_and_clears_the_due_query() {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) =
            seed_project_and_environment(&db, "claim-stamp-test", false).await;

        let monitor = status_monitors::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(Some(environment.id)),
            name: Set("slow monitor".to_string()),
            monitor_type: Set("web".to_string()),
            check_interval_seconds: Set(600),
            is_active: Set(true),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        assert!(
            monitor.next_check_at.is_none(),
            "a fresh monitor starts unscheduled and therefore due"
        );

        let before = Utc::now();
        assert!(
            HealthCheckService::claim_due_monitor(db.as_ref(), &monitor, before).await,
            "an unclaimed due monitor must be claimable"
        );

        let reloaded = status_monitors::Entity::find_by_id(monitor.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("monitor still exists");
        let next = reloaded
            .next_check_at
            .expect("claiming must stamp a due time");
        let delta = (next - before).num_seconds();
        assert!(
            (595..=610).contains(&delta),
            "600s monitor must be pushed out by its own interval, got {delta}s"
        );

        assert!(
            reloaded.updated_at == monitor.updated_at,
            "claiming must not bump updated_at — it is the OCC token \
             persist_check_if_current compares against"
        );

        // And it is genuinely out of the sweep's result set now.
        let due_ids: Vec<i32> = HealthCheckService::due_monitors_query(Utc::now())
            .all(db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(
            !due_ids.contains(&monitor.id),
            "a claimed 600s monitor must not be due again on the next sweep"
        );
    }

    /// Reproduces #2458: a monitor configured for 30s was probed every 45s,
    /// one sweep late, because the claim stamped `next_check_at` from a clock
    /// reading taken *after* the sweep's due query. The sweep one interval
    /// later then missed the row by those milliseconds.
    ///
    /// The claim loop's cost is stood in for by a sleep between the sweep's
    /// due query and its claim, which is exactly where it falls in
    /// `run_all_checks` (one sequential `UPDATE` per due row).
    #[tokio::test]
    async fn a_monitor_is_due_again_exactly_one_interval_after_the_sweep_that_claimed_it() {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) = seed_project_and_environment(&db, "due-cadence", false).await;

        let interval = 30;
        let monitor = status_monitors::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(Some(environment.id)),
            name: Set("thirty second monitor".to_string()),
            monitor_type: Set("web".to_string()),
            check_interval_seconds: Set(interval),
            is_active: Set(true),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        // The sweep reads the clock once, for its due query.
        let sweep_now = Utc::now();
        let due_ids: Vec<i32> = HealthCheckService::due_monitors_query(sweep_now)
            .all(db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|monitor| monitor.id)
            .collect();
        assert!(
            due_ids.contains(&monitor.id),
            "a monitor that has never been checked is due"
        );

        // ... and claims the row afterwards, measurably later.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            HealthCheckService::claim_due_monitor(db.as_ref(), &monitor, sweep_now).await,
            "an unclaimed due monitor must be claimable"
        );

        // The sweep exactly one interval later must select it again. Before
        // the fix the stamp was 50ms past this instant and the monitor waited
        // another whole sweep, turning 30s into 45s.
        let next_sweep = sweep_now + chrono::Duration::seconds(i64::from(interval));
        let due_ids: Vec<i32> = HealthCheckService::due_monitors_query(next_sweep)
            .all(db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|monitor| monitor.id)
            .collect();
        assert!(
            due_ids.contains(&monitor.id),
            "a {interval}s monitor must be due again {interval}s after the sweep \
             that claimed it, not a sweep later"
        );

        // And it is not due a sweep *early*: the tolerance absorbs jitter,
        // it does not bring every monitor forward.
        let early_sweep = next_sweep
            - chrono::Duration::from_std(SCHEDULER_SWEEP_INTERVAL)
                .expect("the sweep interval fits in a chrono duration");
        let due_ids: Vec<i32> = HealthCheckService::due_monitors_query(early_sweep)
            .all(db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|monitor| monitor.id)
            .collect();
        assert!(
            !due_ids.contains(&monitor.id),
            "a {interval}s monitor must not be probed a sweep early"
        );
    }

    /// A monitor that comes due a few milliseconds after the sweep's own
    /// clock reading is probed by that sweep rather than left for the next
    /// one. Timer jitter puts rows exactly there, and so does every stamp
    /// written outside a sweep (`schedule_next_check`, which reads the clock
    /// at an arbitrary moment); without the tolerance each of those costs a
    /// full [`SCHEDULER_SWEEP_INTERVAL`]. A row due past the tolerance waits
    /// for its own tick, so nothing is probed meaningfully early.
    #[tokio::test]
    async fn a_monitor_due_just_after_the_sweep_clock_is_still_claimed_by_that_sweep() {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) =
            seed_project_and_environment(&db, "due-tolerance", false).await;

        let sweep_now = Utc::now();
        let insert = |name: &'static str, next_check_at: temps_core::UtcDateTime| {
            let db = db.clone();
            async move {
                status_monitors::ActiveModel {
                    project_id: Set(project.id),
                    environment_id: Set(Some(environment.id)),
                    name: Set(name.to_string()),
                    monitor_type: Set("web".to_string()),
                    check_interval_seconds: Set(60),
                    is_active: Set(true),
                    next_check_at: Set(Some(next_check_at)),
                    created_at: Set(Utc::now()),
                    updated_at: Set(Utc::now()),
                    ..Default::default()
                }
                .insert(db.as_ref())
                .await
                .unwrap()
            }
        };

        // Just past the sweep's clock: inside the tolerance, so it is due now.
        let jittered = insert(
            "due 5ms from now",
            sweep_now + chrono::Duration::milliseconds(5),
        )
        .await;
        // Just past the tolerance: it waits for its own tick rather than
        // being probed early.
        let later = insert(
            "due just past the tolerance",
            sweep_now + chrono::Duration::milliseconds(SCHEDULER_DUE_TOLERANCE_MS + 500),
        )
        .await;

        let due_ids: Vec<i32> = HealthCheckService::due_monitors_query(sweep_now)
            .all(db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|monitor| monitor.id)
            .collect();

        assert!(
            due_ids.contains(&jittered.id),
            "a monitor due inside the tolerance must be probed by this sweep, \
             not a whole sweep later"
        );
        assert!(
            !due_ids.contains(&later.id),
            "a monitor due past the tolerance must wait for its own tick, \
             not be probed early"
        );
    }

    /// A sweep that starts late still measures from the time its tick was
    /// scheduled, so the stamps it writes stay on the grid.
    #[tokio::test]
    async fn a_late_sweep_is_measured_from_its_scheduled_tick() {
        let tick = tokio::time::Instant::now() - Duration::from_secs(2);
        let before = Utc::now();
        let scheduled = HealthCheckService::scheduled_wall_time(tick);
        let after = Utc::now();

        assert!(
            scheduled <= before - chrono::Duration::seconds(2) + chrono::Duration::milliseconds(50),
            "a tick 2s late must be dated 2s back: {scheduled} vs {before}"
        );
        assert!(
            scheduled >= after - chrono::Duration::seconds(2) - chrono::Duration::milliseconds(50),
            "and not further: {scheduled} vs {after}"
        );

        // A tick not yet late is dated now.
        let on_time = HealthCheckService::scheduled_wall_time(tokio::time::Instant::now());
        assert!((Utc::now() - on_time).num_milliseconds().abs() < 50);
    }

    /// The cadence over several sweeps, which is what the issue measured:
    /// consecutive probes of a 30s monitor are 30s apart, not 45s. Walks a
    /// logical sweep grid rather than waiting three real minutes. Each sweep's
    /// instant is off the exact grid by a few milliseconds, as the wall clock
    /// drifts from the monotonic one the ticks run on; a strict comparison
    /// slipped a monitor a whole sweep on that alone.
    ///
    /// An interval that is not a multiple of the sweep runs at the next tick
    /// after it (31s and 35s every 45s, 46s and 50s every 60s, 61s every
    /// 75s), never on the tick before it.
    #[tokio::test]
    async fn consecutive_sweeps_probe_a_monitor_at_its_configured_interval() {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) = seed_project_and_environment(&db, "due-grid", false).await;

        let sweep_secs = i64::try_from(SCHEDULER_SWEEP_INTERVAL.as_secs())
            .expect("the sweep interval fits in an i64 of seconds");

        // Offset of each sweep's instant from the exact grid, cycling. A later
        // sweep landing earlier than the one that claimed the row is the case
        // a strict `next_check_at <= now` comparison missed.
        let jitter_ms = [40_i64, 2, 25, 0, 12];

        for interval in [30_i32, 45, 60, 31, 35, 46, 50, 61] {
            let monitor = status_monitors::ActiveModel {
                project_id: Set(project.id),
                environment_id: Set(Some(environment.id)),
                name: Set(format!("monitor every {interval}s")),
                monitor_type: Set("web".to_string()),
                check_interval_seconds: Set(interval),
                is_active: Set(true),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();

            // A fixed 15s grid, as `tokio::time::interval` drives it.
            let start = Utc::now();
            let mut probe_ticks = Vec::new();
            for tick in 0..13_i64 {
                let jitter = jitter_ms[usize::try_from(tick).unwrap_or(0) % jitter_ms.len()];
                let sweep_now = start
                    + chrono::Duration::seconds(tick * sweep_secs)
                    + chrono::Duration::milliseconds(jitter);
                let due = HealthCheckService::due_monitors_query(sweep_now)
                    .all(db.as_ref())
                    .await
                    .unwrap();
                for row in due.into_iter().filter(|row| row.id == monitor.id) {
                    if HealthCheckService::claim_due_monitor(db.as_ref(), &row, sweep_now).await {
                        probe_ticks.push(tick);
                    }
                }
            }

            let gaps: Vec<i64> = probe_ticks
                .windows(2)
                .map(|pair| (pair[1] - pair[0]) * sweep_secs)
                .collect();
            assert!(
                gaps.len() >= 2,
                "a {interval}s monitor must be probed repeatedly over 180s, \
                 got ticks {probe_ticks:?}"
            );
            // The configured interval rounded up to the sweep grid: exact for
            // multiples of the sweep, the next tick after it otherwise.
            let expected = (i64::from(interval) + sweep_secs - 1) / sweep_secs * sweep_secs;
            assert!(
                gaps.iter().all(|gap| *gap == expected),
                "a {interval}s monitor must be probed every {expected}s, got gaps {gaps:?}"
            );

            // Leave the row out of the next interval's sweeps.
            status_monitors::Entity::delete_by_id(monitor.id)
                .exec(db.as_ref())
                .await
                .unwrap();
        }
    }

    /// Two overlapping sweeps observe the same due row (the sweep spawns each
    /// cycle without awaiting the previous one, so this is the normal case
    /// under load, not a pathology). Exactly one may probe it.
    #[tokio::test]
    async fn overlapping_sweeps_claim_a_due_monitor_exactly_once() {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) =
            seed_project_and_environment(&db, "claim-overlap-test", false).await;

        let monitor = status_monitors::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(Some(environment.id)),
            name: Set("contended monitor".to_string()),
            monitor_type: Set("web".to_string()),
            check_interval_seconds: Set(60),
            is_active: Set(true),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        // Both sweeps selected the row before either wrote, so both hold the
        // same observed snapshot — the exact race the CAS has to settle.
        let sweep_one = monitor.clone();
        let sweep_two = monitor.clone();

        let now = Utc::now();
        let first = HealthCheckService::claim_due_monitor(db.as_ref(), &sweep_one, now).await;
        let second = HealthCheckService::claim_due_monitor(db.as_ref(), &sweep_two, now).await;

        assert!(first, "the first sweep to reach the row wins the claim");
        assert!(
            !second,
            "the second sweep must see rows_affected == 0 and skip the probe \
             instead of duplicating it"
        );

        // A later sweep that re-reads the row observes the new value and must
        // still be refused while the slot is in the future.
        let reloaded = status_monitors::Entity::find_by_id(monitor.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("monitor still exists");
        assert!(
            HealthCheckService::claim_due_monitor(db.as_ref(), &reloaded, Utc::now()).await,
            "a fresh observation of the current value is a valid CAS and re-claims"
        );
    }

    /// A sweep reads an unscheduled monitor, then its interval changes (which
    /// leaves `next_check_at` NULL) before the sweep claims it. The claim must
    /// fail rather than stamp a due time from the old interval; the next sweep
    /// claims it with the new one.
    #[tokio::test]
    async fn a_claim_from_a_stale_interval_is_refused() {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) =
            seed_project_and_environment(&db, "claim-interval-test", false).await;

        let observed = status_monitors::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(Some(environment.id)),
            name: Set("rescheduled monitor".to_string()),
            monitor_type: Set("web".to_string()),
            check_interval_seconds: Set(3600),
            is_active: Set(true),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        status_monitors::Entity::update_many()
            .col_expr(
                status_monitors::Column::CheckIntervalSeconds,
                Expr::value(30),
            )
            .filter(status_monitors::Column::Id.eq(observed.id))
            .exec(db.as_ref())
            .await
            .unwrap();

        assert!(
            !HealthCheckService::claim_due_monitor(db.as_ref(), &observed, Utc::now()).await,
            "a claim computed from the old interval must not win"
        );
        let current = status_monitors::Entity::find_by_id(observed.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("monitor still exists");
        assert!(current.next_check_at.is_none(), "the monitor stays due");

        let before = Utc::now();
        assert!(HealthCheckService::claim_due_monitor(db.as_ref(), &current, Utc::now()).await);
        let next = status_monitors::Entity::find_by_id(observed.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .and_then(|monitor| monitor.next_check_at)
            .expect("the claim stamps a due time");
        let delta = (next - before).num_seconds();
        assert!(
            (25..=40).contains(&delta),
            "stamped from the new 30s interval, got {delta}s"
        );

        // An edit undone before the claim (30 -> 3600 -> 30, each write
        // bumping `updated_at` as `MonitorService::update_monitor` does)
        // restores the interval and the NULL due time. The claim from the
        // snapshot before the edits must still be refused.
        status_monitors::Entity::update_many()
            .col_expr(
                status_monitors::Column::NextCheckAt,
                Expr::value(Option::<temps_core::UtcDateTime>::None),
            )
            .filter(status_monitors::Column::Id.eq(observed.id))
            .exec(db.as_ref())
            .await
            .unwrap();
        let snapshot = status_monitors::Entity::find_by_id(observed.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("monitor still exists");
        for interval in [3600, 30] {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            status_monitors::Entity::update_many()
                .col_expr(
                    status_monitors::Column::CheckIntervalSeconds,
                    Expr::value(interval),
                )
                .col_expr(status_monitors::Column::UpdatedAt, Expr::value(Utc::now()))
                .col_expr(
                    status_monitors::Column::NextCheckAt,
                    Expr::value(Option::<temps_core::UtcDateTime>::None),
                )
                .filter(status_monitors::Column::Id.eq(observed.id))
                .exec(db.as_ref())
                .await
                .unwrap();
        }
        assert!(
            !HealthCheckService::claim_due_monitor(db.as_ref(), &snapshot, Utc::now()).await,
            "a claim from before an undone edit must not win"
        );
        let current = status_monitors::Entity::find_by_id(observed.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("monitor still exists");
        assert_eq!(
            current.check_interval_seconds,
            snapshot.check_interval_seconds
        );
        assert!(current.next_check_at.is_none(), "the monitor stays due");
        assert!(
            HealthCheckService::claim_due_monitor(db.as_ref(), &current, Utc::now()).await,
            "the next sweep claims it"
        );
    }

    /// On-demand environments are excluded from probing (a health check
    /// through the proxy resets the idle timer and defeats scale-to-zero) —
    /// but they must still be stamped, or the sweep re-fetches the entire
    /// on-demand set four times a minute forever.
    #[tokio::test]
    async fn run_all_checks_stamps_on_demand_monitors_instead_of_refetching_them() {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) =
            seed_project_and_environment(&db, "claim-ondemand-test", true).await;

        let monitor = status_monitors::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(Some(environment.id)),
            name: Set("on-demand monitor".to_string()),
            monitor_type: Set("web".to_string()),
            check_interval_seconds: Set(60),
            is_active: Set(true),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        let config_service = test_config_service(&db, &test_db.database_url);
        let job_queue: Arc<dyn temps_core::JobQueue> = Arc::new(NeverJobQueue);
        let service =
            HealthCheckService::new(db.clone(), config_service, job_queue, test_target_checks())
                .expect("test HTTP client should build");

        service
            .run_all_checks()
            .await
            .expect("sweep with only an on-demand monitor should succeed");

        let reloaded = status_monitors::Entity::find_by_id(monitor.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("monitor still exists");
        assert!(
            reloaded.next_check_at.is_some(),
            "an on-demand monitor must be stamped even though it is not probed"
        );

        // Not probed: no status_checks row was written for it.
        let checks = status_checks::Entity::find()
            .filter(status_checks::Column::MonitorId.eq(monitor.id))
            .all(db.as_ref())
            .await
            .unwrap();
        assert!(
            checks.is_empty(),
            "on-demand environments must never be probed by the sweep"
        );

        let due_ids: Vec<i32> = HealthCheckService::due_monitors_query(Utc::now())
            .all(db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(
            !due_ids.contains(&monitor.id),
            "the on-demand monitor must drop out of the next sweep's result set"
        );
    }
}

#[cfg(test)]
mod probe_auth_tests {
    use super::*;
    #[test]
    fn only_local_probe_requests_carry_host_bound_credentials() {
        let client = reqwest::Client::new();
        let url = "http://app.example.test/health";
        let public = authenticated_probe_request(&client, url, None)
            .build()
            .unwrap();
        assert!(!public
            .headers()
            .contains_key(temps_core::probe_auth::HEADER));
        let local = authenticated_probe_request(&client, url, Some("test-key"))
            .build()
            .unwrap();
        let token = local
            .headers()
            .get(temps_core::probe_auth::HEADER)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(temps_core::probe_auth::verify(
            "test-key",
            "app.example.test",
            token,
            temps_core::probe_auth::now()
        ));
        assert!(!temps_core::probe_auth::verify(
            "test-key",
            "other.example.test",
            token,
            temps_core::probe_auth::now()
        ));
        assert_eq!(
            local.headers().get("cache-control").unwrap(),
            "no-cache, no-store"
        );
    }
}

#[cfg(test)]
mod worker_selection_tests {
    use super::use_worker_health;

    #[test]
    fn worker_checks_only_replace_an_absent_address_on_remote_placements() {
        assert!(use_worker_health(true, true));
        assert!(!use_worker_health(false, true)); // public, broken, or unknown
        assert!(!use_worker_health(true, false)); // combined local install
        assert!(!use_worker_health(false, false));
    }
}
