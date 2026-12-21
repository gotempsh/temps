// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

pub use self::error::EngineError;
use self::error::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
pub use temps_service_protocol::{
    HealthProbeResult, HealthProbeStatus, RecoveryTarget, ServiceConfig, ServiceType,
};
use utoipa::ToSchema;

/// Docker interprets name filters as regular-expression substring matches.
/// Anchor and escape a single resource identity before listing containers.
pub fn exact_container_name_filter(name: &str) -> String {
    format!("^/{}$", regex::escape(name.trim_start_matches('/')))
}

/// Return the Docker summary whose name exactly matches `expected_name`.
///
/// Docker's `name` list filter is substring-based: filtering for `redis-cache`
/// also returns `redis-cache-replica`. Lifecycle code must therefore verify the
/// returned names before deciding that the requested managed service exists.
pub fn exact_named_container<'a>(
    containers: &'a [bollard::models::ContainerSummary],
    expected_name: &str,
) -> Option<&'a bollard::models::ContainerSummary> {
    containers.iter().find(|container| {
        container.names.as_ref().is_some_and(|names| {
            names
                .iter()
                .any(|name| name.trim_start_matches('/') == expected_name)
        })
    })
}

/// Join the drift reasons an engine checked before reusing an existing
/// container into one reason, or `None` when nothing drifted.
///
/// A container is replaced for any of them -- changed environment overrides,
/// an edited host port (#2454) -- and the operator sees every reason it is
/// being replaced for, not just the first.
pub fn drift_reasons<const N: usize>(reasons: [Option<String>; N]) -> Option<String> {
    let found: Vec<String> = reasons.into_iter().flatten().collect();
    if found.is_empty() {
        None
    } else {
        Some(found.join("; "))
    }
}

/// Outcome of a recreate that applies changed environment overrides during
/// `init`. When the data-safety guard refused before touching anything (the
/// replacement would not see the data), keep the existing container and log
/// why, so `init` does not leave the service without a container. The
/// refusal is not reported as applied: `start()` sees the same drift, starts
/// the original and returns the refusal through [`env_recreate_on_start`].
/// Any other failure is returned as is.
pub fn keep_original_when_untouched(
    result: Result<()>,
    service_name: &str,
    container_name: &str,
) -> Result<()> {
    match result {
        Err(EngineError::RecreateGuard(guard)) if guard.is_refusal() => {
            tracing::warn!(
                service = %service_name,
                container = %container_name,
                error = %guard,
                "Not applying environment overrides; keeping the existing container unchanged"
            );
            Ok(())
        }
        other => other,
    }
}

/// Whether `parameters` (a service's stored parameters) give every one of
/// `keys` a non-empty value. `start_with_config` loads a stored configuration
/// only then: an engine's parser generates a missing password or port, and a
/// container rebuilt from generated values would not match the service.
pub fn has_stored_values(parameters: &serde_json::Value, keys: &[&str]) -> bool {
    keys.iter()
        .all(|key| !is_empty_parameter_value(parameters.get(*key)))
}

/// What `start()` does after trying to apply changed environment overrides
/// to a service's existing container.
#[derive(Debug)]
pub enum EnvRecreateOnStart {
    /// The replacement was created and started.
    Recreated,
    /// The overrides were not applied, and the original container is in
    /// place exactly as it was: the guard refused before touching anything,
    /// or the replacement failed and the rollback restored the original.
    /// Start it so the service stays up, then return this failure so the
    /// start does not report the overrides as applied.
    StartOriginalThenFail(EngineError),
}

/// Classify the result of a recreate that applies environment overrides on
/// start. Anything that did not leave the original in place (a rollback that
/// did not complete, a non-guard error) is returned as is: that state needs
/// an operator, not a blind start.
pub fn env_recreate_on_start(
    result: Result<()>,
    service_name: &str,
    container_name: &str,
) -> Result<EnvRecreateOnStart> {
    match result {
        Ok(()) => Ok(EnvRecreateOnStart::Recreated),
        Err(EngineError::RecreateGuard(guard)) if guard.original_in_place() => {
            tracing::warn!(
                service = %service_name,
                container = %container_name,
                error = %guard,
                "Environment overrides were not applied; starting the existing container \
                 unchanged and reporting why"
            );
            Ok(EnvRecreateOnStart::StartOriginalThenFail(
                env_overrides_not_applied(service_name, container_name, &guard),
            ))
        }
        Err(other) => Err(other),
    }
}

/// How a change that was saved but not applied ended, as the `reason` of
/// [`EngineError::EnvOverridesNotApplied`] and
/// [`EngineError::HostPortNotApplied`] begins: the guard refused the
/// replacement, or the replacement failed and was rolled back. Fixed text, so
/// a record that must not carry the guard's diagnostic (container output, a
/// value) can still say which happened.
pub const NOT_APPLIED_REFUSED: &str = "replacing the container was refused to keep its data";
/// See [`NOT_APPLIED_REFUSED`].
pub const NOT_APPLIED_ROLLED_BACK: &str = "the replacement failed and the original was restored";

/// Added to the `reason` of [`EngineError::HostPortNotApplied`] once an
/// update that could not apply its edited host port stored the previous port
/// again (#2555 review).
pub const NOT_APPLIED_PORT_SET_BACK: &str =
    "the service is stored with its previous host port again, the one its container is bound to";

/// Added instead of [`NOT_APPLIED_PORT_SET_BACK`] when storing the previous
/// port again failed.
pub const NOT_APPLIED_PORT_NOT_SET_BACK: &str =
    "storing its previous host port again failed, so it is still stored with the edited one";

/// Added to the `reason` of [`EngineError::HostPortNotApplied`] when the
/// service was stopped before the edit
/// ([`OriginalAfterUnappliedPort::KeepStopped`]): its original container was
/// not started again.
pub const NOT_APPLIED_LEFT_STOPPED: &str =
    "the service was stopped, so its container was left stopped";

/// The error returned after starting a service's original container when
/// its environment overrides could not be applied: the guard refused to
/// replace it (`guard` says why, and how to keep the data), or the
/// replacement failed and was rolled back.
pub fn env_overrides_not_applied(
    service_name: &str,
    container_name: &str,
    guard: &recreate_guard::RecreateGuardError,
) -> EngineError {
    EngineError::EnvOverridesNotApplied {
        service: service_name.to_string(),
        container: container_name.to_string(),
        reason: not_applied_reason(service_name, container_name, guard),
    }
}

/// The `reason` of a change that was saved but not applied, which reaches
/// the HTTP response of anyone who may edit the service: whether the guard
/// refused the replacement or it failed and was rolled back, then the guard's
/// own account of it. That account never quotes the replacement's output
/// ([`recreate_guard::ReplacementCause`]), so it says why (a refusal and how
/// to keep the data, or that the port was in use) without a value the image
/// may have printed.
fn not_applied_reason(
    service_name: &str,
    container_name: &str,
    guard: &recreate_guard::RecreateGuardError,
) -> String {
    if guard.is_refusal() {
        return format!("{NOT_APPLIED_REFUSED}: {guard}");
    }
    tracing::warn!(
        service = %service_name,
        container = %container_name,
        error = %guard,
        "The replacement container failed and the original was restored"
    );
    format!("{NOT_APPLIED_ROLLED_BACK}: {guard}")
}

/// The error for a service whose edited host port could not be applied:
/// `ports` is the port part of its drift ([`port_util::host_port_drift`],
/// "host port for 5432/tcp is 5433, not 5599"), `guard` why the replacement
/// did not happen.
pub fn host_port_not_applied(
    service_name: &str,
    container_name: &str,
    ports: &str,
    guard: &recreate_guard::RecreateGuardError,
) -> EngineError {
    EngineError::HostPortNotApplied {
        service: service_name.to_string(),
        container: container_name.to_string(),
        ports: ports.to_string(),
        reason: not_applied_reason(service_name, container_name, guard),
    }
}

tokio::task_local! {
    /// Whether the `init`/`start` running in this task applies a
    /// configuration edit to a service that was stopped before it
    /// ([`with_service_was_stopped`]).
    static SERVICE_WAS_STOPPED: bool;
}

/// Run `operation`, an engine's `init` or `start` applying a saved
/// configuration edit, for a service whose status was `stopped` before the
/// edit (`was_stopped`). An edited host port that cannot be applied then
/// leaves the original container stopped, or starts it again for a service
/// that was running ([`original_after_unapplied_port`]). The engine reads the
/// flag where it decides, in this same task: work it spawns does not see it.
pub async fn with_service_was_stopped<F: std::future::Future>(
    was_stopped: bool,
    operation: F,
) -> F::Output {
    SERVICE_WAS_STOPPED.scope(was_stopped, operation).await
}

/// What an engine does with a service's original container when an edited
/// host port could not be applied and the original is in place
/// ([`finish_drift_recreate`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OriginalAfterUnappliedPort {
    /// The edit was applied to a service that was running
    /// ([`with_service_was_stopped`] with `false`): the manager stopped its
    /// container before `init`, so it is started again and keeps answering
    /// where it did.
    Start,
    /// The edit was applied to a service that was stopped: its container
    /// stays stopped, so it cannot serve while it is reported stopped (the
    /// health monitor skips it), and the reason says so.
    KeepStopped,
    /// Nobody said what the service should be: an `init` that only loads
    /// the configuration (resolving or previewing a project's environment,
    /// provisioning, a plugin's own service). Nothing is started: the
    /// original stays as it was found, and the error is returned as is. A
    /// caller that may only read must never start a stopped service.
    LeaveAsFound,
}

/// What to do with the original container after an edited host port was not
/// applied, from the scope the manager runs `init` and `start` in
/// ([`with_service_was_stopped`]). Outside that scope it is
/// [`OriginalAfterUnappliedPort::LeaveAsFound`]: only an explicit edit of a
/// running service starts anything.
pub fn original_after_unapplied_port() -> OriginalAfterUnappliedPort {
    match SERVICE_WAS_STOPPED.try_with(|stopped| *stopped) {
        Ok(true) => OriginalAfterUnappliedPort::KeepStopped,
        Ok(false) => OriginalAfterUnappliedPort::Start,
        Err(_) => OriginalAfterUnappliedPort::LeaveAsFound,
    }
}

/// Whether the `init` running in this task may replace a service's existing
/// container: to apply drift (changed environment overrides, an edited host
/// port), a new image, or to refresh a stopped one. Only a lifecycle
/// operation of the manager may, and it says so by running `init` in
/// [`with_service_was_stopped`] (an update, a start, a create, a TLS or
/// shared-memory change). Any other `init` only loads the configuration:
/// resolving or previewing a project's environment (which a reader may ask
/// for), provisioning. It must never replace, and with that start, a
/// container: the engine leaves the existing one exactly as it found it
/// ([`left_without_lifecycle_intent`]) and the drift stays for the next
/// lifecycle operation to apply.
pub fn may_replace_existing_container() -> bool {
    original_after_unapplied_port() != OriginalAfterUnappliedPort::LeaveAsFound
}

/// Log that `init` found `container` in need of replacement (`why`) but ran
/// without a lifecycle intent ([`may_replace_existing_container`]), so it
/// was left as it was.
pub fn left_without_lifecycle_intent(service_name: &str, container_name: &str, why: &str) {
    tracing::info!(
        service = %service_name,
        container = %container_name,
        why = %why,
        "Not replacing the existing container: this only loads the service's configuration; \
         the next update or start applies it"
    );
}

/// What an `init` without a lifecycle intent ([`may_replace_existing_container`])
/// does with an existing container that would need replacing (`why`): it
/// leaves it exactly as found. If the container is not bound where the
/// service is stored (`desired_ports`, `(container port, host port)` pairs;
/// empty for an imported container), that is an error, never success: the
/// caller would go on to connect, with the service's credentials, to the
/// edited host port, where the service does not answer and something else
/// may (#2555 review).
///
/// `known_port_drift` is the host port drift the caller already read from
/// the container, if any. It is reported as is: inspecting again could fail
/// and would then lose a mismatch that is already known. Without one, the
/// container is inspected, and an inspection that fails is an error.
///
/// Success here only means the configuration was loaded. It never stands for
/// the container answering on the stored port: a stopped container keeps its
/// configured bindings and publishes none. A credentialed connection checks
/// the live, published binding of a running container first
/// ([`verified_endpoint`]).
pub async fn leave_as_found(
    docker: &bollard::Docker,
    service_name: &str,
    container_name: &str,
    why: &str,
    desired_ports: &[(&str, &str)],
    known_port_drift: Option<&str>,
) -> Result<(), EngineError> {
    left_without_lifecycle_intent(service_name, container_name, why);
    if let Some(ports) = known_port_drift.filter(|_| !desired_ports.is_empty()) {
        return Err(port_left_as_found(service_name, container_name, ports));
    }
    ensure_bound_where_stored(docker, service_name, container_name, desired_ports).await
}

/// The check [`leave_as_found`] ends with, for an engine whose `init` never
/// touches a container (MongoDB applies drift on start): an existing
/// container configured for another host port than the one the service is
/// stored with is [`EngineError::HostPortNotApplied`], so a caller that only
/// loaded the configuration never connects to the edited port. No container,
/// or an empty `desired_ports` (imported), is fine. A container that cannot
/// be inspected is an error, never "no drift".
pub async fn ensure_bound_where_stored(
    docker: &bollard::Docker,
    service_name: &str,
    container_name: &str,
    desired_ports: &[(&str, &str)],
) -> Result<(), EngineError> {
    if desired_ports.is_empty() {
        return Ok(());
    }
    let info = match docker
        .inspect_container(
            container_name,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
    {
        Ok(info) => info,
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => return Ok(()),
        Err(error) => {
            return Err(EngineError::failed(
                service_name,
                format!(
                    "could not inspect container '{container_name}' to check which host port it is bound to: {error}"
                ),
            ))
        }
    };
    match port_util::host_port_drift(info.host_config.as_ref(), desired_ports) {
        None => Ok(()),
        Some(ports) => Err(port_left_as_found(service_name, container_name, &ports)),
    }
}

fn port_left_as_found(service_name: &str, container_name: &str, ports: &str) -> EngineError {
    EngineError::HostPortNotApplied {
        service: service_name.to_string(),
        container: container_name.to_string(),
        ports: ports.to_string(),
        reason: format!("{NOT_APPLIED_ONLY_LOADED}; {NOT_APPLIED_LEFT_AS_FOUND}"),
    }
}

/// Which container a service's credentials may be sent to
/// ([`verified_endpoint`]).
#[derive(Debug, Clone, Copy)]
pub enum EndpointContainer<'a> {
    /// An imported service: the container it was imported from, recorded as
    /// `container_name`, and no other. A container that merely carries a
    /// name Temps would have derived for it is not the imported one, so it
    /// is never tried instead (#2555 review).
    Imported(&'a str),
    /// A service Temps created: the first of `names` (in order of
    /// preference) that exists, and only when it carries Temps's ownership
    /// label for this service ([`OWNER_LABELS`] naming `owner`). A container
    /// that merely has one of those names, created by anyone else or
    /// labelled for another service, is not this service's (#2555 review).
    Managed { names: &'a [String], owner: &'a str },
}

/// The labels Temps has put on every container it created for a service
/// since its first release, holding the service's name: `temps.service_name`
/// (MongoDB: `temps.name`). The recreate guard reads the same two.
pub const OWNER_LABELS: [&str; 2] = ["temps.service_name", "temps.name"];

/// Whether `info`'s container carries Temps's ownership label for `owner`
/// ([`OWNER_LABELS`]).
pub fn labelled_for(info: &bollard::models::ContainerInspectResponse, owner: &str) -> bool {
    info.config
        .as_ref()
        .and_then(|config| config.labels.as_ref())
        .is_some_and(|labels| {
            OWNER_LABELS
                .iter()
                .any(|key| labels.get(*key).is_some_and(|value| value == owner))
        })
}

/// Whether `info`'s container, found as `container_name`, was created by
/// Temps as service `owner`: it carries Temps's ownership label for `owner`
/// ([`labelled_for`]), or the labels a worker's agent gives every service
/// container it creates (`sh.temps.managed` and `sh.temps.service` set to
/// `true`, a service type, and `sh.temps.service.name` naming that
/// container), which is how a worker's standalone services are created. A
/// container that merely has the name carries neither (#2555 review).
pub fn owned_by(
    info: &bollard::models::ContainerInspectResponse,
    owner: &str,
    container_name: &str,
) -> bool {
    if labelled_for(info, owner) {
        return true;
    }
    let Some(labels) = info.config.as_ref().and_then(|c| c.labels.as_ref()) else {
        return false;
    };
    let label = |key: &str| labels.get(key).map(String::as_str);
    label("sh.temps.managed") == Some("true")
        && label("sh.temps.service") == Some("true")
        && label("sh.temps.service.type").is_some_and(|kind| !kind.is_empty())
        && label("sh.temps.service.name") == Some(container_name)
}

/// The address a connection to a service stored with `host` is made to on
/// this node: an IP literal (bracketed or not) is itself, and `localhost`
/// (or no host) is the IPv4 loopback, where Temps publishes every managed
/// service ([`crate::utils::local_port_binding`]). A wildcard is dialled as
/// its family's loopback. Any other name is `None`: nothing here can tell
/// which address it resolves to, so a binding cannot be checked against it.
pub fn dial_address(host: &str) -> Option<std::net::IpAddr> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let host = host.trim();
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if bare.is_empty() || bare.eq_ignore_ascii_case("localhost") {
        return Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    match bare.parse::<IpAddr>().ok()? {
        IpAddr::V4(ip) if ip.is_unspecified() => Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        IpAddr::V6(ip) if ip.is_unspecified() => Some(IpAddr::V6(Ipv6Addr::LOCALHOST)),
        ip => Some(ip),
    }
}

/// Point `parameters` at `dial`, the address an endpoint check verified,
/// when their `host` does not already name it exactly: `localhost` (or no
/// host, or a wildcard) is pinned to the loopback address the binding was
/// checked against. A client never resolves `localhost` itself, so it can
/// never pick `::1` where the check confirmed only `127.0.0.1` and reach
/// something else listening there (#2555 review). An exact address literal
/// is left as written.
pub fn pin_dialled_host(parameters: &mut serde_json::Value, dial: std::net::IpAddr) {
    let Some(parameters) = parameters.as_object_mut() else {
        return;
    };
    let stored = parameters
        .get("host")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let bracketed = stored.starts_with('[') && stored.ends_with(']');
    let bare = if bracketed {
        &stored[1..stored.len() - 1]
    } else {
        stored.as_str()
    };
    if bare
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| !ip.is_unspecified() && ip == dial)
    {
        return;
    }
    let pinned = match dial {
        std::net::IpAddr::V6(ip) if bracketed => format!("[{ip}]"),
        ip => ip.to_string(),
    };
    parameters.insert("host".to_string(), serde_json::Value::String(pinned));
}

