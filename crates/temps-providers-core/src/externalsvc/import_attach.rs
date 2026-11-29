// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reaching a container the operator imports as a managed service.
//!
//! An import names a running container and the port the operator connects to
//! it on, which is the port it publishes on the host. A control plane on the
//! host verifies the credentials at `localhost:<that port>`. A containerized
//! control plane cannot: its loopback is its own. It reaches the container by
//! name on the Temps network, at the port the engine listens on inside it, so
//! the container has to join that network before the credentials are checked.
//!
//! [`verify_imported_container`] does both in the order the environment
//! needs, and takes the container off the network again when it joined it
//! only for a verification that failed. The stored parameters keep the
//! published port, as for a service Temps created; [`super::dial`] maps them
//! the same way.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use bollard::models::{NetworkConnectRequest, NetworkDisconnectRequest, PortMap};
use bollard::Docker;
use temps_core::ExecutionEnvironment;
use tokio::sync::OwnedMutexGuard;
use tracing::{debug, info, warn};

use super::error::{EngineError, Result};

/// The port the engine listens on inside an imported container, given the
/// port the operator entered, or `None` when the entered port is not one the
/// container publishes, nor one it exposes without publishing.
///
/// The entered port is usually one the container publishes; then it is the
/// container port bound to it. A container on the Temps network may publish
/// nothing, and the operator enters the port it listens on: that is a port the
/// container exposes and publishes on no host port. A container port that
/// *is* published does not count when entered as such: the entered port is
/// stored as the service's host port, and the host reaches that container
/// port at the port it is published on instead.
pub fn imported_internal_port(ports: Option<&PortMap>, entered_port: &str) -> Option<String> {
    let entered = entered_port.trim();
    let ports = ports?;
    let container_port = |key: &str| -> Option<String> {
        let (port, protocol) = key.split_once('/').unwrap_or((key, "tcp"));
        (protocol == "tcp").then(|| port.to_string())
    };

    // Only bindings the stored `localhost:<entered>` endpoint reaches: two
    // host addresses can publish the same host port for different container
    // ports, and one on another address is not the one the service uses.
    let mut published: Vec<String> = ports
        .iter()
        .filter(|(_, bindings)| {
            bindings.iter().flatten().any(|binding| {
                binding.host_port.as_deref().map(str::trim) == Some(entered)
                    && reachable_at_localhost(binding.host_ip.as_deref())
            })
        })
        .filter_map(|(key, _)| container_port(key))
        .collect();
    // A host port is bound to one container port; sort so the answer does not
    // depend on map order if a malformed inspect ever lists two.
    published.sort();
    if let Some(port) = published.into_iter().next() {
        return Some(port);
    }

    ports
        .iter()
        .filter(|(_, bindings)| !has_host_port(bindings.as_deref()))
        .filter_map(|(key, _)| container_port(key))
        .any(|port| port == entered)
        .then(|| entered.to_string())
}

/// Whether a port published on `host_ip` answers at `localhost`: on every
/// address (none, `0.0.0.0`, `::`) or on the loopback `localhost` names.
fn reachable_at_localhost(host_ip: Option<&str>) -> bool {
    matches!(
        host_ip.map(str::trim).unwrap_or(""),
        "" | "0.0.0.0" | "::" | "127.0.0.1" | "::1" | "localhost"
    )
}

/// Whether `bindings` publish a container port on some host port.
fn has_host_port(bindings: Option<&[bollard::models::PortBinding]>) -> bool {
    bindings.into_iter().flatten().any(|binding| {
        binding
            .host_port
            .as_deref()
            .is_some_and(|port| !port.trim().is_empty())
    })
}

/// Whether `ports` publishes TCP container port `container_port` on some
/// host port.
fn publishes_container_port(ports: Option<&PortMap>, container_port: &str) -> bool {
    ports.into_iter().flatten().any(|(key, bindings)| {
        let (port, protocol) = key.split_once('/').unwrap_or((key, "tcp"));
        protocol == "tcp" && port == container_port && has_host_port(bindings.as_deref())
    })
}

/// The host ports `ports` publishes for TCP, sorted, for an error message.
fn published_host_ports(ports: Option<&PortMap>) -> Vec<String> {
    let mut published: Vec<String> = ports
        .into_iter()
        .flatten()
        .filter(|(key, _)| {
            key.split_once('/')
                .is_none_or(|(_, protocol)| protocol == "tcp")
        })
        .flat_map(|(_, bindings)| bindings.iter().flatten())
        .filter_map(|binding| binding.host_port.as_deref().map(str::trim))
        .filter(|port| !port.is_empty())
        .map(str::to_string)
        .collect();
    published.sort();
    published.dedup();
    published
}

/// An imported container, as the engine's import inspected it.
#[derive(Debug, Clone, Copy)]
pub struct ImportedContainer<'a> {
    /// The managed service being imported, for errors.
    pub service_name: &'a str,
    /// The engine, for messages ("PostgreSQL").
    pub engine: &'a str,
    /// The container ID the operator selected.
    pub container_id: &'a str,
    /// The container's name, which it is reached by on the Temps network.
    pub container_name: &'a str,
    /// The ports the container exposes and publishes.
    pub ports: Option<&'a PortMap>,
    /// The port the operator entered.
    pub entered_port: &'a str,
    /// The port the engine listens on by default.
    pub default_internal_port: &'a str,
}

/// Verify an imported container's credentials with `verify`, and attach it
/// to the Temps network, for the environment this process was started in.
///
/// `verify` receives the host and port to connect to.
pub async fn verify_imported_container<T>(
    docker: &Docker,
    container: &ImportedContainer<'_>,
    verify: impl AsyncFnOnce(String, String) -> Result<T>,
) -> Result<T> {
    verify_imported_container_for_environment(
        docker,
        temps_core::runtime::execution_environment_compatibility(),
        container,
        verify,
    )
    .await
}

