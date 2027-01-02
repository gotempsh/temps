// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One replica's deployment, phase by phase.
//!
//! [`DeployImageJob::deploy_single_replica`] reads top to bottom as the order
//! these run in: prepare the request, create and track the container, verify
//! what the host actually did, wait for it to run, stream its logs, wait for
//! the application to be ready. Everything after the create runs on a tracked
//! container, so any failure from there on is cleaned up with the rest of the
//! deployment.

use super::*;
use temps_core::repo_config::HealthCheckConfig;
use temps_deployer::DeployResult;
use temps_providers::externalsvc::port_util::is_port_conflict_error;

use crate::services::image_check::{
    check_image, explained_when_slow, ImageCheckError, ImageUse, DEPLOYMENT_CHECK_TIMEOUT,
};
use crate::services::public_ports::FormerPorts;
use crate::services::NodeAssignment;

/// What the create call needs, decided before anything exists on a host.
struct PreparedReplica {
    request: DeployRequest,
    container_port: Option<u16>,
    /// The first TCP port it publishes publicly (ADR-143).
    public_tcp: Option<PortMapping>,
    closes_tcp: bool,
    health: HealthCheckConfig,
    /// Node name recorded in the ADR 045 audit and in operator messages.
    node_name: String,
}

/// A created, tracked container and what every later phase needs to reach it.
struct CreatedReplica<'a> {
    context: &'a WorkflowContext,
    deployer: &'a Arc<dyn ContainerDeployer>,
    assignment: &'a NodeAssignment,
    result: DeployResult,
    container_port: Option<u16>,
    public_tcp: Option<PortMapping>,
    /// A public TCP port of the version before is closed by this one.
    closes_tcp: bool,
}

/// How often a starting replica is polled during its first seconds.
const FAST_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// How long a replica is polled at [`FAST_POLL_INTERVAL`].
const FAST_POLL_WINDOW: Duration = Duration::from_secs(10);
/// How often it is polled after that: at most 40 polls in the first 10 s,
/// then one a second.
const SLOW_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Pause after the first probe an application answered but did not pass. It
/// doubles each time up to [`STARTUP_REPORT_INTERVAL`]: unlike a refused
/// connection, each of these is a request the application served, so they
/// stay rare enough not to trip its rate limiter or fill its access log.
const FIRST_UNHEALTHY_RETRY: Duration = Duration::from_millis(500);
/// Time between the two healthy probes that make a replica ready. Nothing
/// looks at the container again before it replaces the previous deployment,
/// so this is what catches an application that answers once and then exits.
const CONFIRMATION_DELAY: Duration = Duration::from_secs(2);
/// How often a wait that polls faster than this inspects the container again
/// and writes to the deployment log.
const STARTUP_REPORT_INTERVAL: Duration = Duration::from_secs(5);

/// The pause after the `failures`th consecutive probe (from 1) that reached
/// the application without passing.
fn unhealthy_retry_delay(failures: u32) -> Duration {
    FIRST_UNHEALTHY_RETRY
        .saturating_mul(2_u32.saturating_pow(failures.saturating_sub(1)))
        .min(STARTUP_REPORT_INTERVAL)
}

/// The pause between polls of a replica that has been starting for `waited`.
fn poll_interval(waited: Duration) -> Duration {
    if waited < FAST_POLL_WINDOW {
        FAST_POLL_INTERVAL
    } else {
        SLOW_POLL_INTERVAL
    }
}

/// Lets something through at once, then at most once per
/// [`STARTUP_REPORT_INTERVAL`].
#[derive(Default)]
struct StartupThrottle {
    last: Option<std::time::Instant>,
}

impl StartupThrottle {
    fn due(&mut self) -> bool {
        let due = self
            .last
            .is_none_or(|last| last.elapsed() >= STARTUP_REPORT_INTERVAL);
        if due {
            self.last = Some(std::time::Instant::now());
        }
        due
    }
}

/// The readiness budget, shared by the wait-for-running and health phases.
struct StartupClock {
    started: std::time::Instant,
    limit: Duration,
}

impl StartupClock {
    fn start(limit: Duration) -> Self {
        Self {
            started: std::time::Instant::now(),
            limit,
        }
    }

    fn elapsed_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    fn limit_secs(&self) -> u64 {
        self.limit.as_secs()
    }

    fn expired(&self) -> bool {
        self.started.elapsed() > self.limit
    }

    fn remaining(&self) -> Duration {
        self.limit.saturating_sub(self.started.elapsed())
    }

    /// Sleep for `delay`, or for what is left of the budget when that is less.
    async fn pause(&self, delay: Duration) {
        tokio::time::sleep(delay.min(self.remaining())).await;
    }

    /// Sleep until the next poll of a replica that is still starting.
    async fn pause_before_poll(&self) {
        self.pause(poll_interval(self.started.elapsed())).await;
    }
}

/// The node name and ID a replica is told it runs on. The control plane is
/// node 0.
fn replica_node_identity(assignment: &NodeAssignment) -> (String, String) {
    match assignment {
        NodeAssignment::Remote {
            node_name, node_id, ..
        } => (node_name.clone(), node_id.to_string()),
        NodeAssignment::Local => ("control-plane".to_string(), "0".to_string()),
    }
}

/// Docker labels for the log aggregator to discover this container.
/// The collector inspects these labels to enrich log lines with project/env/service context.
/// `sh.temps.managed` marks this as a Temps-managed container for reconciliation.
fn replica_labels(context: &WorkflowContext, service_name: &str) -> HashMap<String, String> {
    let mut labels = HashMap::new();
    labels.insert("sh.temps.managed".to_string(), "true".to_string());
    labels.insert(
        "sh.temps.project_id".to_string(),
        context.project_id.to_string(),
    );
    labels.insert(
        "sh.temps.environment".to_string(),
        context.environment_id.to_string(),
    );
    labels.insert("sh.temps.service".to_string(), service_name.to_string());
    labels.insert(
        "sh.temps.deploy_id".to_string(),
        context.deployment_id.to_string(),
    );
    // Said here, not left to the image: Docker copies an image's labels to
    // its containers, and these two decide whose traffic it is.
    labels.insert(
        temps_workload::labels::KIND.to_string(),
        temps_workload::WorkloadKind::Deployment
            .as_str()
            .to_string(),
    );
    labels.insert(
        temps_workload::labels::OWNER_ID.to_string(),
        context.deployment_id.to_string(),
    );
    labels
}

/// How many host ports a local replica tries before its deployment fails.
const LOCAL_HOST_PORT_ATTEMPTS: u32 = 3;

/// Whether this request names a host port, rather than letting Docker pick
/// one. A public port does not count: it is the one that was claimed, and no
/// other will do.
fn has_a_picked_host_port(request: &DeployRequest) -> bool {
    request
        .port_mappings
        .iter()
        .any(|mapping| mapping.host_port != 0 && !mapping.is_public())
}

/// Where the control plane reaches a replica: a remote node through its
/// private IP and host port, since it cannot resolve a Docker network name
/// there, and a local one through the standard container URL resolution.
fn replica_url(
    assignment: &NodeAssignment,
    container_name: &str,
    container_port: u16,
    host_port: u16,
    path: Option<&str>,
) -> String {
    if let Some(private_addr) = assignment.private_address() {
        format!(
            "http://{}:{}{}",
            temps_core::node_address::url_host(private_addr),
            host_port,
            path.unwrap_or("")
        )
    } else {
        temps_core::DeploymentMode::build_container_url(
            container_name,
            container_port,
            host_port,
            path,
        )
    }
}

/// Where a `tcp` check finds a port that is only published publicly: next to
/// the container when this process shares its network, and otherwise on the
/// address of the server it is published on, never on loopback.
fn public_tcp_address(
    assignment: &NodeAssignment,
    container_name: &str,
    public: &PortMapping,
) -> String {
    match &public.host_ip {
        Some(address) if !(assignment.is_local() && temps_core::DeploymentMode::is_docker()) => {
            format!("{address}:{}", public.host_port)
        }
        _ => format!("{container_name}:{}", public.container_port),
    }
}