/// Whether a binding published on `host_ip` (Docker's `HostIp`) receives a
/// connection made to `dial`: no address is every interface, `0.0.0.0` every
/// IPv4 interface, `::` every IPv6 interface (Docker may publish it
/// IPv6-only, so it never covers an IPv4 dial), and anything else only that
/// address. A binding on another interface, or on the other family, does
/// not: something else may listen on the dialled address and port. Docker's
/// default publish lists both `0.0.0.0` and `::`, so it covers either.
pub fn binding_covers(host_ip: Option<&str>, dial: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    let host_ip = host_ip.map(str::trim).unwrap_or_default();
    if host_ip.is_empty() {
        return true;
    }
    let bare = host_ip
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host_ip);
    match bare.parse::<IpAddr>() {
        Ok(IpAddr::V6(ip)) if ip.is_unspecified() => dial.is_ipv6(),
        Ok(IpAddr::V4(ip)) if ip.is_unspecified() => dial.is_ipv4(),
        Ok(ip) => ip == dial,
        Err(_) => false,
    }
}

/// The container [`verified_endpoint`] confirmed: its name and id, and the
/// host port it publishes each checked container port on. Two
/// verifications that return the same value saw the same container bound
/// the same way, so a connection opened after the first may be reused after
/// the second.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedEndpoint {
    pub container: String,
    pub container_id: String,
    /// `(container_port, host_port)`, in the order they were checked.
    pub ports: Vec<(String, u16)>,
}

/// How a connection made with a service's credentials reaches its
/// container, which decides what [`verified_endpoint`] must confirm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointPath {
    /// Through the port the container publishes on its host, reaching that
    /// host at this address: every binding checked must cover it
    /// ([`binding_covers`]). For a connection relayed by the node's agent
    /// (a Mac worker's loopback relay), the address the relay forwards to,
    /// not the loopback address the client dials.
    Published(std::net::IpAddr),
    /// Over the internal Docker network, to the container by name (RustFS's
    /// `rc` session): no host binding is involved, so only the container's
    /// identity is confirmed (labelled as the service's own, running, and
    /// its id returned for the caller to pin).
    ContainerNetwork,
}

/// Confirm that the control plane is about to connect, with a service's
/// credentials, to that service's own container: the container `container`
/// names exists, is running, and publishes every `(container_port,
/// host_port)` of `ports` (each `/tcp`) on that host port right now. A
/// credential sent to more than one port (an S3 API and its admin API) is
/// checked at every one of them. The published binding
/// (`NetworkSettings.Ports`), never the configured one
/// (`HostConfig.PortBindings`), which a stopped container keeps while
/// publishing nothing.
///
/// A service Temps created is accepted only in a container labelled as its
/// own ([`OWNER_LABELS`]), and, on a [`EndpointPath::Published`] path, every
/// binding must receive a connection made to the address it reaches
/// ([`dial_address`], [`binding_covers`]). On the
/// [`EndpointPath::ContainerNetwork`] path no binding is checked.
///
/// Anything it cannot confirm fails closed with
/// [`EngineError::EndpointNotVerified`], and the caller connects to nothing:
/// a container that is missing, stopped, cannot be inspected or is not
/// labelled as the service's, and a binding that is missing, on another port
/// (an edited port that was not applied, #2555 review) or on another
/// address, where something else may be listening.
pub async fn verified_endpoint(
    docker: &bollard::Docker,
    service_name: &str,
    container: EndpointContainer<'_>,
    path: EndpointPath,
    ports: &[(String, u16)],
) -> Result<VerifiedEndpoint, EngineError> {
    let refused = |container: &str, reason: String| EngineError::EndpointNotVerified {
        service: service_name.to_string(),
        container: container.to_string(),
        reason,
    };
    let imported;
    let candidates = match container {
        EndpointContainer::Imported(name) => {
            imported = [name.to_string()];
            &imported[..]
        }
        EndpointContainer::Managed { names, .. } => names,
    };
    if ports.is_empty() && matches!(path, EndpointPath::Published(_)) {
        return Err(refused(
            candidates.first().map(String::as_str).unwrap_or_default(),
            "no port to check was given".to_string(),
        ));
    }
    let mut found = None;
    for candidate in candidates {
        match docker
            .inspect_container(
                candidate,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => {
                found = Some((candidate.as_str(), info));
                break;
            }
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => {}
            Err(error) => {
                return Err(refused(
                    candidate,
                    format!("its container could not be inspected: {error}"),
                ))
            }
        }
    }
    let Some((container_name, info)) = found else {
        let first = candidates.first().map(String::as_str).unwrap_or_default();
        let reason = match container {
            EndpointContainer::Imported(_) => {
                "the container it was imported from does not exist on this host".to_string()
            }
            EndpointContainer::Managed { .. } => "it has no container on this host".to_string(),
        };
        return Err(refused(first, reason));
    };
    if let EndpointContainer::Managed { owner, .. } = container {
        if !owned_by(&info, owner, container_name) {
            return Err(refused(
                container_name,
                format!(
                    "the container named '{container_name}' is not labelled as service \
                     '{owner}''s (no {} label naming it, nor the labels a worker's agent \
                     creates it with), so it is not the one Temps created",
                    OWNER_LABELS.join(" or ")
                ),
            ));
        }
    }
    if !info
        .state
        .as_ref()
        .and_then(|state| state.running)
        .unwrap_or(false)
    {
        return Err(refused(
            container_name,
            "its container is not running".to_string(),
        ));
    }
    let EndpointPath::Published(dial) = path else {
        return Ok(VerifiedEndpoint {
            container: container_name.to_string(),
            container_id: info.id.clone().unwrap_or_default(),
            ports: Vec::new(),
        });
    };
    for (container_port, host_port) in ports {
        let published = published_bindings(&info, container_port);
        let on_port: Vec<&(Option<String>, u16)> = published
            .iter()
            .filter(|(_, port)| port == host_port)
            .collect();
        if on_port.is_empty() {
            let live = if published.is_empty() {
                "publishes nothing for it".to_string()
            } else {
                let ports: Vec<String> =
                    published.iter().map(|(_, port)| port.to_string()).collect();
                format!("publishes it on host port {}", ports.join(", "))
            };
            return Err(refused(
                container_name,
                format!(
                    "the service is stored with host port {host_port} for {container_port}/tcp, but its container {live}"
                ),
            ));
        }
        if !on_port
            .iter()
            .any(|(host_ip, _)| binding_covers(host_ip.as_deref(), dial))
        {
            let addresses: Vec<String> = on_port
                .iter()
                .map(|(host_ip, _)| host_ip.clone().unwrap_or_default())
                .collect();
            return Err(refused(
                container_name,
                format!(
                    "its container publishes host port {host_port} for {container_port}/tcp on \
                     {}, not on {dial}, the address a connection is made to; something else \
                     may be listening there",
                    addresses.join(", ")
                ),
            ));
        }
    }
    Ok(VerifiedEndpoint {
        container: container_name.to_string(),
        container_id: info.id.clone().unwrap_or_default(),
        ports: ports.to_vec(),
    })
}

/// The host ports `info`'s container publishes `container_port`/tcp on now
/// (on any address).
pub fn published_host_ports(
    info: &bollard::models::ContainerInspectResponse,
    container_port: &str,
) -> Vec<u16> {
    published_bindings(info, container_port)
        .into_iter()
        .map(|(_, port)| port)
        .collect()
}

/// The `(HostIp, host port)` bindings `info`'s container publishes
/// `container_port`/tcp on now.
fn published_bindings(
    info: &bollard::models::ContainerInspectResponse,
    container_port: &str,
) -> Vec<(Option<String>, u16)> {
    let key = format!("{container_port}/tcp");
    info.network_settings
        .as_ref()
        .and_then(|settings| settings.ports.as_ref())
        .and_then(|ports| ports.get(&key))
        .and_then(|bindings| bindings.as_ref())
        .map(|bindings| {
            bindings
                .iter()
                .filter_map(|binding| {
                    let port = binding.host_port.as_deref()?.parse::<u16>().ok()?;
                    Some((binding.host_ip.clone(), port))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The `reason` of [`EngineError::HostPortNotApplied`] from
/// [`leave_as_found`].
pub const NOT_APPLIED_ONLY_LOADED: &str =
    "this request only loads the service's configuration and never replaces its container, \
     so nothing connects to the edited port";

/// Added to the `reason` of [`EngineError::HostPortNotApplied`] when no
/// lifecycle intent was given ([`OriginalAfterUnappliedPort::LeaveAsFound`]).
pub const NOT_APPLIED_LEFT_AS_FOUND: &str =
    "its container was left as it was found and was not started";

/// What `init` returns after the recreate it ran to apply an existing
/// container's drift. `port_drift` is the edited host port part of that drift
/// ([`port_util::host_port_drift`]), if any.
///
/// Without one this is [`keep_original_when_untouched`]: an override `start()`
/// reports as not applied. An edited port has no such second check, and the
/// service is stored with the new port while the container still answers on
/// the old one, so a recreate that left the original in place (refused, or
/// rolled back) must not read as success (#2454).
/// [`EngineError::HostPortNotApplied`] names the service and both ports.
/// `original` says what happens to the original
/// ([`original_after_unapplied_port`]): started again for a service that was
/// running, kept stopped for one that was stopped, and otherwise left as it
/// was found.
/// Anything else, a rollback that did not complete included, is returned as
/// is: that state needs an operator, not a blind start.
pub async fn finish_drift_recreate(
    docker: &bollard::Docker,
    result: Result<()>,
    service_name: &str,
    container_name: &str,
    port_drift: Option<&str>,
    original: OriginalAfterUnappliedPort,
) -> Result<()> {
    let Some(ports) = port_drift else {
        return keep_original_when_untouched(result, service_name, container_name);
    };
    let guard = match result {
        Err(EngineError::RecreateGuard(guard)) if guard.original_in_place() => guard,
        other => return other,
    };
    tracing::warn!(
        service = %service_name,
        container = %container_name,
        ports = %ports,
        error = %guard,
        "The edited host port was not applied; keeping the existing container on its previous port"
    );
    let mut error = host_port_not_applied(service_name, container_name, ports, &guard);
    let left = match original {
        OriginalAfterUnappliedPort::Start => None,
        OriginalAfterUnappliedPort::KeepStopped => Some(NOT_APPLIED_LEFT_STOPPED),
        OriginalAfterUnappliedPort::LeaveAsFound => Some(NOT_APPLIED_LEFT_AS_FOUND),
    };
    if let Some(left) = left {
        if let EngineError::HostPortNotApplied { reason, .. } = &mut error {
            reason.push_str("; ");
            reason.push_str(left);
        }
        return Err(error);
    }
    match docker
        .start_container(
            container_name,
            None::<bollard::query_parameters::StartContainerOptions>,
        )
        .await
    {
        // Already running: a refusal touches nothing, and a rollback can
        // restore it running.
        Ok(())
        | Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 304, ..
        }) => {}
        Err(start_error) => {
            tracing::error!(
                service = %service_name,
                container = %container_name,
                error = %start_error,
                "Could not start the existing container after its edited host port was not applied"
            );
            if let EngineError::HostPortNotApplied { reason, .. } = &mut error {
                reason.push_str(&format!(
                    "; starting the existing container again failed: {start_error}"
                ));
            }
        }
    }
    Err(error)
}

/// [`port_util::container_host_port_drift`] for an engine's `init`: whether
/// the existing `container_name` is bound where `desired` stores it. When
/// the container cannot be inspected nothing is replaced, and that is
/// [`EngineError::HostPortNotApplied`], never "no drift": a port-only edit
/// must not read as applied while the container may still be on the
/// previous port, and the manager stores the previous port again (#2555
/// review).
pub async fn checked_host_port_drift(
    docker: &bollard::Docker,
    service_name: &str,
    container_name: &str,
    desired: &[(&str, &str)],
) -> Result<Option<String>> {
    port_util::container_host_port_drift(docker, container_name, desired)
        .await
        .map_err(|error| host_port_unconfirmed(service_name, container_name, desired, &error))
}

/// [`EngineError::HostPortNotApplied`] for an existing container that could
/// not be inspected (`error`) to confirm it is bound where `desired` stores
/// it: nothing was replaced, so the stored port is not known to be applied.
pub fn host_port_unconfirmed(
    service_name: &str,
    container_name: &str,
    desired: &[(&str, &str)],
    error: &dyn std::fmt::Display,
) -> EngineError {
    let ports: Vec<String> = desired
        .iter()
        .map(|(container_port, host_port)| {
            format!("host port {host_port} for {container_port} could not be confirmed")
        })
        .collect();
    EngineError::HostPortNotApplied {
        service: service_name.to_string(),
        container: container_name.to_string(),
        ports: ports.join("; "),
        reason: format!(
            "its container could not be inspected to confirm where it is bound ({error}), \
             so nothing was replaced"
        ),
    }
}

/// What `init` returns after the recreate it ran to change a container's
/// image. When the same edit also changed a host port (`port_drift`), a
/// recreate that left the original in place is that port not applied,
/// exactly as for a port-only edit ([`finish_drift_recreate`]): the original
/// is started again for a service that was running, from the lifecycle
/// intent ([`original_after_unapplied_port`]), and the manager stores the
/// previous port again (#2555 review). Without one, the result as is.
pub async fn finish_image_recreate(
    docker: &bollard::Docker,
    result: Result<()>,
    service_name: &str,
    container_name: &str,
    port_drift: Option<&str>,
) -> Result<()> {
    match port_drift {
        Some(_) => {
            finish_drift_recreate(
                docker,
                result,
                service_name,
                container_name,
                port_drift,
                original_after_unapplied_port(),
            )
            .await
        }
        None => result,
    }
}

pub mod cluster_role;
pub mod container_download;
pub use temps_docker_util::upload as container_upload;
pub mod error;
pub mod exec_util;
pub mod managed_s3;
pub mod naming;
pub mod port_util;
pub mod recreate_guard;
pub mod restore_container_state;
pub mod restore_helper;
pub mod restore_image;
pub mod restore_staging;
pub mod s3_multipart;
pub mod s3_util;
pub mod server_tls;
pub mod tcp_probe;
pub mod walg_fetch;

// Test utilities for backup and restore testing
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "shared test helpers"
)]
#[cfg(any(test, feature = "test-support"))]
pub mod test_utils;
// Re-export services for easier access
pub use cluster_role::{ClusterRole, PgAutoFailoverState};
pub use managed_s3::{
    ManagedS3Backend, ManagedS3BackendKind, ManagedS3BackendSelection, ManagedS3Error,
    ManagedS3MirrorReport, MigrationSource,
};
pub use naming::{legacy_managed_instance_names, managed_instance_name};

/// Result of a successful `backup_to_s3` call.
///
/// Engines must always return the final S3 location. They should also return
/// `size_bytes` whenever it can be determined cheaply (e.g., a known temp
/// file's length). When the engine can't compute size locally — for example
/// WAL-G, which streams chunks straight to S3 — it returns `None` and the
/// service-layer orchestrator falls back to listing the S3 prefix.
pub fn is_empty_parameter_value(value: Option<&serde_json::Value>) -> bool {
    match value {
        None => true,
        Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::String(s)) => s.is_empty(),
        _ => false,
    }
}

/// Docker objects a managed service derives from its name: the containers it
/// runs and the volumes holding its data. `remove()` deletes exactly these, so
/// anything that must not delete foreign data (such as tearing down a
/// cancelled restore) checks them first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DockerResourceNames {
    pub containers: Vec<String>,
    pub volumes: Vec<String>,
}

impl DockerResourceNames {
    /// Every container and volume name, containers first.
    pub fn all(&self) -> impl Iterator<Item = &str> {
        self.containers
            .iter()
            .chain(self.volumes.iter())
            .map(String::as_str)
    }
}

#[derive(Debug, Clone)]
pub struct BackupOutcome {
    /// Where the backup landed (S3 URL or relative key, engine-specific).
    pub location: String,
    /// Size of the backup in bytes if the engine can determine it without
    /// a separate S3 list. `None` means "ask S3".
    pub size_bytes: Option<i64>,
}

impl BackupOutcome {
    pub fn new(location: impl Into<String>, size_bytes: Option<i64>) -> Self {
        Self {
            location: location.into(),
            size_bytes,
        }
    }
}

