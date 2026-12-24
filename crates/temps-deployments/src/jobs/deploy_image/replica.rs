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

use crate::services::NodeAssignment;

/// What the create call needs, decided before anything exists on a host.
struct PreparedReplica {
    request: DeployRequest,
    container_port: Option<u16>,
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

/// Whether this request names a host port, rather than letting Docker pick one.
fn has_a_picked_host_port(request: &DeployRequest) -> bool {
    request
        .port_mappings
        .iter()
        .any(|mapping| mapping.host_port != 0)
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
            health,
            node_name,
        } = self
            .prepare_replica(image_tag, context, replica_index, assignment)
            .await?;

        let checked_image = self
            .require_non_root_image(image_store, image_tag, &node_name, context)
            .await?;

        let replica = CreatedReplica {
            context,
            deployer,
            assignment,
            result: self.create_tracked_container(request, deployer).await?,
            container_port,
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
        let container_port = self
            .resolve_replica_container_port(image_tag, context, assignment)
            .await?;
        let port_mappings = self
            .replica_port_mappings(context, assignment, container_port)
            .await?;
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
    ) -> Result<Option<u16>, WorkflowError> {
        if self.config.configured_port.is_some() || assignment.is_local() {
            return Ok(self.resolve_container_port(image_tag, context).await);
        }
        let Some(node_id) = assignment.node_id() else {
            return Ok(self.resolve_container_port(image_tag, context).await);
        };
        let remote = self.remote_deployer_for_node_id(node_id).await?;
        let image = remote.inspect_image(image_tag).await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Cannot determine declared ports for image {image_tag} on node {node_id}: {error}"
            ))
        })?;
        Ok(match image.config {
            Some(config) => config.exposed_ports.into_iter().min(),
            None => Some(self.config.port as u16), // Compatibility with older agents.
        })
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
                        if mapping.host_port != 0 {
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
                    clock.pause(Duration::from_secs(5)).await;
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
        self.log(
            context,
            format!("Container status: {:?}, waiting...", status),
        )
        .await?;
        clock.pause(Duration::from_secs(5)).await;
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
        if matches!(kind, "http" | "tcp") && replica.container_port.is_none() {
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

    async fn probe_replica_without_http(
        &self,
        replica: &CreatedReplica<'_>,
        health: &HealthCheckConfig,
        clock: &StartupClock,
    ) -> Result<(), WorkflowError> {
        let address = replica.container_port.map(|port| {
            let url = replica_url(
                replica.assignment,
                &replica.result.container_name,
                port,
                replica.result.host_port,
                None,
            );
            url.trim_start_matches("http://").to_string()
        });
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

        let client = temps_core::http_client::client_builder()
            .timeout(std::time::Duration::from_secs(5))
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

            self.fail_if_replica_stopped(replica, clock).await?;

            let request_budget = clock.remaining().min(Duration::from_secs(5));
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
                        clock.pause(Duration::from_secs(2)).await;
                    } else {
                        // 4xx, 5xx = application error
                        consecutive_successes = 0;
                        probe.last_failure = Some(format!("HTTP {status}"));

                        self.log(
                            context,
                            format!(
                                "Health check failed - server returned error status {} (not healthy), retrying... ({}/{}s)",
                                status, clock.elapsed_secs(), clock.limit_secs()
                            ),
                        )
                        .await?;
                        clock.pause(Duration::from_secs(5)).await;
                    }
                }
                Err(e) => {
                    consecutive_successes = 0; // Reset counter on connection error
                    probe.record_transport_error(&e);
                    self.log(
                        context,
                        format!("Connectivity check failed ({}), retrying...", e),
                    )
                    .await?;
                    clock.pause(Duration::from_secs(5)).await;
                }
            }
        }
    }

    /// Check if container is still running (it may have crashed).
    /// This prevents waiting the full timeout for a container that
    /// already exited — or that Docker keeps restarting, which
    /// `RestartPolicy::UnlessStopped` reports as running between crashes.
    async fn fail_if_replica_stopped(
        &self,
        replica: &CreatedReplica<'_>,
        clock: &StartupClock,
    ) -> Result<(), WorkflowError> {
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
                Ok(())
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
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicBool;
    use temps_deployer::{ContainerInfo, ContainerStats, DeployerError, ExecResult};

    const CONTAINER_ID: &str = "replica-container";

    /// A local image store whose one image declares `env` (`None`: it does
    /// not report its configuration).
    struct ImageWithEnv(Option<Vec<String>>);

    #[async_trait]
    impl temps_deployer::ImageBuilder for ImageWithEnv {
        async fn build_image(
            &self,
            _request: temps_deployer::BuildRequest,
        ) -> Result<temps_deployer::BuildResult, temps_deployer::BuilderError> {
            unimplemented!("not used")
        }

        async fn build_image_with_callback(
            &self,
            _request: temps_deployer::BuildRequestWithCallback,
        ) -> Result<temps_deployer::BuildResult, temps_deployer::BuilderError> {
            unimplemented!("not used")
        }

        async fn import_image(
            &self,
            _image_path: std::path::PathBuf,
            _tag: &str,
        ) -> Result<String, temps_deployer::BuilderError> {
            unimplemented!("not used")
        }

        async fn save_image(
            &self,
            _image_name: &str,
            _output_path: &std::path::Path,
        ) -> Result<(), temps_deployer::BuilderError> {
            unimplemented!("not used")
        }

        async fn extract_from_image(
            &self,
            _image_name: &str,
            _source_path: &str,
            _destination_path: &std::path::Path,
        ) -> Result<(), temps_deployer::BuilderError> {
            unimplemented!("not used")
        }

        async fn list_images(&self) -> Result<Vec<String>, temps_deployer::BuilderError> {
            unimplemented!("not used")
        }

        async fn remove_image(
            &self,
            _image_name: &str,
        ) -> Result<(), temps_deployer::BuilderError> {
            unimplemented!("not used")
        }

        async fn inspect_image(
            &self,
            image_name: &str,
        ) -> Result<temps_deployer::ImageInfo, temps_deployer::BuilderError> {
            Ok(temps_deployer::ImageInfo {
                id: format!("sha256:{image_name}"),
                architecture: "amd64".to_string(),
                os: "linux".to_string(),
                platform: "linux/amd64".to_string(),
                size_bytes: 1,
                tags: vec![image_name.to_string()],
                created: None,
                working_dir: None,
                config: self.0.clone().map(|env| temps_deployer::ImageConfig {
                    exposed_ports: Vec::new(),
                    user: None,
                    user_omitted: false,
                    env,
                    entrypoint: Vec::new(),
                }),
            })
        }

        fn get_native_platform(&self) -> String {
            "linux/amd64".to_string()
        }
    }

    /// Deployer whose create result and inspection sequence each test scripts.
    /// The last scripted inspection repeats. `created` flips on the create
    /// call, so a log writer can start failing at exactly that point.
    #[derive(Default)]
    struct ScriptedDeployer {
        create_error: Option<String>,
        /// Failures for the next create calls, before `create_error` applies.
        create_errors: Mutex<VecDeque<String>>,
        docker_socket_mounted: bool,
        /// Host port the agent reports it picked; the request's otherwise.
        reported_host_port: Option<u16>,
        inspections: Mutex<VecDeque<Result<ContainerInfo, String>>>,
        /// Once the scripted inspections are used up, never answer again
        /// (instead of repeating the last one).
        stall_after_inspections: bool,
        logs: Option<String>,
        /// What reading the entrypoint's file capabilities returns; `None`
        /// answers like a deployer that cannot read them.
        file_capabilities: Option<Result<Option<temps_workload::FileCapabilities>, String>>,
        /// Paths whose file capabilities were read.
        capability_reads: Mutex<Vec<String>>,
        created: Arc<AtomicBool>,
        requests: Mutex<Vec<DeployRequest>>,
        removed: Mutex<Vec<String>>,
    }

    fn state(status: DeployerContainerStatus) -> Result<ContainerInfo, String> {
        Ok(ContainerInfo {
            status,
            restart_count: Some(0),
            ..Default::default()
        })
    }

    impl ScriptedDeployer {
        fn inspecting(
            inspections: impl IntoIterator<Item = Result<ContainerInfo, String>>,
        ) -> Self {
            Self {
                inspections: Mutex::new(inspections.into_iter().collect()),
                ..Default::default()
            }
        }

        fn creations(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl ContainerDeployer for ScriptedDeployer {
        async fn exec_in_container(
            &self,
            container_id: &str,
            _command: Vec<String>,
            _timeout: Duration,
        ) -> Result<ExecResult, DeployerError> {
            Err(DeployerError::ExecFailed {
                container_id: container_id.to_string(),
                reason: "probe command failed".to_string(),
            })
        }

        async fn deploy_container(
            &self,
            request: DeployRequest,
        ) -> Result<DeployResult, DeployerError> {
            self.requests.lock().unwrap().push(request.clone());
            if let Some(reason) = self.create_errors.lock().unwrap().pop_front() {
                return Err(DeployerError::Other(reason));
            }
            if let Some(reason) = &self.create_error {
                return Err(DeployerError::Other(reason.clone()));
            }
            self.created.store(true, Ordering::SeqCst);
            let mapping = request.port_mappings.first();
            Ok(DeployResult {
                container_id: CONTAINER_ID.to_string(),
                container_name: request.container_name.clone(),
                container_port: mapping.map(|p| p.container_port).unwrap_or(8080),
                host_port: self
                    .reported_host_port
                    .or(mapping.map(|p| p.host_port))
                    .unwrap_or(8080),
                status: DeployerContainerStatus::Running,
                docker_socket_mounted: self.docker_socket_mounted,
            })
        }

        async fn start_container(&self, _: &str) -> Result<(), DeployerError> {
            Ok(())
        }

        async fn stop_container(&self, _: &str) -> Result<(), DeployerError> {
            Ok(())
        }

        async fn pause_container(&self, _: &str) -> Result<(), DeployerError> {
            Ok(())
        }

        async fn resume_container(&self, _: &str) -> Result<(), DeployerError> {
            Ok(())
        }

        async fn remove_container(&self, container_id: &str) -> Result<(), DeployerError> {
            self.removed.lock().unwrap().push(container_id.to_string());
            Ok(())
        }

        async fn get_container_info(&self, _: &str) -> Result<ContainerInfo, DeployerError> {
            let next = {
                let mut inspections = self.inspections.lock().unwrap();
                if self.stall_after_inspections || inspections.len() > 1 {
                    inspections.pop_front()
                } else {
                    inspections.front().cloned()
                }
            };
            if next.is_none() && self.stall_after_inspections {
                std::future::pending::<()>().await;
            }
            match next {
                Some(Ok(info)) => Ok(info),
                Some(Err(reason)) => Err(DeployerError::Other(reason)),
                None => state(DeployerContainerStatus::Running).map_err(DeployerError::Other),
            }
        }

        async fn get_container_stats(&self, _: &str) -> Result<ContainerStats, DeployerError> {
            Err(DeployerError::Other("not scripted".to_string()))
        }

        async fn list_containers(&self) -> Result<Vec<ContainerInfo>, DeployerError> {
            Ok(Vec::new())
        }

        async fn get_container_logs(&self, _: &str) -> Result<String, DeployerError> {
            self.logs
                .clone()
                .ok_or_else(|| DeployerError::Other("no logs scripted".to_string()))
        }

        async fn file_capabilities(
            &self,
            container_id: &str,
            path: &str,
        ) -> Result<Option<temps_workload::FileCapabilities>, DeployerError> {
            self.capability_reads.lock().unwrap().push(path.to_string());
            match &self.file_capabilities {
                Some(Ok(found)) => Ok(found.clone()),
                Some(Err(_)) | None => Err(DeployerError::file_capabilities(
                    container_id,
                    path,
                    "scripted",
                    reason_or_unsupported(self.file_capabilities.as_ref()),
                )),
            }
        }

        async fn stream_container_logs(
            &self,
            _: &str,
        ) -> Result<Box<dyn futures::Stream<Item = String> + Unpin + Send>, DeployerError> {
            Err(DeployerError::Other("not scripted".to_string()))
        }
    }

    fn reason_or_unsupported(
        scripted: Option<&Result<Option<temps_workload::FileCapabilities>, String>>,
    ) -> String {
        match scripted {
            Some(Err(reason)) => reason.clone(),
            _ => "not supported".to_string(),
        }
    }

    /// Records deploy-log lines, and fails each write while `failing` is set.
    #[derive(Default)]
    struct RecordingLogWriter {
        lines: Mutex<Vec<String>>,
        failing: Arc<AtomicBool>,
    }

    #[async_trait]
    impl crate::workflow::LogWriter for RecordingLogWriter {
        async fn write_log(&self, message: String) -> Result<(), WorkflowError> {
            if self.failing.load(Ordering::SeqCst) {
                return Err(WorkflowError::Other("log store unavailable".to_string()));
            }
            self.lines.lock().unwrap().push(message);
            Ok(())
        }

        fn stage_id(&self) -> i32 {
            1
        }
    }

    fn builder() -> DeployImageJobBuilder {
        DeployImageJobBuilder::new(
            "test-project",
            temps_core::docker_socket_grant::DeployCaller::Platform,
        )
        .job_id("deploy".to_string())
        .build_job_id("build".to_string())
        .target(DeploymentTarget::Docker {
            registry_url: "local".to_string(),
            network: None,
        })
        .service_name("web".to_string())
        .configured_port(Some(3000))
        .health_check_path(None)
        .health_check_timeout_secs(1)
    }

    fn context_writing_to(writer: &Arc<RecordingLogWriter>) -> WorkflowContext {
        WorkflowContext::new("run-7".to_string(), 7, 2, 3, writer.clone())
    }

    fn remote_on(private_address: &str) -> NodeAssignment {
        NodeAssignment::Remote {
            node_id: 9,
            node_name: "worker-9".to_string(),
            address: "http://127.0.0.1:1".to_string(),
            private_address: private_address.to_string(),
            platform: None,
        }
    }

    async fn deploy(
        job: &DeployImageJob,
        context: &WorkflowContext,
        deployer: &Arc<ScriptedDeployer>,
        assignment: &NodeAssignment,
        docker_socket_required: bool,
    ) -> Result<(String, u16, Option<u16>), WorkflowError> {
        let target: Arc<dyn ContainerDeployer> = deployer.clone();
        job.deploy_single_replica(
            "app:1",
            context,
            0,
            None,
            &target,
            ReplicaTarget {
                assignment,
                docker_socket_required,
                image_store: None,
            },
        )
        .await
    }

    /// Nothing was created, so nothing may be tracked or retained.
    fn assert_nothing_created(job: &DeployImageJob, deployer: &ScriptedDeployer) {
        assert_eq!(deployer.creations(), 0, "the create call must not run");
        assert_nothing_tracked(job);
    }

    fn assert_nothing_tracked(job: &DeployImageJob) {
        assert!(job.container_ids.lock().unwrap().is_empty());
        assert!(job.replica_deployers.lock().unwrap().is_empty());
        assert!(job.failed_candidates.lock().unwrap().is_empty());
    }

    /// The leak rule: a failure after the create must leave the container
    /// tracked with its owning deployer, so cleanup can remove it from the
    /// node it actually runs on.
    async fn assert_tracked_and_removable(
        job: &DeployImageJob,
        context: &WorkflowContext,
        deployer: &ScriptedDeployer,
    ) {
        assert_eq!(
            job.container_ids.lock().unwrap().as_slice(),
            [CONTAINER_ID],
            "a created container must stay tracked"
        );
        assert!(job
            .replica_deployers
            .lock()
            .unwrap()
            .contains_key(CONTAINER_ID));
        job.cleanup_container(context)
            .await
            .expect("cleanup must succeed");
        assert_eq!(
            deployer.removed.lock().unwrap().as_slice(),
            [CONTAINER_ID],
            "cleanup must remove it through the deployer that created it"
        );
    }

    fn execution_message(error: WorkflowError) -> String {
        match error {
            WorkflowError::JobExecutionFailed(message) => message,
            other => panic!("expected JobExecutionFailed, got {other:?}"),
        }
    }

    /// An HTTP server answering every request with `status`.
    async fn spawn_http_server(status: &'static str) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0_u8; 1024];
                let _ = stream.read(&mut request).await;
                let response =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        port
    }

    /// A port nothing is listening on.
    async fn closed_port() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    }

    /// Inspection result proving a private-only bind for a remote replica.
    fn privately_bound(host_port: u16) -> Result<ContainerInfo, String> {
        Ok(ContainerInfo {
            status: DeployerContainerStatus::Running,
            restart_count: Some(0),
            ports: vec![PortMapping {
                host_port,
                container_port: 3000,
                protocol: Protocol::Tcp,
                host_ip: Some("127.0.0.1".to_string()),
            }],
            ..Default::default()
        })
    }

    // Prepare phase: every failure happens before the create call.

    const DATABASE_URL: &str = "postgres://app:db-password-41c7@db:5432/app";
    const REMOTE_DATABASE_URL: &str = "postgres://app:db-password-41c7@db.temps.local:5432/app";
    const DEPLOYMENT_TOKEN: &str = "dt_0123456789abcdef0123456789abcdef";
    const TLS_KEY: &str = "declared-secret-value-9e2b";

    /// A job whose replicas get linked-service, platform and user variables
    /// and one declared secret, with the environment's credential delivery.
    fn job_delivering(
        delivery: Option<
            temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery,
        >,
        deployer: &Arc<ScriptedDeployer>,
    ) -> DeployImageJob {
        let variables = |database_url: &str| {
            HashMap::from([
                ("DATABASE_URL".to_string(), database_url.to_string()),
                ("TEMPS_API_TOKEN".to_string(), DEPLOYMENT_TOKEN.to_string()),
                ("CRON_SECRET".to_string(), DEPLOYMENT_TOKEN.to_string()),
                (
                    "OTEL_EXPORTER_OTLP_HEADERS".to_string(),
                    format!("x-temps-project=web,authorization=Bearer {DEPLOYMENT_TOKEN}"),
                ),
                (
                    "TEMPS_API_URL".to_string(),
                    "https://temps.internal/api".to_string(),
                ),
                ("LOG_LEVEL".to_string(), "info".to_string()),
            ])
        };
        let mut builder = builder()
            .environment_variables(variables(DATABASE_URL))
            .remote_environment_variables(Some(variables(REMOTE_DATABASE_URL)))
            .secrets(HashMap::from([(
                "TLS_KEY".to_string(),
                TLS_KEY.to_string(),
            )]));
        if let Some(delivery) = delivery {
            builder = builder.credential_delivery(delivery);
        }
        builder.build(deployer.clone()).unwrap()
    }

    const CREDENTIAL_VALUES: [&str; 4] = [
        "db-password-41c7",
        DEPLOYMENT_TOKEN,
        TLS_KEY,
        "authorization=Bearer",
    ];

    /// ADR-137: an environment on `env` delivery (every environment from
    /// before the column, and the column default) creates its containers
    /// from exactly the request it did before.
    #[tokio::test]
    async fn env_delivery_leaves_the_create_request_unchanged() {
        use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;
        let deployer = Arc::new(ScriptedDeployer::default());
        let context = context_writing_to(&Arc::default());
        for assignment in [NodeAssignment::Local, remote_on("10.0.0.9")] {
            let untouched = job_delivering(None, &deployer)
                .prepare_replica("app:1", &context, 0, &assignment)
                .await
                .unwrap()
                .request;
            let explicit = job_delivering(Some(EnvironmentCredentialDelivery::Env), &deployer)
                .prepare_replica("app:1", &context, 0, &assignment)
                .await
                .unwrap()
                .request;
            assert_eq!(untouched.environment_vars, explicit.environment_vars);
            assert_eq!(untouched.secrets, explicit.secrets);

            let database_url = if assignment.is_local() {
                DATABASE_URL
            } else {
                REMOTE_DATABASE_URL
            };
            assert_eq!(untouched.environment_vars["DATABASE_URL"], database_url);
            assert_eq!(
                untouched.environment_vars["TEMPS_API_TOKEN"],
                DEPLOYMENT_TOKEN
            );
            assert_eq!(untouched.environment_vars["CRON_SECRET"], DEPLOYMENT_TOKEN);
            assert!(
                untouched.environment_vars["OTEL_EXPORTER_OTLP_HEADERS"].contains(DEPLOYMENT_TOKEN)
            );
            assert!(
                !untouched
                    .environment_vars
                    .keys()
                    .any(|name| name.ends_with("_FILE")),
                "no file pointer is added under env delivery"
            );
            assert_eq!(
                untouched.secrets,
                HashMap::from([("TLS_KEY".to_string(), TLS_KEY.to_string())]),
                "only the declared secret is a file"
            );
        }
    }

    /// A variable marked secret is a file on this host and on a worker,
    /// although nothing about it looks like a credential. Under `env` it is
    /// the variable it always was.
    #[tokio::test]
    async fn file_delivery_moves_a_variable_marked_secret_whatever_it_is_called() {
        use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;
        let deployer = Arc::new(ScriptedDeployer::default());
        let variables = HashMap::from([
            ("SMTP_PASS".to_string(), "correct horse".to_string()),
            ("SMTP_HOST".to_string(), "mail.example.test".to_string()),
        ]);
        for assignment in [NodeAssignment::Local, remote_on("10.0.0.9")] {
            for (delivery, as_file) in [
                (EnvironmentCredentialDelivery::File, true),
                (EnvironmentCredentialDelivery::Env, false),
            ] {
                let request = builder()
                    .environment_variables(variables.clone())
                    .remote_environment_variables(Some(variables.clone()))
                    .secret_variables(["SMTP_PASS".to_string()].into())
                    .credential_delivery(delivery)
                    .build(deployer.clone())
                    .unwrap()
                    .prepare_replica(
                        "app:1",
                        &context_writing_to(&Arc::default()),
                        0,
                        &assignment,
                    )
                    .await
                    .unwrap()
                    .request;
                assert_eq!(request.environment_vars.contains_key("SMTP_PASS"), !as_file);
                assert_eq!(request.secrets.contains_key("SMTP_PASS"), as_file);
                assert_eq!(request.environment_vars["SMTP_HOST"], "mail.example.test");
                // What a job run beside the container later reads.
                assert_eq!(
                    crate::services::credential_delivery::delivered_as_files(&request.labels),
                    as_file
                );
            }
        }
    }

    /// ADR-137: under `file` delivery the request a container is created
    /// from, on this host or on a worker, carries no credential as a
    /// variable. The deployment token follows the same path as every other
    /// credential.
    #[tokio::test]
    async fn file_delivery_keeps_every_credential_out_of_the_create_request_environment() {
        use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;
        let deployer = Arc::new(ScriptedDeployer::default());
        for assignment in [NodeAssignment::Local, remote_on("10.0.0.9")] {
            let writer = Arc::new(RecordingLogWriter::default());
            let context = context_writing_to(&writer);
            let before = job_delivering(None, &deployer)
                .prepare_replica("app:1", &context, 0, &assignment)
                .await
                .unwrap()
                .request;
            let request = job_delivering(Some(EnvironmentCredentialDelivery::File), &deployer)
                .prepare_replica("app:1", &context, 0, &assignment)
                .await
                .unwrap()
                .request;

            let moved = [
                "CRON_SECRET",
                "DATABASE_URL",
                "OTEL_EXPORTER_OTLP_HEADERS",
                "TEMPS_API_TOKEN",
            ];
            for name in moved {
                assert!(
                    !request.environment_vars.contains_key(name),
                    "{name} is still a variable"
                );
                assert_eq!(
                    request.secrets.get(name),
                    before.environment_vars.get(name),
                    "{name}'s file holds the value the variable had"
                );
                assert_eq!(
                    request.environment_vars[&format!("{name}_FILE")],
                    format!("/run/secrets/{name}")
                );
            }
            for (name, value) in &request.environment_vars {
                for credential in CREDENTIAL_VALUES {
                    assert!(
                        !value.contains(credential),
                        "{name} still carries a credential"
                    );
                }
            }
            assert_eq!(request.secrets["TLS_KEY"], TLS_KEY, "declared secrets stay");
            assert_eq!(request.secrets.len(), moved.len() + 1);

            // Everything that is not a credential is delivered as before.
            for (name, value) in &before.environment_vars {
                if !moved.contains(&name.as_str()) {
                    assert_eq!(request.environment_vars.get(name), Some(value), "{name}");
                }
            }
            assert_eq!(
                request.environment_vars["TEMPS_API_URL"],
                "https://temps.internal/api"
            );

            // The deployment log names what moved and never a value.
            let lines = writer.lines.lock().unwrap().join("\n");
            assert!(
                lines.contains(
                    "Delivering 4 credential variable(s) as files under /run/secrets instead \
                     of the container environment: CRON_SECRET, DATABASE_URL, \
                     OTEL_EXPORTER_OTLP_HEADERS, TEMPS_API_TOKEN"
                ),
                "{lines}"
            );
            for credential in CREDENTIAL_VALUES {
                assert!(!lines.contains(credential), "the log carries a credential");
            }
        }
    }

    /// A credential whose name cannot be a file name is refused before a
    /// container exists, instead of being left in the environment.
    #[tokio::test]
    async fn file_delivery_refuses_a_credential_it_cannot_name_before_anything_is_created() {
        use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = builder()
            .environment_variables(HashMap::from([(
                "API-TOKEN".to_string(),
                "tok-abcdef123456".to_string(),
            )]))
            .credential_delivery(EnvironmentCredentialDelivery::File)
            .build(deployer.clone())
            .unwrap();
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err();

        match error {
            WorkflowError::JobValidationFailed(message) => {
                assert!(message.contains("Deployment 7"), "{message}");
                assert!(message.contains("'API-TOKEN'"), "{message}");
                assert!(!message.contains("tok-abcdef123456"), "{message}");
            }
            other => panic!("expected JobValidationFailed, got {other:?}"),
        }
        assert_nothing_created(&job, &deployer);
    }

    #[tokio::test]
    async fn an_invalid_health_probe_fails_before_anything_is_created() {
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = builder()
            .health(Some(HealthCheckConfig {
                probe_type: Some("gopher".to_string()),
                ..Default::default()
            }))
            .build(deployer.clone())
            .unwrap();
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err();

        match error {
            WorkflowError::JobValidationFailed(message) => {
                assert!(message.contains("deployment 7"), "{message}");
                assert!(message.contains("gopher"), "{message}");
            }
            other => panic!("expected JobValidationFailed, got {other:?}"),
        }
        assert_nothing_created(&job, &deployer);
    }

    #[tokio::test]
    async fn an_unreadable_repository_health_config_fails_before_anything_is_created() {
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = builder().build(deployer.clone()).unwrap();
        let mut context = context_writing_to(&Arc::default());
        context
            .set_output("build", "health", "not a health config")
            .unwrap();

        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err();

        assert_nothing_created(&job, &deployer);
    }

    #[tokio::test]
    async fn a_remote_port_lookup_failure_fails_before_anything_is_created() {
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = builder()
            .configured_port(None)
            .build(deployer.clone())
            .unwrap();
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &remote_on("10.0.0.9"), false)
            .await
            .unwrap_err();

        let message = execution_message(error);
        assert!(message.contains("build node 9"), "{message}");
        assert_nothing_created(&job, &deployer);
    }

    #[tokio::test]
    async fn a_public_worker_address_is_refused_before_anything_is_created() {
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &remote_on("8.8.8.8"), false)
            .await
            .unwrap_err();

        let message = execution_message(error);
        assert!(message.contains("'8.8.8.8' is public"), "{message}");
        assert_nothing_created(&job, &deployer);
    }

    #[tokio::test]
    async fn an_unreachable_linked_service_is_refused_before_anything_is_created() {
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = builder()
            .cross_node_service_blockers(vec![crate::services::CrossNodeServiceBlocker {
                service_id: 3,
                service_name: "db".to_string(),
                node_id: None,
                fqdn: None,
                detail: "cluster DNS is disabled".to_string(),
                remedy: "enable cluster DNS".to_string(),
                setup_path: "/settings".to_string(),
            }])
            .build(deployer.clone())
            .unwrap();
        let writer = Arc::new(RecordingLogWriter::default());
        let context = context_writing_to(&writer);

        let error = deploy(&job, &context, &deployer, &remote_on("10.0.0.9"), false)
            .await
            .unwrap_err();

        assert!(
            matches!(
                error,
                WorkflowError::CrossNodeServiceUnreachable { ref node_name, .. }
                    if node_name == "worker-9"
            ),
            "{error:?}"
        );
        // The deploy log is where the operator sees this.
        assert!(writer
            .lines
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("worker-9")));
        assert_nothing_created(&job, &deployer);
    }

    /// A worker replica on the node that runs the blocked service shares its
    /// app network, so the service's container name still resolves: the
    /// guard must let it through with the remote env (which keeps that
    /// name), instead of demanding an overlay DNS record it does not need.
    #[tokio::test]
    async fn a_replica_on_the_services_own_node_is_not_blocked() {
        let deployer = Arc::new(ScriptedDeployer::default());
        let mut remote = HashMap::new();
        remote.insert(
            "DATABASE_URL".to_string(),
            "postgres://app:pw@postgres-db:5432/app".to_string(),
        );
        let job = builder()
            .remote_environment_variables(Some(remote))
            .cross_node_service_blockers(vec![crate::services::CrossNodeServiceBlocker {
                service_id: 3,
                service_name: "db".to_string(),
                node_id: Some(9),
                fqdn: None,
                detail: "no internal DNS record".to_string(),
                remedy: "restart the service".to_string(),
                setup_path: "/storage/3".to_string(),
            }])
            .build(deployer.clone())
            .unwrap();
        let context = context_writing_to(&Arc::default());

        // `remote_on` schedules on node 9, where the service runs. What
        // happens after the container is created is not under test here.
        let result = deploy(&job, &context, &deployer, &remote_on("10.0.0.9"), false).await;

        assert!(
            !matches!(
                result,
                Err(WorkflowError::CrossNodeServiceUnreachable { .. })
            ),
            "{result:?}"
        );
        let requests = deployer.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "the replica must have been created");
        assert_eq!(
            requests[0].environment_vars["DATABASE_URL"],
            "postgres://app:pw@postgres-db:5432/app"
        );
    }

    /// A blocked service on the control plane is out of reach of workers
    /// only: a replica on the control plane reaches it by container name.
    #[tokio::test]
    async fn a_local_replica_is_not_blocked_by_a_service_on_the_control_plane() {
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = builder()
            .cross_node_service_blockers(vec![crate::services::CrossNodeServiceBlocker {
                service_id: 3,
                service_name: "db".to_string(),
                node_id: None,
                fqdn: None,
                detail: "cluster DNS is disabled".to_string(),
                remedy: "enable cluster DNS".to_string(),
                setup_path: "/settings".to_string(),
            }])
            .build(deployer.clone())
            .unwrap();
        let context = context_writing_to(&Arc::default());

        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .expect("a control-plane replica reaches services by name");

        let requests = deployer.requests.lock().unwrap();
        let env = &requests[0].environment_vars;
        assert_eq!(env["TEMPS_NODE_NAME"], "control-plane");
        assert_eq!(env["TEMPS_NODE_ID"], "0");
        assert_eq!(env["TEMPS_REPLICA"], "1");
    }

    /// A replica on the control plane linked to a blocked service on a
    /// worker would get a container name that only resolves on that worker:
    /// it is refused with the reason, before any container is created.
    #[tokio::test]
    async fn a_local_replica_is_refused_when_a_worker_service_is_unreachable() {
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = builder()
            .cross_node_service_blockers(vec![crate::services::CrossNodeServiceBlocker {
                service_id: 3,
                service_name: "db".to_string(),
                node_id: Some(9),
                fqdn: None,
                detail: "cluster DNS is disabled".to_string(),
                remedy: "enable cluster DNS".to_string(),
                setup_path: "/settings".to_string(),
            }])
            .build(deployer.clone())
            .unwrap();
        let writer = Arc::new(RecordingLogWriter::default());
        let context = context_writing_to(&writer);

        let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err();

        assert!(
            matches!(
                error,
                WorkflowError::CrossNodeServiceUnreachable { ref node_name, .. }
                    if node_name == "control-plane"
            ),
            "{error:?}"
        );
        assert!(writer
            .lines
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("cluster DNS is disabled")));
        assert_nothing_created(&job, &deployer);
    }

    /// A replica on the control plane starts with the local map, which the
    /// planner has already pointed at a worker service's internal DNS name;
    /// the remote map is for workers only.
    #[tokio::test]
    async fn a_local_replica_starts_with_the_control_plane_map() {
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = builder()
            .environment_variables(HashMap::from([(
                "DATABASE_URL".to_string(),
                "postgres://app:pw@db.temps.local:5432/app".to_string(),
            )]))
            .remote_environment_variables(Some(HashMap::from([(
                "DATABASE_URL".to_string(),
                "postgres://app:pw@remote-only.example:5432/app".to_string(),
            )])))
            .build(deployer.clone())
            .unwrap();
        let context = context_writing_to(&Arc::default());

        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .expect("the replica starts");

        let requests = deployer.requests.lock().unwrap();
        assert_eq!(
            requests[0].environment_vars["DATABASE_URL"],
            "postgres://app:pw@db.temps.local:5432/app"
        );
    }

    /// A replica on the control plane carries the control-plane names the
    /// planner rewrote to, so this host refuses to create it if its cluster
    /// resolver stopped answering after planning; a worker replica carries
    /// the worker names, checked by that worker.
    #[tokio::test]
    async fn a_replica_carries_the_internal_names_of_its_placement() {
        let hosts = crate::services::workflow_planner::ClusterDnsHosts {
            worker: vec![
                "db.temps.local".to_string(),
                "cache.temps.local".to_string(),
            ],
            control_plane: vec!["db.temps.local".to_string()],
        };
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = builder()
            .environment_variables(HashMap::from([(
                "DATABASE_URL".to_string(),
                "postgres://app:pw@db.temps.local:5432/app".to_string(),
            )]))
            .cluster_dns_hosts(hosts.clone())
            .build(deployer.clone())
            .unwrap();
        let context = context_writing_to(&Arc::default());

        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .expect("the replica starts");

        let requests = deployer.requests.lock().unwrap();
        assert_eq!(requests[0].cluster_dns_hosts, vec!["db.temps.local"]);
        assert_eq!(
            replica_cluster_dns_hosts(&hosts, &remote_on("10.0.0.9")),
            vec!["db.temps.local", "cache.temps.local"]
        );
    }

    /// A replica on this host of an environment that records starts with
    /// the recorder as its proxy and the label that keeps it in the
    /// recorder's table; one on a worker, or while the recorder does not
    /// serve, starts as it always did, and the deployment log says so.
    #[tokio::test]
    async fn a_local_replica_of_a_recording_environment_starts_through_the_recorder() {
        use crate::services::egress_recording::RecordedEgress;
        use temps_workload_egress::steering::STEERED_LABEL;

        let recorder = "172.18.0.1:13128".parse().unwrap();
        let installation = temps_workload_egress::steering::InstallationId::from_bytes([7; 8]);
        let recorded_image =
            |recorded_egress, assignment: &NodeAssignment, isolation, image: ImageWithEnv| {
                let assignment = assignment.clone();
                async move {
                    let deployer = Arc::new(ScriptedDeployer::default());
                    let mut variables = HashMap::new();
                    variables.insert(
                        "DATABASE_URL".to_string(),
                        "postgres://app:pw@postgres-main:5432/app".to_string(),
                    );
                    let job = builder()
                        .environment_variables(variables.clone())
                        .remote_environment_variables(Some(variables))
                        .recorded_egress(recorded_egress)
                        .workload_isolation(isolation)
                        .image_builder(Arc::new(image))
                        .build(deployer.clone())
                        .unwrap();
                    let writer = Arc::new(RecordingLogWriter::default());
                    let context = context_writing_to(&writer);
                    // What the container is created with is what matters here,
                    // not whether the scripted replica then becomes ready.
                    let _ = deploy(&job, &context, &deployer, &assignment, false).await;
                    let request = deployer
                        .requests
                        .lock()
                        .unwrap()
                        .first()
                        .cloned()
                        .expect("a container was created");
                    let lines = writer.lines.lock().unwrap().join("\n");
                    (request, lines)
                }
            };
        let plain_image = || ImageWithEnv(Some(vec!["PATH=/usr/bin".to_string()]));
        let recorded_with = |recorded_egress, assignment: &NodeAssignment, isolation| {
            recorded_image(recorded_egress, assignment, isolation, plain_image())
        };
        let recorded = |recorded_egress, assignment: &NodeAssignment| {
            recorded_with(
                recorded_egress,
                assignment,
                temps_workload::Isolation::Process,
            )
        };

        let (request, lines) = recorded(
            RecordedEgress::Proxy(recorder, installation),
            &NodeAssignment::Local,
        )
        .await;
        let env = &request.environment_vars;
        for name in ["HTTPS_PROXY", "https_proxy"] {
            assert_eq!(env[name], "http://172.18.0.1:13128", "{name}");
        }
        assert!(
            !env.contains_key("HTTP_PROXY") && !env.contains_key("http_proxy"),
            "plain HTTP stays direct"
        );
        assert!(
            !env.contains_key("PATH"),
            "nothing of the image's own ENV is copied"
        );
        // A database driver never goes through the HTTPS proxy: its linked
        // service's single-label name is not put in NO_PROXY, where clients
        // would also read it as a suffix.
        assert!(
            !env["NO_PROXY"]
                .split(',')
                .any(|host| host == "postgres-main"),
            "a single-label host only a database URL names is not a NO_PROXY entry: {}",
            env["NO_PROXY"]
        );
        assert!(
            env["NO_PROXY"].split(',').any(|host| host == "10.0.0.0/8"),
            "private ranges stay direct: {}",
            env["NO_PROXY"]
        );
        assert_eq!(
            request.labels[STEERED_LABEL], "0707070707070707@172.18.0.1:13128",
            "the label names the installation that steered it"
        );
        assert!(lines.contains("Recording outbound connections"), "{lines}");

        for (plan, assignment, said) in [
            (RecordedEgress::Off, NodeAssignment::Local, None),
            (
                RecordedEgress::NotServing,
                NodeAssignment::Local,
                Some("egress recorder is not serving on this node"),
            ),
            (
                RecordedEgress::Proxy(recorder, installation),
                remote_on("127.0.0.1"),
                Some("runs on a worker node, which does not record yet"),
            ),
        ] {
            let (request, lines) = recorded(plan, &assignment).await;
            assert!(
                !request.environment_vars.contains_key("HTTPS_PROXY")
                    && !request.environment_vars.contains_key("NO_PROXY")
                    && !request.labels.contains_key(STEERED_LABEL),
                "{plan:?} on {assignment:?} is not steered"
            );
            match said {
                Some(said) => assert!(lines.contains(said), "{plan:?}: {lines}"),
                None => assert!(!lines.contains("recording"), "{lines}"),
            }
        }

        // Only a container is known by its address: a microVM replica is
        // left with its own way out, and the log says why.
        let (request, lines) = recorded_with(
            RecordedEgress::Proxy(recorder, installation),
            &NodeAssignment::Local,
            temps_workload::Isolation::MicroVm,
        )
        .await;
        assert!(
            !request.environment_vars.contains_key("HTTPS_PROXY")
                && !request.labels.contains_key(STEERED_LABEL),
            "a microVM replica is not steered"
        );
        assert!(
            lines.contains("isolation, which does not record yet"),
            "{lines}"
        );

        // A proxy the image sets in its own ENV is the workload's route: it
        // is kept, not replaced, and the log says so. An image whose ENV
        // cannot be read is left alone too.
        for (image, said) in [
            (
                ImageWithEnv(Some(vec![
                    "HTTPS_PROXY=http://image-proxy.example.com:8080".to_string(),
                ])),
                "goes through a proxy of its own (HTTPS_PROXY)",
            ),
            (
                ImageWithEnv(Some(vec![
                    "ALL_PROXY=socks5://image-proxy.example.com:1080".to_string(),
                ])),
                "goes through a proxy of its own (ALL_PROXY)",
            ),
            (
                ImageWithEnv(None),
                "the image's own proxy settings could not be read",
            ),
        ] {
            let (request, lines) = recorded_image(
                RecordedEgress::Proxy(recorder, installation),
                &NodeAssignment::Local,
                temps_workload::Isolation::Process,
                image,
            )
            .await;
            assert!(
                !request.environment_vars.contains_key("HTTPS_PROXY")
                    && !request.environment_vars.contains_key("NO_PROXY")
                    && !request.labels.contains_key(STEERED_LABEL),
                "{said}: not steered"
            );
            assert!(lines.contains(said), "{said}: {lines}");
        }
    }

    // Create phase.

    const PORT_TAKEN: &str = "failed to bind host port for 0.0.0.0:41000: address already in use";

    #[tokio::test]
    async fn a_local_replica_pins_a_host_port_so_a_restart_cannot_move_it() {
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());

        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .expect("a replica with no health path is ready once running");

        let requests = deployer.requests.lock().unwrap();
        assert_ne!(requests[0].port_mappings[0].host_port, 0);
    }

    #[tokio::test]
    async fn a_local_replica_that_loses_its_port_retries_on_another() {
        let deployer = Arc::new(ScriptedDeployer {
            create_errors: Mutex::new(VecDeque::from([PORT_TAKEN.to_string()])),
            ..ScriptedDeployer::default()
        });
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());

        let (_, host_port, _) = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .expect("the second port is free");

        let requests = deployer.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let retried = requests[1].port_mappings[0].host_port;
        assert_ne!(retried, 0);
        assert_eq!(
            host_port, retried,
            "the port it ended up on is the one reported"
        );
    }

    #[tokio::test]
    async fn a_local_replica_stops_retrying_when_ports_keep_being_taken() {
        let deployer = Arc::new(ScriptedDeployer {
            create_error: Some(PORT_TAKEN.to_string()),
            ..ScriptedDeployer::default()
        });
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err();

        assert_eq!(deployer.creations(), LOCAL_HOST_PORT_ATTEMPTS as usize);
        assert!(
            error.to_string().contains("address already in use"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn only_a_lost_port_makes_a_local_replica_retry() {
        let deployer = Arc::new(ScriptedDeployer {
            create_error: Some("no space left on device".to_string()),
            ..ScriptedDeployer::default()
        });
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());

        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err();

        assert_eq!(deployer.creations(), 1);
    }

    #[tokio::test]
    async fn a_remote_replica_has_no_picked_port_to_retry() {
        let deployer = Arc::new(ScriptedDeployer {
            create_error: Some(PORT_TAKEN.to_string()),
            ..ScriptedDeployer::default()
        });
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());

        deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
            .await
            .unwrap_err();

        assert_eq!(deployer.creations(), 1);
    }

    #[tokio::test]
    async fn a_failed_create_leaves_nothing_tracked() {
        let deployer = Arc::new(ScriptedDeployer {
            create_error: Some("no space left".to_string()),
            ..Default::default()
        });
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err();

        let message = execution_message(error);
        assert!(
            message.starts_with("Failed to deploy container:"),
            "{message}"
        );
        assert!(message.contains("no space left"), "{message}");
        assert_nothing_tracked(&job);
    }

    /// The rule the whole phase order exists for: the first fallible step after
    /// the create is a log write, and it runs on an already tracked container.
    /// The writer stays broken through cleanup too, as a full disk would: cleanup
    /// has to remove the container without being able to log anything.
    #[tokio::test]
    async fn a_log_write_failure_right_after_create_cannot_leak_the_container() {
        for docker_socket_mounted in [false, true] {
            let deployer = Arc::new(ScriptedDeployer {
                docker_socket_mounted,
                ..Default::default()
            });
            let job = builder().build(deployer.clone()).unwrap();
            let writer = Arc::new(RecordingLogWriter {
                failing: deployer.created.clone(),
                ..Default::default()
            });
            let context = context_writing_to(&writer);

            deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
                .await
                .expect_err("the failing log write must fail the replica");

            assert_eq!(deployer.creations(), 1);
            assert!(
                writer.failing.load(Ordering::SeqCst),
                "the writer must still be broken when cleanup runs"
            );
            assert_tracked_and_removable(&job, &context, &deployer).await;
        }
    }

    // Verify phase.

    #[tokio::test]
    async fn a_gated_replica_without_the_socket_stays_tracked_but_is_not_a_candidate() {
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, true)
            .await
            .unwrap_err();

        assert!(
            matches!(error, WorkflowError::DockerSocketNotMounted { .. }),
            "{error:?}"
        );
        assert!(job.failed_candidates.lock().unwrap().is_empty());
        assert_tracked_and_removable(&job, &context, &deployer).await;
    }

    /// An agent that ignores `host_ip`, or that cannot be inspected at all,
    /// fails closed: the container is torn down, never retained.
    #[tokio::test]
    async fn an_unconfirmed_private_binding_forbids_retention_and_stays_tracked() {
        let published_on_all_interfaces = Ok(ContainerInfo {
            status: DeployerContainerStatus::Running,
            ports: vec![PortMapping {
                host_port: 49000,
                container_port: 3000,
                protocol: Protocol::Tcp,
                host_ip: Some("0.0.0.0".to_string()),
            }],
            ..Default::default()
        });
        for inspection in [
            published_on_all_interfaces,
            Err("agent unreachable".to_string()),
        ] {
            let deployer = Arc::new(ScriptedDeployer {
                reported_host_port: Some(49000),
                ..ScriptedDeployer::inspecting([inspection])
            });
            let job = builder().build(deployer.clone()).unwrap();
            let context = context_writing_to(&Arc::default());

            let error = deploy(&job, &context, &deployer, &remote_on("10.0.0.9"), false)
                .await
                .unwrap_err();

            let message = execution_message(error);
            assert!(message.contains(CONTAINER_ID), "{message}");
            assert!(message.contains("10.0.0.9"), "{message}");
            assert!(job.retention_forbidden.load(Ordering::Acquire));
            assert!(job.failed_candidates.lock().unwrap().is_empty());
            assert_tracked_and_removable(&job, &context, &deployer).await;
        }
    }

    #[tokio::test]
    async fn a_confirmed_replica_is_recorded_as_a_retention_candidate_on_its_node() {
        let deployer = Arc::new(ScriptedDeployer {
            reported_host_port: Some(49000),
            ..ScriptedDeployer::inspecting([privately_bound(49000)])
        });
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());

        let (container_id, host_port, container_port) =
            deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
                .await
                .expect("a private bind with no health path is ready once running");

        assert_eq!(container_id, CONTAINER_ID);
        assert_eq!(host_port, 49000);
        assert_eq!(container_port, Some(3000));
        assert!(!job.retention_forbidden.load(Ordering::Acquire));
        let candidates = job.failed_candidates.lock().unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].container_id, CONTAINER_ID);
        assert_eq!(candidates[0].image_name, "app:1");
        assert_eq!(candidates[0].node_id, Some(9));
        assert_eq!(candidates[0].host_port, 49000);
    }

    // Wait-for-running phase. Each case is a candidate, so its logs stay
    // reachable after the failure.

    #[tokio::test]
    async fn an_exit_during_startup_reports_why_and_stays_tracked() {
        let deployer = Arc::new(ScriptedDeployer {
            logs: Some("boom: missing module".to_string()),
            ..ScriptedDeployer::inspecting([Ok(ContainerInfo {
                status: DeployerContainerStatus::Exited,
                exit_code: Some(3),
                restart_count: Some(0),
                ..Default::default()
            })])
        });
        let job = builder().build(deployer.clone()).unwrap();
        let writer = Arc::new(RecordingLogWriter::default());
        let context = context_writing_to(&writer);

        let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err();

        let message = execution_message(error);
        assert!(
            message.starts_with("Container exited during startup"),
            "{message}"
        );
        assert!(
            !message.contains("boom"),
            "runtime output stays out of the failure reason: {message}"
        );
        assert!(writer
            .lines
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("boom: missing module")));
        assert_eq!(job.failed_candidates.lock().unwrap().len(), 1);
        assert_tracked_and_removable(&job, &context, &deployer).await;
    }

    const TINI_EPERM: &str = "[FATAL tini (7)] exec /app/server failed: Operation not permitted";

    fn net_bind_service() -> temps_workload::FileCapabilities {
        temps_workload::FileCapabilities {
            permitted: vec!["NET_BIND_SERVICE".to_string()],
            effective: true,
        }
    }

    fn crash_looping(
        logs: &str,
        exit_code: i32,
        file_capabilities: Option<Result<Option<temps_workload::FileCapabilities>, String>>,
    ) -> Arc<ScriptedDeployer> {
        Arc::new(ScriptedDeployer {
            logs: Some(logs.to_string()),
            file_capabilities,
            ..ScriptedDeployer::inspecting([Ok(ContainerInfo {
                status: DeployerContainerStatus::Running,
                exit_code: Some(exit_code),
                restart_count: Some(CRASH_LOOP_RESTART_THRESHOLD),
                ..Default::default()
            })])
        })
    }

    #[tokio::test]
    async fn an_entrypoint_needing_a_capability_is_annotated_and_explained() {
        let deployer = crash_looping(TINI_EPERM, 1, Some(Ok(Some(net_bind_service()))));
        let job = builder().build(deployer.clone()).unwrap();
        let writer = Arc::new(RecordingLogWriter::default());
        let context = context_writing_to(&writer);

        let message = execution_message(
            deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
                .await
                .unwrap_err(),
        );
        assert!(
            message.starts_with(
                "Container keeps restarting during startup [entrypoint_needs_capability: NET_BIND_SERVICE verified] ("
            ),
            "{message}"
        );
        assert!(!message.contains("/app/server"), "{message}");
        assert_eq!(
            deployer.capability_reads.lock().unwrap().as_slice(),
            ["/app/server"]
        );
        let lines = writer.lines.lock().unwrap().clone();
        assert!(
            lines.iter().any(|line| line.contains(
                "The image's entrypoint /app/server needs the Linux capability NET_BIND_SERVICE (set with setcap), which Temps removes by default. Allow it for this project and redeploy, or remove it from the image (`setcap -r /app/server`) and listen on a port above 1024."
            )),
            "{lines:?}"
        );

        // The classifier reads the annotation from the persisted reason.
        let reason = format!(
            "Job execution failed: Required job 'deploy_container' failed: {:?}",
            Some(format!("Job execution failed: {message}"))
        );
        let info = crate::services::describe_failure(Some(&reason), Some(7)).unwrap();
        assert_eq!(
            info.code,
            crate::services::DeploymentFailureCode::EntrypointNeedsCapability
        );
        assert!(info.suggested_fix.is_some());
    }

    #[tokio::test]
    async fn unreadable_file_capabilities_infer_net_bind_service() {
        let deployer = crash_looping(TINI_EPERM, 1, Some(Err("archive refused".to_string())));
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());
        let message = execution_message(
            deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
                .await
                .unwrap_err(),
        );
        assert!(
            message.contains("[entrypoint_needs_capability: NET_BIND_SERVICE inferred]"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn other_crash_loops_and_binaries_without_file_capabilities_are_not_annotated() {
        for (logs, exit_code, caps) in [
            // A 126 that is EACCES, not EPERM: never probes the binary.
            ("sh: /app/server: Permission denied", 126, None),
            // An ordinary crash loop.
            ("Error: Cannot find module '/app/server.js'", 1, None),
            // EPERM, but the binary has no file capabilities.
            (TINI_EPERM, 1, Some(Ok(None))),
        ] {
            let deployer = crash_looping(logs, exit_code, caps);
            let job = builder().build(deployer.clone()).unwrap();
            let context = context_writing_to(&Arc::default());
            let message = execution_message(
                deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
                    .await
                    .unwrap_err(),
            );
            assert!(
                message.starts_with("Container keeps restarting during startup ("),
                "{logs}: {message}"
            );
        }
    }

    #[tokio::test]
    async fn a_capability_the_project_already_allows_is_not_suggested_again() {
        let deployer = crash_looping(TINI_EPERM, 1, Some(Ok(Some(net_bind_service()))));
        let job = builder()
            .allowed_capabilities(vec![temps_workload::ContainerCapability::NetBindService])
            .build(deployer.clone())
            .unwrap();
        let writer = Arc::new(RecordingLogWriter::default());
        let context = context_writing_to(&writer);
        let message = execution_message(
            deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
                .await
                .unwrap_err(),
        );
        assert!(
            !message.contains("entrypoint_needs_capability"),
            "{message}"
        );
        assert!(writer
            .lines
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("which this project already allows")));
    }

    #[tokio::test]
    async fn a_crash_loop_during_startup_fails_and_stays_tracked() {
        let deployer = Arc::new(ScriptedDeployer::inspecting([Ok(ContainerInfo {
            status: DeployerContainerStatus::Running,
            restart_count: Some(CRASH_LOOP_RESTART_THRESHOLD),
            ..Default::default()
        })]));
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err();

        let message = execution_message(error);
        assert!(message.contains("keeps restarting"), "{message}");
        assert_tracked_and_removable(&job, &context, &deployer).await;
    }

    #[tokio::test]
    async fn an_uninspectable_container_times_out_and_stays_tracked() {
        let deployer = Arc::new(ScriptedDeployer::inspecting([Err(
            "no such container".to_string()
        )]));
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err();

        let message = execution_message(error);
        assert!(
            message.contains("could not be inspected within the startup timeout"),
            "{message}"
        );
        for detail in [
            format!("Deployment {}", context.deployment_id),
            job.job_id.clone(),
            "waiting for the container to run".to_string(),
            "control-plane".to_string(),
            "limit ".to_string(),
            "waited ".to_string(),
            "no such container".to_string(),
        ] {
            assert!(message.contains(&detail), "missing {detail}: {message}");
        }
        assert_tracked_and_removable(&job, &context, &deployer).await;
    }

    #[tokio::test]
    async fn a_stalled_inspection_keeps_the_earlier_inspection_error() {
        let deployer = Arc::new(ScriptedDeployer {
            stall_after_inspections: true,
            ..ScriptedDeployer::inspecting([Err("permission denied".to_string())])
        });
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err();

        let message = execution_message(error);
        assert!(
            message.contains("could not be inspected within the startup timeout"),
            "{message}"
        );
        assert!(
            message.contains("Last inspection failed: ") && message.contains("permission denied"),
            "the earlier cause must survive the stalled retry: {message}"
        );
        assert_tracked_and_removable(&job, &context, &deployer).await;
    }

    #[tokio::test]
    async fn a_container_that_never_starts_names_its_state_and_stays_tracked() {
        for (status, expected) in [
            (DeployerContainerStatus::Created, "'created'"),
            (DeployerContainerStatus::Paused, "'Paused'"),
        ] {
            let deployer = Arc::new(ScriptedDeployer::inspecting([state(status)]));
            let job = builder().build(deployer.clone()).unwrap();
            let context = context_writing_to(&Arc::default());

            let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
                .await
                .unwrap_err();

            let message = execution_message(error);
            assert!(
                message.starts_with("Container took too long to start"),
                "{message}"
            );
            assert!(message.contains(expected), "{message}");
            assert_tracked_and_removable(&job, &context, &deployer).await;
        }
    }

    #[tokio::test]
    async fn a_process_probe_diagnoses_the_exit_it_saw_not_the_next_attempt() {
        // The probe sees the 126 exit; by the time the failure is diagnosed
        // the container has restarted and reports Running with exit code 0.
        let deployer = Arc::new(ScriptedDeployer {
            logs: Some("sh: /app/server: Operation not permitted".to_string()),
            file_capabilities: Some(Ok(Some(net_bind_service()))),
            ..ScriptedDeployer::inspecting([
                state(DeployerContainerStatus::Running),
                Ok(ContainerInfo {
                    status: DeployerContainerStatus::Exited,
                    exit_code: Some(126),
                    restart_count: Some(1),
                    ..Default::default()
                }),
                Ok(ContainerInfo {
                    status: DeployerContainerStatus::Running,
                    exit_code: Some(0),
                    restart_count: Some(1),
                    ..Default::default()
                }),
            ])
        });
        let job = builder()
            .health(Some(HealthCheckConfig {
                probe_type: Some("process".to_string()),
                ..Default::default()
            }))
            .build(deployer.clone())
            .unwrap();
        let context = context_writing_to(&Arc::default());

        let message = execution_message(
            deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
                .await
                .unwrap_err(),
        );
        assert!(
            message.contains("[entrypoint_needs_capability: NET_BIND_SERVICE verified]"),
            "{message}"
        );
        assert_eq!(
            deployer.capability_reads.lock().unwrap().as_slice(),
            ["/app/server"]
        );
    }

    // Readiness phase.

    #[tokio::test]
    async fn a_port_probe_on_a_portless_worker_is_refused_and_stays_tracked() {
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = builder()
            .configured_port(None)
            .health(Some(HealthCheckConfig {
                probe_type: Some("tcp".to_string()),
                ..Default::default()
            }))
            .build(deployer.clone())
            .unwrap();
        let context = {
            let mut context = context_writing_to(&Arc::default());
            context
                .set_output(
                    "build",
                    "image_config",
                    crate::jobs::build_image::BuiltImageConfig {
                        exposed_ports: Vec::new(),
                        working_dir: None,
                        user: None,
                        entrypoint: Vec::new(),
                    },
                )
                .unwrap();
            context
        };

        let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err();

        match error {
            WorkflowError::JobValidationFailed(message) => {
                assert!(message.contains("health.type: tcp"), "{message}");
            }
            other => panic!("expected JobValidationFailed, got {other:?}"),
        }
        assert_tracked_and_removable(&job, &context, &deployer).await;
    }

    #[tokio::test]
    async fn a_failed_exec_probe_writes_the_startup_logs_and_stays_tracked() {
        let deployer = Arc::new(ScriptedDeployer {
            logs: Some("worker never came up".to_string()),
            ..Default::default()
        });
        let job = builder()
            .health(Some(HealthCheckConfig {
                probe_type: Some("exec".to_string()),
                command: vec!["check".to_string()],
                ..Default::default()
            }))
            .build(deployer.clone())
            .unwrap();
        let writer = Arc::new(RecordingLogWriter::default());
        let context = context_writing_to(&writer);

        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .expect_err("a probe that never passes must fail the replica");

        assert!(writer
            .lines
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("worker never came up")));
        assert_tracked_and_removable(&job, &context, &deployer).await;
    }

    /// Deployer and job for an HTTP-probed replica on `host_port`: the first
    /// inspection proves the private bind, then `inspections` play in order.
    fn http_probed(
        host_port: u16,
        inspections: Vec<Result<ContainerInfo, String>>,
    ) -> (Arc<ScriptedDeployer>, DeployImageJob) {
        let mut script = vec![privately_bound(host_port), privately_bound(host_port)];
        script.extend(inspections);
        let deployer = Arc::new(ScriptedDeployer {
            reported_host_port: Some(host_port),
            ..ScriptedDeployer::inspecting(script)
        });
        let job = builder()
            .health_check_path(Some("/ready".to_string()))
            .build(deployer.clone())
            .unwrap();
        (deployer, job)
    }

    #[tokio::test]
    async fn an_app_that_never_listens_times_out_naming_the_port_and_stays_tracked() {
        let (deployer, job) = http_probed(closed_port().await, Vec::new());
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
            .await
            .unwrap_err();

        let message = execution_message(error);
        assert!(
            message.contains("never accepted connections on port 3000"),
            "{message}"
        );
        assert_tracked_and_removable(&job, &context, &deployer).await;
    }

    #[tokio::test]
    async fn an_app_answering_5xx_times_out_as_unhealthy_and_stays_tracked() {
        let port = spawn_http_server("503 Service Unavailable").await;
        let (deployer, job) = http_probed(port, Vec::new());
        let writer = Arc::new(RecordingLogWriter::default());
        let context = context_writing_to(&writer);

        let error = deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
            .await
            .unwrap_err();

        let message = execution_message(error);
        assert!(message.contains("health checks did not pass"), "{message}");
        assert!(writer
            .lines
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains(&format!("127.0.0.1:{port}/ready"))));
        assert_tracked_and_removable(&job, &context, &deployer).await;
    }

    #[tokio::test]
    async fn an_exit_while_probing_fails_at_once_and_stays_tracked() {
        let port = closed_port().await;
        let (deployer, job) = http_probed(
            port,
            vec![Ok(ContainerInfo {
                status: DeployerContainerStatus::Dead,
                exit_code: Some(137),
                restart_count: Some(0),
                ..Default::default()
            })],
        );
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
            .await
            .unwrap_err();

        let message = execution_message(error);
        assert!(
            message.starts_with("Container exited during startup"),
            "{message}"
        );
        assert_tracked_and_removable(&job, &context, &deployer).await;
    }

    #[tokio::test]
    async fn a_crash_loop_while_probing_fails_at_once_and_stays_tracked() {
        let port = closed_port().await;
        let (deployer, job) = http_probed(
            port,
            vec![Ok(ContainerInfo {
                status: DeployerContainerStatus::Running,
                restart_count: Some(CRASH_LOOP_RESTART_THRESHOLD),
                ..Default::default()
            })],
        );
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
            .await
            .unwrap_err();

        let message = execution_message(error);
        assert!(message.contains("keeps restarting"), "{message}");
        assert_tracked_and_removable(&job, &context, &deployer).await;
    }

    #[tokio::test]
    async fn losing_the_container_while_probing_fails_and_stays_tracked() {
        let port = closed_port().await;
        let (deployer, job) = http_probed(port, vec![Err("agent unreachable".to_string())]);
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
            .await
            .unwrap_err();

        let message = execution_message(error);
        assert!(
            message.contains("Cannot evaluate HTTP probe for container"),
            "{message}"
        );
        assert_tracked_and_removable(&job, &context, &deployer).await;
    }

    #[tokio::test]
    async fn two_consecutive_healthy_probes_make_the_replica_ready() {
        let port = spawn_http_server("204 No Content").await;
        let (deployer, job) = http_probed(port, Vec::new());
        // Two probes with a pause between them must fit in the budget.
        let mut job = job;
        job.config.health_check_timeout_secs = 30;
        let writer = Arc::new(RecordingLogWriter::default());
        let context = context_writing_to(&writer);

        let (container_id, host_port, container_port) =
            deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
                .await
                .expect("a healthy app is ready");

        assert_eq!(container_id, CONTAINER_ID);
        assert_eq!(host_port, port);
        assert_eq!(container_port, Some(3000));
        let lines = writer.lines.lock().unwrap();
        assert!(lines.iter().any(|line| line.contains("(2/2)")));
        assert!(lines
            .iter()
            .any(|line| line.contains(&format!("ready at http://127.0.0.1:{port}"))));
    }

    #[test]
    fn health_path_precedence_is_override_then_repository_then_config_then_default() {
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = |customize: fn(DeployImageJobBuilder) -> DeployImageJobBuilder| {
            customize(builder()).build(deployer.clone()).unwrap()
        };

        let everything = job(|b| {
            b.health_check_path_override(Some("/override".to_string()))
                .health(Some(HealthCheckConfig {
                    path: "/config".to_string(),
                    ..Default::default()
                }))
                .health_check_path(Some("/default".to_string()))
        });
        assert_eq!(
            everything.effective_replica_health_path(Some("/repo")),
            Some("/override".to_string())
        );

        let no_override = job(|b| {
            b.health(Some(HealthCheckConfig {
                path: "/config".to_string(),
                ..Default::default()
            }))
            .health_check_path(Some("/default".to_string()))
        });
        assert_eq!(
            no_override.effective_replica_health_path(Some("/repo")),
            Some("/repo".to_string())
        );
        assert_eq!(
            no_override.effective_replica_health_path(None),
            Some("/config".to_string())
        );

        let default_only = job(|b| b.health_check_path(Some("/default".to_string())));
        assert_eq!(
            default_only.effective_replica_health_path(None),
            Some("/default".to_string())
        );

        let cleared = job(|b| b);
        assert_eq!(cleared.effective_replica_health_path(None), None);
    }

    #[test]
    fn remote_replica_urls_bracket_ipv6_exactly_once() {
        for address in ["fd00::9", "[fd00::9]"] {
            assert_eq!(
                replica_url(&remote_on(address), "web", 3000, 49000, Some("/ready")),
                "http://[fd00::9]:49000/ready"
            );
            assert_eq!(
                replica_url(&remote_on(address), "web", 3000, 49000, None),
                "http://[fd00::9]:49000"
            );
        }
    }

    #[test]
    fn replica_url_uses_the_private_address_for_remote_nodes() {
        assert_eq!(
            replica_url(&remote_on("10.0.0.9"), "web", 3000, 49000, Some("/ready")),
            "http://10.0.0.9:49000/ready"
        );
        assert_eq!(
            replica_url(&remote_on("10.0.0.9"), "web", 3000, 49000, None),
            "http://10.0.0.9:49000"
        );
        assert_eq!(
            replica_url(&NodeAssignment::Local, "web", 3000, 49000, Some("/ready")),
            temps_core::DeploymentMode::build_container_url("web", 3000, 49000, Some("/ready"))
        );
    }

    #[test]
    fn only_multi_replica_deployments_number_their_containers() {
        let deployer = Arc::new(ScriptedDeployer::default());
        let single = builder().build(deployer.clone()).unwrap();
        assert_eq!(single.replica_container_name(0), "web");
        let many = builder().replicas(3).build(deployer).unwrap();
        assert_eq!(many.replica_container_name(0), "web-1");
        assert_eq!(many.replica_container_name(2), "web-3");
    }

    #[test]
    fn labels_identify_the_deployment_for_log_collection_and_reconciliation() {
        let context = context_writing_to(&Arc::default());
        let labels = replica_labels(&context, "web");
        assert_eq!(labels["sh.temps.managed"], "true");
        assert_eq!(labels["sh.temps.service"], "web");
        assert_eq!(labels["sh.temps.deploy_id"], "7");
        assert_eq!(
            labels["sh.temps.project_id"],
            context.project_id.to_string()
        );
        assert_eq!(
            labels["sh.temps.environment"],
            context.environment_id.to_string()
        );
        // Set here so the image's own cannot stand in for them.
        assert_eq!(labels[temps_workload::labels::KIND], "deployment");
        assert_eq!(labels[temps_workload::labels::OWNER_ID], "7");
    }

    /// #2462: a replica Temps stops (one kept for a failed deployment's
    /// logs) must stay stopped when Docker or the host restarts. `always`
    /// started it again; `unless-stopped` still restarts it after a crash.
    #[tokio::test]
    async fn a_replica_restarts_unless_temps_stopped_it() {
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());

        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .expect("a replica with no health path is ready once running");

        let requests = deployer.requests.lock().unwrap();
        assert!(
            matches!(requests[0].restart_policy, RestartPolicy::UnlessStopped),
            "{:?}",
            requests[0].restart_policy
        );
        // Without a database there is no owner ID: the replica still starts,
        // and the cleanup of interrupted deployments never matches it.
        assert!(!requests[0]
            .labels
            .contains_key(crate::services::container_ownership::CONTAINER_INSTANCE_LABEL));
    }

    /// #2446: a replica carries this install's owner ID and the name it was
    /// created with, which is what lets a later cleanup prove it is this
    /// install's when its deployment is interrupted before recording it.
    #[tokio::test]
    async fn a_replica_carries_the_proof_that_this_install_created_it() {
        use crate::services::container_ownership::{
            CONTAINER_INSTANCE_LABEL, CONTAINER_NAME_LABEL,
        };
        if !temps_test_utils::docker_available().await {
            eprintln!("SKIPPED replica ownership label test: Docker unavailable");
            return;
        }
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .expect("test database");
        let db = test_db.connection_arc();
        let data_dir = tempfile::tempdir().expect("data directory");
        let mut server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://test:test@localhost/test".to_string(),
            None,
            None,
        )
        .expect("server config");
        server_config.data_dir = data_dir.path().to_path_buf();
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            db.clone(),
        ));
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = builder()
            .failed_container_retention(db.clone(), 7)
            .config_service(config_service)
            .build(deployer.clone())
            .unwrap();
        let context = context_writing_to(&Arc::default());

        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .expect("a replica with no health path is ready once running");

        let owner = temps_docker_housekeeping::services::image_ownership::load_image_owner_id(
            db.as_ref(),
            data_dir.path(),
        )
        .await
        .expect("owner ID readable")
        .expect("creating the replica created the owner ID");
        let requests = deployer.requests.lock().unwrap();
        assert_eq!(requests[0].labels[CONTAINER_INSTANCE_LABEL], owner);
        assert_eq!(
            requests[0].labels[CONTAINER_NAME_LABEL],
            requests[0].container_name
        );
        assert_eq!(requests[0].labels["sh.temps.deploy_id"], "7");
    }
}