/// Stream container logs into the deployment log for a bounded time and line
/// count. Runs detached, so its write failures are ignored: a lost log line
/// never fails a deployment from here.
async fn stream_replica_startup_logs(
    deployer: Arc<dyn ContainerDeployer>,
    container_id: String,
    context: WorkflowContext,
    log_id: Option<String>,
    log_service: Option<Arc<LogService>>,
) {
    // Helper macro to write logs in the background task
    macro_rules! write_log {
        ($level:expr, $msg:expr) => {
            if let (Some(ref log_id), Some(ref log_service)) = (&log_id, &log_service) {
                let _ = log_service
                    .append_structured_log(log_id, $level, $msg.clone())
                    .await;
            }
            let _ = context.log(&$msg).await;
        };
    }

    write_log!(
        LogLevel::Info,
        "📋 Streaming container logs for 15s...".to_string()
    );

    // Ask the selected deployer for logs. For worker assignments this
    // streams through the worker agent instead of opening the control
    // plane's local Docker socket.
    let mut log_stream = match deployer.stream_container_logs(&container_id).await {
        Ok(stream) => stream,
        Err(e) => {
            write_log!(
                LogLevel::Warning,
                format!("⚠️  Cannot stream logs from the container's node: {}", e)
            );
            return;
        }
    };
    let mut line_count = 0;
    let max_lines = 100;
    let timeout = tokio::time::sleep(std::time::Duration::from_secs(15));
    tokio::pin!(timeout);

    loop {
        tokio::select! {
            _ = &mut timeout => {
                write_log!(LogLevel::Info,
                    format!("📋 Log streaming complete ({} lines captured)", line_count));
                break;
            }
            log_result = log_stream.next() => {
                match log_result {
                    Some(log_output) => {
                        let clean_msg = log_output.trim().to_string();
                        if !clean_msg.is_empty() {
                            write_log!(LogLevel::Info,
                                format!("🐳 {}", clean_msg));
                            line_count += 1;

                            if line_count >= max_lines {
                                write_log!(LogLevel::Info,
                                    format!("📋 Log limit reached ({} lines), stopping stream...", max_lines));
                                break;
                            }
                        }
                    }
                    None => {
                        write_log!(LogLevel::Info,
                            format!("📋 Log streaming complete ({} lines captured)", line_count));
                        break;
                    }
                }
            }
        }
    }
}

impl DeployImageJob {
    /// Deploy a single replica of the container
    pub(super) async fn deploy_single_replica(
        &self,
        // Tag resolved for the target node's architecture by the caller — on a
        // multi-arch build this is the per-node tag, not the primary one.
        image_tag: &str,
        context: &WorkflowContext,
        replica_index: u32,
        health_check_override: Option<&str>,
        deployer: &Arc<dyn ContainerDeployer>,
        target: ReplicaTarget<'_>,
    ) -> Result<(String, u16, Option<u16>), WorkflowError> {
        let ReplicaTarget {
            assignment,
            docker_socket_required,
            image_store,
        } = target;

        let PreparedReplica {
            request,
            container_port,
            public_tcp,
            closes_tcp,
            health,
            node_name,
        } = self
            .prepare_replica(image_tag, context, replica_index, assignment)
            .await?;
        let request = self
            .admit_replica_image(request, context, assignment)
            .await?;

        // Asked about the image the container is created from: the image ID
        // the admission check let through when there is one, which the tag
        // may no longer name, and the tag otherwise.
        let checked_image = self
            .require_non_root_image(image_store, &request.image_name, &node_name, context)
            .await?;

        // Last before the create: whatever can fail without touching the
        // running version has passed.
        self.stop_previous_version(context).await?;
        let replica = CreatedReplica {
            context,
            deployer,
            assignment,
            result: self.create_tracked_container(request, deployer).await?,
            container_port,
            public_tcp,
            closes_tcp,
        };

        if let Some(checked) = &checked_image {
            self.confirm_non_root_image(checked, &node_name).await?;
        }
        self.verify_created_replica(&replica, &node_name, docker_socket_required, image_tag)
            .await?;

        // Wait for deployment to be ready (with timeout)
        self.log(context, "Waiting for container to start...".to_string())
            .await?;
        let clock = StartupClock::start(std::time::Duration::from_secs(
            self.config.health_check_timeout_secs,
        ));

        self.wait_for_replica_running(&replica, &clock).await?;
        self.spawn_replica_log_stream(&replica);
        self.wait_for_replica_ready(&replica, &health, health_check_override, &clock)
            .await?;

        let endpoint_url = if container_port.is_none() {
            "background worker (healthy)".to_string()
        } else {
            replica_url(
                assignment,
                &replica.result.container_name,
                replica.result.container_port,
                replica.result.host_port,
                None,
            )
        };
        self.log(
            context,
            format!("✅ Replica {} ready at {}", replica_index + 1, endpoint_url),
        )
        .await?;

        // Return container ID, host port, and container port
        Ok((
            replica.result.container_id,
            replica.result.host_port,
            container_port,
        ))
    }

    /// Prepare phase: decide everything the create call needs. Nothing exists
    /// on any host yet, so a failure here has nothing to clean up.
    async fn prepare_replica(
        &self,
        image_tag: &str,
        context: &WorkflowContext,
        replica_index: u32,
        assignment: &NodeAssignment,
    ) -> Result<PreparedReplica, WorkflowError> {
        // Prepare deployment request using temps-deployer types
        self.log(context, "Deploying container image...".to_string())
            .await?;

        let log_path = std::env::temp_dir().join(format!("deploy_{}.log", self.job_id));
        let health = self.resolve_replica_health(context)?;
        let public_ports = self.claimed_public_ports(context, assignment).await?;
        let closing = match &self.public_ports {
            Some(rollout) => rollout
                .closing_tcp(context.environment_id)
                .await
                .map_err(|error| WorkflowError::JobExecutionFailed(error.to_string()))?,
            None => Vec::new(),
        };
        let closes_tcp = !closing.is_empty();
        // One that is being closed is no more where the app answers HTTP than
        // it was while it was open.
        let claimed: Vec<u16> = public_ports
            .iter()
            .filter(|port| matches!(port.protocol, Protocol::Tcp))
            .map(|port| port.container_port)
            .chain(closing)
            .collect();
        let former = match &self.public_ports {
            Some(rollout) => rollout
                .former_ports(context.environment_id, context.deployment_id)
                .await
                .map_err(|error| WorkflowError::JobExecutionFailed(error.to_string()))?,
            None => FormerPorts::default(),
        };
        let container_port = self
            .resolve_web_port(image_tag, context, assignment, claimed, &former)
            .await?;
        if let (Some(port), true, "http") = (
            self.config.configured_port,
            !public_ports.is_empty(),
            health.kind(true),
        ) {
            self.log(
                context,
                format!(
                    "This deployment also has to answer HTTP on port {port}, because that is the \
                     port in the service's settings. If it serves no web page, clear the port \
                     under Port and health check"
                ),
            )
            .await?;
        }
        let mut port_mappings = self
            .replica_port_mappings(context, assignment, container_port)
            .await?;
        let public_tcp = public_ports
            .iter()
            .find(|port| matches!(port.protocol, Protocol::Tcp))
            .cloned();
        // After the app's own, which is the one the route uses.
        port_mappings.extend(public_ports);
        let resource_limits = self.replica_resource_limits();
        let (node_name, node_id) = replica_node_identity(assignment);
        let mut environment_vars = self
            .replica_environment(
                context,
                assignment,
                (&node_name, node_id),
                replica_index,
                container_port,
            )
            .await?;
        let container_name = self.replica_container_name(replica_index);
        let mut labels = replica_labels(context, &self.config.service_name);
        // What lets a later cleanup prove this container is this install's
        // when the deployment is interrupted before recording it.
        if let (Some(db), Some(config_service)) =
            (self.failed_container_db.as_ref(), &self.config_service)
        {
            labels.extend(
                crate::services::container_ownership::ownership_labels(
                    db.as_ref(),
                    &config_service.data_dir(),
                    &container_name,
                )
                .await,
            );
        }
        self.steer_replica_egress(
            image_tag,
            context,
            assignment,
            &mut environment_vars,
            &mut labels,
        )
        .await?;

        // Last, so it sees every variable the replica gets, whoever set it.
        let (environment_vars, secrets) = self
            .deliver_replica_credentials(context, environment_vars)
            .await?;
        crate::services::credential_delivery::label_delivery(
            &mut labels,
            self.config.credential_delivery,
        );

        let request = DeployRequest {
            image_name: image_tag.to_string(),
            container_name,
            environment_vars,
            secrets,
            port_mappings,
            network_name: None,
            extra_networks: Vec::new(),
            resource_limits,
            // Restarts on a crash, and with the daemon or the host while it
            // runs. Unlike `always`, one Temps stopped stays stopped then:
            // the replicas kept for a failed deployment's logs, for example.
            restart_policy: RestartPolicy::UnlessStopped,
            log_path,
            command: self.config.command.clone(),
            entrypoint: self.config.entrypoint.clone(),
            log_config: self.log_config.clone(),
            labels,
            // ADR 045: the slug, never an instruction. The executing host
            // answers from its own environment whether this project gets
            // `/var/run/docker.sock` — but it may only answer "yes" when the
            // control plane also declared the project, which is what the
            // second field carries. Both halves must agree.
            project_slug: self.config.project_slug.clone(),
            control_plane_grants_socket: self.config.control_plane_grants_socket,
            // The project's container security opt-in, read when the job
            // was built. The executing host applies it in the one hardened
            // host-config function every project container goes through.
            allowed_capabilities: self.config.allowed_capabilities.clone(),
            read_only_root: self.config.read_only_root.clone(),
            // The names this placement's variables were rewritten to. The
            // host creating the container refuses it if its cluster resolver
            // is not answering at that moment (it may have stopped since
            // planning), rather than starting an app that cannot resolve them.
            cluster_dns_hosts: replica_cluster_dns_hosts(
                &self.config.cluster_dns_hosts,
                assignment,
            ),
        };

        Ok(PreparedReplica {
            request,
            container_port,
            public_tcp,
            closes_tcp,
            health,
            node_name,
        })
    }