/// Decrypted S3 credentials for services that need to pass them to external tools
/// (e.g., WAL-G running inside a Docker container via `docker exec`).
/// The `backup_to_s3` orchestrator decrypts the encrypted credentials from the
/// `s3_sources` model and passes them through this struct.
#[derive(Clone)]
pub struct S3Credentials {
    pub access_key_id: String,
    pub secret_key: String,
    /// STS-style session token for a *temporary* credential. `None` for the
    /// long-lived credentials operators configure themselves, which is the
    /// only kind that existed before managed backup sources.
    ///
    /// SigV4 rejects a temporary key pair unless this token is signed with it
    /// as `X-Amz-Security-Token`, so it must reach both
    /// [`S3Credentials::build_s3_client`] and the `AWS_SESSION_TOKEN`
    /// environment of every engine that shells out to `wal-g`/`mc`.
    pub session_token: Option<String>,
    pub region: String,
    pub endpoint: Option<String>,
    pub bucket_name: String,
    pub bucket_path: String,
    pub force_path_style: bool,
}

/// Hand-written so a `{:?}` anywhere — a `tracing` field, an error message, a
/// panic in a test — cannot print the secret key or the session token. The
/// derived impl printed `secret_key` verbatim.
impl std::fmt::Debug for S3Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Credentials")
            .field("access_key_id", &self.access_key_id)
            .field("secret_key", &"[REDACTED]")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("region", &self.region)
            .field("endpoint", &self.endpoint)
            .field("bucket_name", &self.bucket_name)
            .field("bucket_path", &self.bucket_path)
            .field("force_path_style", &self.force_path_style)
            .finish()
    }
}

/// The `AWS_SESSION_TOKEN=<token>` entry a shelled-out engine (`wal-g`,
/// `mariabackup`, anything using the AWS SDK's default credential chain) needs
/// alongside `AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY` when — and only when —
/// the credential is a temporary one.
///
/// Returns `None` for a long-lived credential so callers can
/// `env.extend(aws_session_token_env(...))` and have the variable be *absent*
/// rather than empty. An empty `AWS_SESSION_TOKEN` is not the same as no
/// session token: the SDKs sign it and the provider rejects the request.
pub fn aws_session_token_env(session_token: Option<&str>) -> Option<String> {
    session_token
        .filter(|token| !token.is_empty())
        .map(|token| format!("AWS_SESSION_TOKEN={token}"))
}

/// Bytes that cannot appear literally in the userinfo of an `MC_HOST_<alias>`
/// / `RC_HOST_<alias>` URL.
///
/// `mc` parses that variable with Go's `net/url`, and `rc` (the RustFS client
/// that replaced it) with a URL parser; both percent-decode userinfo (verified:
/// rc rejects a raw `/` in the secret and accepts `%2F`), so every byte that would otherwise terminate the authority
/// (`/ ? #`), separate the userinfo from the host (`@`), or separate the three
/// credential fields (`:`) has to be escaped — as does `%` itself, being the
/// escape character. `[`/`]` are gen-delims that Go rejects outright in
/// userinfo, and a raw space or control byte is never valid there either.
/// Non-ASCII bytes are always escaped by `utf8_percent_encode`, independent of
/// this set.
///
/// Deliberately minimal. An access key or secret key drawn from the usual
/// base64/hex alphabet contains none of these bytes, so its encoded form is the
/// *same bytes* it has always been and every existing long-lived credential
/// produces the exact `MC_HOST_*` string it produced before. Only a value that
/// would otherwise have built a malformed URL changes — and STS session tokens
/// routinely contain `/`.
const MC_USERINFO_ESCAPE: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
    .add(b'%')
    .add(b':')
    .add(b'/')
    .add(b'?')
    .add(b'#')
    .add(b'@')
    .add(b'[')
    .add(b']')
    .add(b'\\')
    .add(b' ');

/// Percent-encode one credential field for splicing into an `MC_HOST_*` /
/// `RC_HOST_*` URL.
///
/// Returns `Cow::Borrowed` — the identical bytes — for anything that needs no
/// escaping, which is every ordinary access key and secret key.
fn encode_mc_userinfo(value: &str) -> std::borrow::Cow<'_, str> {
    percent_encoding::utf8_percent_encode(value, MC_USERINFO_ESCAPE).into()
}

/// The credential segment of an `MC_HOST_<alias>` / `RC_HOST_<alias>` URL.
///
/// The name predates the move from MinIO's `mc` to the RustFS client `rc`;
/// both take the same userinfo format, and `temps-backup` still calls this.
/// `rc` has no session-token field (it would read `secret:token` as the
/// secret), so rc callers pass `None` here and send the token with `-H`
/// instead — see `rc_client`.
///
/// `mc`/`rc` take `<scheme>://<access key>:<secret key>[:<session token>]@<host>`.
/// The session token is a third colon-separated field rather than an
/// environment variable, because `mc` does not read `AWS_SESSION_TOKEN` at all.
/// A long-lived credential produces the two-field form byte-for-byte as before.
///
/// Each field is percent-encoded (see [`MC_USERINFO_ESCAPE`]) because an STS
/// session token routinely contains `/` and `+`, and a raw `/` in userinfo ends
/// the URL authority — mc would fail to parse the variable at all and report a
/// confusing URL error instead of a credential error.
pub fn mc_host_credential(
    access_key: &str,
    secret_key: &str,
    session_token: Option<&str>,
) -> String {
    let access_key = encode_mc_userinfo(access_key);
    let secret_key = encode_mc_userinfo(secret_key);
    match session_token.filter(|token| !token.is_empty()) {
        Some(token) => {
            let token = encode_mc_userinfo(token);
            format!("{access_key}:{secret_key}:{token}")
        }
        None => format!("{access_key}:{secret_key}"),
    }
}

/// Remove credentials from external-client output before it reaches logs,
/// persisted restore/backup errors, or API responses. Replacing the individual
/// key values also redacts them when `mc` echoes a credential-bearing URL.
///
/// Prefer [`SensitiveValues`] over calling this with a hand-rolled array: it is
/// what guarantees no credential field is left off the list.
pub fn redact_sensitive_output(output: &str, sensitive_values: &[&str]) -> String {
    sensitive_values
        .iter()
        .filter(|value| !value.is_empty())
        .fold(output.to_string(), |redacted, value| {
            redacted.replace(value, "***")
        })
}

/// Every credential value that must not survive into a log line, a persisted
/// `external_service_backups.error_message` / `restore_runs.error`, or an API
/// response.
///
/// `mc` echoed the credential-bearing `MC_HOST_*` URL it failed to use straight
/// into stderr (`rc` has not been seen to, but the redaction stays so a client
/// change cannot start leaking credentials), and that stderr is logged, persisted and surfaced. Each call
/// site that captures external-client output therefore has to know *every*
/// secret that could appear in it. Hand-rolled arrays drifted the moment a new
/// credential field (the STS session token) was added, so this type is the one
/// place that builds the list: [`SensitiveValues::credential`] takes the
/// session token as a required argument precisely so a call site cannot
/// silently omit it, and it registers the percent-encoded spelling too, because
/// that is the form mc prints back from an `MC_HOST_*` URL.
#[derive(Debug, Default, Clone)]
pub struct SensitiveValues<'a> {
    values: Vec<std::borrow::Cow<'a, str>>,
}

impl<'a> SensitiveValues<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register one credential triple. `session_token` is `None` for every
    /// long-lived, operator-configured credential — pass it explicitly rather
    /// than omitting the argument, so adding a credential is always a decision
    /// about all three fields.
    #[must_use]
    pub fn credential(
        mut self,
        access_key: &'a str,
        secret_key: &'a str,
        session_token: Option<&'a str>,
    ) -> Self {
        self.push(access_key);
        self.push(secret_key);
        if let Some(token) = session_token {
            self.push(token);
        }
        self
    }

    /// Register an already-assembled [`S3Credentials`], token included.
    #[must_use]
    pub fn s3_credentials(self, credentials: &'a S3Credentials) -> Self {
        self.credential(
            &credentials.access_key_id,
            &credentials.secret_key,
            credentials.session_token.as_deref(),
        )
    }

    /// Replace every registered credential value in `output` with `***`.
    pub fn redact(&self, output: &str) -> String {
        let values: Vec<&str> = self.values.iter().map(|value| value.as_ref()).collect();
        redact_sensitive_output(output, &values)
    }

    fn push(&mut self, value: &'a str) {
        // An empty needle would match at every position; skip it rather than
        // turning the whole message into `***`.
        if value.is_empty() {
            return;
        }
        // The URL-encoded spelling first: it is the longer of the two and the
        // form mc prints when it echoes the `MC_HOST_*` URL back.
        let encoded = encode_mc_userinfo(value);
        if encoded != value {
            self.values
                .push(std::borrow::Cow::Owned(encoded.into_owned()));
        }
        self.values.push(std::borrow::Cow::Borrowed(value));
    }
}

impl S3Credentials {
    /// See [`aws_session_token_env`] — `None` unless these are temporary
    /// credentials.
    pub fn session_token_env(&self) -> Option<String> {
        aws_session_token_env(self.session_token.as_deref())
    }

    /// Build an `aws_sdk_s3::Client` from already-decrypted credentials.
    /// Used by post-backup steps (e.g. listing the WAL-G prefix to compute
    /// size) when we already hold a decrypted credential set and don't
    /// want to round-trip back through the encryption service.
    pub async fn build_s3_client(&self) -> aws_sdk_s3::Client {
        let creds = aws_sdk_s3::config::Credentials::new(
            self.access_key_id.clone(),
            self.secret_key.clone(),
            // Third argument is the session token: `None` for a long-lived
            // credential (unchanged behaviour), `Some` for a temporary one,
            // which SigV4 will not accept without it.
            self.session_token.clone(),
            None,
            "temps-backup",
        );

        let mut config_builder = aws_sdk_s3::config::Config::builder()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new(self.region.clone()))
            .force_path_style(self.uses_path_style())
            .credentials_provider(creds);

        if let Some(endpoint_url) = self.endpoint_url() {
            config_builder = config_builder.endpoint_url(endpoint_url);
        }

        aws_sdk_s3::Client::from_conf(config_builder.build())
    }

    /// The endpoint with an explicit scheme, as every client must receive it
    /// (see [`temps_core::s3_endpoint`]). `None` for AWS S3 itself.
    pub fn endpoint_url(&self) -> Option<String> {
        self.endpoint
            .as_deref()
            .filter(|endpoint| !endpoint.trim().is_empty())
            .map(temps_core::s3_endpoint::endpoint_url)
    }

    /// Path-style addressing as clients must use it, and why: forced for an
    /// IP-literal endpoint, otherwise `force_path_style` (which a caller
    /// building these credentials from an S3 source has already resolved
    /// with [`temps_entities::s3_sources::Model::effective_path_style`]).
    pub fn path_style(&self) -> temps_core::s3_endpoint::EffectivePathStyle {
        temps_core::s3_endpoint::effective_path_style(
            self.endpoint.as_deref(),
            self.force_path_style,
            false,
        )
    }

    /// Whether a client must send `AWS_S3_FORCE_PATH_STYLE=true`.
    pub fn uses_path_style(&self) -> bool {
        self.path_style().force_path_style
    }

    /// Resolve the S3 endpoint for use inside a Docker container.
    ///
    /// When WAL-G runs inside a Docker container via `docker exec`, `localhost` in the
    /// S3 endpoint refers to the container itself, not the host machine. This method
    /// detects `localhost`/`127.0.0.1` endpoints and resolves them to a Docker-accessible
    /// address by:
    ///
    /// 1. Finding a running container on the target network that exposes the S3 port
    /// 2. Falling back to `host.docker.internal` if no container is found on the network
    ///
    /// For non-localhost endpoints (e.g., `https://s3.amazonaws.com`), the endpoint is
    /// returned unchanged since the container can reach external addresses directly.
    pub async fn resolve_endpoint_for_container(
        &self,
        docker: &bollard::Docker,
        container_name: &str,
    ) -> Option<String> {
        let endpoint = self.endpoint.as_ref()?;

        // Always a full URL with an explicit scheme. A bare `host:port` used
        // to be returned unchanged for a non-loopback host, and WAL-G reads a
        // scheme-less `AWS_ENDPOINT` as HTTPS: every `wal-push` to a plain
        // HTTP store failed while Temps's own (HTTP-defaulting) SDK client
        // reported the source healthy.
        let url = temps_core::s3_endpoint::endpoint_url(endpoint);

        // Check if the host is localhost/127.0.0.1
        let is_localhost = url.contains("://localhost") || url.contains("://127.0.0.1");
        if !is_localhost {
            // External endpoint (e.g., s3.amazonaws.com) — usable from the container
            return Some(url);
        }

        let port = endpoint_port(&url);

        // Determine which Docker network the target container is on
        let target_network = match docker
            .inspect_container(
                container_name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => info
                .network_settings
                .and_then(|ns| ns.networks)
                .and_then(|nets| nets.into_keys().next()),
            Err(_) => None,
        };

        // Search for an S3/MinIO container on the same network that exposes the matching port
        if let (Some(port), Some(network)) = (port, &target_network) {
            if let Ok(containers) = docker
                .list_containers(Some(bollard::query_parameters::ListContainersOptions {
                    all: false, // only running containers
                    ..Default::default()
                }))
                .await
            {
                for container in &containers {
                    // Skip the target container itself
                    let names = container.names.as_deref().unwrap_or(&[]);
                    let container_name_clean = canonical_container_name(names).unwrap_or("");
                    if container_name_clean == container_name {
                        continue;
                    }

                    // Check if this container is on the same network
                    let on_same_network = container
                        .network_settings
                        .as_ref()
                        .and_then(|ns| ns.networks.as_ref())
                        .is_some_and(|nets| nets.contains_key(network.as_str()));

                    if !on_same_network {
                        continue;
                    }

                    // Check if this container exposes the matching host port
                    let has_matching_port = container
                        .ports
                        .as_ref()
                        .is_some_and(|ports| ports.iter().any(|p| p.public_port == Some(port)));

                    if has_matching_port {
                        // Found the S3 container — use its internal port
                        let internal_port = container
                            .ports
                            .as_ref()
                            .and_then(|ports| {
                                ports
                                    .iter()
                                    .find(|p| p.public_port == Some(port))
                                    .map(|p| p.private_port)
                            })
                            .unwrap_or(port);

                        let scheme = if url.starts_with("https") {
                            "https"
                        } else {
                            "http"
                        };
                        let resolved =
                            format!("{}://{}:{}", scheme, container_name_clean, internal_port);
                        tracing::info!(
                            "Resolved S3 endpoint '{}' -> '{}' (container '{}' on network '{}')",
                            endpoint,
                            resolved,
                            container_name_clean,
                            network
                        );
                        return Some(resolved);
                    }
                }
            }
        }

        // Fallback: use host.docker.internal (works on Docker Desktop for macOS/Windows,
        // and on Linux with --add-host=host.docker.internal:host-gateway)
        let resolved = url
            .replace("://localhost", "://host.docker.internal")
            .replace("://127.0.0.1", "://host.docker.internal");
        tracing::info!(
            "Resolved S3 endpoint '{}' -> '{}' (fallback to host.docker.internal)",
            endpoint,
            resolved
        );
        Some(resolved)
    }
}

/// The port a client connects to for `url`, including the scheme's default.
///
/// Normalisation drops a default port (`http://localhost:80` becomes
/// `http://localhost`), and an object store published on the host's port 80
/// or 443 must still be matched to the container that publishes it.
fn endpoint_port(url: &str) -> Option<u16> {
    temps_core::s3_endpoint::S3Endpoint::parse(url, None)
        .ok()
        .map(|endpoint| endpoint.effective_port())
}

/// Select the canonical Docker container name from `ContainerSummary::names`.
///
/// Docker's legacy `--link` support prepends aliases such as
/// `/source-container/object-store` before the canonical `/object-store`
/// entry. Using the first value turns the alias into a URL path and makes
/// direct-to-S3 backup clients connect to the wrong host.
fn canonical_container_name(names: &[String]) -> Option<&str> {
    names
        .iter()
        .map(|name| name.trim_start_matches('/'))
        .find(|name| !name.is_empty() && !name.contains('/'))
}

#[cfg(test)]
mod env_recreate_tests {
    use super::recreate_guard::{ManagedEngine, RecreateGuardError};
    use super::*;

    fn refused() -> EngineError {
        RecreateGuardError::DataInContainerLayer {
            engine: ManagedEngine::Redis,
            service: "cache".to_string(),
            container: "redis-cache".to_string(),
            operation: "applying its environment overrides".to_string(),
            data_dir: "/data".to_string(),
        }
        .into()
    }

    fn replacement_failed(original_in_place: bool) -> EngineError {
        RecreateGuardError::ReplacementFailed {
            engine: ManagedEngine::Redis,
            service: "cache".to_string(),
            container: "redis-cache".to_string(),
            operation: "applying its environment overrides".to_string(),
            cause: recreate_guard::ReplacementCause::classify("container exited with code 1"),
            rollback: String::new(),
            original_in_place,
        }
        .into()
    }

    #[test]
    fn stored_values_must_all_be_present() {
        let stored = serde_json::json!({ "port": "6379", "password": "x", "empty": "" });
        assert!(has_stored_values(&stored, &["port", "password"]));
        assert!(!has_stored_values(&stored, &["port", "empty"]));
        assert!(!has_stored_values(&stored, &["port", "missing"]));
    }