/// [`verify_imported_container`] for an explicit execution environment.
///
/// Projects reach a managed service by container name on the Temps network,
/// so a successful import always attaches. A failed one leaves the container
/// as it found it:
///
/// * on the host, the credentials are checked at `localhost:<entered port>`
///   first and the container attaches only once they pass. An attach failure
///   is logged: projects can still be linked once the operator attaches it;
/// * in a container, the control plane only reaches the container through
///   that network, so it attaches first (a failure is an error naming the
///   network) and disconnects it again if verification fails or is
///   cancelled, unless it was already attached. Two imports are refused
///   before anything is changed: an entered port the container neither
///   publishes nor exposes (other than the engine's default), since the
///   check would pass on the container network while the stored host port
///   points elsewhere; and a container whose engine listens on a port other
///   than the default, since every later connection (health checks,
///   metrics, queries) dials the engine's default port on the container.
pub async fn verify_imported_container_for_environment<T>(
    docker: &Docker,
    execution_environment: ExecutionEnvironment,
    container: &ImportedContainer<'_>,
    verify: impl AsyncFnOnce(String, String) -> Result<T>,
) -> Result<T> {
    let network_name = temps_core::NETWORK_NAME.as_str();
    let matched_internal_port = imported_internal_port(container.ports, container.entered_port);
    let internal_port = matched_internal_port
        .clone()
        .unwrap_or_else(|| container.default_internal_port.to_string());
    let (dial_host, dial_port) = super::dial::engine_dial_address_for_environment(
        execution_environment,
        "localhost",
        container.entered_port,
        container.container_name,
        &internal_port,
    );

    if !needs_network_to_verify(execution_environment) {
        let verified = verify(dial_host, dial_port).await?;
        match attach(docker, container).await {
            Ok(Attachment::Joined) => record_import_join(container.container_id),
            Ok(Attachment::AlreadyAttached) => {}
            Err(cause) => warn!(
                "Failed to attach imported {} container '{}' to {}: {}",
                container.engine, container.container_name, network_name, cause
            ),
        }
        return Ok(verified);
    }

    // Entering the engine's own port is an import of a container that
    // publishes nothing for it; one that does publish it is reached from the
    // host at that published port, which is what must be entered.
    let unpublished_default = container.entered_port.trim() == container.default_internal_port
        && !publishes_container_port(container.ports, container.default_internal_port);
    if matched_internal_port.is_none() && !unpublished_default {
        let published = published_host_ports(container.ports);
        return Err(EngineError::invalid_input(
            container.service_name,
            format!(
                "Cannot import {engine} container '{name}': port {entered} is not a port it \
                 publishes on the host, nor one it listens on without publishing \
                 ({published}). Temps runs in a container \
                 and checks the credentials on the '{network}' network, where the check \
                 would pass whatever port was entered, while the entered port is what \
                 Temps stores for connecting from the host. Enter the host port the \
                 container publishes for {engine}.",
                engine = container.engine,
                name = container.container_name,
                entered = container.entered_port.trim(),
                network = network_name,
                published = if published.is_empty() {
                    "it publishes none".to_string()
                } else {
                    format!("it publishes {}", published.join(", "))
                },
            ),
        ));
    }

    if internal_port != container.default_internal_port {
        return Err(EngineError::invalid_input(
            container.service_name,
            format!(
                "Cannot import {engine} container '{name}': it listens on port {internal} \
                 inside the container, but Temps runs in a container and reaches managed \
                 services on the '{network}' network at the {engine} port {default}, which \
                 is also the port its health checks, metrics and queries use after the \
                 import. Configure the container to listen on {default} (it can keep \
                 publishing {entered} on the host), or run Temps on the host.",
                engine = container.engine,
                name = container.container_name,
                internal = internal_port,
                network = network_name,
                default = container.default_internal_port,
                entered = container.entered_port.trim(),
            ),
        ));
    }

    // The operator may name the container by name, short ID or full ID.
    // Every one of those is the same container, so the lock, the connect and
    // the disconnect all use the full ID Docker reports for it.
    let canonical_id = canonical_container_id(docker, container.container_id)
        .await
        .map_err(|cause| {
            EngineError::connection(
                container.service_name,
                format!(
                    "Cannot import {} container '{}': Temps runs in a container and reaches \
                     imported services by container name on the '{}' network, but \
                     inspecting the container failed: {}",
                    container.engine, container.container_name, network_name, cause
                ),
            )
        })?;
    let canonical = ImportedContainer {
        container_id: &canonical_id,
        ..*container
    };
    let container = &canonical;
    let held = lock_container_for_import(container.container_id).await;
    let attach_failed = |cause: String| {
        EngineError::connection(
            container.service_name,
            format!(
                "Cannot import {} container '{}': Temps runs in a container and reaches \
                 imported services by container name on the '{}' network, but attaching \
                 the container to it failed: {}",
                container.engine, container.container_name, network_name, cause
            ),
        )
    };
    // Under the lock, so no other import changes it meanwhile: a container
    // already attached is left as it is, whatever happens next.
    let found = network_membership(docker, container.container_id)
        .await
        .map_err(attach_failed)?;
    let already_attached = found == NetworkMembership::Attached;
    // A container this import joins has its guard armed before the connect is
    // sent: the daemon can apply a connect whose reply never arrives (a
    // cancelled import, a lost response), and that container must not stay
    // on the network unverified.
    let joined = if already_attached {
        drop(held);
        None
    } else {
        // Recorded durably before the connect: a control plane that stops
        // before the service is registered leaves the record, and the next
        // start undoes this attachment ([`ImportJoinJournal`]). Without the
        // record, nothing would ever undo it, so the import does not attach.
        if let Some(journal) = import_join_journal() {
            journal
                .intend(container.container_id, network_name)
                .await
                .map_err(|cause| {
                    attach_failed(format!(
                        "recording the attachment first (so a restart can undo it) failed: \
                         {cause}"
                    ))
                })?;
        }
        let joined = JoinedNetwork {
            docker: docker.clone(),
            container_id: container.container_id.to_string(),
            container_name: container.container_name.to_string(),
            engine: container.engine.to_string(),
            armed: true,
            held: Some(held),
        };
        match attach(docker, container).await {
            Ok(Attachment::Joined) => {
                record_joined_endpoint(docker, container.container_id).await;
                Some(joined)
            }
            // Attached by someone else between the check and the connect:
            // not this import's to undo.
            Ok(Attachment::AlreadyAttached) => {
                if let Some(journal) = import_join_journal() {
                    forget_join(&*journal, container.container_id).await;
                }
                joined.keep();
                None
            }
            Err(cause) => {
                joined.leave().await;
                return Err(attach_failed(cause));
            }
        }
    };

    // The credentials go to the address the daemon reports for the selected
    // container on the network, never to its name: that network's DNS also
    // answers for any other endpoint registering the name as an alias.
    let dial_host = match verified_container_address(docker, container.container_id).await {
        Ok(address) => temps_core::node_address::url_host(&address.to_string()),
        Err(cause) => {
            if let Some(joined) = joined {
                joined.leave().await;
            }
            return Err(attach_failed(cause));
        }
    };

    match verify(dial_host, dial_port).await {
        Ok(verified) => {
            if let Some(joined) = joined {
                // Recorded as this import's, so a failed registration undoes
                // it and never an attachment someone else made.
                record_import_join(container.container_id);
                joined.keep();
            }
            Ok(verified)
        }
        Err(error) => {
            if let Some(joined) = joined {
                joined.leave().await;
            }
            Err(error)
        }
    }
}