    /// Split the replica's variables into the container's configured
    /// environment and its secret files, per the environment's
    /// `credential_delivery` (ADR-137).
    ///
    /// Under `env` the variables and the declared secrets are returned as
    /// they are. Under `file` every variable that holds a credential leaves
    /// the environment and becomes a file beside the declared secrets, so
    /// the request this host, a worker or the workload plane creates the
    /// container from carries none of them as a variable. The deployment
    /// log names what moved, never a value.
    async fn deliver_replica_credentials(
        &self,
        context: &WorkflowContext,
        environment_vars: HashMap<String, String>,
    ) -> Result<(HashMap<String, String>, HashMap<String, String>), WorkflowError> {
        let delivered = crate::services::credential_delivery::deliver(
            self.config.credential_delivery,
            environment_vars,
            self.config.secrets.clone(),
            &self.config.secret_variables,
        )
        .map_err(|error| {
            WorkflowError::JobValidationFailed(format!(
                "Deployment {} cannot deliver its credentials as files: {error}",
                context.deployment_id
            ))
        })?;
        if !delivered.moved.is_empty() {
            self.log_at(
                context,
                LogLevel::Info,
                format!(
                    "Delivering {} credential variable(s) as files under {} instead of the \
                     container environment: {}. Each has a <NAME>_FILE variable with its path",
                    delivered.moved.len(),
                    temps_workload_env::SECRETS_DIR,
                    delivered.moved.join(", ")
                ),
            )
            .await?;
        }
        if !delivered.shadowed.is_empty() {
            self.log_at(
                context,
                LogLevel::Warning,
                format!(
                    "Variable(s) {} share a name with a secret: the secret's value is the one \
                     delivered at {}/<NAME>, and the variable's value is not delivered",
                    delivered.shadowed.join(", "),
                    temps_workload_env::SECRETS_DIR
                ),
            )
            .await?;
        }
        Ok((
            delivered.env.into_iter().collect(),
            delivered.secret_files.into_iter().collect(),
        ))
    }

    /// The health probe to run: the repository's `.temps.yaml` when the build
    /// recorded one, then the deployment config, then the default.
    fn resolve_replica_health(
        &self,
        context: &WorkflowContext,
    ) -> Result<HealthCheckConfig, WorkflowError> {
        let repository_health =
            context.get_output::<HealthCheckConfig>(&self.build_job_id, "health")?;
        let health = repository_health
            .or_else(|| self.config.health.clone())
            .unwrap_or_default();
        health.validate().map_err(|reason| {
            WorkflowError::JobValidationFailed(format!(
                "Invalid health probe for deployment {}: {reason}",
                context.deployment_id
            ))
        })?;
        Ok(health)
    }