    /// `init` keeps the original on a refusal; `start` then starts it and
    /// reports the overrides as not applied, with the guard's reason.
    #[test]
    fn refusal_keeps_the_original_but_is_reported_on_start() {
        assert!(keep_original_when_untouched(Err(refused()), "cache", "redis-cache").is_ok());
        match env_recreate_on_start(Err(refused()), "cache", "redis-cache") {
            Ok(EnvRecreateOnStart::StartOriginalThenFail(error)) => {
                let message = error.to_string();
                assert!(message.contains("not applied"), "{message}");
                assert!(message.contains("refused"), "{message}");
                assert!(message.contains("not on any mount"), "{message}");
            }
            other => panic!("expected start-then-fail, got {other:?}"),
        }
        assert!(matches!(
            env_recreate_on_start(Ok(()), "cache", "redis-cache"),
            Ok(EnvRecreateOnStart::Recreated)
        ));
    }

    /// A rolled-back replacement starts the original and then reports the
    /// change as not applied; an incomplete rollback is returned as is.
    #[test]
    fn rolled_back_replacement_is_reported_after_starting_the_original() {
        match env_recreate_on_start(Err(replacement_failed(true)), "cache", "redis-cache") {
            Ok(EnvRecreateOnStart::StartOriginalThenFail(error)) => {
                let message = error.to_string();
                assert!(message.contains("redis-cache"), "{message}");
                assert!(message.contains("not applied"), "{message}");
                assert!(message.contains(NOT_APPLIED_ROLLED_BACK), "{message}");
                assert!(
                    !message.contains("exited with code 1"),
                    "the replacement's output stays in the server log: {message}"
                );
            }
            other => panic!("expected start-then-fail, got {other:?}"),
        }
        assert!(matches!(
            env_recreate_on_start(Err(replacement_failed(false)), "cache", "redis-cache"),
            Err(EngineError::RecreateGuard(_))
        ));
    }

    /// A Docker client that answers nothing: the restart after a port that
    /// was not applied fails, and the error says so as well.
    fn unreachable_docker() -> bollard::Docker {
        bollard::Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
            .expect("docker client value")
    }

    const PORT_DRIFT: &str = "host port for 6379/tcp is 6460, not 6390";

    /// #2454: `init` used to turn a refused port change into success, so the
    /// service was stored on the new port while its container still answered
    /// on the old one. It must fail, naming the service and both ports.
    #[tokio::test]
    async fn a_refused_port_change_is_an_error_naming_both_ports() {
        let error = finish_drift_recreate(
            &unreachable_docker(),
            Err(refused()),
            "cache",
            "redis-cache",
            Some(PORT_DRIFT),
            OriginalAfterUnappliedPort::Start,
        )
        .await
        .expect_err("a port change that was refused is not applied");
        let EngineError::HostPortNotApplied {
            service,
            container,
            ports,
            reason,
        } = &error
        else {
            panic!("expected HostPortNotApplied, got {error:?}");
        };
        assert_eq!(service, "cache");
        assert_eq!(container, "redis-cache");
        assert_eq!(ports, PORT_DRIFT);
        assert!(reason.contains("refused"), "{reason}");
        assert!(
            reason.contains("starting the existing container again failed"),
            "a failed restart is reported too: {reason}"
        );
        let message = error.to_string();
        assert!(
            message.contains("'cache'") && message.contains("6460") && message.contains("6390"),
            "{message}"
        );
        assert!(
            error.is_client_error(),
            "a 409 the console shows: {message}"
        );
        assert!(
            message.contains("save the service's configuration again"),
            "says how to retry; a start does not apply the port: {message}"
        );
    }

    /// A rolled-back replacement leaves the original in place too: the port
    /// was still not applied. The 409 says so and names both ports, but never
    /// quotes the replacement's output: an image can print a write-only value
    /// there (unkeyed, so no redactor recognises it), and anyone who may edit
    /// the service reads this response, not only those who may read secrets.
    #[tokio::test]
    async fn a_rolled_back_port_change_never_returns_the_replacement_output() {
        let printed = "invalid exporter credential 'synthetic-token-4832'";
        let replacement = RecreateGuardError::ReplacementFailed {
            engine: ManagedEngine::Postgres,
            service: "orders".to_string(),
            container: "postgres-orders".to_string(),
            operation: "applying its configuration".to_string(),
            cause: recreate_guard::ReplacementCause::classify(&format!(
                "container exited with code 1: {printed}"
            )),
            rollback: String::new(),
            original_in_place: true,
        };
        let error = finish_drift_recreate(
            &unreachable_docker(),
            Err(replacement.into()),
            "orders",
            "postgres-orders",
            Some(PORT_DRIFT),
            OriginalAfterUnappliedPort::Start,
        )
        .await
        .expect_err("a port change that was rolled back is not applied");
        assert!(
            matches!(&error, EngineError::HostPortNotApplied { reason, .. }
                if reason.starts_with(NOT_APPLIED_ROLLED_BACK)),
            "{error:?}"
        );
        let problem = temps_core::problemdetails::Problem::from(&error);
        assert_eq!(problem.status_code.as_u16(), 409);
        let detail = problem
            .body
            .get("detail")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        assert!(
            detail.contains("6460") && detail.contains("6390"),
            "{detail}"
        );
        assert!(detail.contains(NOT_APPLIED_ROLLED_BACK), "{detail}");
        assert!(
            detail.contains(&recreate_guard::ReplacementCause::DidNotStart.to_string()),
            "the 409 says why, without the output: {detail}"
        );
        assert!(!detail.contains("synthetic-token"), "{detail}");
        assert!(!detail.contains("exited with code 1"), "{detail}");
    }

    /// Everything written to the log while `operation` runs on this thread.
    async fn logged_by<F: std::future::Future>(operation: F) -> (F::Output, String) {
        #[derive(Clone, Default)]
        struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Captured {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let output = {
            let _default = tracing::subscriber::set_default(subscriber);
            operation.await
        };
        let logged = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();
        (output, logged)
    }

    /// A replacement that failed can print a write-only value it was given
    /// (unkeyed, so no redactor recognises it). The warnings written when the
    /// original is kept, and the response of a failed replacement, say what
    /// happened to which service, never that output.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_replacement_output_never_reaches_the_server_log() {
        let printed = "invalid exporter credential 'synthetic-token-4832'";
        let replacement = |original_in_place| RecreateGuardError::ReplacementFailed {
            engine: ManagedEngine::Postgres,
            service: "orders".to_string(),
            container: "postgres-orders".to_string(),
            operation: "applying its configuration".to_string(),
            cause: recreate_guard::ReplacementCause::classify(&format!(
                "container exited with code 1: {printed}"
            )),
            rollback: "The original container was restored".to_string(),
            original_in_place,
        };

        let (port, port_log) = logged_by(finish_drift_recreate(
            &unreachable_docker(),
            Err(replacement(true).into()),
            "orders",
            "postgres-orders",
            Some(PORT_DRIFT),
            OriginalAfterUnappliedPort::KeepStopped,
        ))
        .await;
        assert!(port.is_err());
        let (overrides, overrides_log) = logged_by(async {
            env_recreate_on_start(Err(replacement(true).into()), "orders", "postgres-orders")
        })
        .await;
        assert!(matches!(
            overrides,
            Ok(EnvRecreateOnStart::StartOriginalThenFail(_))
        ));

        for logged in [&port_log, &overrides_log] {
            assert!(
                logged.contains("orders") && logged.contains("postgres-orders"),
                "the log still names the service and its container: {logged}"
            );
            assert!(
                logged.contains(recreate_guard::REPLACEMENT_OUTPUT_WITHHELD),
                "{logged}"
            );
            assert!(!logged.contains("synthetic-token"), "{logged}");
            assert!(!logged.contains("exited with code 1"), "{logged}");
        }
        assert!(port_log.contains("6460"), "{port_log}");

        // A rollback that did not complete is returned as is, and its
        // response leaves the output out too.
        let problem =
            temps_core::problemdetails::Problem::from(&EngineError::from(replacement(false)));
        assert_eq!(problem.status_code.as_u16(), 500);
        let detail = problem
            .body
            .get("detail")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        assert!(detail.contains("postgres-orders"), "{detail}");
        assert!(!detail.contains("synthetic-token"), "{detail}");
    }

    /// A service that was stopped before its port edit must not be started
    /// by the edit that could not be applied: it would serve while reported
    /// `stopped`, which the health monitor skips. The Docker client answers
    /// nothing, so any start attempt would show up in the reason.
    #[tokio::test]
    async fn a_stopped_service_whose_port_was_not_applied_is_never_started() {
        let error = finish_drift_recreate(
            &unreachable_docker(),
            Err(refused()),
            "cache",
            "redis-cache",
            Some(PORT_DRIFT),
            OriginalAfterUnappliedPort::KeepStopped,
        )
        .await
        .expect_err("a port change that was refused is not applied");
        let EngineError::HostPortNotApplied { reason, .. } = &error else {
            panic!("expected HostPortNotApplied, got {error:?}");
        };
        assert!(
            !reason.contains("starting the existing container again"),
            "the original of a stopped service is not started: {reason}"
        );
        assert!(reason.contains(NOT_APPLIED_LEFT_STOPPED), "{reason}");
    }

    /// The decision reaches the engine through the scope the manager runs
    /// `init` and `start` in, and nowhere else. Outside it (a read-only
    /// preview of a project's environment, provisioning) nothing is started.
    #[tokio::test]
    async fn the_decision_holds_only_inside_its_scope() {
        use OriginalAfterUnappliedPort::*;
        assert_eq!(original_after_unapplied_port(), LeaveAsFound);
        assert_eq!(
            with_service_was_stopped(true, async { original_after_unapplied_port() }).await,
            KeepStopped
        );
        assert_eq!(
            with_service_was_stopped(false, async { original_after_unapplied_port() }).await,
            Start
        );
        assert_eq!(original_after_unapplied_port(), LeaveAsFound);
    }

    /// An `init` nobody gave a lifecycle intent (resolving or previewing a
    /// project's environment, which a Reader may ask for) must not start a
    /// stopped service's original container after a refused or rolled-back
    /// port change: it would serve on its old port while reported stopped.
    /// The Docker client answers nothing, so any start attempt would show up
    /// in the reason.
    #[tokio::test]
    async fn an_unscoped_init_never_starts_the_original_after_an_unapplied_port() {
        for outcome in [refused(), replacement_failed(true)] {
            let error = finish_drift_recreate(
                &unreachable_docker(),
                Err(outcome),
                "cache",
                "redis-cache",
                Some(PORT_DRIFT),
                original_after_unapplied_port(),
            )
            .await
            .expect_err("a port change that was not applied is an error");
            let EngineError::HostPortNotApplied { reason, ports, .. } = &error else {
                panic!("expected HostPortNotApplied, got {error:?}");
            };
            assert_eq!(ports, PORT_DRIFT);
            assert!(
                !reason.contains("starting the existing container again"),
                "nothing is started without a lifecycle intent: {reason}"
            );
            assert!(reason.contains(NOT_APPLIED_LEFT_AS_FOUND), "{reason}");
            assert!(!reason.contains(NOT_APPLIED_LEFT_STOPPED), "{reason}");
        }
    }

    /// Without an edited port nothing changes: a refused override recreate
    /// keeps the original, and `start()` reports it.
    #[tokio::test]
    async fn without_a_port_drift_a_refusal_keeps_the_original() {
        assert!(finish_drift_recreate(
            &unreachable_docker(),
            Err(refused()),
            "cache",
            "redis-cache",
            None,
            OriginalAfterUnappliedPort::Start,
        )
        .await
        .is_ok());
    }

    /// An applied port is success, and a rollback that did not complete is
    /// returned as is, never followed by a blind start.
    #[tokio::test]
    async fn an_applied_port_succeeds_and_an_incomplete_rollback_is_returned_as_is() {
        assert!(finish_drift_recreate(
            &unreachable_docker(),
            Ok(()),
            "cache",
            "redis-cache",
            Some(PORT_DRIFT),
            OriginalAfterUnappliedPort::Start,
        )
        .await
        .is_ok());
        assert!(matches!(
            finish_drift_recreate(
                &unreachable_docker(),
                Err(replacement_failed(false)),
                "cache",
                "redis-cache",
                Some(PORT_DRIFT),
                OriginalAfterUnappliedPort::Start,
            )
            .await,
            Err(EngineError::RecreateGuard(_))
        ));
    }
}

#[cfg(test)]
mod left_as_found_tests {
    use super::*;