/// One lock per imported container, held from attaching it until the import
/// keeps it or its disconnect has been answered.
///
/// A failed import cancelled while its disconnect is pending disconnects again
/// from a spawned task. Without the lock, a retry could join the same
/// container and verify before that task runs, and the task would then remove
/// the retry's attachment: a disconnect names only the network and the
/// container. Holding the lock until the cleanup completes makes a retry wait
/// for it. Entries live while some import holds or waits on them; the number
/// of distinct containers imported is small.
static IMPORT_LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The full ID of the container `reference` names (a name, short or full ID).
async fn canonical_container_id(
    docker: &Docker,
    reference: &str,
) -> std::result::Result<String, String> {
    let inspected = docker
        .inspect_container(
            reference,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
        .map_err(|e| e.to_string())?;
    inspected
        .id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "the daemon reported no ID for it".to_string())
}

/// The address container `container_id` (a full ID) has on the Temps network.
async fn verified_container_address(
    docker: &Docker,
    container_id: &str,
) -> std::result::Result<std::net::IpAddr, String> {
    let inspected = docker
        .inspect_container(
            container_id,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
        .map_err(|e| format!("inspecting it for its address failed: {e}"))?;
    super::confirmed_dial::address_on_network(&inspected, temps_core::NETWORK_NAME.as_str())
        .ok_or_else(|| "the daemon reports no address for it on the network".to_string())
}

/// How container `container_id` is on the Temps network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NetworkMembership {
    Detached,
    /// Attached by anyone: an operator, the container's own setup, or an
    /// import whose control plane stopped before registering it. Nothing on
    /// the endpoint proves which, so it is never this import's to undo.
    Attached,
}

fn membership(inspected: &bollard::models::ContainerInspectResponse) -> NetworkMembership {
    let attached = inspected
        .network_settings
        .as_ref()
        .and_then(|settings| settings.networks.as_ref())
        .is_some_and(|networks| networks.contains_key(temps_core::NETWORK_NAME.as_str()));
    if attached {
        NetworkMembership::Attached
    } else {
        NetworkMembership::Detached
    }
}

/// How container `container_id` (a full ID) is on the Temps network.
async fn network_membership(
    docker: &Docker,
    container_id: &str,
) -> std::result::Result<NetworkMembership, String> {
    let inspected = docker
        .inspect_container(
            container_id,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
        .map_err(|e| format!("inspecting it failed: {e}"))?;
    Ok(membership(&inspected))
}

/// Wait for exclusive use of `container_id` (a full ID) by an import.
async fn lock_container_for_import(container_id: &str) -> OwnedMutexGuard<()> {
    let lock = {
        // A panic while holding the map leaves it usable: it only maps IDs to
        // locks.
        let mut locks = IMPORT_LOCKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        locks.entry(container_id.to_string()).or_default().clone()
    };
    lock.lock_owned().await
}

/// Whether [`attach`] joined the container to the network or found it on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attachment {
    Joined,
    AlreadyAttached,
}

/// Connect `container` to the Temps network.
async fn attach(
    docker: &Docker,
    container: &ImportedContainer<'_>,
) -> std::result::Result<Attachment, String> {
    let network_name = temps_core::NETWORK_NAME.as_str();
    // `ensure_network_exists` fails with a non-`Send` error; turn it into text
    // before the next await.
    crate::utils::ensure_network_exists(docker)
        .await
        .map_err(|e| format!("the network could not be created: {}", e))?;
    let request = NetworkConnectRequest {
        container: container.container_id.to_string(),
        endpoint_config: None,
    };
    match docker.connect_network(network_name, request).await {
        Ok(()) => {
            info!(
                "Attached imported {} container '{}' to {}",
                container.engine, container.container_name, network_name
            );
            Ok(Attachment::Joined)
        }
        // Docker answers 403 when the container is already attached.
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 403, ..
        }) => {
            debug!(
                "Imported {} container '{}' is already attached to {}",
                container.engine, container.container_name, network_name
            );
            Ok(Attachment::AlreadyAttached)
        }
        Err(e) => Err(e.to_string()),
    }
}

/// A container this import joined to the Temps network. Unless [`Self::keep`]
/// is called it is disconnected again: by [`Self::leave`], or, when the
/// import is dropped mid-verification, on a task spawned from `Drop`.
struct JoinedNetwork {
    docker: Docker,
    container_id: String,
    container_name: String,
    engine: String,
    armed: bool,
    /// This import's hold on the container ([`lock_container_for_import`]),
    /// released once the container is kept or its disconnect is answered.
    held: Option<OwnedMutexGuard<()>>,
}

impl JoinedNetwork {
    /// The import succeeded: the container stays on the network.
    fn keep(mut self) {
        self.armed = false;
        self.held = None;
    }

    /// The import failed: disconnect the container now. The guard stays armed
    /// until the disconnect has been answered, so an import cancelled while it
    /// is still pending (waiting for a connection to the daemon, say) still
    /// disconnects the container from `Drop`.
    async fn leave(mut self) {
        detach(
            &self.docker,
            &self.container_id,
            &self.container_name,
            &self.engine,
        )
        .await;
        self.armed = false;
        self.held = None;
    }
}

impl Drop for JoinedNetwork {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let network_name = temps_core::NETWORK_NAME.as_str();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let docker = self.docker.clone();
                let container_id = std::mem::take(&mut self.container_id);
                let container_name = std::mem::take(&mut self.container_name);
                let engine = std::mem::take(&mut self.engine);
                // Held until this disconnect is answered, so a retry of the
                // import cannot join in between and be disconnected by it.
                let held = self.held.take();
                runtime.spawn(async move {
                    detach(&docker, &container_id, &container_name, &engine).await;
                    drop(held);
                });
            }
            Err(_) => warn!(
                "Imported {} container '{}' was attached to {} for an import that was \
                 cancelled, and no runtime is left to disconnect it; disconnect it with \
                 `docker network disconnect {} {}`",
                self.engine, self.container_name, network_name, network_name, self.container_name
            ),
        }
    }
}