    /// Determine the actual container port to expose
    /// Priority: explicit environment/project override > Image EXPOSE directive > default
    async fn resolve_replica_container_port(
        &self,
        image_tag: &str,
        context: &WorkflowContext,
        assignment: &NodeAssignment,
        claimed: &[u16],
    ) -> Result<Option<u16>, WorkflowError> {
        if self.config.configured_port.is_some() || assignment.is_local() {
            return Ok(self
                .resolve_container_port(image_tag, context, claimed)
                .await);
        }
        let Some(node_id) = assignment.node_id() else {
            return Ok(self
                .resolve_container_port(image_tag, context, claimed)
                .await);
        };
        let remote = self.remote_deployer_for_node_id(node_id).await?;
        let image = remote.inspect_image(image_tag).await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Cannot determine declared ports for image {image_tag} on node {node_id}: {error}"
            ))
        })?;
        Ok(match image.config {
            Some(config) => config
                .exposed_ports
                .into_iter()
                .filter(|port| !claimed.contains(port))
                .min(),
            None => Some(self.config.port as u16), // Compatibility with older agents.
        })
    }

    /// Where the app answers HTTP, if it does: not on a port that is public
    /// (`claimed`), nor on one that was until it was removed. The image still
    /// has that one in its `EXPOSE`, and a game does not turn into a website
    /// because its port was closed.
    async fn resolve_web_port(
        &self,
        image_tag: &str,
        context: &WorkflowContext,
        assignment: &NodeAssignment,
        claimed: Vec<u16>,
        former: &FormerPorts,
    ) -> Result<Option<u16>, WorkflowError> {
        let not_web = [claimed.as_slice(), former.public_tcp.as_slice()].concat();
        let port = self
            .resolve_replica_container_port(image_tag, context, assignment, &not_web)
            .await?;
        let removed: Vec<String> = former
            .public_tcp
            .iter()
            .filter(|port| !claimed.contains(port))
            .map(u16::to_string)
            .collect();
        if port.is_some() || removed.is_empty() {
            return Ok(port);
        }
        if former.had_web_port {
            // A website would lose its route, so what is left is its port.
            return self
                .resolve_replica_container_port(image_tag, context, assignment, &claimed)
                .await;
        }
        self.log(
            context,
            format!(
                "No web port: container port {} was public until it was removed, so it is not \
                 used for HTTP. If the app serves a website on it, set the port under Port and \
                 health check",
                removed.join(", ")
            ),
        )
        .await?;
        Ok(None)
    }

    /// The bindings of the public ports this environment holds (ADR-143).
    async fn claimed_public_ports(
        &self,
        context: &WorkflowContext,
        assignment: &NodeAssignment,
    ) -> Result<Vec<PortMapping>, WorkflowError> {
        let Some(rollout) = &self.public_ports else {
            return Ok(Vec::new());
        };
        let claimed = rollout
            .take_up(context.environment_id, context.deployment_id)
            .await
            .map_err(|error| WorkflowError::JobExecutionFailed(error.to_string()))?;
        if !claimed.is_empty() {
            // Now, while the running version has not been stopped.
            if let Some(blocker) = crate::services::public_ports::publishing_blocker(
                self.config.workload_mode,
                self.config.replicas,
            ) {
                return Err(WorkflowError::JobExecutionFailed(blocker));
            }
        }
        let mut mappings = Vec::with_capacity(claimed.len());
        for port in claimed {
            // The environment is pinned to the server its ports are on, and
            // the scheduler honours that. Publishing anywhere else would take
            // a port nobody checked.
            if port.node_id != assignment.node_id() {
                let (node_name, node_id) = replica_node_identity(assignment);
                return Err(WorkflowError::JobExecutionFailed(format!(
                    "Public port {} is held on server {}, but this deployment was placed on \
                     '{node_name}' (id={node_id}). Pin the environment to the server that holds \
                     its ports, or remove them",
                    port.public_port,
                    port.node_id.unwrap_or(temps_core::CONTROL_PLANE_NODE_ID),
                )));
            }
            self.log(
                context,
                format!(
                    "🌐 Publishing {} port {} → container port {} ({})",
                    port.transport.as_str().to_uppercase(),
                    port.public_port,
                    port.container_port,
                    port.name
                ),
            )
            .await?;
            mappings.push(crate::services::public_ports::port_mapping(&port));
        }
        Ok(mappings)
    }

    /// Stops the version that runs when the environment holds a public port:
    /// two containers cannot publish one port. It is started again when this
    /// deployment fails.
    async fn stop_previous_version(&self, context: &WorkflowContext) -> Result<(), WorkflowError> {
        let Some(rollout) = &self.public_ports else {
            return Ok(());
        };
        let failed = |error: crate::services::public_ports::RolloutError| {
            WorkflowError::JobExecutionFailed(format!(
                "Could not free the environment's public ports: {error}"
            ))
        };
        if !rollout
            .stops_first(context.environment_id)
            .await
            .map_err(failed)?
        {
            return Ok(());
        }
        let stopping = rollout
            .begin_stop(context.environment_id, context.deployment_id)
            .await
            .map_err(failed)?;
        let names = stopping.names();
        if names.is_empty() {
            return Ok(());
        }
        let grace = rollout.stop_grace(context.environment_id).await;
        self.log(
            context,
            format!(
                "⏸️  Stopping the running version first, because two containers cannot share a \
                 public port: {}. It has {}s to save and exit",
                names.join(", "),
                grace.as_secs()
            ),
        )
        .await?;
        let killed = stopping.stop(grace).await.map_err(failed)?;
        if killed.is_empty() {
            return self
                .log(context, "The running version stopped".to_string())
                .await;
        }
        self.log_at(
            context,
            LogLevel::Warning,
            format!(
                "⚠️  {} did not exit within {}s and was killed: data it had not saved may be \
                 lost. Raise the environment's stop timeout if it needs longer",
                killed.join(", "),
                grace.as_secs()
            ),
        )
        .await
    }

    /// Publish the container port. For local deployments, allocate a port on
    /// this host: the route and the proxy use the recorded port, and Docker can
    /// give a dynamic binding a new port each time the container starts. For
    /// remote deployments, set host_port=0 so Docker on the agent picks an
    /// available port, bound to the node's private address.
    async fn replica_port_mappings(
        &self,
        context: &WorkflowContext,
        assignment: &NodeAssignment,
        container_port: Option<u16>,
    ) -> Result<Vec<PortMapping>, WorkflowError> {
        let host_port = if assignment.is_local() && container_port.is_some() {
            Self::find_available_port()?
        } else {
            0
        };
        self.log(
            context,
            format!(
                "🔌 {} host port: {} → container port: {}",
                if assignment.is_local() {
                    "Allocated"
                } else {
                    "Requesting dynamic"
                },
                if host_port == 0 {
                    "auto".to_string()
                } else {
                    host_port.to_string()
                },
                container_port
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "none (background worker)".to_string())
            ),
        )
        .await?;

        let host_ip = assignment
            .private_address()
            .map(private_remote_bind_address)
            .transpose()?;
        Ok(container_port
            .map(|container_port| PortMapping {
                host_port,
                container_port,
                protocol: Protocol::Tcp,
                host_ip,
            })
            .into_iter()
            .collect())
    }

    /// Convert k8s-style strings ("1000m", "512Mi", "2", "1Gi") into the
    /// numeric ResourceLimits the deployer feeds to bollard. The previous
    /// implementation called `parse::<f64>()` directly, which silently
    /// returned None for any value containing a unit suffix — so even the
    /// builder defaults ("1000m" / "512Mi") never made it to the container.
    fn replica_resource_limits(&self) -> ResourceLimits {
        ResourceLimits {
            cpu_limit: self
                .config
                .resources
                .cpu_limit
                .as_ref()
                .and_then(|s| parse_cpu_cores(s)),
            memory_limit_mb: self
                .config
                .resources
                .memory_limit
                .as_ref()
                .and_then(|s| parse_memory_mb(s)),
            disk_limit_mb: None,
        }
    }

    /// Sends a replica of an environment that records its outbound
    /// connections through this host's egress recorder, by starting it with
    /// the recorder as its HTTP(S) proxy and the label that keeps it in the
    /// recorder's table. Says in the deployment log what was done, and why
    /// when a replica is not recorded: only replicas on this host are, and
    /// only while the recorder serves.
    async fn steer_replica_egress(
        &self,
        image_tag: &str,
        context: &WorkflowContext,
        assignment: &NodeAssignment,
        environment_vars: &mut HashMap<String, String>,
        labels: &mut HashMap<String, String>,
    ) -> Result<(), WorkflowError> {
        use crate::services::egress_recording::RecordedEgress;
        use temps_workload_egress::steering::STEERED_LABEL;

        let recorded = self.config.recorded_egress;
        let (address, installation) = match recorded {
            RecordedEgress::Off => return Ok(()),
            _ if !assignment.is_local() => {
                return self
                    .log(
                        context,
                        "Outbound connection recording is on for this environment, but this \
                         replica runs on a worker node, which does not record yet: its \
                         connections are not recorded"
                            .to_string(),
                    )
                    .await;
            }
            _ if self.config.workload_isolation != temps_workload::Isolation::Process => {
                // The recorder knows a caller by its address on the
                // deployment network, which only a container has: a replica
                // in a microVM or in the node runtime would be sent to a
                // proxy that refuses it, and lose its way out.
                return self
                    .log(
                        context,
                        format!(
                            "Outbound connection recording is on for this environment, but \
                             this replica runs with {} isolation, which does not record yet: \
                             its connections are not recorded",
                            temps_workload_plane::scheduler::isolation_name(
                                self.config.workload_isolation
                            )
                        ),
                    )
                    .await;
            }
            RecordedEgress::NotServing => {
                return self
                    .log(
                        context,
                        "Outbound connection recording is on for this environment, but the \
                         egress recorder is not serving on this node: this replica's \
                         connections are not recorded. Redeploy once it is"
                            .to_string(),
                    )
                    .await;
            }
            RecordedEgress::Proxy(address, installation) => (address, installation),
        };
        // The container starts with its image's `ENV` under its own
        // variables: a proxy the image sets is the workload's own route,
        // which a steered HTTPS_PROXY would replace.
        let (image_routing, image_hosts) = match self.image_routing_variables(image_tag).await {
            Ok(image) => image,
            Err(unknown) => {
                return self
                    .log(
                        context,
                        format!(
                            "Outbound connection recording is on for this environment, but \
                             the image's own proxy settings could not be read ({unknown}), so \
                             they are left as they are: this replica's connections are not \
                             recorded"
                        ),
                    )
                    .await;
            }
        };
        let mut existing = image_routing;
        existing.extend(
            environment_vars
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        );
        let Some(steering) = recorded.variables(&existing, &image_hosts) else {
            return Ok(());
        };
        if !steering.steers() {
            return self
                .log(
                    context,
                    format!(
                        "Outbound connection recording is on for this environment, but the \
                         deployment or its image goes through a proxy of its own ({}), \
                         which is kept: its connections are not recorded",
                        steering.kept.join(", ")
                    ),
                )
                .await;
        }
        let bare_name_variables = steering.bare_name_variables.clone();
        environment_vars.extend(steering.variables);
        labels.insert(
            STEERED_LABEL.to_string(),
            temps_workload_egress::steering::steered_label(installation, address),
        );
        self.log(
            context,
            format!(
                "Recording outbound connections: HTTPS to public destinations goes through \
                 the egress recorder at {address}; plain HTTP and internal addresses stay \
                 direct"
            ),
        )
        .await?;
        if bare_name_variables.is_empty() {
            return Ok(());
        }
        // Clients read a single-label NO_PROXY entry as a suffix as well:
        // said, so a gap in the record is never silent. Named by variable,
        // never by value: a resolved value may be secret.
        self.log(
            context,
            format!(
                "Kept direct because only this replica's network resolves them: the \
                 single-label hosts named by {}. HTTP clients also treat a single-label \
                 host as a domain suffix, so HTTPS to any host ending in .<that name> goes \
                 direct too and is not recorded",
                bare_name_variables.join(", ")
            ),
        )
        .await
    }

    /// The proxy variables `image_tag` sets in its own `ENV`
    /// ([`temps_workload_egress::steering::ROUTING_VARIABLES`]) and its
    /// entries naming internal hosts
    /// ([`temps_workload_egress::steering::image_host_variables`]), read
    /// from this host's image store: a steered replica always runs here.
    async fn image_routing_variables(
        &self,
        image_tag: &str,
    ) -> Result<(HashMap<String, String>, HashMap<String, String>), ImageRoutingUnknown> {
        let builder = self
            .image_builder
            .as_ref()
            .ok_or(ImageRoutingUnknown::NoImageBuilder)?;
        let image = builder
            .inspect_image(image_tag)
            .await
            .map_err(ImageRoutingUnknown::Inspect)?;
        let config = image.config.ok_or(ImageRoutingUnknown::NotReported)?;
        let env = || config.env.iter().map(String::as_str);
        Ok((
            temps_workload_egress::steering::image_routing_variables(env()),
            temps_workload_egress::steering::image_host_variables(env()),
        ))
    }

    /// Use remote environment variables for remote deployments (linked-service
    /// container names rewritten to their internal `*.temps.local` DNS names),
    /// fall back to local env vars.
    async fn replica_environment(
        &self,
        context: &WorkflowContext,
        assignment: &NodeAssignment,
        (node_name, node_id): (&str, String),
        replica_index: u32,
        container_port: Option<u16>,
    ) -> Result<HashMap<String, String>, WorkflowError> {
        // Refuse to start a container that has been handed a connection
        // string which cannot possibly connect. Managed service ports bind
        // to 127.0.0.1 on their own host, so when the planner could not
        // produce a resolvable name there is no working address at all — and
        // a container that boots and then fails to reach its database
        // forever is the exact silent failure this guards. That holds on the
        // control plane too, for a service that runs on a worker.
        let replica_node_id = match assignment {
            NodeAssignment::Remote { node_id, .. } => Some(*node_id),
            NodeAssignment::Local => None,
        };
        if let Some(error) = cross_node_unreachable_error(
            node_name,
            replica_node_id,
            &self.config.cross_node_service_blockers,
        ) {
            tracing::error!("{}", error);
            self.log(context, format!("❌ {}", error)).await?;
            return Err(error);
        }

        let mut environment_vars = if !assignment.is_local() {
            if let Some(ref remote_vars) = self.config.remote_environment_variables {
                tracing::info!(
                    "Using REMOTE environment variables for non-local assignment (has {} remote vars)",
                    remote_vars.len()
                );
                remote_vars.clone()
            } else {
                tracing::warn!(
                    "Non-local assignment but no remote_environment_variables available, using local vars"
                );
                self.config.environment_variables.clone()
            }
        } else {
            tracing::info!("Using LOCAL environment variables for local assignment");
            self.config.environment_variables.clone()
        };

        // Inject this replica's node identity so the workload can report which
        // node (and replica) is serving a given request — useful for debugging
        // multi-node scheduling and load distribution. Set on every node, local
        // or remote.
        environment_vars.insert("TEMPS_NODE_NAME".to_string(), node_name.to_string());
        environment_vars.insert("TEMPS_NODE_ID".to_string(), node_id);
        environment_vars.insert("TEMPS_REPLICA".to_string(), (replica_index + 1).to_string());

        if let Some(container_port) = container_port {
            if let Some(previous) = align_port_env_with_container_port(
                &mut environment_vars,
                self.config.configured_port,
                container_port,
            ) {
                self.log(
                    context,
                    format!(
                        "Setting PORT={} to match the port detected from the image (was {})",
                        container_port, previous
                    ),
                )
                .await?;
            }
        }

        tracing::info!(
            "Deploying container with {} env vars (Postgres host configured: {}, URL configured: {})",
            environment_vars.len(),
            environment_vars.contains_key("POSTGRES_HOST"),
            environment_vars.contains_key("POSTGRES_URL")
        );

        Ok(environment_vars)
    }

    /// Create unique container name for each replica
    fn replica_container_name(&self, replica_index: u32) -> String {
        if self.config.replicas > 1 {
            format!("{}-{}", self.config.service_name, replica_index + 1)
        } else {
            self.config.service_name.clone()
        }
    }

    /// Ask the registered [`ImageAdmission`], if any, whether this replica may
    /// run the image its host holds. An admitted replica is created from the
    /// image ID that was checked. Nothing has been created yet.
    async fn admit_replica_image(
        &self,
        mut request: DeployRequest,
        context: &WorkflowContext,
        assignment: &NodeAssignment,
    ) -> Result<DeployRequest, WorkflowError> {
        let Some(admission) = &self.image_admission else {
            return Ok(request);
        };
        let host = match assignment {
            NodeAssignment::Local => self
                .image_builder
                .clone()
                .ok_or_else(|| "this process has no image store".into()),
            NodeAssignment::Remote { node_id, .. } => {
                match self.remote_deployer_for_node_id(*node_id).await {
                    Ok(remote) => Ok(remote as Arc<dyn temps_deployer::ImageBuilder>),
                    Err(error) => Err(error.into()),
                }
            }
        };
        let image = request.image_name.clone();
        let check = check_image(
            admission.as_ref(),
            host,
            self.image_builder.as_deref(),
            &image,
            ImageUse {
                project_id: context.project_id,
                environment_id: context.environment_id,
                deployment_id: context.deployment_id,
                node_id: assignment.node_id(),
            },
        );
        let explained = explained_when_slow(check, async {
            let message = format!(
                "Image '{image}' is being checked before it starts. This can take several minutes."
            );
            if let Err(error) = self.log(context, message).await {
                tracing::warn!(deployment_id = context.deployment_id, %error, "Could not log");
            }
        });
        let checked = tokio::time::timeout(DEPLOYMENT_CHECK_TIMEOUT, explained)
            .await
            .unwrap_or_else(|_| {
                Err(ImageCheckError::TooSlow {
                    image: image.clone(),
                    minutes: DEPLOYMENT_CHECK_TIMEOUT.as_secs() / 60,
                })
            });
        match checked {
            Ok(None) => Ok(request),
            Ok(Some(image_id)) => {
                self.log(context, format!("Image '{image}' was checked: {image_id}"))
                    .await?;
                request.image_name = image_id;
                Ok(request)
            }
            Err(error) => {
                tracing::warn!(
                    deployment_id = context.deployment_id,
                    %error,
                    "Refused to create a container from an image"
                );
                Err(match error {
                    ImageCheckError::Refused { .. } => WorkflowError::ImageRefused {
                        reason: error.to_string(),
                    },
                    _ => WorkflowError::JobExecutionFailed(error.to_string()),
                })
            }
        }
    }

    /// Create phase: the one place a replica's container comes into existence.
    /// Nothing fallible may run between the create and `track_container`.
    async fn create_tracked_container(
        &self,
        mut request: DeployRequest,
        deployer: &Arc<dyn ContainerDeployer>,
    ) -> Result<DeployResult, WorkflowError> {
        let mut attempt = 1;
        let deploy_result = loop {
            match deployer.deploy_container(request.clone()).await {
                Ok(result) => break result,
                // The port this job picked is free until Docker binds it, so
                // something else can take it first. A dynamic binding (port 0)
                // has no port to pick again.
                Err(error)
                    if attempt < LOCAL_HOST_PORT_ATTEMPTS
                        && has_a_picked_host_port(&request)
                        && is_port_conflict_error(&error.to_string()) =>
                {
                    let host_port = Self::find_available_port()?;
                    tracing::warn!(
                        container = %request.container_name,
                        attempt,
                        host_port,
                        error = %error,
                        "Replica's host port was taken before Docker could bind it; retrying with \
                         another port"
                    );
                    for mapping in &mut request.port_mappings {
                        if mapping.host_port != 0 && !mapping.is_public() {
                            mapping.host_port = host_port;
                        }
                    }
                    attempt += 1;
                }
                Err(error) => {
                    return Err(WorkflowError::JobExecutionFailed(format!(
                        "Failed to deploy container: {}",
                        error
                    )));
                }
            }
        };

        // Store both the ID and its owning deployer before status checks,
        // startup log streaming, health checks, or ANY other fallible work —
        // including the ADR-045 audit and logging below. A container that
        // exists but is not tracked cannot be cleaned up, and the socket-
        // mounted case is the worst one to leak: a transient log-write error
        // would otherwise strand a running, root-equivalent container.
        self.track_container(deploy_result.container_id.clone(), deployer.clone());

        // A steered replica reaches the network through the recorder, which
        // knows a caller by its address. Docker assigned that address just
        // now, so the recorder is told at once instead of on its next pass:
        // the application's first connection must already find it. It
        // rediscovers: recording may have been turned off since this
        // replica was planned, and the replica still goes through it.
        if request
            .labels
            .contains_key(temps_workload_egress::steering::STEERED_LABEL)
        {
            if let Some(recorder) = &self.egress_recorder {
                recorder.rediscover().await;
            }
        }

        Ok(deploy_result)
    }

    /// Verify phase: compare what the host says it did with what this
    /// placement requires, then make the container a retention candidate.
    async fn verify_created_replica(
        &self,
        replica: &CreatedReplica<'_>,
        node_name: &str,
        docker_socket_required: bool,
        image_tag: &str,
    ) -> Result<(), WorkflowError> {
        self.enforce_replica_docker_socket(replica, node_name, docker_socket_required)
            .await?;
        self.confirm_private_replica_binding(replica).await?;
        {
            let mut candidates =
                lock_deployment_state(&self.failed_candidates, "failed_candidates");
            candidates.push(FailedContainerCandidate {
                container_id: replica.result.container_id.clone(),
                container_name: replica.result.container_name.clone(),
                container_port: replica.container_port,
                host_port: replica.result.host_port,
                image_name: image_tag.to_string(),
                node_id: replica.assignment.node_id(),
            });
        }

        self.log(
            replica.context,
            format!("Deployment created: {}", replica.result.container_id),
        )
        .await
    }

    async fn enforce_replica_docker_socket(
        &self,
        replica: &CreatedReplica<'_>,
        node_name: &str,
        docker_socket_required: bool,
    ) -> Result<(), WorkflowError> {
        let context = replica.context;
        // ADR 045: the executing host reports back whether it actually mounted
        // `/var/run/docker.sock`. Audited here rather than inferred from the
        // control plane's view, because only that host knows its own grant —
        // and this record is the only durable evidence that a given container
        // was root-equivalent on a given machine.
        if replica.result.docker_socket_mounted {
            self.audit_docker_socket_mount(context, node_name).await;
            self.persist_docker_socket_mounted(context).await;
            self.log(
                context,
                format!(
                    "⚠️  Host Docker socket mounted into this container on '{}' — this \
                     project is granted host Docker access there and is root-equivalent on \
                     that machine (ADR 045)",
                    node_name
                ),
            )
            .await?;
        }

        // ADR 045: the scheduler placed this replica here *because* the
        // project requires the socket, and the host started it without one.
        // Either that host's own `TEMPS_DOCKER_SOCKET_PROJECTS` disagrees with
        // the control plane's declaration (a half-applied config change, or an
        // agent that was never restarted) or the gate was bypassed. Accepting
        // it would leave the workload running with none of the access it
        // exists for, reported as healthy.
        //
        // Checked after `track_container` so the container this rejects is
        // torn down with the rest of the failed deployment rather than left
        // running untracked.
        if docker_socket_required && !replica.result.docker_socket_mounted {
            let error = WorkflowError::DockerSocketNotMounted {
                node: node_name.to_string(),
                project_slug: self
                    .config
                    .project_slug
                    .clone()
                    .unwrap_or_else(|| self.config.service_name.clone()),
                env: temps_core::docker_socket_grant::DOCKER_SOCKET_PROJECTS_ENV,
            };
            tracing::error!(
                node = %node_name,
                container_id = %replica.result.container_id,
                project_slug = self.config.project_slug.as_deref().unwrap_or("<unknown>"),
                "Gated deployment started without the host Docker socket"
            );
            // The deploy log is the only place the user sees this.
            self.log(context, format!("❌ {}", error)).await?;
            return Err(error);
        }
        Ok(())
    }

    /// A rolling-upgrade cluster may still have an older agent that ignores
    /// PortMapping.host_ip. Inspect what Docker actually published before
    /// this container becomes eligible for retention; fail closed if the
    /// worker cannot prove a private-only bind.
    async fn confirm_private_replica_binding(
        &self,
        replica: &CreatedReplica<'_>,
    ) -> Result<(), WorkflowError> {
        let Some(expected_host_ip) = replica
            .assignment
            .private_address()
            .filter(|_| replica.container_port.is_some())
        else {
            return Ok(());
        };
        let private_host_ip = private_remote_bind_address(expected_host_ip)?;
        let binding_is_private = replica
            .deployer
            .get_container_info(&replica.result.container_id)
            .await
            .map(|info| {
                confirms_private_port_binding(
                    &info.ports,
                    replica.result.container_port,
                    replica.result.host_port,
                    &private_host_ip,
                )
            })
            .unwrap_or(false);
        if !binding_is_private {
            self.retention_forbidden.store(true, Ordering::Release);
            return Err(WorkflowError::JobExecutionFailed(format!(
                "Worker did not confirm that container {} is bound only to private address {}; refusing to retain or route it. Upgrade the Temps agent on this node.",
                replica.result.container_id, private_host_ip
            )));
        }
        Ok(())
    }

    fn replica_inspection_timeout(
        &self,
        replica: &CreatedReplica<'_>,
        clock: &StartupClock,
        operation: &str,
        last_error: Option<&temps_deployer::DeployerError>,
    ) -> WorkflowError {
        let (node_name, node_id) = replica_node_identity(replica.assignment);
        let cause = last_error.map_or_else(
            || "The inspection did not complete before the startup deadline".to_string(),
            |error| format!("Last inspection failed: {error}"),
        );
        WorkflowError::JobExecutionFailed(format!(
            "Deployment {} job '{}': container {} could not be inspected within the startup timeout \
             while {operation} on node '{node_name}' (id={node_id}; limit {}s, waited {}s). {cause}",
            replica.context.deployment_id, self.job_id, replica.result.container_id,
            clock.limit_secs(), clock.elapsed_secs(),
        ))
    }

    /// Wait-for-running phase: poll until Docker reports the container running,
    /// failing on an exit, a crash loop, or the startup budget running out.
    async fn wait_for_replica_running(
        &self,
        replica: &CreatedReplica<'_>,
        clock: &StartupClock,
    ) -> Result<(), WorkflowError> {
        let context = replica.context;
        let deployer = replica.deployer;
        let container_id = replica.result.container_id.as_str();
        // An inspection that stalls until the deadline says nothing about why;
        // the error from the attempt before it usually does (e.g. permission
        // denied), so carry it until an inspection succeeds.
        let mut last_inspection_error: Option<temps_deployer::DeployerError> = None;
        let mut report = StartupThrottle::default();
        loop {
            // Try to get container info, but don't fail hard if it can't be found
            // (container might have been removed by Docker or other processes)
            let container_info = match tokio::time::timeout(
                clock.remaining(),
                deployer.get_container_info(container_id),
            )
            .await
            .map_err(|_| {
                self.replica_inspection_timeout(
                    replica,
                    clock,
                    "waiting for the container to run",
                    last_inspection_error.as_ref(),
                )
            })? {
                Ok(info) => {
                    last_inspection_error = None;
                    info
                }
                Err(e) => {
                    // Container not found - might have been removed, but that's okay
                    // Log a warning but don't fail the deployment
                    if report.due() {
                        tracing::warn!(
                            "Cannot verify container {} during deployment - container may have been removed: {}",
                            container_id,
                            e
                        );
                        self.log(
                            context,
                            format!(
                                "⏳ Container status check failed (may have been removed): {}",
                                e
                            ),
                        )
                        .await?;
                    }

                    // Wait a bit and try again, but don't fail if we can't verify
                    if clock.expired() {
                        return Err(self.replica_inspection_timeout(
                            replica,
                            clock,
                            "waiting for the container to run",
                            Some(&e),
                        ));
                    }
                    last_inspection_error = Some(e);
                    clock.pause_before_poll().await;
                    continue;
                }
            };

            if container_info.restart_count.unwrap_or(0) >= CRASH_LOOP_RESTART_THRESHOLD {
                let finding = self
                    .diagnose_startup_failure(
                        context,
                        deployer.as_ref(),
                        container_id,
                        container_info.exit_code,
                    )
                    .await;
                return Err(WorkflowError::JobExecutionFailed(annotated(
                    finding,
                    container_crash_loop_message(
                        &container_info,
                        container_info.restart_count.unwrap_or(0),
                    ),
                )));
            }
            match container_info.status {
                DeployerContainerStatus::Running => {
                    self.log(context, "✅ Container is running".to_string())
                        .await?;
                    return Ok(());
                }
                DeployerContainerStatus::Exited | DeployerContainerStatus::Dead => {
                    let finding = self
                        .diagnose_startup_failure(
                            context,
                            deployer.as_ref(),
                            container_id,
                            container_info.exit_code,
                        )
                        .await;
                    let message = annotated(
                        finding,
                        container_exit_failure_message(&container_info, clock.elapsed_secs()),
                    );
                    self.log(context, format!("❌ {message}")).await?;
                    return Err(WorkflowError::JobExecutionFailed(message));
                }
                DeployerContainerStatus::Created => {
                    self.keep_waiting_for_replica_start(
                        context,
                        clock,
                        "created",
                        &container_info.status,
                        &mut report,
                    )
                    .await?;
                }
                _ => {
                    let state = format!("{:?}", container_info.status);
                    self.keep_waiting_for_replica_start(
                        context,
                        clock,
                        &state,
                        &container_info.status,
                        &mut report,
                    )
                    .await?;
                }
            }
        }
    }

    async fn keep_waiting_for_replica_start(
        &self,
        context: &WorkflowContext,
        clock: &StartupClock,
        state: &str,
        status: &DeployerContainerStatus,
        report: &mut StartupThrottle,
    ) -> Result<(), WorkflowError> {
        if clock.expired() {
            let message = format!(
                "Container took too long to start: still in Docker state '{state}' \
                 after waiting {}s (readiness limit of {}s)",
                clock.elapsed_secs(),
                clock.limit_secs()
            );
            self.log(context, format!("⏱️  {message}")).await?;
            return Err(WorkflowError::JobExecutionFailed(message));
        }
        if report.due() {
            self.log(
                context,
                format!("Container status: {:?}, waiting...", status),
            )
            .await?;
        }
        clock.pause_before_poll().await;
        Ok(())
    }

    /// Log phase: stream container logs in background (non-blocking), which
    /// runs concurrently with health checks. The handle is stored for cleanup
    /// on cancellation.
    fn spawn_replica_log_stream(&self, replica: &CreatedReplica<'_>) {
        let log_task = tokio::spawn(stream_replica_startup_logs(
            replica.deployer.clone(),
            replica.result.container_id.clone(),
            replica.context.clone(),
            self.log_id.clone(),
            self.log_service.clone(),
        ));

        let mut task_handle = lock_deployment_state(&self.log_stream_task, "log_stream_task");
        *task_handle = Some(log_task);
    }

    /// Precedence (highest first):
    ///   1. explicit deploy-time override (config.health_check_path_override) —
    ///      set by image/static deploys that can't read .temps.yaml
    ///   2. .temps.yaml health.path (build job output, passed as health_check_override)
    ///   3. default config.health_check_path ("/" unless explicitly cleared)
    fn effective_replica_health_path(&self, health_check_override: Option<&str>) -> Option<String> {
        self.config
            .health_check_path_override
            .clone()
            .or_else(|| health_check_override.map(String::from))
            .or_else(|| self.config.health.as_ref().map(|h| h.path.clone()))
            .or_else(|| self.config.health_check_path.clone())
    }

    /// Readiness phase: wait for the application to be ready.
    /// When no path resolves, skip HTTP health checks: only the container running
    /// status from the previous phase gates the deploy. Rollbacks and promotions
    /// must not opt into this: they run the reused image against the target
    /// environment's current variables, so having passed once proves nothing.
    async fn wait_for_replica_ready(
        &self,
        replica: &CreatedReplica<'_>,
        health: &HealthCheckConfig,
        health_check_override: Option<&str>,
        clock: &StartupClock,
    ) -> Result<(), WorkflowError> {
        let effective_health_path = self.effective_replica_health_path(health_check_override);
        let kind = health.kind(replica.container_port.is_some());
        // A game whose only TCP port is public has no route, and still a port
        // that a `tcp` check can knock on.
        let listens =
            replica.container_port.is_some() || (kind == "tcp" && replica.public_tcp.is_some());
        if kind == "tcp" && !listens && self.may_run_without_a_port(replica).await? {
            // Failing here would bring back the version that has the port
            // open, and later ones, which cannot all be edited first: a
            // rollback, or a move away from a server that is down.
            self.log(
                replica.context,
                "health.type: tcp has no port left to connect to, because the public one was \
                 removed: checking that the container stays up instead. Set health.type: process \
                 to make that the check"
                    .to_string(),
            )
            .await?;
            let health = HealthCheckConfig {
                probe_type: Some("process".to_string()),
                ..health.clone()
            };
            return self
                .probe_replica_without_http(replica, &health, clock)
                .await;
        }
        if matches!(kind, "http" | "tcp") && !listens {
            return Err(WorkflowError::JobValidationFailed(format!("health.type: {kind} requires a declared port; for a background worker set health.type: process")));
        }
        if kind != "http" {
            self.probe_replica_without_http(replica, health, clock)
                .await
        } else if let Some(ref health_path) = effective_health_path {
            self.probe_replica_over_http(replica, health_path, clock)
                .await
        } else {
            self.log(
                replica.context,
                "Health check path not configured - skipping HTTP health checks (container is running)".to_string(),
            )
            .await
        }
    }

    /// Whether a `tcp` check without a port is what removing a public port
    /// leaves behind. A worker that never had one still fails, and so does a
    /// website that forgot to declare its own: it would lose its route.
    async fn may_run_without_a_port(
        &self,
        replica: &CreatedReplica<'_>,
    ) -> Result<bool, WorkflowError> {
        if replica.closes_tcp {
            return Ok(true);
        }
        let Some(rollout) = &self.public_ports else {
            return Ok(false);
        };
        rollout
            .former_ports(
                replica.context.environment_id,
                replica.context.deployment_id,
            )
            .await
            .map(|former| former.only_public())
            .map_err(|error| WorkflowError::JobExecutionFailed(error.to_string()))
    }

    async fn probe_replica_without_http(
        &self,
        replica: &CreatedReplica<'_>,
        health: &HealthCheckConfig,
        clock: &StartupClock,
    ) -> Result<(), WorkflowError> {
        let address = match (replica.container_port, &replica.public_tcp) {
            (Some(port), _) => {
                let url = replica_url(
                    replica.assignment,
                    &replica.result.container_name,
                    port,
                    replica.result.host_port,
                    None,
                );
                Some(url.trim_start_matches("http://").to_string())
            }
            // Only when asked for: without a route the default is `process`.
            (None, Some(public)) if health.kind(false) == "tcp" => Some(public_tcp_address(
                replica.assignment,
                &replica.result.container_name,
                public,
            )),
            (None, _) => None,
        };
        let mut observed_exit_code = None;
        if let Err(error) = wait_for_non_http_probe_observing(
            replica.deployer.as_ref(),
            &replica.result.container_id,
            health,
            address.as_deref(),
            clock.remaining(),
            Some((self, replica.context)),
            &mut observed_exit_code,
        )
        .await
        {
            // Recognise an entrypoint exec failure from the exit code of the
            // inspection that failed the probe: a later one can already see
            // the next attempt. Only a failure without one (a probe timeout,
            // an exec failure) reads it again, best-effort.
            let exit_code = match observed_exit_code {
                Some(code) => Some(code),
                None => tokio::time::timeout(
                    Duration::from_secs(10),
                    replica
                        .deployer
                        .get_container_info(&replica.result.container_id),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .and_then(|info| info.exit_code),
            };
            let finding = self
                .diagnose_startup_failure(
                    replica.context,
                    replica.deployer.as_ref(),
                    &replica.result.container_id,
                    exit_code,
                )
                .await;
            return Err(match error {
                WorkflowError::JobExecutionFailed(message) => {
                    WorkflowError::JobExecutionFailed(annotated(finding, message))
                }
                other => other,
            });
        }
        Ok(())
    }

    async fn probe_replica_over_http(
        &self,
        replica: &CreatedReplica<'_>,
        health_path: &str,
        clock: &StartupClock,
    ) -> Result<(), WorkflowError> {
        let context = replica.context;
        self.log(
            context,
            "Waiting for application to be ready...".to_string(),
        )
        .await?;
        let health_check_url = replica_url(
            replica.assignment,
            &replica.result.container_name,
            replica.result.container_port,
            replica.result.host_port,
            Some(health_path),
        );
        self.log(context, format!("Health check URL: {}", health_check_url))
            .await?;

        // Whether the current probe was answered with a redirect: the error of
        // one that leads nowhere does not say that the application served it.
        let redirected = Arc::new(AtomicBool::new(false));
        let saw_redirect = redirected.clone();
        let client = temps_core::http_client::client_builder()
            .timeout(std::time::Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                saw_redirect.store(true, Ordering::Relaxed);
                reqwest::redirect::Policy::default().redirect(attempt)
            }))
            .build()
            .map_err(|e| {
                WorkflowError::JobExecutionFailed(format!("Failed to create HTTP client: {}", e))
            })?;

        let mut consecutive_successes = 0;
        let required_successes = 2; // Require 2 consecutive successful connections

        // What the last failed probe saw, so a timeout can say *why* the
        // app never became ready instead of a bare "timed out".
        let mut probe = ReadinessProbeState::default();
        let probe_port = replica.result.container_port;
        let mut unhealthy_probes = 0;
        // One each, so that an application that starts answering with an error
        // is reported at once and not hidden behind the refusals before it.
        let mut unreachable_report = StartupThrottle::default();
        let mut unhealthy_report = StartupThrottle::default();
        let mut inspection = StartupThrottle::default();
        let mut last_restart_count = None;

        loop {
            // Check for overall timeout
            if clock.expired() {
                let message = probe.timeout_message(
                    probe_port,
                    health_path,
                    clock.limit_secs(),
                    clock.elapsed_secs(),
                );
                self.log(context, format!("⏱️  {message}")).await?;
                return Err(WorkflowError::JobExecutionFailed(message));
            }

            // Always inspect before the probe that would confirm readiness;
            // otherwise probing faster must not inspect more often.
            if inspection.due() || consecutive_successes > 0 {
                let restart_count = self.fail_if_replica_stopped(replica, clock).await?;
                if last_restart_count.is_some_and(|last| last != restart_count) {
                    // The process that answered is gone; its successor has to
                    // pass both probes itself.
                    consecutive_successes = 0;
                }
                last_restart_count = Some(restart_count);
            }

            let request_budget = clock.remaining().min(Duration::from_secs(5));
            redirected.store(false, Ordering::Relaxed);
            match client
                .get(&health_check_url)
                .timeout(request_budget)
                .send()
                .await
            {
                Ok(response) => {
                    let status = response.status();

                    // Any HTTP response means the server is running.
                    // 2xx, 3xx, 404, and 405 are all valid — the health check
                    // path may not exist but the server is up and responding.
                    // Only 5xx indicates a real problem.
                    let is_healthy = http_probe_status_is_healthy(status);
                    probe.responded = true;
                    if is_healthy {
                        consecutive_successes += 1;
                        unhealthy_probes = 0;

                        let message = format!(
                            "Health check passed - server healthy with status {} ({}/{})",
                            status, consecutive_successes, required_successes
                        );
                        if let (Some(ref log_id), Some(ref log_service)) =
                            (&self.log_id, &self.log_service)
                        {
                            log_service
                                .append_structured_log(log_id, LogLevel::Success, message.clone())
                                .await
                                .map_err(|e| {
                                    WorkflowError::Other(format!("Failed to write log: {}", e))
                                })?;
                        }
                        context.log(&message).await?;

                        if consecutive_successes >= required_successes {
                            self.log(context, "Application is ready and healthy!".to_string())
                                .await?;
                            return Ok(());
                        }
                        clock.pause(CONFIRMATION_DELAY).await;
                    } else {
                        // 4xx, 5xx = application error
                        consecutive_successes = 0;
                        probe.last_failure = Some(format!("HTTP {status}"));

                        if unhealthy_report.due() {
                            self.log(
                                context,
                                format!(
                                    "Health check failed - server returned error status {} (not healthy), retrying... ({}/{}s)",
                                    status, clock.elapsed_secs(), clock.limit_secs()
                                ),
                            )
                            .await?;
                        }
                        unhealthy_probes += 1;
                        clock.pause(unhealthy_retry_delay(unhealthy_probes)).await;
                    }
                }
                Err(e) => {
                    consecutive_successes = 0; // Reset counter on connection error
                    probe.record_transport_error(&e, request_budget);
                    if unreachable_report.due() {
                        self.log(
                            context,
                            format!("Connectivity check failed ({}), retrying...", e),
                        )
                        .await?;
                    }
                    if e.is_timeout() || redirected.load(Ordering::Relaxed) {
                        // The application served this probe.
                        unhealthy_probes += 1;
                        clock.pause(unhealthy_retry_delay(unhealthy_probes)).await;
                    } else {
                        clock.pause_before_poll().await;
                    }
                }
            }
        }
    }

    /// Check if container is still running (it may have crashed).
    /// This prevents waiting the full timeout for a container that
    /// already exited — or that Docker keeps restarting, which
    /// `RestartPolicy::UnlessStopped` reports as running between crashes.
    /// Returns how often Docker has restarted it.
    async fn fail_if_replica_stopped(
        &self,
        replica: &CreatedReplica<'_>,
        clock: &StartupClock,
    ) -> Result<i64, WorkflowError> {
        let context = replica.context;
        let container_id = replica.result.container_id.as_str();
        let container_info = tokio::time::timeout(
            clock.remaining(),
            replica.deployer.get_container_info(container_id),
        )
        .await
        .map_err(|_| {
            self.replica_inspection_timeout(replica, clock, "inspecting before an HTTP probe", None)
        })?
        .map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Cannot evaluate HTTP probe for container {}: {error}",
                container_id
            ))
        })?;
        let restarts = container_info.restart_count.unwrap_or(0);
        match container_info.status {
            DeployerContainerStatus::Exited | DeployerContainerStatus::Dead => {
                let finding = self
                    .diagnose_startup_failure(
                        context,
                        replica.deployer.as_ref(),
                        container_id,
                        container_info.exit_code,
                    )
                    .await;
                let message = annotated(
                    finding,
                    container_exit_failure_message(&container_info, clock.elapsed_secs()),
                );
                self.log(context, format!("❌ {message}")).await?;
                Err(WorkflowError::JobExecutionFailed(message))
            }
            _ if restarts >= CRASH_LOOP_RESTART_THRESHOLD => {
                let finding = self
                    .diagnose_startup_failure(
                        context,
                        replica.deployer.as_ref(),
                        container_id,
                        container_info.exit_code,
                    )
                    .await;
                let message = annotated(
                    finding,
                    container_crash_loop_message(&container_info, restarts),
                );
                self.log(context, format!("❌ {message}")).await?;
                Err(WorkflowError::JobExecutionFailed(message))
            }
            _ => {
                // Container is still running, continue with connectivity checks
                Ok(restarts)
            }
        }
    }
}

/// Why an image's own proxy settings are unknown, so a replica is not
/// steered over them.
#[derive(Debug, thiserror::Error)]
enum ImageRoutingUnknown {
    #[error("this host has no image builder to inspect the image with")]
    NoImageBuilder,
    #[error("inspecting the image failed: {0}")]
    Inspect(temps_deployer::BuilderError),
    #[error("the image store did not report the image's configuration")]
    NotReported,
}

/// The rewritten internal DNS names a replica's variables carry where it
/// lands: the control-plane list on the control plane, the worker list on a
/// worker.
fn replica_cluster_dns_hosts(
    hosts: &crate::services::workflow_planner::ClusterDnsHosts,
    assignment: &NodeAssignment,
) -> Vec<String> {
    match assignment {
        NodeAssignment::Local => hosts.control_plane.clone(),
        NodeAssignment::Remote { .. } => hosts.worker.clone(),
    }
}

#[cfg(test)]
mod tests;