    /// Review of #2555: an `init` without a lifecycle intent left a
    /// container bound to its previous port as found and reported success,
    /// so the caller connected to the edited port. Left as found is only
    /// success when the container is bound where the service is stored.
    #[tokio::test]
    async fn a_container_left_on_another_port_is_the_port_not_applied() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/redis-cache/json",
            200,
            serde_json::json!({
                "Id": "cache",
                "Name": "/redis-cache",
                "Config": { "Labels": { "temps.service_name": "cache" } },
                "HostConfig": {
                    "PortBindings": {
                        "6379/tcp": [{ "HostIp": "127.0.0.1", "HostPort": "6460" }]
                    }
                }
            }),
        );
        let docker = fake.docker();

        let error = leave_as_found(
            &docker,
            "cache",
            "redis-cache",
            "host port drift",
            &[("6379/tcp", "6390")],
            None,
        )
        .await
        .expect_err("the edited port is not where the service answers");
        let EngineError::HostPortNotApplied {
            service,
            container,
            ports,
            reason,
        } = &error
        else {
            panic!("expected HostPortNotApplied, got {error:#}");
        };
        assert_eq!(service, "cache");
        assert_eq!(container, "redis-cache");
        assert!(ports.contains("6460") && ports.contains("6390"), "{ports}");
        assert!(reason.contains(NOT_APPLIED_ONLY_LOADED), "{reason}");
        assert!(reason.contains(NOT_APPLIED_LEFT_AS_FOUND), "{reason}");

        leave_as_found(
            &docker,
            "cache",
            "redis-cache",
            "its image changed",
            &[("6379/tcp", "6460")],
            None,
        )
        .await
        .expect("configured where it is stored: the configuration loads");

        // Loading is all that succeeded: the container is stopped and
        // publishes nothing, so nobody may connect to it with the service's
        // credentials (#2555 review).
        let names = ["redis-cache".to_string()];
        let refused = verified_endpoint(
            &docker,
            "cache",
            EndpointContainer::Managed {
                names: &names,
                owner: "cache",
            },
            EndpointPath::Published(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            &[("6379".to_string(), 6460)],
        )
        .await
        .expect_err("a stopped container is no endpoint");
        assert!(
            matches!(&refused, EngineError::EndpointNotVerified { reason, .. } if reason.contains("not running")),
            "{refused:#}"
        );

        // An imported container (nothing to compare) and one that does not
        // exist (nothing listens anywhere) are fine.
        let calls = fake.calls().len();
        ensure_bound_where_stored(&docker, "cache", "redis-cache", &[])
            .await
            .expect("imported");
        assert_eq!(
            fake.calls().len(),
            calls,
            "an imported container is not inspected"
        );
        ensure_bound_where_stored(&docker, "cache", "redis-gone", &[("6379/tcp", "6390")])
            .await
            .expect("no container");
    }

    /// Review of #2555: a mismatch the caller already read was lost when the
    /// second inspection failed, and a failed inspection read as no drift.
    #[tokio::test]
    async fn a_known_mismatch_is_kept_and_a_failed_inspection_is_an_error() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/redis-cache/json",
            500,
            serde_json::json!({ "message": "daemon is busy" }),
        );
        let docker = fake.docker();

        let error = leave_as_found(
            &docker,
            "cache",
            "redis-cache",
            "host port drift",
            &[("6379/tcp", "6390")],
            Some("host port for 6379/tcp is 6460, not 6390"),
        )
        .await
        .expect_err("the known mismatch is reported");
        assert!(
            matches!(&error, EngineError::HostPortNotApplied { ports, .. } if ports.contains("6460")),
            "{error:#}"
        );
        assert!(
            fake.calls().is_empty(),
            "a known mismatch is not inspected again: {:?}",
            fake.calls()
        );

        let error = leave_as_found(
            &docker,
            "cache",
            "redis-cache",
            "its image changed",
            &[("6379/tcp", "6390")],
            None,
        )
        .await
        .expect_err("an inspection that failed proves nothing");
        assert!(error.to_string().contains("could not inspect"), "{error:#}");
    }

    /// Review of #2555: an inspection that failed read as "no drift", so a
    /// port-only edit "succeeded" while the container stayed on its previous
    /// port. It is the port not applied, and nothing is replaced.
    #[tokio::test]
    async fn a_container_that_cannot_be_inspected_has_its_port_not_applied() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/redis-cache/json",
            500,
            serde_json::json!({ "message": "daemon is busy" }),
        );
        let error = checked_host_port_drift(
            &fake.docker(),
            "cache",
            "redis-cache",
            &[("6379/tcp", "6470")],
        )
        .await
        .expect_err("an unknown binding is not an applied one");
        let EngineError::HostPortNotApplied {
            service,
            ports,
            reason,
            ..
        } = &error
        else {
            panic!("expected HostPortNotApplied, got {error:#}");
        };
        assert_eq!(service, "cache");
        assert!(ports.contains("6470"), "{ports}");
        assert!(reason.contains("could not be inspected"), "{reason}");
        assert!(
            fake.calls()
                .iter()
                .all(|call| call.to_string().starts_with("GET ")),
            "nothing was replaced: {:?}",
            fake.calls()
        );
    }

    /// Review of #2555: an image change that also edited the port returned
    /// the guard's refusal as is. With an edited port it is that port not
    /// applied; without one, the result is returned unchanged.
    #[tokio::test]
    async fn a_refused_image_change_with_an_edited_port_is_the_port_not_applied() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let docker = fake.docker();
        let refused = || -> Result<()> {
            Err(recreate_guard::RecreateGuardError::DataInContainerLayer {
                engine: recreate_guard::ManagedEngine::Redis,
                service: "cache".to_string(),
                container: "redis-cache".to_string(),
                operation: "changing its image".to_string(),
                data_dir: "/data".to_string(),
            }
            .into())
        };
        let error = with_service_was_stopped(
            true,
            finish_image_recreate(
                &docker,
                refused(),
                "cache",
                "redis-cache",
                Some("host port for 6379/tcp is 6460, not 6470"),
            ),
        )
        .await
        .expect_err("not applied");
        assert!(
            matches!(&error, EngineError::HostPortNotApplied { reason, .. }
                if reason.contains(NOT_APPLIED_LEFT_STOPPED)),
            "{error:#}"
        );
        let error = finish_image_recreate(&docker, refused(), "cache", "redis-cache", None)
            .await
            .expect_err("the refusal itself");
        assert!(matches!(error, EngineError::RecreateGuard(_)), "{error:#}");
    }

    const LOOPBACK: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

    /// A Redis container `name`, labelled as `owner`'s when given, that
    /// publishes 6379/tcp on each of `published` (`HostIp`, `HostPort`).
    fn redis_container(
        fake: &temps_docker_capture::FakeDocker,
        name: &str,
        running: bool,
        owner: Option<&str>,
        published: &[(&str, &str)],
    ) {
        let bindings: Vec<_> = published
            .iter()
            .map(|(ip, port)| serde_json::json!({ "HostIp": ip, "HostPort": port }))
            .collect();
        let labels = match owner {
            Some(owner) => serde_json::json!({
                "temps.service_type": "redis",
                "temps.service_name": owner,
            }),
            None => serde_json::json!({}),
        };
        fake.respond(
            temps_docker_capture::Method::GET,
            &format!("/containers/{name}/json"),
            200,
            serde_json::json!({
                "Id": name,
                "Name": format!("/{name}"),
                "Config": { "Labels": labels },
                "State": { "Running": running, "Status": if running { "running" } else { "exited" } },
                "HostConfig": {
                    "PortBindings": {
                        "6379/tcp": [{ "HostIp": "127.0.0.1", "HostPort": "6460" }]
                    }
                },
                "NetworkSettings": { "Ports": { "6379/tcp": bindings } },
            }),
        );
    }

    fn running_redis(
        fake: &temps_docker_capture::FakeDocker,
        name: &str,
        running: bool,
        published: &[&str],
    ) {
        let published: Vec<(&str, &str)> =
            published.iter().map(|port| ("127.0.0.1", *port)).collect();
        redis_container(fake, name, running, Some("cache"), &published);
    }

    async fn check_redis(
        docker: &bollard::Docker,
        candidates: &[&str],
        dial: std::net::IpAddr,
    ) -> Result<VerifiedEndpoint, EngineError> {
        let candidates: Vec<String> = candidates.iter().map(|c| c.to_string()).collect();
        verified_endpoint(
            docker,
            "cache",
            EndpointContainer::Managed {
                names: &candidates,
                owner: "cache",
            },
            EndpointPath::Published(dial),
            &[("6379".to_string(), 6460)],
        )
        .await
    }

    /// A credentialed connection is made only to the service's own running
    /// container, at the host port it publishes now (#2555 review).
    #[tokio::test]
    async fn only_a_running_container_publishing_the_stored_port_is_an_endpoint() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        running_redis(&fake, "redis-live", true, &["6460"]);
        running_redis(&fake, "redis-moved", true, &["6461"]);
        running_redis(&fake, "redis-stopped", false, &[]);
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/redis-broken/json",
            500,
            serde_json::json!({ "message": "daemon is busy" }),
        );
        let docker = fake.docker();

        let live = check_redis(&docker, &["redis-gone", "redis-live"], LOOPBACK)
            .await
            .expect("its own running container");
        assert_eq!(
            live.container, "redis-live",
            "a service Temps created is the first of its names that exists"
        );
        assert_eq!(live.container_id, "redis-live");
        assert_eq!(live.ports, vec![("6379".to_string(), 6460)]);
        for (candidates, expected) in [
            (vec!["redis-moved"], "publishes it on host port 6461"),
            (vec!["redis-stopped"], "not running"),
            (vec!["redis-broken", "redis-live"], "could not be inspected"),
            (vec!["redis-gone"], "no container"),
        ] {
            let error = check_redis(&docker, &candidates, LOOPBACK)
                .await
                .expect_err("nothing to connect to");
            let EngineError::EndpointNotVerified {
                service, reason, ..
            } = &error
            else {
                panic!("expected EndpointNotVerified, got {error:#}");
            };
            assert_eq!(service, "cache");
            assert!(reason.contains(expected), "{candidates:?}: {reason}");
        }

        // An imported service is its recorded container and nothing else:
        // a running container with a derived name publishing the stored port
        // is not it.
        let error = verified_endpoint(
            &docker,
            "cache",
            EndpointContainer::Imported("redis-gone"),
            EndpointPath::Published(LOOPBACK),
            &[("6379".to_string(), 6460)],
        )
        .await
        .expect_err("the imported container is gone");
        assert!(
            error.to_string().contains("imported from does not exist"),
            "{error:#}"
        );
        verified_endpoint(
            &docker,
            "cache",
            EndpointContainer::Imported("redis-live"),
            EndpointPath::Published(LOOPBACK),
            &[("6379".to_string(), 6460)],
        )
        .await
        .expect("the imported container itself");
    }

    /// A container that only has one of a service's names is not the
    /// service's: an unlabelled one (anyone can name a container
    /// `redis-cache`, or `cache`) and one Temps labelled for another service
    /// are refused, even running on the stored port; the first name that
    /// exists decides, so a later name is not tried instead (#2555 review).
    #[tokio::test]
    async fn a_container_not_labelled_as_the_services_own_is_refused() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        redis_container(&fake, "cache", true, None, &[("127.0.0.1", "6460")]);
        redis_container(
            &fake,
            "redis-billing",
            true,
            Some("billing"),
            &[("127.0.0.1", "6460")],
        );
        running_redis(&fake, "redis-live", true, &["6460"]);
        let docker = fake.docker();

        for (candidates, expected) in [
            // The legacy bare name, created by someone else.
            (vec!["redis-gone", "cache"], "'cache' is not labelled"),
            // Labelled, but as another service's.
            (vec!["redis-billing"], "'redis-billing' is not labelled"),
            // The first that exists decides: the labelled one after it is
            // not tried instead.
            (vec!["cache", "redis-live"], "'cache' is not labelled"),
        ] {
            let error = check_redis(&docker, &candidates, LOOPBACK)
                .await
                .expect_err("not the service's own container");
            assert!(
                matches!(&error, EngineError::EndpointNotVerified { reason, .. } if reason.contains(expected)),
                "{candidates:?}: {error:#}"
            );
        }
    }

    /// The published binding must receive the connection the control plane
    /// makes: a port published on another interface, or only on the other
    /// address family, leaves the dialled address free for something else
    /// to listen on (#2555 review).
    #[tokio::test]
    async fn the_binding_must_cover_the_address_that_is_dialled() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        redis_container(
            &fake,
            "redis-elsewhere",
            true,
            Some("cache"),
            &[("192.0.2.10", "6460")],
        );
        redis_container(&fake, "redis-v6", true, Some("cache"), &[("::1", "6460")]);
        redis_container(
            &fake,
            "redis-v4-wild",
            true,
            Some("cache"),
            &[("0.0.0.0", "6460")],
        );
        redis_container(
            &fake,
            "redis-v6-wild",
            true,
            Some("cache"),
            &[("::", "6460")],
        );
        redis_container(&fake, "redis-any", true, Some("cache"), &[("", "6460")]);
        // Docker's default publish: both wildcards.
        redis_container(
            &fake,
            "redis-default",
            true,
            Some("cache"),
            &[("0.0.0.0", "6460"), ("::", "6460")],
        );
        let docker = fake.docker();
        let localhost = dial_address("localhost").expect("localhost is dialled");
        let v6 = dial_address("[::1]").expect("an IPv6 literal");
        let worker: std::net::IpAddr = "192.0.2.10".parse().expect("an address");

        for (container, dial) in [
            ("redis-elsewhere", localhost),
            ("redis-v6", localhost),
            ("redis-v4-wild", v6),
            // `::` alone may be IPv6-only: an IPv4 dial is not covered.
            ("redis-v6-wild", localhost),
            ("redis-elsewhere", "192.0.2.11".parse().expect("an address")),
        ] {
            let error = check_redis(&docker, &[container], dial)
                .await
                .expect_err("the dialled address is not where it is published");
            assert!(
                matches!(&error, EngineError::EndpointNotVerified { reason, .. }
                    if reason.contains(&format!("not on {dial}"))),
                "{container} dialled at {dial}: {error:#}"
            );
        }
        for (container, dial) in [
            ("redis-v4-wild", localhost),
            ("redis-default", localhost),
            ("redis-default", v6),
            ("redis-any", localhost),
            ("redis-v6-wild", v6),
            ("redis-any", v6),
            ("redis-v6", v6),
            ("redis-elsewhere", worker),
        ] {
            check_redis(&docker, &[container], dial)
                .await
                .unwrap_or_else(|error| panic!("{container} dialled at {dial}: {error:#}"));
        }
    }

    #[test]
    fn the_dialled_address_of_a_stored_host() {
        use std::net::IpAddr;
        let ip = |s: &str| s.parse::<IpAddr>().expect("an address");
        assert_eq!(dial_address("localhost"), Some(ip("127.0.0.1")));
        assert_eq!(dial_address(""), Some(ip("127.0.0.1")));
        assert_eq!(dial_address("0.0.0.0"), Some(ip("127.0.0.1")));
        assert_eq!(dial_address("[::]"), Some(ip("::1")));
        assert_eq!(dial_address("[fd00::7]"), Some(ip("fd00::7")));
        assert_eq!(dial_address("10.100.0.7"), Some(ip("10.100.0.7")));
        assert_eq!(dial_address("db.example.internal"), None);
    }

    /// Review of #2555: a client resolving `localhost` could dial `::1`
    /// where the binding was confirmed only on `127.0.0.1`. The host is
    /// pinned to the verified address; an exact literal is kept.
    #[test]
    fn a_local_host_is_pinned_to_the_address_that_was_verified() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().expect("an address");
        let pinned = |host: serde_json::Value, dial: &str| {
            let mut parameters = serde_json::json!({ "host": host, "port": "5432" });
            pin_dialled_host(&mut parameters, ip(dial));
            parameters["host"].clone()
        };
        assert_eq!(pinned("localhost".into(), "127.0.0.1"), "127.0.0.1");
        assert_eq!(pinned("".into(), "127.0.0.1"), "127.0.0.1");
        assert_eq!(pinned("0.0.0.0".into(), "127.0.0.1"), "127.0.0.1");
        assert_eq!(pinned("[::]".into(), "::1"), "[::1]");
        assert_eq!(pinned("[::1]".into(), "::1"), "[::1]");
        assert_eq!(pinned("127.0.0.1".into(), "127.0.0.1"), "127.0.0.1");
        let mut missing = serde_json::json!({ "port": "6379" });
        pin_dialled_host(&mut missing, ip("127.0.0.1"));
        assert_eq!(missing["host"], "127.0.0.1");
        // Every host pinned is exactly the address the check was given.
        for host in ["localhost", "", "0.0.0.0"] {
            let dial = dial_address(host).expect("dialled");
            assert_eq!(pinned(host.into(), &dial.to_string()), dial.to_string());
        }
    }

    /// A credential sent to two ports (an S3 API and its admin API) is sent
    /// only when the container publishes both where they are stored.
    #[tokio::test]
    async fn every_port_a_credential_reaches_is_checked() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/garage-store/json",
            200,
            serde_json::json!({
                "Id": "garage-id",
                "Config": { "Labels": { "temps.service_name": "store" } },
                "State": { "Running": true },
                "NetworkSettings": { "Ports": {
                    "3900/tcp": [{ "HostIp": "127.0.0.1", "HostPort": "3900" }],
                    "3903/tcp": [{ "HostIp": "127.0.0.1", "HostPort": "3913" }]
                } },
            }),
        );
        let docker = fake.docker();
        let names = vec!["garage-store".to_string()];
        let error = verified_endpoint(
            &docker,
            "store",
            EndpointContainer::Managed {
                names: &names,
                owner: "store",
            },
            EndpointPath::Published(LOOPBACK),
            &[("3900".to_string(), 3900), ("3903".to_string(), 3903)],
        )
        .await
        .expect_err("the admin port is published elsewhere");
        assert!(
            error.to_string().contains(
                "host port 3903 for 3903/tcp, but its container publishes it on host port 3913"
            ),
            "{error:#}"
        );
        let verified = verified_endpoint(
            &docker,
            "store",
            EndpointContainer::Managed {
                names: &names,
                owner: "store",
            },
            EndpointPath::Published(LOOPBACK),
            &[("3900".to_string(), 3900), ("3903".to_string(), 3913)],
        )
        .await
        .expect("both ports published where stored");
        assert_eq!(verified.container_id, "garage-id");
    }
}

#[cfg(test)]
mod s3_endpoint_tests {
    use super::{canonical_container_name, endpoint_port};

    /// An explicit default port is dropped by normalisation; the container
    /// lookup still needs it to find the store published on that port.
    #[test]
    fn endpoint_port_includes_the_scheme_default() {
        let normalised = temps_core::s3_endpoint::endpoint_url("http://localhost:80");
        assert_eq!(normalised, "http://localhost");
        assert_eq!(endpoint_port(&normalised), Some(80));
        assert_eq!(
            endpoint_port(&temps_core::s3_endpoint::endpoint_url(
                "https://127.0.0.1:443"
            )),
            Some(443)
        );
        assert_eq!(
            endpoint_port(&temps_core::s3_endpoint::endpoint_url("localhost:9000")),
            Some(9000)
        );
    }

    #[test]
    fn canonical_container_name_ignores_link_aliases() {
        let names = vec![
            "/mariadb-source/minio-store".to_string(),
            "/minio-store".to_string(),
        ];

        assert_eq!(canonical_container_name(&names), Some("minio-store"));
    }

    #[test]
    fn canonical_container_name_accepts_an_unprefixed_name() {
        let names = vec!["minio-store".to_string()];

        assert_eq!(canonical_container_name(&names), Some("minio-store"));
    }

    #[test]
    fn canonical_container_name_rejects_empty_or_alias_only_lists() {
        let names = vec![String::new(), "/source/minio-store".to_string()];

        assert_eq!(canonical_container_name(&names), None);
    }
}

/// Optional cgroup resource limits applied to a service container.
///
/// All fields are `Option<i64>`: `None` means "no limit" (the kernel default),
/// matching Docker's behavior when the corresponding `HostConfig` field is
/// left at zero. Operators opt in to limits explicitly through the
/// `PATCH /external-services/{id}/resources` endpoint or by writing the
/// `resources` block into `ServiceConfig::parameters` at create time.
///
/// These map directly onto bollard fields:
/// - `memory_mb`     → `HostConfig.memory`        (bytes)
/// - `memory_swap_mb`→ `HostConfig.memory_swap`   (bytes; ≥ memory)
/// - `nano_cpus`     → `HostConfig.nano_cpus`     (1e9 = 1 full CPU)
/// - `cpu_shares`    → `HostConfig.cpu_shares`    (relative weight, default 1024)
/// - `shm_size_mb`   → `HostConfig.shm_size`      (bytes; default 64 MiB)
///
/// IMPORTANT: enabling hard memory limits causes the kernel OOM killer to
/// terminate the container when the working set exceeds the limit. The
/// container will restart (RestartPolicy::ALWAYS) but in-flight queries
/// fail. Surface this clearly in any UI that lets users set limits.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub struct ServiceResourceLimits {
    /// Hard memory limit in MiB. None = unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<i64>,
    /// Memory + swap limit in MiB. None = unlimited.
    /// MUST be >= memory_mb when both are set; Docker rejects the request otherwise.
    /// Set equal to `memory_mb` to disable swap entirely.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_swap_mb: Option<i64>,
    /// CPU quota in nano-cpus. 1_000_000_000 = 1 full CPU core. None = unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nano_cpus: Option<i64>,
    /// Relative CPU weight (default 1024). Only used when `nano_cpus` is None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_shares: Option<i64>,
    /// Shared memory (/dev/shm) size in MiB. None = Docker default (64 MiB).
    /// Maps to HostConfig.shm_size (bytes). PostgreSQL uses /dev/shm for parallel
    /// query workers and large work_mem; the 64 MiB default causes "could not
    /// resize shared memory segment ... No space left on device" under load.
    /// NOTE: shm_size is fixed at container-create time — Docker's live update
    /// API cannot change it, so changing this value recreates the container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shm_size_mb: Option<i64>,
}

impl ServiceResourceLimits {
    /// True when no limits are set — the container runs unconstrained.
    pub fn is_unlimited(&self) -> bool {
        self.memory_mb.is_none()
            && self.memory_swap_mb.is_none()
            && self.nano_cpus.is_none()
            && self.cpu_shares.is_none()
            && self.shm_size_mb.is_none()
    }