/// Containers (full IDs) an import itself joined to the Temps network whose
/// service is not registered yet: [`undo_import_attachment`] disconnects only
/// these. An attachment found in place (made by an operator or by an earlier
/// run, even one made after the import first looked) is never recorded, so a
/// failed registration cannot remove it. Entries live from a verification
/// until its import registers or gives up; the database reservation of the
/// container allows one import of it at a time.
static PENDING_IMPORT_JOINS: LazyLock<Mutex<std::collections::HashSet<String>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

fn pending_import_joins() -> std::sync::MutexGuard<'static, std::collections::HashSet<String>> {
    // A panic while holding the set leaves it usable: it only holds IDs.
    PENDING_IMPORT_JOINS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn record_import_join(container_id: &str) {
    pending_import_joins().insert(container_id.to_string());
}

/// Whether this process's import joined `container_id` and has not settled
/// it; forgets it either way.
fn take_import_join(container_id: &str) -> bool {
    pending_import_joins().remove(container_id)
}

/// The service of container `container_id` (a full ID) is registered: an
/// attachment its import made is the service's from now on.
pub fn settle_import_attachment(container_id: &str) {
    take_import_join(container_id);
}

/// Take container `container_id` (a full ID) off the Temps network again
/// after its credentials were verified but its import did not complete (the
/// service could not be registered), when that import is what attached it.
/// A container that was already attached, by anyone, is left alone. Holds the
/// container's import lock while it does, so no other import of it attaches
/// meanwhile. Failure is logged: the import has already failed with its own
/// error.
pub async fn undo_import_attachment(docker: &Docker, container_id: &str, container_name: &str) {
    let _held = lock_container_for_import(container_id).await;
    if !take_import_join(container_id) {
        debug!(
            "Imported container '{}' was not attached by this import; it stays on {}",
            container_name,
            temps_core::NETWORK_NAME.as_str()
        );
        return;
    }
    detach(docker, container_id, container_name, "imported").await;
}

/// Disconnect a container an import attached. Failure is logged: the import
/// has already failed with its own error.
async fn detach(docker: &Docker, container_id: &str, container_name: &str, engine: &str) {
    let network_name = temps_core::NETWORK_NAME.as_str();
    let request = NetworkDisconnectRequest {
        container: container_id.to_string(),
        force: None,
    };
    match docker.disconnect_network(network_name, request).await {
        Ok(()) => {
            info!(
                "Disconnected imported {} container '{}' from {}: the import did not complete",
                engine, container_name, network_name
            );
            if let Some(journal) = import_join_journal() {
                forget_join(&*journal, container_id).await;
            }
        }
        Err(e) => warn!(
            "Imported {} container '{}' stays attached to {} after a failed import; \
             disconnecting it failed: {}. Disconnect it with `docker network disconnect {} {}`",
            engine, container_name, network_name, e, network_name, container_name
        ),
    }
}

/// Where imports record the network attachments they make before their
/// service is registered, durably: a control plane that stops in between
/// leaves the record, and the next start undoes exactly that attachment (its
/// endpoint ID). Set once at startup by the layer that owns the database
/// ([`set_import_join_journal`]); without one, imports attach unrecorded.
#[async_trait::async_trait]
pub trait ImportJoinJournal: Send + Sync {
    /// The import is about to join container `container_id` (a full ID) to
    /// `network`.
    async fn intend(&self, container_id: &str, network: &str) -> std::result::Result<(), String>;
    /// The join created endpoint `endpoint_id`.
    async fn joined(
        &self,
        container_id: &str,
        endpoint_id: &str,
    ) -> std::result::Result<(), String>;
    /// The attachment is the registered service's now, or was undone.
    async fn forget(&self, container_id: &str) -> std::result::Result<(), String>;
}

static IMPORT_JOIN_JOURNAL: std::sync::OnceLock<Arc<dyn ImportJoinJournal>> =
    std::sync::OnceLock::new();

/// Record imports' network attachments in `journal`. The first one set wins:
/// there is one per process.
pub fn set_import_join_journal(journal: Arc<dyn ImportJoinJournal>) {
    let _ = IMPORT_JOIN_JOURNAL.set(journal);
}

fn import_join_journal() -> Option<Arc<dyn ImportJoinJournal>> {
    IMPORT_JOIN_JOURNAL.get().cloned()
}

/// Record the endpoint the join of `container_id` created. Without it the
/// record cannot prove an attachment found later is this one, and a restart
/// leaves it (with a warning) rather than guess.
async fn record_joined_endpoint(docker: &Docker, container_id: &str) {
    let Some(journal) = import_join_journal() else {
        return;
    };
    let endpoint = match joined_endpoint(docker, container_id).await {
        Ok(Some(endpoint)) => endpoint,
        Ok(None) => {
            warn!(
                container_id,
                "The imported container's new endpoint could not be read"
            );
            return;
        }
        Err(error) => {
            warn!(container_id, %error, "The imported container's new endpoint could not be read");
            return;
        }
    };
    if let Err(error) = journal.joined(container_id, &endpoint).await {
        warn!(container_id, %error, "Could not record the imported container's endpoint");
    }
}