    /// Validate that memory_swap >= memory when both are set, and that no
    /// negative values slipped through.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(mem) = self.memory_mb {
            if mem <= 0 {
                return Err(format!("memory_mb must be > 0, got {}", mem));
            }
        }
        if let Some(swap) = self.memory_swap_mb {
            if swap <= 0 {
                return Err(format!("memory_swap_mb must be > 0, got {}", swap));
            }
            if let Some(mem) = self.memory_mb {
                if swap < mem {
                    return Err(format!(
                        "memory_swap_mb ({}) must be >= memory_mb ({})",
                        swap, mem
                    ));
                }
            }
        }
        if let Some(nc) = self.nano_cpus {
            if nc <= 0 {
                return Err(format!("nano_cpus must be > 0, got {}", nc));
            }
        }
        if let Some(cs) = self.cpu_shares {
            if cs <= 0 {
                return Err(format!("cpu_shares must be > 0, got {}", cs));
            }
        }
        if let Some(shm) = self.shm_size_mb {
            if shm <= 0 {
                return Err(format!("shm_size_mb must be > 0, got {}", shm));
            }
        }
        Ok(())
    }

    /// Extract a `ServiceResourceLimits` block from a service-config parameters JSON.
    ///
    /// Looks for a `resources` object at the top level. Missing or malformed
    /// blocks resolve to `ServiceResourceLimits::default()` (unlimited) so existing
    /// services continue to run unconstrained until an operator opts in.
    pub fn from_parameters(parameters: &serde_json::Value) -> Self {
        parameters
            .get("resources")
            .and_then(|v| serde_json::from_value::<ServiceResourceLimits>(v.clone()).ok())
            .unwrap_or_default()
    }

    /// Apply these limits to a bollard `HostConfig`. Fields with `None`
    /// values are left untouched, preserving Docker defaults.
    pub fn apply_to_host_config(&self, host_config: &mut bollard::models::HostConfig) {
        if let Some(mb) = self.memory_mb {
            host_config.memory = Some(mb.saturating_mul(1024 * 1024));
        }
        if let Some(mb) = self.memory_swap_mb {
            host_config.memory_swap = Some(mb.saturating_mul(1024 * 1024));
        }
        if let Some(nc) = self.nano_cpus {
            host_config.nano_cpus = Some(nc);
        }
        if let Some(cs) = self.cpu_shares {
            host_config.cpu_shares = Some(cs);
        }
        if let Some(mb) = self.shm_size_mb {
            host_config.shm_size = Some(mb.saturating_mul(1024 * 1024));
        }
    }
}

/// Capabilities a service exposes for the generic restore framework.
///
/// Each engine overrides `ExternalService::restore_capabilities` to declare
/// what it supports. The handler layer uses this to validate requests and
/// the UI uses it to conditionally show options (e.g., PITR picker).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RestoreCapabilities {
    /// Restore a backup onto the same running service (destructive).
    pub restore_in_place: bool,
    /// Why `restore_in_place` is false for this service when it is a
    /// limitation of its current setup the operator can act on (an HA
    /// cluster with members on worker nodes), for the console to show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_in_place_unavailable_reason: Option<String>,
    /// Restore a backup into a freshly provisioned service.
    pub restore_to_new_service: bool,
    /// Point-in-time recovery using engine-specific continuous archives
    /// (WAL for Postgres, AOF for Redis, oplog for MongoDB, object versions for S3).
    pub pitr: bool,
    /// Earliest recoverable timestamp, if `pitr` is true. Derived from
    /// engine-specific archive metadata (e.g., `pg_stat_archiver`).
    #[schema(value_type = Option<String>, format = DateTime)]
    pub earliest_pitr_time: Option<chrono::DateTime<chrono::Utc>>,
    /// Latest recoverable timestamp, if `pitr` is true.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub latest_pitr_time: Option<chrono::DateTime<chrono::Utc>>,
}

impl Default for RestoreCapabilities {
    fn default() -> Self {
        Self {
            restore_in_place: true,
            restore_in_place_unavailable_reason: None,
            restore_to_new_service: false,
            pitr: false,
            earliest_pitr_time: None,
            latest_pitr_time: None,
        }
    }
}

/// What the caller wants to do with a backup.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RestoreMode {
    /// Restore onto the existing service, replacing current data.
    InPlace,
    /// Provision a new service and restore the backup into it.
    NewService {
        /// Name for the new service.
        name: String,
        /// Optional parameter overrides (e.g., different port, volume).
        /// Parameters not specified are copied from the source service.
        #[serde(default)]
        parameter_overrides: serde_json::Value,
    },
    /// Point-in-time recovery. Only valid when `RestoreCapabilities::pitr` is true.
    /// May apply in-place or create a new service depending on `target`.
    Pitr {
        /// Whether PITR creates a new service or restores in place.
        to_new_service: bool,
        /// Optional new service name (required when `to_new_service` is true).
        new_service_name: Option<String>,
        /// The recovery target — engine decides which variant it honors.
        target: RecoveryTarget,
    },
}

/// How a physical restore makes the restored data accept the service's
/// configured login.
///
/// A physical backup (a WAL-G base backup) carries its origin server's roles
/// and their passwords. When the orchestrator holds the origin's login it
/// merges it into the restore's config, and the restored data accepts it as
/// is. A backup from a server this one does not know (one found in S3, or one
/// whose origin service is gone) answers only to passwords Temps does not
/// have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RestoredLogin {
    /// The restored roles accept the configured login: the backup is the
    /// target's own, or the origin's login was merged into the config.
    #[default]
    AsConfigured,
    /// Before verifying the restored server, set the configured user's
    /// password inside the restored data (creating the user when the backup
    /// has none by that name). Every other role keeps the password it had.
    SetConfiguredPassword,
}

/// Context passed to restore methods: database handle, S3 clients, and
/// supporting services the orchestrator needs.
///
/// Kept as a struct (not positional args) because the list will grow as
/// more engines plug in (e.g., cluster coordinator, volume driver).
pub struct RestoreContext<'a> {
    pub s3_client: &'a aws_sdk_s3::Client,
    pub s3_credentials: &'a S3Credentials,
    /// S3 source row with DECRYPTED `access_key_id`, `secret_key` and
    /// `session_token` fields. The orchestrator clones the DB row and swaps the
    /// ciphertext out before handing it here, so trait implementations can use
    /// these values directly (passing to mc, env vars, etc.) without calling
    /// `EncryptionService::decrypt_string` again — doing so would fail
    /// because the bytes are no longer ciphertext.
    ///
    /// `session_token` is `None` for every long-lived operator-configured
    /// credential and `Some` only for a temporary (STS-style) one; it is
    /// exactly as sensitive as `secret_key` and must be redacted out of any
    /// external-client output the implementation logs or persists.
    pub s3_source: &'a temps_entities::s3_sources::Model,
    pub backup: &'a temps_entities::backups::Model,
    pub backup_location: &'a str,
    /// The TARGET service — where the restored data will land.
    pub source_service: &'a temps_entities::external_services::Model,
    /// Config to use for the restore. For `restore_to_new_service` this is
    /// the template the new service clones. For `in_place` / PITR this is
    /// the config applied to the running container.
    ///
    /// The orchestrator pre-merges the ORIGIN service's password into this
    /// config (when the origin is known) because restored PGDATA / Redis
    /// AOF / mongo auth files carry source-side credential hashes. Using
    /// the target's credentials against restored data would fail
    /// authentication. When the origin is unknown (orphan), this is
    /// unchanged from the target's config and the caller is warned that
    /// the password is whatever the backup's original credentials were.
    pub source_config: ServiceConfig,
    /// The target's live settings before origin credentials are merged.
    /// Pre-restore SQL probes must authenticate with these settings; restored
    /// data and new managed clones use `source_config` instead.
    pub live_target_config: ServiceConfig,
    pub pool: &'a temps_database::DbConnection,
    /// Cancellation and write-boundary hooks for this restore. Engines poll
    /// [`RestoreGate::is_cancelled`] while they fetch the backup and call
    /// [`RestoreGate::begin_target_writes`] right before their first write to
    /// the target's live data. Callers that cannot cancel pass
    /// [`NoopRestoreGate`].
    pub gate: &'a dyn RestoreGate,
    /// Whether the restore sets the configured login inside the restored
    /// data. Only physical PostgreSQL restores act on it.
    pub restored_login: RestoredLogin,
    /// Networks a container the restore creates on this host must join
    /// before it reads the backup, besides the host's own bridge: set when
    /// the store is on another node and reached over the overlay, as the
    /// control plane's managed containers reach it. `None` when the store
    /// is reachable from the bridge alone.
    pub container_network: Option<std::sync::Arc<dyn RestoreContainerNetwork>>,
}

/// Puts a container a restore uses on this host on the networks it needs to
/// reach the backup's store (ADR 059 overlay), as a managed service's
/// container is once it is created.
///
/// A container on the host's bridge alone resolves the store's overlay name
/// but has no route to another node's overlay subnet. Engines call
/// [`Self::attach`] on every container they create for a restore before
/// starting it, including one rebuilt after the data swap (it starts straight
/// into recovery, which fetches WAL from the store), then
/// [`Self::await_routes`] once it runs, before anything in it reads the store.
/// Routes can only be confirmed once the container runs, so recovery is
/// held at [`RESTORE_STORE_ROUTED_MARKER`] until they are.
#[async_trait]
pub trait RestoreContainerNetwork: Send + Sync {
    /// Attach `container`, created or running. A container already attached
    /// is left as it is.
    async fn attach(&self, container: &str) -> std::result::Result<(), RestoreNetworkError>;

    /// Return once the running `container` routes to the backup's store
    /// over the network, having written [`RESTORE_STORE_ROUTED_MARKER`] in
    /// it.
    async fn await_routes(&self, container: &str) -> std::result::Result<(), RestoreNetworkError>;
}

/// Written in a restore's container by
/// [`RestoreContainerNetwork::await_routes`] once it routes to the backup's
/// store, holding the identity of the network namespace whose routes were
/// confirmed ([`RESTORE_NETNS_IDENTITY`]). A server that starts straight
/// into recovery runs its `restore_command` before the routes can be
/// confirmed; that command waits until this file names its own namespace,
/// so a store not yet reachable is never read as the end of the WAL archive.
/// A container restarted keeps its files but gets a new namespace without
/// the routes, so a marker left from before the restart does not count.
pub const RESTORE_STORE_ROUTED_MARKER: &str = "/tmp/temps-restore-store-routed";

/// Shell printing the network namespace of the process running it (the
/// container's, inside it): `net:[<inode>]`, different after a restart.
pub const RESTORE_NETNS_IDENTITY: &str = "readlink /proc/self/ns/net";

/// The failure of a source behind a [`RestoreNetworkError`].
pub type RestoreNetworkSource = Box<dyn std::error::Error + Send + Sync>;

/// Why a restore's container could not join the network that reaches the
/// backup's store ([`RestoreContainerNetwork`]).
#[derive(Debug, thiserror::Error)]
pub enum RestoreNetworkError {
    #[error("Docker is not available on the control plane")]
    DockerUnavailable,

    #[error("the overlay network '{network}' is not set up on this host: {source}")]
    OverlayNotSetUp {
        network: String,
        #[source]
        source: RestoreNetworkSource,
    },

    #[error(
        "could not attach container '{container}' to the overlay network '{network}': {source}"
    )]
    AttachFailed {
        container: String,
        network: String,
        #[source]
        source: RestoreNetworkSource,
    },

    #[error("could not read the overlay network '{network}': {source}")]
    OverlayUnreadable {
        network: String,
        #[source]
        source: RestoreNetworkSource,
    },

    #[error("the overlay network '{network}' has no gateway")]
    NoGateway { network: String },

    #[error(
        "container '{container}' could not resolve the store '{store_host}' within \
         {waited_secs}s; check that the control plane's overlay is up and reaches the store's \
         node (`temps network status`)"
    )]
    StoreUnresolved {
        container: String,
        store_host: String,
        waited_secs: u64,
    },

    #[error(
        "container '{container}' got no route to the store '{store_host}' ({address}) \
         through the overlay gateway {gateway} within {waited_secs}s; the control plane's \
         overlay route reconciler gives every container on '{network}' a route to each peer, \
         so check that the control plane's overlay is up and reaches the store's node \
         (`temps network status`)"
    )]
    NoRouteToStore {
        container: String,
        store_host: String,
        address: std::net::Ipv4Addr,
        gateway: std::net::Ipv4Addr,
        network: String,
        waited_secs: u64,
    },
    #[error(
        "This Temps runs with local workloads disabled (control-plane profile), so it does not \
         put the restore's container '{container}' on the overlay network; restore into a \
         service on a worker node, or run the control plane with `--profile full`"
    )]
    LocalWorkloadsDisabled { container: String },
    #[error(
        "Container '{container}' routes to the backup's store, but recording that in it \
         ({marker}) failed, so its recovery would not fetch WAL: {source}"
    )]
    RoutedMarkerUnwritten {
        container: String,
        marker: &'static str,
        #[source]
        source: RestoreNetworkSource,
    },
    /// The container stopped serving while the restore waited for its
    /// routes, so every probe in it failed: what failed is the container,
    /// not the network ([`restore_container_state`]).
    #[error(
        "container '{container}' stopped or restarted ({}), so the restore stopped waiting for \
         it; its last log lines:\n{last_logs}",
        restore_container_state::describe_stopped(.status, .exit_code, .restarts)
    )]
    ContainerNotRunning {
        container: String,
        status: String,
        exit_code: Option<i64>,
        restarts: i64,
        last_logs: String,
    },
}

impl RestoreNetworkError {
    /// Whether the failure is the network's: `false` when the restore's
    /// container itself stopped, which no network setting would fix.
    pub fn is_network_failure(&self) -> bool {
        !matches!(self, Self::ContainerNotRunning { .. })
    }
}

/// Returned by [`RestoreGate::begin_target_writes`] when a cancellation won
/// the race against the restore's first write: the engine must remove its
/// scratch data and return without touching the target.
#[derive(Debug, Clone, thiserror::Error)]
#[error("Restore of {target} was cancelled before it wrote to the target")]
pub struct RestoreCancelled {
    /// Name of the service (or container) the restore was writing to.
    pub target: String,
}

/// A cancelled restore staged its backup with a process that could not be
/// confirmed stopped, so it may still be writing into the service's scratch
/// data. The run must keep holding the service until it is confirmed gone.
#[derive(Debug, Clone, thiserror::Error)]
#[error("Restore of {target} was cancelled, but its staged download could not be confirmed stopped: {reason}")]
pub struct StagedRestoreStillRunning {
    /// Name of the service (or container) the restore was staging for.
    pub target: String,
    /// Why the stop could not be confirmed.
    pub reason: String,
}

/// Hooks a restore orchestrator hands to an engine so a restore can be
/// cancelled while it is still only *reading* the backup.
///
/// The orchestrator owns the decision: `begin_target_writes` is the single
/// point after which an in-place restore can no longer be stopped. An engine
/// that honours the gate (see [`ExternalService::defers_target_writes`])
/// must call it exactly once, after the backup is staged and before the
/// first write to the target's data. Engines that do not honour it are gated
/// by the orchestrator before they are called, which is always safe.
#[async_trait]
pub trait RestoreGate: Send + Sync {
    /// Whether a cancellation is pending. Cheap; called between chunks.
    fn is_cancelled(&self) -> bool;

    /// Enter the write phase. `Err` means a cancellation was recorded first.
    async fn begin_target_writes(&self) -> std::result::Result<(), RestoreCancelled>;
}

/// A gate for callers with no cancellation (CLI restores, tests): never
/// cancelled, always allows writes.
pub struct NoopRestoreGate;

#[async_trait]
impl RestoreGate for NoopRestoreGate {
    fn is_cancelled(&self) -> bool {
        false
    }

    async fn begin_target_writes(&self) -> std::result::Result<(), RestoreCancelled> {
        Ok(())
    }
}

/// A restore on a node is gated by its deadline: once the deadline expired
/// it counts as cancelled, so an engine still staging unwinds and is refused
/// the write phase; once it entered the write phase the deadline no longer
/// stops it (see [`temps_service_protocol::TargetWriteBoundary`]).
#[async_trait]
impl RestoreGate for temps_service_protocol::TargetWriteBoundary {
    fn is_cancelled(&self) -> bool {
        self.is_expired()
    }

    async fn begin_target_writes(&self) -> std::result::Result<(), RestoreCancelled> {
        if temps_service_protocol::TargetWriteBoundary::begin_target_writes(self) {
            Ok(())
        } else {
            Err(RestoreCancelled {
                target: self.target().to_string(),
            })
        }
    }
}

/// Outcome of a restore-to-new-service operation.
///
/// The orchestrator uses these to create the new `external_services` row
/// and wire it up to projects/environments as the caller requested.
#[derive(Debug, Clone)]
pub struct NewServiceRestoreResult {
    /// The parameters (docker container id, port, credentials, etc.)
    /// that the new service ended up with. These get persisted into
    /// `external_service_params` by the handler.
    pub parameters: HashMap<String, String>,
    /// The new service's effective connection string.
    pub connection_info: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ServiceParameter {
    pub name: String,
    pub required: bool,
    pub encrypted: bool,
    pub description: String,
    pub default_value: Option<String>,
    pub validation_pattern: Option<String>,
    /// Optional list of valid choices for this parameter
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choices: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogicalResource {
    pub name: String,
    pub resource_type: String,
    pub credentials: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeEnvVar {
    pub name: String,
    pub description: String,
    pub example: String,
    /// Whether this variable contains sensitive data (passwords, keys, tokens)
    pub sensitive: bool,
}

/// Information about an available Docker container that can be imported
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AvailableContainer {
    /// Container ID or name
    pub container_id: String,
    /// Container name
    pub container_name: String,
    /// Docker image name (e.g., "gotempsh/postgres-walg:18-bookworm")
    pub image: String,
    /// Extracted version from image (e.g., "17")
    pub version: String,
    /// Service type this container represents
    pub service_type: ServiceType,
    /// Whether the container is currently running
    pub is_running: bool,
    /// Exposed ports (e.g., [5432] for PostgreSQL, [6379] for Redis)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exposed_ports: Vec<u16>,
}

/// Specification for a cluster member to be created.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterMemberSpec {
    /// Service-type-specific role (e.g., "monitor", "primary", "replica", "arbiter", "sentinel", "node")
    pub role: String,
    /// Target worker node ID. None = local (control plane).
    pub node_id: Option<i32>,
    /// Stable ordinal for this member (0, 1, 2, ...)
    pub ordinal: i32,
    /// WireGuard IP or hostname for inter-member communication
    pub hostname: Option<String>,
}

/// Result from initializing a single cluster member.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterMemberResult {
    pub ordinal: i32,
    pub role: String,
    pub container_id: String,
    pub container_name: String,
    pub port: Option<i32>,
    pub status: String,
}

/// Info about an existing cluster member, used for connection string generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterMemberInfo {
    pub role: String,
    pub hostname: String,
    pub port: i32,
    pub status: String,
}

/// Join database scope components without adding a trailing separator when a
/// project-wide or custom link intentionally has no environment component.
pub fn scoped_resource_name(project_scope: &str, environment_scope: &str) -> String {
    if environment_scope.is_empty() {
        project_scope.to_string()
    } else {
        format!("{project_scope}_{environment_scope}")
    }
}

/// Why a preview reports a variable as pending
/// ([`ExternalService::variables_assigned_at_deploy`]).
pub const ASSIGNED_AT_FIRST_DEPLOY: &str = "Assigned at first deploy: a deployment of this \
     environment is given its own value, which a preview never claims";

#[async_trait]
#[allow(clippy::too_many_arguments)]
pub trait ExternalService: Send + Sync {
    /// Initialize the service with given configuration
    /// Returns a HashMap of inferred parameters that should be stored
    async fn init(&self, config: ServiceConfig) -> Result<HashMap<String, String>>;

    /// Check if the service is healthy
    async fn health_check(&self) -> Result<bool>;

    /// Structured health probe used by the background `ExternalServiceHealthMonitor`.
    ///
    /// Engines should override this to run a **real** check (Postgres `SELECT 1`,
    /// Redis `PING`, MongoDB `ping`, S3 `HeadBucket`, …) against the
    /// credentials in `service_config`. The default implementation returns
    /// `Down` with a clear message so any engine that forgets to implement
    /// this is visibly broken rather than silently green.
    ///
    /// Implementations MUST:
    /// - Apply their own timeout (≤ 5s total is recommended).
    /// - Never return secret material in `error_message`.
    async fn health_probe(&self, _service_config: ServiceConfig) -> Result<HealthProbeResult> {
        Ok(HealthProbeResult::down(
            "health_probe not implemented for this service type",
        ))
    }

    /// Restart the service container so that a freshly stored `metrics_ingest_key`
    /// in the config takes effect as OTLP env vars.
    ///
    /// The key is read from `service_config` — callers must persist it first.
    /// Default is a no-op; only OTLP-push engines (RustFS) override this.
    async fn apply_ingest_key(&self, _service_config: ServiceConfig) -> Result<()> {
        Ok(())
    }

    /// Force this service's container to be recreated so a CMD-level config
    /// change (e.g. `shared_preload_libraries`) takes effect.
    ///
    /// Unlike a plain `start()` on a fresh, unhydrated instance, callers here
    /// pass `service_config` explicitly so the engine can populate its
    /// in-memory config before recreating — a freshly-constructed instance
    /// (as returned by `ExternalServiceManager::create_service_instance_for_parameter_value`)
    /// has no config until `init()`/this method hydrates it, and the normal
    /// reconcile-on-start drift check needs that config to build the new
    /// container once a recreate is warranted.
    ///
    /// Default is a no-op; only engines with CMD-baked config that can drift
    /// post-creation (currently Postgres, for `shared_preload_libraries`)
    /// override this.
    async fn force_recreate(&self, _service_config: ServiceConfig) -> Result<()> {
        Ok(())
    }

    /// Enable continuous WAL/log-shipping archiving into `walg_prefix` after
    /// a successful base backup, so a subsequent restore isn't limited to
    /// exactly the backup's snapshot moment.
    ///
    /// Without this, `wal-g backup-push` alone produces a base backup whose
    /// `backup_label` references a stop LSN/checkpoint that no WAL segment
    /// ever gets archived for — restore then fails at Postgres startup with
    /// "could not locate required checkpoint record", because
    /// `wal-g wal-fetch` has nothing to fetch. Callers should treat failure
    /// here as non-fatal to the backup itself (log and continue): the base
    /// backup already succeeded, only continuous archiving is missing.
    ///
    /// Default is a no-op; only Postgres (WAL-G) overrides it.
    async fn enable_continuous_archiving(
        &self,
        _service_config: ServiceConfig,
        _s3_credentials: &S3Credentials,
        _walg_prefix: &str,
    ) -> Result<()> {
        Ok(())
    }

    /// This engine's support for importing data from an external database
    /// (see [`crate::data_import`]). `None` — the default — means the engine
    /// cannot receive imports; the console then says so instead of hiding
    /// the feature. Engines opt in by implementing
    /// [`crate::data_import::DataImportEngine`] and returning `Some(self)`.
    fn data_import(&self) -> Option<&dyn crate::data_import::DataImportEngine> {
        None
    }

    /// Get service type
    fn get_type(&self) -> ServiceType;

    /// Get service name
    fn get_name(&self) -> String;

    /// Get connection string or endpoint
    fn get_connection_info(&self) -> Result<String>;

    /// Cleanup/shutdown the service
    async fn cleanup(&self) -> Result<()>;

    /// Get parameter schema as JSON Schema
    /// Services must implement this to provide their configuration schema
    fn get_parameter_schema(&self) -> Option<serde_json::Value>;

    /// Start the service
    async fn start(&self) -> Result<()>;

    /// Start the service with its stored configuration loaded first, so the
    /// start-time reconciliation of changed environment overrides knows the
    /// desired specification. A freshly constructed instance (what the
    /// manager builds for every start) has none until this or `init` loads
    /// it, and `init` may create or replace the container.
    ///
    /// Loading must have no side effects: no container is created, stopped
    /// or removed, nothing is generated and no port is probed. Engines that
    /// reconcile overrides on start override this; the default starts as is.
    async fn start_with_config(&self, _service_config: ServiceConfig) -> Result<()> {
        self.start().await
    }

    /// Stop the service
    async fn stop(&self) -> Result<()>;

    /// Remove the service and its data completely
    async fn remove(&self) -> Result<()>;

    /// Whether `init` runs the service in the container a `container_name`
    /// parameter names, without creating one, and addresses it by that name
    /// (its connection host included). A worker adopts a container an
    /// earlier release created under the service's bare name this way; an
    /// engine that only knows its own container name would create a second,
    /// empty one beside it, so adoption is refused for it (#2555 review).
    fn addresses_recorded_container(&self) -> bool {
        false
    }

    /// Storage an engine without a [`Self::recreate_plan`] gives a container
    /// created now from `service_config`: where its data lives and the
    /// volumes mounted there. An edit that recreates its container checks
    /// the existing one keeps its data there before anything is saved or
    /// stopped (#2555 review). `None`: the engine creates no data volume.
    fn unguarded_storage(
        &self,
        _service_config: &ServiceConfig,
    ) -> Option<recreate_guard::ReplacementStorage> {
        None
    }

    /// The engine and storage a container created now from `service_config`
    /// would use, so a caller that has to replace this service's container
    /// can do it through [`recreate_guard`]. `None` means the engine cannot
    /// be replaced by a generic caller, which must then refuse.
    fn recreate_plan(
        &self,
        _service_config: &ServiceConfig,
    ) -> Option<(
        recreate_guard::ManagedEngine,
        recreate_guard::ReplacementStorage,
    )> {
        None
    }

    /// Check `service_config` the way `init` parses it (its image against
    /// the engine's image policy, its required fields), without Docker. An
    /// update calls it before it saves, stops or pulls anything, so an image
    /// the engine would refuse is a 400 and never reaches the host. The
    /// default accepts everything.
    fn validate_config(&self, _service_config: &ServiceConfig) -> Result<()> {
        Ok(())
    }

    /// The image reference this engine creates its container from when the
    /// service asks for `requested`. The same reference by default; an engine
    /// that rewrites references (MinIO's former Docker Hub defaults) returns
    /// the one its container then reports, so a check that the container runs
    /// the requested image compares like with like.
    fn effective_image(&self, requested: &str) -> String {
        requested.to_string()
    }

    /// Other names a host may hold `image` under (an
    /// [`Self::effective_image`]), which the engine uses instead of `image`
    /// when it cannot be pulled and is not present itself: MinIO retags a
    /// local copy pulled under its former Docker Hub spelling. A check that
    /// the engine can create its container from `image` accepts a host that
    /// holds one of these. None by default.
    fn local_image_fallbacks(&self, _image: &str) -> Vec<String> {
        Vec::new()
    }

    /// Docker container and volume names this service owns, derived from its
    /// name. `None` when the engine does not report them, which callers must
    /// treat as "unknown" and never as "nothing exists".
    fn docker_resource_names(&self) -> Option<DockerResourceNames> {
        None
    }

    /// Startup readiness gate (see [`crate::readiness`]). Engines whose
    /// container accepts connections before it can serve a real request
    /// return a target here, and the manager keeps the service `starting`
    /// until the target reports a usable answer. `None` (the default) marks
    /// the service `running` as soon as its container starts.
    fn readiness_target(
        &self,
        _service_config: &ServiceConfig,
    ) -> Option<Box<dyn crate::readiness::ReadinessTarget>> {
        None
    }

    fn get_environment_variables(
        &self,
        parameters: &HashMap<String, String>,
    ) -> Result<HashMap<String, String>>;

    fn get_docker_environment_variables(
        &self,
        parameters: &HashMap<String, String>,
    ) -> Result<HashMap<String, String>>;

    /// Provision a logical resource (like a database or schema) for a specific project and environment
    async fn provision_resource(
        &self,
        _service_config: ServiceConfig,
        project_id: &str,
        environment: &str,
    ) -> Result<LogicalResource> {
        Ok(LogicalResource {
            name: format!("{}_{}", project_id, environment),
            resource_type: "default".to_string(),
            credentials: HashMap::new(),
        })
    }

    /// Deprovision a logical resource
    async fn deprovision_resource(&self, _project_id: &str, _environment: &str) -> Result<()> {
        Ok(())
    }

    /// Get definitions of environment variables that will be available at runtime
    fn get_runtime_env_definitions(&self) -> Vec<RuntimeEnvVar> {
        Vec::new()
    }

    /// Get actual runtime environment variables for a specific project/environment
    async fn get_runtime_env_vars(
        &self,
        _config: ServiceConfig,
        _project_id: &str,
        _environment: &str,
    ) -> Result<HashMap<String, String>> {
        Ok(HashMap::new())
    }

    /// Side-effect-free variant of [`Self::get_runtime_env_vars`] for the UI
    /// preview path. Same `<project>_<env>` convention, but must not
    /// provision databases, buckets, or other external resources — the user
    /// is just looking at what their deployment *would* receive.
    ///
    /// It is called on an engine that was never `init`ed, with the stored
    /// configuration in `config`: a preview is configuration only, so
    /// nothing creates, starts or replaces a container for it (#2555
    /// review). An engine that must read the running service for it says so
    /// in [`Self::preview_reads_the_service`].
    ///
    /// Default delegates to `get_runtime_env_vars`. Services with
    /// provisioning side effects (Postgres `CREATE DATABASE`, S3 bucket
    /// create, etc.) override this to skip the side effect while still
    /// returning per-tenant values.
    async fn preview_runtime_env_vars(
        &self,
        config: ServiceConfig,
        project_id: &str,
        environment: &str,
    ) -> Result<HashMap<String, String>> {
        self.get_runtime_env_vars(config, project_id, environment)
            .await
    }
    /// Whether [`Self::preview_runtime_env_vars`] connects to the running
    /// service with its credentials (Redis reads which database a project
    /// was given). The caller then confirms the endpoint first and refuses
    /// the preview of a service that is not running where it is stored.
    fn preview_reads_the_service(&self) -> bool {
        false
    }

    /// The runtime variables whose value a deployment is given when it is
    /// first provisioned (Redis's logical database, and the URL that names
    /// it). [`Self::preview_runtime_env_vars`] leaves out the ones not
    /// assigned yet instead of returning a value no client can use, and the
    /// caller reports them as pending ([`ASSIGNED_AT_FIRST_DEPLOY`]).
    fn variables_assigned_at_deploy(&self) -> &'static [&'static str] {
        &[]
    }

    fn get_local_address(&self, service_config: ServiceConfig) -> Result<String>;

    /// Get the effective host and port for connecting to this service
    /// In Docker mode, returns (container_name, internal_port)
    /// In Baremetal mode, returns (localhost, exposed_port)
    fn get_effective_address(&self, service_config: ServiceConfig) -> Result<(String, String)>;

    /// Get the Docker container name for this service.
    /// Used by cross-node env var rewriting to match container names in connection strings.
    fn get_docker_container_name(&self) -> String;

    /// Get the internal port used inside the Docker container (e.g., "5432" for Postgres).
    /// Used by cross-node env var rewriting alongside `get_docker_container_name`.
    fn get_docker_internal_port(&self) -> String;

    /// Every port inside the container the control plane sends this
    /// service's credentials to, each with the parameter that stores the
    /// host port it is published on: the engine's own port by default, and
    /// an admin API too where one is called with a credential (Garage).
    /// [`verified_endpoint`] checks all of them before any is connected to.
    fn credentialed_ports(&self) -> Vec<(String, &'static str)> {
        vec![(self.get_docker_internal_port(), "port")]
    }

    /// Every port inside the container the engine publishes on the host,
    /// each with the parameter that stores its host port: the credentialed
    /// ones ([`Self::credentialed_ports`]) and any other (RustFS's console).
    /// What the container must be bound to for its stored configuration to
    /// be applied (#2555 review).
    fn published_ports(&self) -> Vec<(String, &'static str)> {
        self.credentialed_ports()
    }

    /// Backup the service data to an S3 location
    /// s3_client: Pre-built S3 client with decrypted credentials (for services that upload via AWS SDK)
    /// s3_credentials: Decrypted S3 credentials (for services that use WAL-G / external tools)
    /// s3_source: The S3 source configuration to use for backup
    /// subpath: The subpath within the S3 bucket where the backup should be stored
    async fn backup_to_s3(
        &self,
        _s3_client: &aws_sdk_s3::Client,
        _s3_credentials: &S3Credentials,
        _backup: temps_entities::backups::Model,
        _s3_source: &temps_entities::s3_sources::Model,
        _subpath: &str,
        _subpath_root: &str,
        _pool: &temps_database::DbConnection,
        _external_service: &temps_entities::external_services::Model,
        _service_config: ServiceConfig,
    ) -> Result<BackupOutcome> {
        Err(EngineError::unsupported(
            self.get_name(),
            self.get_type(),
            "Backup",
        ))
    }

    /// Restore the service data from an S3 backup
    async fn restore_from_s3(
        &self,
        _s3_client: &aws_sdk_s3::Client,
        _s3_credentials: &S3Credentials,
        _backup_location: &str,
        _s3_source: &temps_entities::s3_sources::Model,
        _service_config: ServiceConfig,
    ) -> Result<()> {
        Err(EngineError::unsupported(
            self.get_name(),
            self.get_type(),
            "Restore",
        ))
    }

    /// Whether `restore_in_place` (and an in-place `restore_pitr`) for a
    /// backup at `backup_location` stages the backup first and calls
    /// [`RestoreGate::begin_target_writes`] before writing to the target.
    ///
    /// Returning `true` lets an in-place restore be cancelled while the
    /// backup downloads. The default is `false`: the orchestrator then closes
    /// the gate itself before calling the engine, exactly as before.
    fn defers_target_writes(&self, _backup_location: &str) -> bool {
        false
    }

    /// Stop any restore download this service staged and is still running,
    /// and confirm it has exited.
    ///
    /// An engine that stages a backup with a process detached from the
    /// orchestrator (PostgreSQL's WAL-G `backup-fetch`) must make sure it is
    /// gone before a cancelled or abandoned run releases the service: a
    /// fetch that keeps writing into the shared scratch directory would mix
    /// with the next restore's files. `Ok` means nothing is running any more;
    /// an error means that could not be confirmed. Engines that stage
    /// in-process have nothing to stop.
    async fn stop_staged_restore(&self) -> Result<()> {
        Ok(())
    }

    /// Restore into the existing service with access to the selected backup row.
    /// Engines that need backup-specific metadata (for example WAL-G user data)
    /// override this method; the default preserves the legacy restore path.
    async fn restore_in_place(&self, ctx: RestoreContext<'_>) -> Result<()> {
        self.restore_from_s3(
            ctx.s3_client,
            ctx.s3_credentials,
            ctx.backup_location,
            ctx.s3_source,
            ctx.source_config,
        )
        .await
    }

    // -----------------------------------------------------------------------
    // Generic restore framework (Phase 1 of restore/PITR project).
    // Engines override `restore_capabilities` to declare what they support
    // and implement the matching method(s). Callers MUST consult
    // `restore_capabilities()` before invoking these methods — the default
    // impls return "not supported" so unimplemented paths fail fast.
    // -----------------------------------------------------------------------

    /// Declare what restore modes this service supports.
    ///
    /// The default preserves current behavior: in-place restore works for any
    /// service that implements `restore_from_s3`, and nothing else is claimed.
    /// Engines that can provision fresh services from a backup should override
    /// to set `restore_to_new_service = true`. Only Postgres should set
    /// `pitr = true` initially (after WAL archiving is hardened).
    async fn restore_capabilities(
        &self,
        _service_config: ServiceConfig,
    ) -> Result<RestoreCapabilities> {
        Ok(RestoreCapabilities::default())
    }

    /// Provision a new service and restore the given backup into it.
    ///
    /// Implementations should:
    /// 1. Create a fresh container/bucket/volume sized for the backup.
    /// 2. Stream or download the backup into the new storage.
    /// 3. Start the service and verify health.
    /// 4. Return the parameters the orchestrator should persist.
    ///
    /// The new service's `external_services` row is created by the handler
    /// layer after this returns — implementations should not insert rows.
    async fn restore_to_new_service(
        &self,
        _ctx: RestoreContext<'_>,
        _new_service_name: String,
        _parameter_overrides: serde_json::Value,
    ) -> Result<NewServiceRestoreResult> {
        Err(EngineError::unsupported(
            self.get_name(),
            self.get_type(),
            "Restore to a new service",
        ))
    }

    /// Perform a point-in-time recovery.
    ///
    /// Only called when `restore_capabilities().pitr == true`. If
    /// `to_new_service` is true the implementation should behave like
    /// `restore_to_new_service` but apply the recovery target before
    /// promoting; otherwise it restores in-place.
    async fn restore_pitr(
        &self,
        _ctx: RestoreContext<'_>,
        _target: RecoveryTarget,
        _to_new_service: bool,
        _new_service_name: Option<String>,
    ) -> Result<Option<NewServiceRestoreResult>> {
        Err(EngineError::unsupported(
            self.get_name(),
            self.get_type(),
            "Point-in-time restore",
        ))
    }

    /// Whether [`Self::upgrade`] is implemented. An engine that answers
    /// `false` applies a new image by recreating its container from `init`
    /// instead, so an image edit is never routed to an upgrade it refuses
    /// (#2555 review).
    fn supports_upgrade(&self) -> bool {
        false
    }

    /// Upgrade the service to a new version/image with data migration
    /// This method handles version-specific upgrade logic (e.g., pg_upgrade for PostgreSQL)
    ///
    /// # Arguments
    /// * `old_config` - Configuration of the current running service
    /// * `new_config` - Configuration with the new version/image
    ///
    /// # Returns
    /// * `Ok(())` if upgrade successful
    /// * `Err(...)` if upgrade failed or not supported
    async fn upgrade(&self, _old_config: ServiceConfig, _new_config: ServiceConfig) -> Result<()> {
        Err(EngineError::unsupported(
            self.get_name(),
            self.get_type(),
            "Upgrade",
        ))
    }

    /// Get the default/recommended Docker image and version for this service
    /// Returns (image_name, version) tuple
    fn get_default_docker_image(&self) -> (String, String) {
        ("".to_string(), "latest".to_string())
    }

    /// Get the currently running Docker image and version for this service
    /// Returns (image_name, version) tuple
    async fn get_current_docker_image(&self) -> Result<(String, String)> {
        Err(EngineError::unsupported(
            self.get_name(),
            self.get_type(),
            "Getting the current Docker image",
        ))
    }

    /// Get the default/recommended version for this service
    fn get_default_version(&self) -> String {
        "latest".to_string()
    }

    /// Get the currently running version for this service
    async fn get_current_version(&self) -> Result<String> {
        Err(EngineError::unsupported(
            self.get_name(),
            self.get_type(),
            "Getting the current version",
        ))
    }

    // -----------------------------------------------------------------------
    // Cluster lifecycle methods (opt-in for service types that support clustering)
    // -----------------------------------------------------------------------

    /// Whether this service type supports cluster topology.
    fn supports_cluster(&self) -> bool {
        false
    }

    /// Valid roles for this service type in cluster mode.
    /// Used for validation when creating or modifying cluster members.
    fn valid_cluster_roles(&self) -> Vec<&'static str> {
        Vec::new()
    }

    /// Initialize a cluster with the given member specifications.
    /// Members must be created in the returned order (monitor first, then primary, then replicas).
    ///
    /// Returns a Vec of `ClusterMemberResult` with container details for each member.
    async fn init_cluster(
        &self,
        _config: ServiceConfig,
        _members: Vec<ClusterMemberSpec>,
    ) -> Result<Vec<ClusterMemberResult>> {
        Err(EngineError::unsupported(
            self.get_name(),
            self.get_type(),
            "Cluster mode",
        ))
    }

    /// Build the connection string for a cluster, given all member addresses.
    /// E.g., multi-host libpq for Postgres, replica set URI for MongoDB.
    fn cluster_connection_string(
        &self,
        _members: &[ClusterMemberInfo],
        _config: &ServiceConfig,
    ) -> Result<String> {
        Err(EngineError::unsupported(
            self.get_name(),
            self.get_type(),
            "Cluster connection string",
        ))
    }

    /// Get the Docker image to use for cluster members (may differ from standalone).
    fn get_cluster_docker_image(&self) -> (String, String) {
        self.get_default_docker_image()
    }

    /// Import an existing running Docker container as a managed service
    /// User provides container ID and necessary credentials/configuration
    ///
    /// # Arguments
    /// * `container_id` - Docker container ID or name of the running service
    /// * `service_name` - Name to register the service as in Temps
    /// * `credentials` - User-provided credentials (username, password, etc)
    /// * `additional_config` - Any additional configuration needed (ports, paths, etc)
    ///
    /// # Returns
    /// * Returns registered ServiceConfig with managed parameters
    async fn import_from_container(
        &self,
        _container_id: String,
        _service_name: String,
        _credentials: HashMap<String, String>,
        _additional_config: serde_json::Value,
    ) -> Result<ServiceConfig> {
        Err(EngineError::unsupported(
            self.get_name(),
            self.get_type(),
            "Import",
        ))
    }
}