/// The ID of the endpoint container `container_id` has on the Temps network.
pub async fn joined_endpoint(
    docker: &Docker,
    container_id: &str,
) -> std::result::Result<Option<String>, bollard::errors::Error> {
    let inspected = docker
        .inspect_container(
            container_id,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await?;
    Ok(inspected
        .network_settings
        .and_then(|settings| settings.networks)
        .and_then(|mut networks| networks.remove(temps_core::NETWORK_NAME.as_str()))
        .and_then(|endpoint| endpoint.endpoint_id)
        .filter(|endpoint| !endpoint.is_empty()))
}

async fn forget_join(journal: &dyn ImportJoinJournal, container_id: &str) {
    if let Err(error) = journal.forget(container_id).await {
        warn!(container_id, %error, "Could not clear the record of an import's attachment");
    }
}

/// Disconnect container `container_id` from the Temps network if its
/// endpoint there is still `endpoint_id`: the attachment an import made and
/// recorded before the control plane stopped. Run under the container's
/// reservation, with no service owning it. Returns whether the record is
/// settled (disconnected, or nothing of it left); `false` keeps it for the
/// next start.
pub async fn release_recorded_join(
    docker: &Docker,
    container_id: &str,
    endpoint_id: Option<&str>,
) -> bool {
    let _held = lock_container_for_import(container_id).await;
    let current = match joined_endpoint(docker, container_id).await {
        Ok(current) => current,
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => return true,
        Err(error) => {
            warn!(
                container_id,
                %error,
                "Could not check an attachment an interrupted import left; checking again at the \
                 next start"
            );
            return false;
        }
    };
    let Some(recorded) = endpoint_id else {
        if current.is_some() {
            warn!(
                container_id,
                "An import was interrupted while attaching container {container_id} to {}; Temps \
                 cannot tell whether the attachment is that import's and leaves it. If no service \
                 manages the container, disconnect it with `docker network disconnect {} \
                 {container_id}`",
                temps_core::NETWORK_NAME.as_str(),
                temps_core::NETWORK_NAME.as_str()
            );
        }
        return true;
    };
    if current.as_deref() != Some(recorded) {
        // Gone, or attached again since (an operator's endpoint): not the
        // import's to undo.
        return true;
    }
    let request = NetworkDisconnectRequest {
        container: container_id.to_string(),
        force: None,
    };
    match docker
        .disconnect_network(temps_core::NETWORK_NAME.as_str(), request)
        .await
    {
        Ok(()) => {
            info!(
                container_id,
                "Disconnected container {container_id} from {}: an import attached it and was \
                 interrupted before its service was registered",
                temps_core::NETWORK_NAME.as_str()
            );
            true
        }
        Err(error) => {
            warn!(
                container_id,
                %error,
                "Could not disconnect an attachment an interrupted import left; trying again at \
                 the next start"
            );
            false
        }
    }
}

/// Whether this control plane can only verify an import through the Temps
/// network, so an import that cannot join it cannot proceed.
fn needs_network_to_verify(execution_environment: ExecutionEnvironment) -> bool {
    !matches!(execution_environment, ExecutionEnvironment::Host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::PortBinding;
    use std::collections::HashMap;
    use temps_docker_capture::{FakeDocker, Method};

    fn binding(host_port: &str) -> PortBinding {
        PortBinding {
            host_ip: Some("0.0.0.0".to_string()),
            host_port: Some(host_port.to_string()),
        }
    }

    fn ports(entries: &[(&str, Option<Vec<PortBinding>>)]) -> PortMap {
        entries
            .iter()
            .map(|(key, bindings)| (key.to_string(), bindings.clone()))
            .collect::<HashMap<_, _>>()
    }

    #[test]
    fn test_entered_published_port_maps_to_the_bound_container_port() {
        let map = ports(&[("5432/tcp", Some(vec![binding("15432")]))]);

        assert_eq!(
            imported_internal_port(Some(&map), "15432").as_deref(),
            Some("5432")
        );
    }

    #[test]
    fn test_published_port_bound_to_a_non_default_container_port() {
        let map = ports(&[
            ("6380/tcp", Some(vec![binding("16380")])),
            ("6379/tcp", None),
        ]);

        assert_eq!(
            imported_internal_port(Some(&map), "16380").as_deref(),
            Some("6380")
        );
    }

    #[test]
    fn test_entered_exposed_port_of_an_unpublished_container_is_used_as_is() {
        let map = ports(&[("27018/tcp", None)]);

        assert_eq!(
            imported_internal_port(Some(&map), "27018").as_deref(),
            Some("27018")
        );
    }

    #[test]
    fn test_udp_binding_on_the_entered_port_is_not_the_engine_port() {
        let map = ports(&[
            ("9999/udp", Some(vec![binding("15432")])),
            ("5432/tcp", None),
        ]);

        assert_eq!(imported_internal_port(Some(&map), "15432"), None);
    }

    /// Only a binding the stored `localhost` endpoint reaches counts: the same
    /// host port on another address publishes another container port.
    #[test]
    fn test_a_port_published_on_another_address_does_not_match() {
        let on = |ip: &str, port: &str| bollard::models::PortBinding {
            host_ip: Some(ip.to_string()),
            host_port: Some(port.to_string()),
        };
        let map = ports(&[
            ("27017/tcp", Some(vec![on("127.0.0.1", "30000")])),
            ("18080/tcp", Some(vec![on("127.0.0.2", "30000")])),
        ]);
        assert_eq!(
            imported_internal_port(Some(&map), "30000").as_deref(),
            Some("27017")
        );

        let elsewhere = ports(&[("27017/tcp", Some(vec![on("10.0.0.5", "30000")]))]);
        assert_eq!(imported_internal_port(Some(&elsewhere), "30000"), None);

        let everywhere = ports(&[("27017/tcp", Some(vec![on("0.0.0.0", "30000")]))]);
        assert_eq!(
            imported_internal_port(Some(&everywhere), "30000").as_deref(),
            Some("27017")
        );
    }

    #[test]
    fn test_unknown_port_or_no_port_data_matches_nothing() {
        let map = ports(&[("5432/tcp", Some(vec![binding("15432")]))]);

        assert_eq!(imported_internal_port(Some(&map), "7000"), None);
        assert_eq!(imported_internal_port(None, "15432"), None);
        assert_eq!(imported_internal_port(Some(&map), " "), None);
    }

    #[test]
    fn test_published_host_ports_lists_tcp_bindings_once() {
        let map = ports(&[
            ("5432/tcp", Some(vec![binding("15432"), binding("15432")])),
            ("9187/tcp", Some(vec![binding("19187")])),
            ("5432/udp", Some(vec![binding("25432")])),
            ("8008/tcp", None),
        ]);

        assert_eq!(published_host_ports(Some(&map)), vec!["15432", "19187"]);
        assert!(published_host_ports(None).is_empty());
    }

    /// A PostgreSQL container publishing its engine port as 15432.
    fn published_postgres() -> PortMap {
        ports(&[("5432/tcp", Some(vec![binding("15432")]))])
    }

    fn imported<'a>(ports: Option<&'a PortMap>, entered_port: &'a str) -> ImportedContainer<'a> {
        ImportedContainer {
            service_name: "imported-pg",
            engine: "PostgreSQL",
            container_id: "abc123",
            container_name: "legacy-db",
            ports,
            entered_port,
            default_internal_port: "5432",
        }
    }

    fn network_path(action: &str) -> String {
        format!("/networks/{}/{action}", temps_core::NETWORK_NAME.as_str())
    }

    fn called(fake: &FakeDocker, path: &str) -> bool {
        fake.calls()
            .iter()
            .any(|call| call.method == "POST" && call.path == path)
    }

    /// The full ID the fake daemon reports for the imported container.
    const FULL_ID: &str = "abc123def4567890abc123def4567890abc123def4567890abc123def4567890";

    /// The inspect of container `id` once it is on the Temps network.
    fn on_network(id: &str) -> serde_json::Value {
        serde_json::json!({
            "Id": id,
            "Name": "/legacy-db",
            "NetworkSettings": {
                "Networks": { (temps_core::NETWORK_NAME.as_str()): { "IPAddress": "10.213.0.9" } }
            },
        })
    }

    async fn fake_daemon(connect_status: u16) -> FakeDocker {
        let fake = FakeDocker::start().await.unwrap();
        fake.respond(
            Method::GET,
            "/containers/",
            200,
            serde_json::json!({ "Id": FULL_ID, "Name": "/legacy-db" }),
        );
        // Once connected, the daemon reports its address on the network.
        fake.respond_after(
            Method::POST,
            &network_path("connect"),
            Method::GET,
            "/containers/",
            200,
            on_network(FULL_ID),
        );
        fake.respond(
            Method::POST,
            &network_path("connect"),
            connect_status,
            serde_json::Value::Null,
        );
        fake.respond(
            Method::POST,
            &network_path("disconnect"),
            200,
            serde_json::Value::Null,
        );
        fake
    }

    fn rejected() -> EngineError {
        EngineError::connection("imported-pg", "password authentication failed")
    }

    #[tokio::test]
    async fn test_host_verifies_on_localhost_before_attaching() {
        let fake = fake_daemon(200).await;
        let map = ports(&[("5432/tcp", Some(vec![binding("15432")]))]);
        let calls_at_verify = std::sync::Mutex::new(None);

        let address = verify_imported_container_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Host,
            &imported(Some(&map), "15432"),
            async |host, port| {
                *calls_at_verify.lock().unwrap() = Some(fake.calls().len());
                Ok((host, port))
            },
        )
        .await
        .unwrap();

        assert_eq!(address, ("localhost".to_string(), "15432".to_string()));
        assert_eq!(*calls_at_verify.lock().unwrap(), Some(0));
        assert!(called(&fake, &network_path("connect")));
    }

    #[tokio::test]
    async fn test_host_rejected_credentials_never_touch_the_network() {
        let fake = fake_daemon(200).await;

        let error = verify_imported_container_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Host,
            &imported(None, "15432"),
            async |_, _| Err::<(), _>(rejected()),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("password authentication failed"));
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    #[tokio::test]
    async fn test_container_verifies_at_the_daemon_address_after_attaching() {
        let fake = fake_daemon(200).await;
        let map = ports(&[("5432/tcp", Some(vec![binding("15432")]))]);

        let address = verify_imported_container_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Docker,
            &imported(Some(&map), "15432"),
            async |host, port| {
                assert!(called(&fake, &network_path("connect")));
                Ok((host, port))
            },
        )
        .await
        .unwrap();

        assert_eq!(address, ("10.213.0.9".to_string(), "5432".to_string()));
        assert!(!called(&fake, &network_path("disconnect")));
    }

    #[tokio::test]
    async fn test_container_rejected_credentials_detach_a_container_it_joined() {
        let map = published_postgres();
        let fake = fake_daemon(200).await;

        let error = verify_imported_container_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Docker,
            &imported(Some(&map), "15432"),
            async |_, _| Err::<(), _>(rejected()),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("password authentication failed"));
        assert!(called(&fake, &network_path("connect")));
        assert!(called(&fake, &network_path("disconnect")));
    }

    #[tokio::test]
    async fn test_container_rejected_credentials_keep_an_existing_attachment() {
        let map = published_postgres();
        let fake = fake_daemon(403).await;

        verify_imported_container_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Docker,
            &imported(Some(&map), "15432"),
            async |_, _| Err::<(), _>(rejected()),
        )
        .await
        .unwrap_err();

        assert!(called(&fake, &network_path("connect")));
        assert!(!called(&fake, &network_path("disconnect")));
    }

    #[tokio::test]
    async fn test_container_cancelled_verification_detaches_a_container_it_joined() {
        let map = published_postgres();
        let fake = fake_daemon(200).await;
        let docker = fake.docker();
        let container = imported(Some(&map), "15432");

        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            verify_imported_container_for_environment(
                &docker,
                ExecutionEnvironment::Docker,
                &container,
                async |_, _| std::future::pending::<Result<()>>().await,
            ),
        )
        .await;
        assert!(cancelled.is_err(), "the verification never completes");

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !called(&fake, &network_path("disconnect")) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no disconnect after cancellation: {:?}",
                fake.calls()
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn test_container_refuses_a_non_default_engine_port_before_attaching() {
        let fake = fake_daemon(200).await;
        let map = ports(&[("5433/tcp", Some(vec![binding("15433")]))]);

        let error = verify_imported_container_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Docker,
            &imported(Some(&map), "15433"),
            async |_, _| -> Result<()> { panic!("verification must not run") },
        )
        .await
        .unwrap_err();

        assert!(matches!(error, EngineError::InvalidInput { .. }), "{error}");
        let message = error.to_string();
        assert!(message.contains("legacy-db"), "{message}");
        assert!(message.contains("5433"), "{message}");
        assert!(message.contains("5432"), "{message}");
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    #[tokio::test]
    async fn test_host_accepts_a_non_default_engine_port() {
        let fake = fake_daemon(200).await;
        let map = ports(&[("5433/tcp", Some(vec![binding("15433")]))]);

        let address = verify_imported_container_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Host,
            &imported(Some(&map), "15433"),
            async |host, port| Ok((host, port)),
        )
        .await
        .unwrap();

        assert_eq!(address, ("localhost".to_string(), "15433".to_string()));
    }

    #[tokio::test]
    async fn test_container_refuses_a_port_the_container_does_not_publish() {
        let fake = fake_daemon(200).await;
        let map = published_postgres();

        let error = verify_imported_container_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Docker,
            &imported(Some(&map), "7000"),
            async |_, _| -> Result<()> { panic!("verification must not run") },
        )
        .await
        .unwrap_err();

        assert!(matches!(error, EngineError::InvalidInput { .. }), "{error}");
        let message = error.to_string();
        assert!(message.contains("legacy-db"), "{message}");
        assert!(message.contains("port 7000"), "{message}");
        assert!(message.contains("it publishes 15432"), "{message}");
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    #[tokio::test]
    async fn test_container_without_port_data_needs_the_engine_port() {
        let fake = fake_daemon(200).await;

        let error = verify_imported_container_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Docker,
            &imported(None, "15432"),
            async |_, _| -> Result<()> { panic!("verification must not run") },
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("it publishes none"), "{error}");
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());

        let address = verify_imported_container_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Docker,
            &imported(None, "5432"),
            async |host, port| Ok((host, port)),
        )
        .await
        .unwrap();
        assert_eq!(address, ("10.213.0.9".to_string(), "5432".to_string()));
    }

    #[tokio::test]
    async fn test_cancelled_leave_still_disconnects_from_drop() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        // A daemon that accepts connections and never answers, so the first
        // disconnect stays pending until the leave is cancelled.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                held.push(socket);
            }
        });
        let docker = Docker::connect_with_http(
            &format!("http://{address}"),
            120,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        let joined = JoinedNetwork {
            docker,
            container_id: "cancelled-leave-1".to_string(),
            container_name: "legacy-db".to_string(),
            engine: "PostgreSQL".to_string(),
            armed: true,
            held: Some(lock_container_for_import("cancelled-leave-1").await),
        };

        let cancelled =
            tokio::time::timeout(std::time::Duration::from_millis(300), joined.leave()).await;
        assert!(cancelled.is_err(), "the disconnect never completes");

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while accepted.load(Ordering::SeqCst) < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "Drop sent no second disconnect after the leave was cancelled"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        server.abort();
    }

    #[tokio::test]
    async fn test_a_retry_waits_for_a_cancelled_imports_pending_disconnect() {
        // A daemon that never answers holds the cancelled import's disconnect.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let hanging = Docker::connect_with_http(
            &format!("http://{address}"),
            120,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        let joined = JoinedNetwork {
            docker: hanging,
            container_id: "retry-race-full-id".to_string(),
            container_name: "legacy-db".to_string(),
            engine: "PostgreSQL".to_string(),
            armed: true,
            held: Some(lock_container_for_import("retry-race-full-id").await),
        };
        let cancelled =
            tokio::time::timeout(std::time::Duration::from_millis(200), joined.leave()).await;
        assert!(cancelled.is_err(), "the disconnect never completes");

        // The retry names the same container by name; the daemon resolves it
        // to the ID the cancelled import held its lock under.
        let fake = fake_daemon(200).await;
        fake.respond(
            Method::GET,
            "/containers/legacy-db/json",
            200,
            serde_json::json!({ "Id": "retry-race-full-id", "Name": "/legacy-db" }),
        );
        let map = published_postgres();
        let retry = ImportedContainer {
            container_id: "legacy-db",
            ..imported(Some(&map), "15432")
        };
        let blocked = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            verify_imported_container_for_environment(
                &fake.docker(),
                ExecutionEnvironment::Docker,
                &retry,
                async |_, _| Ok(()),
            ),
        )
        .await;
        assert!(blocked.is_err(), "the retry waits for the pending cleanup");
        assert!(
            !called(&fake, &network_path("connect")),
            "{:?}",
            fake.calls()
        );

        // The pending disconnect fails once the daemon goes away; the retry
        // then proceeds.
        server.abort();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            verify_imported_container_for_environment(
                &fake.docker(),
                ExecutionEnvironment::Docker,
                &retry,
                async |_, _| Ok(()),
            ),
        )
        .await
        .expect("the retry proceeds after the cleanup")
        .unwrap();
        assert!(called(&fake, &network_path("connect")));
    }

    #[tokio::test]
    async fn test_container_refuses_its_published_engine_port_entered_as_the_host_port() {
        let fake = fake_daemon(200).await;
        let map = published_postgres();

        let error = verify_imported_container_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Docker,
            &imported(Some(&map), "5432"),
            async |_, _| -> Result<()> { panic!("verification must not run") },
        )
        .await
        .unwrap_err();

        assert!(matches!(error, EngineError::InvalidInput { .. }), "{error}");
        assert!(error.to_string().contains("it publishes 15432"), "{error}");
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    #[test]
    fn test_a_published_container_port_is_not_matched_as_an_internal_port() {
        let map = ports(&[("5432/tcp", Some(vec![binding("15432")]))]);

        assert_eq!(imported_internal_port(Some(&map), "5432"), None);
        assert!(publishes_container_port(Some(&map), "5432"));
        assert!(!publishes_container_port(
            Some(&ports(&[("5432/tcp", None)])),
            "5432"
        ));
    }

    #[tokio::test]
    async fn test_a_failed_connect_is_undone_in_case_the_daemon_applied_it() {
        // The daemon can apply a connect whose reply is lost; the import then
        // fails, and the container must not stay on the network unverified.
        let fake = fake_daemon(500).await;
        let map = published_postgres();

        verify_imported_container_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Docker,
            &imported(Some(&map), "15432"),
            async |_, _| -> Result<()> { panic!("verification must not run") },
        )
        .await
        .unwrap_err();

        assert!(called(&fake, &network_path("connect")));
        assert!(
            called(&fake, &network_path("disconnect")),
            "{:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn test_a_container_already_on_the_network_is_neither_joined_nor_left() {
        let fake = fake_daemon(200).await;
        fake.respond(
            Method::GET,
            "/containers/",
            200,
            serde_json::json!({
                "Id": FULL_ID,
                "Name": "/legacy-db",
                "NetworkSettings": {
                    "Networks": { (temps_core::NETWORK_NAME.as_str()): { "IPAddress": "10.213.0.9" } }
                },
            }),
        );
        let map = published_postgres();

        verify_imported_container_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Docker,
            &imported(Some(&map), "15432"),
            async |_, _| Err::<(), _>(rejected()),
        )
        .await
        .unwrap_err();

        assert!(
            !called(&fake, &network_path("connect")),
            "{:?}",
            fake.calls()
        );
        assert!(
            !called(&fake, &network_path("disconnect")),
            "{:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn test_undoing_an_import_attachment_disconnects_the_container() {
        let fake = fake_daemon(200).await;
        record_import_join("undo-import-1");

        undo_import_attachment(&fake.docker(), "undo-import-1", "legacy-db").await;

        assert!(
            called(&fake, &network_path("disconnect")),
            "{:?}",
            fake.calls()
        );
    }

    /// A fake daemon for container `id`, which is on the Temps network when
    /// `attached` (an operator attached it) and joins it on connect otherwise.
    async fn fake_daemon_for(id: &str, attached: bool) -> FakeDocker {
        let fake = FakeDocker::start().await.unwrap();
        let unattached = serde_json::json!({ "Id": id, "Name": "/legacy-db" });
        fake.respond(
            Method::GET,
            "/containers/",
            200,
            if attached { on_network(id) } else { unattached },
        );
        fake.respond_after(
            Method::POST,
            &network_path("connect"),
            Method::GET,
            "/containers/",
            200,
            on_network(id),
        );
        fake.respond(
            Method::POST,
            &network_path("connect"),
            200,
            serde_json::Value::Null,
        );
        fake.respond(
            Method::POST,
            &network_path("disconnect"),
            200,
            serde_json::Value::Null,
        );
        fake
    }

    /// At startup, an attachment an interrupted import recorded is undone
    /// only while the container's endpoint is still the recorded one: a later
    /// attachment (an operator's) has another endpoint ID and stays. A daemon
    /// that cannot be asked keeps the record for the next start.
    #[tokio::test]
    async fn test_a_recorded_join_is_released_only_while_its_endpoint_is_the_recorded_one() {
        let id = "interrupted-import-000000000000000000000000000000000000000000000000";
        let attached = |endpoint: &str| {
            serde_json::json!({
                "Id": id,
                "Name": "/legacy-db",
                "NetworkSettings": { "Networks": { (temps_core::NETWORK_NAME.as_str()): {
                    "IPAddress": "10.213.0.9", "EndpointID": endpoint,
                } } },
            })
        };
        let daemon = |status: u16, body: serde_json::Value| async move {
            let fake = FakeDocker::start().await.unwrap();
            fake.respond(Method::GET, "/containers/", status, body);
            fake.respond(
                Method::POST,
                &network_path("disconnect"),
                200,
                serde_json::Value::Null,
            );
            fake
        };

        let fake = daemon(200, attached("endpoint-of-the-import")).await;
        assert!(release_recorded_join(&fake.docker(), id, Some("endpoint-of-the-import")).await);
        assert!(
            called(&fake, &network_path("disconnect")),
            "its own attachment goes"
        );

        let fake = daemon(200, attached("endpoint-made-later")).await;
        assert!(release_recorded_join(&fake.docker(), id, Some("endpoint-of-the-import")).await);
        assert!(
            !called(&fake, &network_path("disconnect")),
            "a later one stays"
        );

        let fake = daemon(200, attached("endpoint-of-the-import")).await;
        assert!(release_recorded_join(&fake.docker(), id, None).await);
        assert!(
            !called(&fake, &network_path("disconnect")),
            "unproven stays"
        );

        let fake = daemon(404, serde_json::json!({ "message": "No such container" })).await;
        assert!(
            release_recorded_join(&fake.docker(), id, Some("e")).await,
            "gone"
        );

        let fake = daemon(500, serde_json::json!({ "message": "daemon busy" })).await;
        assert!(
            !release_recorded_join(&fake.docker(), id, Some("e")).await,
            "kept for the next start"
        );
        assert!(!called(&fake, &network_path("disconnect")));
    }

    /// An attachment made by someone else (here, already in place when the
    /// import looks) survives a failed registration's undo.
    #[tokio::test]
    async fn test_a_failed_registration_never_disconnects_an_attachment_it_did_not_make() {
        let id = "operator-attached-0000000000000000000000000000000000000000000000000";
        let fake = fake_daemon_for(id, true).await;
        let map = published_postgres();

        verify_imported_container_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Docker,
            &ImportedContainer {
                container_id: id,
                ..imported(Some(&map), "15432")
            },
            async |_, _| Ok(()),
        )
        .await
        .unwrap();
        undo_import_attachment(&fake.docker(), id, "legacy-db").await;

        assert!(
            !called(&fake, &network_path("disconnect")),
            "{:?}",
            fake.calls()
        );
    }

    /// A join this import made is undone when the registration fails, and
    /// is the service's once the registration is settled.
    #[tokio::test]
    async fn test_only_an_unsettled_join_of_this_import_is_undone() {
        let id = "import-joined-00000000000000000000000000000000000000000000000000000";
        let map = published_postgres();
        let verify = async |fake: &FakeDocker| {
            verify_imported_container_for_environment(
                &fake.docker(),
                ExecutionEnvironment::Docker,
                &ImportedContainer {
                    container_id: id,
                    ..imported(Some(&map), "15432")
                },
                async |_, _| Ok(()),
            )
            .await
            .unwrap();
        };

        let fake = fake_daemon_for(id, false).await;
        verify(&fake).await;
        undo_import_attachment(&fake.docker(), id, "legacy-db").await;
        assert!(
            called(&fake, &network_path("disconnect")),
            "{:?}",
            fake.calls()
        );

        let fake = fake_daemon_for(id, false).await;
        verify(&fake).await;
        settle_import_attachment(id);
        undo_import_attachment(&fake.docker(), id, "legacy-db").await;
        assert!(
            !called(&fake, &network_path("disconnect")),
            "a registered service keeps its attachment: {:?}",
            fake.calls()
        );
    }

    #[test]
    fn test_only_the_host_environment_can_import_without_the_network() {
        assert!(!needs_network_to_verify(ExecutionEnvironment::Host));
        assert!(needs_network_to_verify(ExecutionEnvironment::Docker));
    }

    #[tokio::test]
    async fn test_attach_failure_is_an_error_naming_the_network_in_a_container() {
        let map = published_postgres();
        // Nothing listens on port 1, so every Docker call fails.
        let docker =
            Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
                .unwrap();

        let error = verify_imported_container_for_environment(
            &docker,
            ExecutionEnvironment::Docker,
            &imported(Some(&map), "15432"),
            async |_, _| -> Result<()> { panic!("verification must not run") },
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("legacy-db"), "{error}");
        assert!(error.contains(temps_core::NETWORK_NAME.as_str()), "{error}");
        assert!(error.contains("container name"), "{error}");
    }

    #[tokio::test]
    async fn test_attach_failure_on_the_host_does_not_block_the_import() {
        let docker =
            Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
                .unwrap();

        verify_imported_container_for_environment(
            &docker,
            ExecutionEnvironment::Host,
            &imported(None, "15432"),
            async |_, _| Ok(()),
        )
        .await
        .unwrap();
    }
}