#[cfg(test)]
mod resource_limits_tests {
    use super::*;

    #[test]
    fn scoped_database_names_omit_empty_environment_separator() {
        assert_eq!(
            scoped_resource_name("storefront", "production"),
            "storefront_production"
        );
        assert_eq!(scoped_resource_name("storefront", ""), "storefront");
        assert_eq!(scoped_resource_name("shared_catalog", ""), "shared_catalog");
    }

    #[test]
    fn default_is_unlimited() {
        let limits = ServiceResourceLimits::default();
        assert!(limits.is_unlimited());
    }

    #[test]
    fn validate_rejects_zero_and_negative_values() {
        // memory must be > 0
        assert!(ServiceResourceLimits {
            memory_mb: Some(0),
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(ServiceResourceLimits {
            memory_mb: Some(-1),
            ..Default::default()
        }
        .validate()
        .is_err());

        // swap < memory is rejected (Docker would refuse the request anyway)
        assert!(ServiceResourceLimits {
            memory_mb: Some(512),
            memory_swap_mb: Some(256),
            ..Default::default()
        }
        .validate()
        .is_err());

        // swap == memory is fine — that disables swap
        assert!(ServiceResourceLimits {
            memory_mb: Some(512),
            memory_swap_mb: Some(512),
            ..Default::default()
        }
        .validate()
        .is_ok());

        // shm_size_mb must be > 0
        assert!(ServiceResourceLimits {
            shm_size_mb: Some(0),
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(ServiceResourceLimits {
            shm_size_mb: Some(256),
            ..Default::default()
        }
        .validate()
        .is_ok());
    }

    #[test]
    fn from_parameters_reads_resources_block() {
        let params = serde_json::json!({
            "port": "5432",
            "resources": {
                "memory_mb": 1024,
                "nano_cpus": 1_000_000_000_i64
            }
        });
        let limits = ServiceResourceLimits::from_parameters(&params);
        assert_eq!(limits.memory_mb, Some(1024));
        assert_eq!(limits.nano_cpus, Some(1_000_000_000));
        assert_eq!(limits.cpu_shares, None);
        assert_eq!(limits.memory_swap_mb, None);
        assert_eq!(limits.shm_size_mb, None);
    }

    #[test]
    fn from_parameters_missing_block_is_unlimited() {
        let params = serde_json::json!({ "port": "5432" });
        let limits = ServiceResourceLimits::from_parameters(&params);
        assert!(limits.is_unlimited());
    }

    #[test]
    fn apply_to_host_config_only_sets_some_fields() {
        let limits = ServiceResourceLimits {
            memory_mb: Some(512),
            nano_cpus: Some(500_000_000),
            ..Default::default()
        };
        let mut hc = bollard::models::HostConfig::default();
        limits.apply_to_host_config(&mut hc);
        // 512 MiB = 536870912 bytes
        assert_eq!(hc.memory, Some(536_870_912));
        assert_eq!(hc.nano_cpus, Some(500_000_000));
        // Untouched fields stay None — Docker default = unlimited.
        assert_eq!(hc.memory_swap, None);
        assert_eq!(hc.cpu_shares, None);
        assert_eq!(hc.shm_size, None);
    }

    #[test]
    fn apply_to_host_config_sets_shm() {
        let limits = ServiceResourceLimits {
            shm_size_mb: Some(256),
            ..Default::default()
        };
        let mut hc = bollard::models::HostConfig::default();
        limits.apply_to_host_config(&mut hc);
        // 256 MiB = 268435456 bytes
        assert_eq!(hc.shm_size, Some(256 * 1024 * 1024));
    }

    #[test]
    fn apply_to_host_config_unlimited_leaves_host_config_untouched() {
        let limits = ServiceResourceLimits::default();
        let mut hc = bollard::models::HostConfig {
            cpu_shares: Some(1024), // pretend something else set this
            ..Default::default()
        };
        limits.apply_to_host_config(&mut hc);
        // None values must not overwrite — preserves whatever the engine set.
        assert_eq!(hc.cpu_shares, Some(1024));
        assert_eq!(hc.memory, None);
    }
}

#[cfg(test)]
mod temporary_credential_tests {
    use super::*;

    fn long_lived() -> S3Credentials {
        S3Credentials {
            access_key_id: "AKIAOPERATOR".to_string(),
            secret_key: "operator-secret".to_string(),
            session_token: None,
            region: "us-east-1".to_string(),
            endpoint: Some("https://s3.example.test".to_string()),
            bucket_name: "backups".to_string(),
            bucket_path: "tenant".to_string(),
            force_path_style: true,
        }
    }

    /// The guarantee for every source an operator configured themselves:
    /// no `AWS_SESSION_TOKEN` is added to the container environment at all.
    /// An *empty* one would be worse than none — the AWS SDKs sign it and the
    /// provider rejects the request.
    #[test]
    fn a_long_lived_credential_contributes_no_session_token_env() {
        assert_eq!(long_lived().session_token_env(), None);
        assert_eq!(aws_session_token_env(None), None);
        assert_eq!(aws_session_token_env(Some("")), None);
    }

    #[test]
    fn a_temporary_credential_contributes_an_aws_session_token_env() {
        let credentials = S3Credentials {
            session_token: Some("sts-session-token".to_string()),
            ..long_lived()
        };

        assert_eq!(
            credentials.session_token_env().as_deref(),
            Some("AWS_SESSION_TOKEN=sts-session-token")
        );
    }

    /// Mirrors how every engine builds its environment: extend with the
    /// helper, then assert the variable is present or absent accordingly.
    #[test]
    fn extending_an_env_vector_is_a_no_op_without_a_session_token() {
        let mut env = vec![
            "AWS_ACCESS_KEY_ID=AKIAOPERATOR".to_string(),
            "AWS_SECRET_ACCESS_KEY=operator-secret".to_string(),
        ];
        let before = env.clone();
        env.extend(long_lived().session_token_env());
        assert_eq!(env, before);
        assert!(!env
            .iter()
            .any(|entry| entry.starts_with("AWS_SESSION_TOKEN")));

        let temporary = S3Credentials {
            session_token: Some("sts-session-token".to_string()),
            ..long_lived()
        };
        env.extend(temporary.session_token_env());
        assert!(env
            .iter()
            .any(|entry| entry == "AWS_SESSION_TOKEN=sts-session-token"));
    }

    #[test]
    fn mc_host_credential_omits_the_token_field_for_a_long_lived_credential() {
        assert_eq!(mc_host_credential("key", "secret", None), "key:secret");
        assert_eq!(mc_host_credential("key", "secret", Some("")), "key:secret");
    }

    #[test]
    fn mc_host_credential_appends_the_token_as_a_third_field() {
        assert_eq!(
            mc_host_credential("key", "secret", Some("token")),
            "key:secret:token"
        );
    }

    /// The no-regression guarantee for every source an operator ever typed in:
    /// percent-encoding must be a byte-for-byte no-op on the alphabets real
    /// access keys and secret keys are drawn from.
    #[test]
    fn mc_host_credential_is_byte_identical_for_a_long_lived_credential() {
        for (access_key, secret_key) in [
            (
                "AKIAIOSFODNN7EXAMPLE",
                "wJalrXUtnFEMIK7MDENGbPxRfiCYEXAMPLEKEY",
            ),
            ("minioadmin", "minioadmin"),
            ("temps-dev", "a-b_c.d~e"),
            ("0123456789", "+=,!*()'$&;"),
        ] {
            assert_eq!(
                mc_host_credential(access_key, secret_key, None),
                format!("{access_key}:{secret_key}"),
                "encoding must not alter a credential that needs no escaping"
            );
        }
    }

    /// A secret key containing `/` (AWS's own example key does) used to splice
    /// a path separator into the URL authority, which ends it — mc reported a
    /// URL parse error rather than anything about credentials.
    #[test]
    fn mc_host_credential_escapes_a_slash_in_the_secret_key() {
        assert_eq!(
            mc_host_credential("AKIAEXAMPLE", "wJalrXUtnFEMI/K7MDENG/bPxRfiCY", None),
            "AKIAEXAMPLE:wJalrXUtnFEMI%2FK7MDENG%2FbPxRfiCY"
        );
    }

    /// STS session tokens are long base64 blobs: `/` must be escaped so the
    /// authority survives, `+` must NOT be (it is a valid userinfo sub-delim
    /// and is not decoded as a space outside a query string), and `:` must be
    /// escaped so it cannot be mistaken for a fourth credential field.
    #[test]
    fn mc_host_credential_escapes_a_session_token_with_url_significant_characters() {
        let token = "FwoGZXIvYXdzE//aB+c:d%e";

        let credential = mc_host_credential("key", "secret", Some(token));

        assert_eq!(credential, "key:secret:FwoGZXIvYXdzE%2F%2FaB+c%3Ad%25e");
        // Exactly two field separators survive, so mc still sees
        // access key / secret key / session token and nothing else.
        assert_eq!(credential.matches(':').count(), 2);
        assert!(!credential.contains('/'), "a raw / would end the authority");
        assert!(!credential.contains('@'));

        // And it still parses as a URL authority, which is the whole point.
        let url = format!("https://{credential}@s3.example.test");
        let (userinfo, host) = url
            .trim_start_matches("https://")
            .rsplit_once('@')
            .expect("userinfo is separated from the host");
        assert_eq!(host, "s3.example.test");
        assert_eq!(userinfo, credential);
    }

    #[test]
    fn sensitive_values_redacts_every_credential_field_including_the_token() {
        let sensitive = SensitiveValues::new()
            .credential("live-key", "live-secret", None)
            .credential("bkp-key", "bkp-secret", Some("sts-session-token"));

        let redacted = sensitive.redact(
            "mc: <ERROR> Unable to initialize \
             https://bkp-key:bkp-secret:sts-session-token@s3.example.test \
             (live alias live-key/live-secret)",
        );

        assert!(!redacted.contains("bkp-secret"));
        assert!(!redacted.contains("sts-session-token"));
        assert!(!redacted.contains("live-secret"));
        assert!(!redacted.contains("bkp-key"));
        assert!(!redacted.contains("live-key"));
    }

    /// mc echoes back the URL it was handed, so the *encoded* spelling is what
    /// actually shows up in stderr for a token containing `/`.
    #[test]
    fn sensitive_values_redacts_the_percent_encoded_spelling_of_a_token() {
        let token = "FwoGZXIvYXdzE//aB";
        let sensitive = SensitiveValues::new().credential("key", "secret", Some(token));

        let stderr = format!(
            "mc: <ERROR> Unable to initialize https://{}@s3.example.test",
            mc_host_credential("key", "secret", Some(token))
        );
        let redacted = sensitive.redact(&stderr);

        assert!(!redacted.contains("FwoGZXIvYXdzE"));
        assert!(!redacted.contains("%2F%2FaB"));
        assert_eq!(
            redacted,
            "mc: <ERROR> Unable to initialize https://***:***:***@s3.example.test"
        );
    }

    /// A `Some("")` token must never turn the whole message into `***`.
    #[test]
    fn sensitive_values_ignores_an_empty_credential_field() {
        let sensitive = SensitiveValues::new().credential("key", "secret", Some(""));

        assert_eq!(
            sensitive.redact("connection refused"),
            "connection refused",
            "an empty needle matches everywhere and must be skipped"
        );
    }

    #[test]
    fn sensitive_values_can_be_built_from_s3_credentials() {
        let credentials = S3Credentials {
            session_token: Some("sts-session-token".to_string()),
            ..long_lived()
        };

        let redacted = SensitiveValues::new()
            .s3_credentials(&credentials)
            .redact("AKIAOPERATOR / operator-secret / sts-session-token");

        assert_eq!(redacted, "*** / *** / ***");
    }

    #[test]
    fn debug_output_redacts_the_secret_key_and_the_session_token() {
        let credentials = S3Credentials {
            session_token: Some("sts-session-token".to_string()),
            ..long_lived()
        };

        let rendered = format!("{credentials:?}");
        assert!(!rendered.contains("operator-secret"));
        assert!(!rendered.contains("sts-session-token"));
        assert!(rendered.contains("AKIAOPERATOR"));
    }
}
