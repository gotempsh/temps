// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Applying a ruleset where the Docker bridges live.
//!
//! On Linux the bridges are the host's: [`HostNft`] runs `nft` directly.
//! On macOS they are inside the Docker VM (colima, Docker Desktop), where
//! Temps cannot run a process. [`DockerVmNft`] runs `nft` in a short-lived
//! helper container on the VM's network namespace with `NET_ADMIN`, and
//! nothing else. Both apply the same bytes, so a policy tested on a laptop
//! is the policy a server enforces.
//!
//! Both refuse to apply when bridged traffic does not reach netfilter
//! (`net.bridge.bridge-nf-call-iptables` is not 1): traffic between two
//! containers on one bridge would then skip every rule, and a policy that
//! silently does not apply is worse than one that fails.

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bollard::models::{ContainerConfig, ContainerCreateBody, HostConfig};
use bollard::query_parameters::{
    CommitContainerOptionsBuilder, CreateContainerOptionsBuilder, LogsOptions,
    RemoveContainerOptions, UploadToContainerOptionsBuilder, WaitContainerOptions,
};
use bollard::Docker;
use futures::StreamExt;
use temps_image_pins::PinnedImage;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::binding::node_removal_ruleset;
use crate::nft::{removal_ruleset, TableName};
use crate::rule::Cidr;

/// Where the kernel says whether bridged frames reach netfilter.
pub const BRIDGE_NF_SYSCTL: &str = "/proc/sys/net/bridge/bridge-nf-call-iptables";

/// Exit code the helper uses for "bridged traffic would bypass the rules".
const EXIT_BRIDGE_NF_DISABLED: i64 = 3;

#[derive(Debug, thiserror::Error)]
pub enum NftError {
    #[error(
        "bridged traffic does not reach netfilter on {location} ({BRIDGE_NF_SYSCTL} is {value}): \
         traffic between containers on one bridge would bypass every policy. \
         Load br_netfilter and set net.bridge.bridge-nf-call-iptables=1"
    )]
    BridgeNetfilterDisabled { location: String, value: String },
    #[error("nft on {location} rejected the ruleset (exit {status}): {output}")]
    Rejected {
        location: String,
        status: i64,
        output: String,
    },
    #[error("could not run '{program}' on {location}: {reason}")]
    Spawn {
        location: String,
        program: String,
        reason: String,
    },
    #[error("Docker {operation} for the nft helper failed: {reason}")]
    Docker { operation: String, reason: String },
    #[error("building the nft helper image {image} failed: {reason}")]
    HelperImage { image: String, reason: String },
    #[error("the tracked connections of restricted workloads on {location} could not be forgotten: {reason}")]
    Connections { location: String, reason: String },
    #[error("nft on {location} did not finish within {timeout_secs}s")]
    Timeout { location: String, timeout_secs: u64 },
}

#[async_trait]
pub trait NftExecutor: Send + Sync {
    /// Applies an `nft -f` script in one transaction.
    async fn apply(&self, ruleset: &str) -> Result<(), NftError>;

    /// Removes `table`. Succeeds when it is already absent.
    async fn remove(&self, table: &TableName) -> Result<(), NftError>;

    /// `nft list table inet <table>`, or `None` when it does not exist.
    async fn list(&self, table: &TableName) -> Result<Option<String>, NftError>;

    /// Whether every one of `tables` (`inet temps_netpol`, see
    /// [`crate::nft::declared_tables`]) is in the kernel. An error when that
    /// cannot be told: a caller must not read it as present.
    async fn tables_present(&self, tables: &[String]) -> Result<bool, NftError>;

    /// Removes both node tables (`inet` and `bridge`) that a previous
    /// process may have left behind, e.g. one that enforced and was
    /// restarted after the node was switched back to legacy. Idempotent.
    ///
    /// Implementations succeed without touching the kernel when they can
    /// tell nothing was ever installed through them (no `nft` program on the
    /// host, no privilege to change the ruleset, no helper image in the
    /// VM), so a node that never enforced pays nothing for the check.
    async fn clear_leftover_tables(&self, table: &TableName) -> Result<(), NftError> {
        self.apply(&node_removal_ruleset(table)).await
    }

    /// Forgets the tracked connections of `addresses`, so the rules just
    /// applied judge them again (see [`crate::conntrack`]), except those a
    /// source in `keep` opened. Returns how many.
    ///
    /// Fails where only a ruleset can be delivered, such as a Docker VM.
    async fn forget_connections(
        &self,
        _addresses: &BTreeSet<IpAddr>,
        _keep: &[Cidr],
    ) -> Result<usize, NftError> {
        Err(NftError::Connections {
            location: self.location(),
            reason: "its connection table is not reachable from here".to_string(),
        })
    }

    /// Where the rules land, for logs and errors.
    fn location(&self) -> String;
}

/// Whether nft refused for lack of privilege: a process that cannot change
/// the ruleset cannot have installed tables through this executor either.
fn not_permitted(output: &str) -> bool {
    output.contains("Operation not permitted") || output.contains("Permission denied")
}

/// The executor for where the daemon runs (ADR-055 §17): the host's own
/// `nft` when this is Linux and the daemon is on this machine (an unset or
/// `unix://` `DOCKER_HOST`, the test `DockerRuntime` makes for host-level
/// facts), the daemon's VM through a helper container otherwise. On macOS a
/// `unix://` socket still leads into a VM, so it takes the helper path.
pub fn choose_executor(docker: Docker, daemon_is_local: bool) -> Box<dyn NftExecutor> {
    if cfg!(target_os = "linux") && daemon_is_local {
        Box::new(HostNft::new())
    } else {
        Box::new(DockerVmNft::new(docker))
    }
}

/// `nft` on this host.
#[derive(Debug, Clone)]
pub struct HostNft {
    program: String,
    timeout: Duration,
}

impl Default for HostNft {
    fn default() -> Self {
        Self::new()
    }
}

impl HostNft {
    pub fn new() -> Self {
        Self {
            program: "nft".to_string(),
            timeout: Duration::from_secs(30),
        }
    }

    async fn run(&self, args: &[&str], stdin: Option<&str>) -> Result<(i64, String), NftError> {
        let location = self.location();
        let mut command = tokio::process::Command::new(&self.program);
        command
            .args(args)
            .stdin(if stdin.is_some() {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let spawn_error = |e: std::io::Error| NftError::Spawn {
            location: location.clone(),
            program: self.program.clone(),
            reason: e.to_string(),
        };
        let mut child = command.spawn().map_err(spawn_error)?;
        if let (Some(script), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(script.as_bytes())
                .await
                .map_err(spawn_error)?;
            drop(pipe);
        }
        let output = tokio::time::timeout(self.timeout, child.wait_with_output())
            .await
            .map_err(|_| NftError::Timeout {
                location: location.clone(),
                timeout_secs: self.timeout.as_secs(),
            })?
            .map_err(spawn_error)?;
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Ok((i64::from(output.status.code().unwrap_or(-1)), text))
    }
}

#[async_trait]
impl NftExecutor for HostNft {
    async fn apply(&self, ruleset: &str) -> Result<(), NftError> {
        let value = tokio::fs::read_to_string(BRIDGE_NF_SYSCTL)
            .await
            .map(|v| v.trim().to_string())
            .unwrap_or_else(|_| "missing".to_string());
        if value != "1" {
            return Err(NftError::BridgeNetfilterDisabled {
                location: self.location(),
                value,
            });
        }
        let (status, output) = self.run(&["-f", "-"], Some(ruleset)).await?;
        rejected_unless_ok(self.location(), status, output)
    }

    async fn remove(&self, table: &TableName) -> Result<(), NftError> {
        let (status, output) = self
            .run(&["-f", "-"], Some(&removal_ruleset(table)))
            .await?;
        rejected_unless_ok(self.location(), status, output)
    }

    async fn list(&self, table: &TableName) -> Result<Option<String>, NftError> {
        let (status, output) = self
            .run(&["list", "table", "inet", table.as_str()], None)
            .await?;
        listing(self.location(), status, output)
    }

    async fn tables_present(&self, tables: &[String]) -> Result<bool, NftError> {
        let (status, output) = self.run(&["list", "tables"], None).await?;
        lists_every(self.location(), status, output, tables)
    }

    async fn clear_leftover_tables(&self, table: &TableName) -> Result<(), NftError> {
        let result = self
            .run(&["-f", "-"], Some(&node_removal_ruleset(table)))
            .await;
        match result {
            // No nft program: nothing can have been installed through it.
            Err(NftError::Spawn { reason, .. })
                if reason.contains("No such file") || reason.contains("not found") =>
            {
                debug!(program = %self.program, table = %table, "no nft program; no leftover network policy tables to clear");
                Ok(())
            }
            Err(e) => Err(e),
            Ok((status, output)) if status != 0 && not_permitted(&output) => {
                debug!(table = %table, %output, "nft not permitted; no leftover network policy tables can exist");
                Ok(())
            }
            Ok((status, output)) => rejected_unless_ok(self.location(), status, output),
        }
    }

    #[cfg(target_os = "linux")]
    async fn forget_connections(
        &self,
        addresses: &BTreeSet<IpAddr>,
        keep: &[Cidr],
    ) -> Result<usize, NftError> {
        let failed = |reason: String| NftError::Connections {
            location: self.location(),
            reason,
        };
        let (addresses, keep) = (addresses.clone(), keep.to_vec());
        tokio::task::spawn_blocking(move || crate::conntrack::forget(&addresses, &keep))
            .await
            .map_err(|e| failed(e.to_string()))?
            .map_err(|e| failed(e.to_string()))
    }

    fn location(&self) -> String {
        "this host".to_string()
    }
}

/// `nft` inside the Docker VM, through a helper container.
pub struct DockerVmNft {
    docker: Docker,
    /// Built from this release's base image, so its name carries that digest.
    image: String,
    timeout: Duration,
    /// One helper at a time: applies are rare and must not interleave.
    serial: Mutex<()>,
    /// When the tables were last seen in the VM, and which.
    seen: Mutex<Option<(Instant, Vec<String>)>>,
}

/// How often [`DockerVmNft::tables_present`] looks: each look is a helper
/// container, unlike the host's own `nft`, which is asked every pass. A
/// flush inside the VM is noticed within this.
const VM_TABLE_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// The helper image: Alpine with nftables, built once per VM and base image.
/// This name alone is the one earlier releases built, from whatever `alpine`
/// was then; see [`helper_image`].
pub const HELPER_IMAGE: &str = "temps-netpol-nft:v1";
const HELPER_BASE_IMAGE: &PinnedImage = &temps_image_pins::ALPINE;

/// The name of the helper image built from the base this release pins. A new
/// digest gives a new name, so an upgrade does not keep using the old build.
pub fn helper_image() -> String {
    let digest = HELPER_BASE_IMAGE.digest;
    let digest = digest.strip_prefix("sha256:").unwrap_or(digest);
    let short: String = digest.chars().take(12).collect();
    format!("{HELPER_IMAGE}-{short}")
}

/// Marks the helper containers, so their own events never wake the enforcer
/// that started them.
pub(crate) const HELPER_LABEL: &str = "sh.temps.netpol.helper";

static HELPER_SEQ: AtomicU64 = AtomicU64::new(0);

fn helper_name(purpose: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!(
        "temps-netpol-{purpose}-{}-{nanos}-{}",
        std::process::id(),
        HELPER_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

impl DockerVmNft {
    pub fn new(docker: Docker) -> Self {
        Self {
            docker,
            image: helper_image(),
            timeout: Duration::from_secs(120),
            serial: Mutex::new(()),
            seen: Mutex::new(None),
        }
    }

    fn docker_error(operation: &str) -> impl Fn(bollard::errors::Error) -> NftError + '_ {
        move |e| NftError::Docker {
            operation: operation.to_string(),
            reason: e.to_string(),
        }
    }

    /// The helper image to run, built if this VM does not have it yet.
    ///
    /// When it cannot be built (no registry or package mirror), one that an
    /// earlier release built is used: the network policies of running
    /// workloads must not stop being applied because of an upgrade.
    pub async fn ensure_helper_image(&self) -> Result<String, NftError> {
        if self.docker.inspect_image(&self.image).await.is_ok() {
            return Ok(self.image.clone());
        }
        let Err(error) = self.build_helper_image().await else {
            return Ok(self.image.clone());
        };
        // Another process may have built it at the same time.
        if self.docker.inspect_image(&self.image).await.is_ok() {
            return Ok(self.image.clone());
        }
        if self.docker.inspect_image(HELPER_IMAGE).await.is_ok() {
            warn!(image = HELPER_IMAGE, %error, "using the nft helper image of an earlier release");
            return Ok(HELPER_IMAGE.to_string());
        }
        Err(error)
    }

    async fn build_helper_image(&self) -> Result<(), NftError> {
        let image_error = |reason: String| NftError::HelperImage {
            image: self.image.clone(),
            reason,
        };
        let base = temps_image_pins::ready(&self.docker, HELPER_BASE_IMAGE, None)
            .await
            .map_err(|e| {
                image_error(format!(
                    "pulling {}: {}",
                    HELPER_BASE_IMAGE.reference,
                    e.cause_text()
                ))
            })?;
        if base != HELPER_BASE_IMAGE.reference {
            return Err(image_error(format!(
                "{} could not be downloaded",
                HELPER_BASE_IMAGE.reference
            )));
        }
        info!(image = %self.image, "building the nft helper image in the Docker VM");
        let name = helper_name("build");
        let run = self
            .run_container(
                &name,
                base,
                &["apk", "add", "--no-cache", "nftables"],
                HelperMode::Plain,
                None,
            )
            .await;
        let (status, output) = match run {
            Ok(done) => done,
            Err(e) => {
                // A failed or timed-out build leaves its container behind,
                // still running after a timeout: remove it (force stops it)
                // so retries do not accumulate containers.
                self.remove_container(&name).await;
                return Err(image_error(e.to_string()));
            }
        };
        let result = if status == 0 {
            let (repo, tag) = self
                .image
                .split_once(':')
                .unwrap_or((&self.image, "latest"));
            let options = CommitContainerOptionsBuilder::new()
                .container(&name)
                .repo(repo)
                .tag(tag)
                .build();
            self.docker
                .commit_container(options, ContainerConfig::default())
                .await
                .map(|_| ())
                .map_err(|e| image_error(format!("committing {name}: {e}")))
        } else {
            Err(image_error(format!(
                "'apk add nftables' exited {status}: {output}"
            )))
        };
        self.remove_container(&name).await;
        result
    }

    async fn remove_container(&self, name: &str) {
        let options = RemoveContainerOptions {
            force: true,
            ..Default::default()
        };
        if let Err(e) = self.docker.remove_container(name, Some(options)).await {
            debug!(container = name, error = %e, "nft helper cleanup failed");
        }
    }

    /// Creates, optionally uploads `/netpol.nft`, starts and waits for a
    /// container. Leaves it in place: the caller removes it.
    async fn run_container(
        &self,
        name: &str,
        image: &str,
        cmd: &[&str],
        mode: HelperMode,
        upload: Option<&str>,
    ) -> Result<(i64, String), NftError> {
        let host_config = match mode {
            HelperMode::Plain => HostConfig::default(),
            HelperMode::NetAdmin => HostConfig {
                network_mode: Some("host".to_string()),
                cap_drop: Some(vec!["ALL".to_string()]),
                cap_add: Some(vec!["NET_ADMIN".to_string()]),
                security_opt: Some(vec!["no-new-privileges".to_string()]),
                ..Default::default()
            },
            // Reads other containers' /proc/<pid>/root/sys: needs the host
            // PID namespace and SYS_PTRACE, and nothing else.
            HelperMode::PortProbe => HostConfig {
                network_mode: Some("host".to_string()),
                pid_mode: Some("host".to_string()),
                cap_drop: Some(vec!["ALL".to_string()]),
                cap_add: Some(vec!["SYS_PTRACE".to_string()]),
                security_opt: Some(vec!["no-new-privileges".to_string()]),
                readonly_rootfs: Some(true),
                ..Default::default()
            },
        };
        let body = ContainerCreateBody {
            image: Some(image.to_string()),
            cmd: Some(cmd.iter().map(|s| s.to_string()).collect()),
            labels: Some([(HELPER_LABEL.to_string(), "1".to_string())].into()),
            host_config: Some(host_config),
            ..Default::default()
        };
        self.docker
            .create_container(
                Some(CreateContainerOptionsBuilder::new().name(name).build()),
                body,
            )
            .await
            .map_err(Self::docker_error("container create"))?;
        if let Some(ruleset) = upload {
            let archive = ruleset_archive(ruleset).map_err(|e| NftError::Docker {
                operation: "ruleset archive".to_string(),
                reason: e.to_string(),
            })?;
            let options = UploadToContainerOptionsBuilder::new().path("/").build();
            self.docker
                .upload_to_container(name, Some(options), bollard::body_full(archive.into()))
                .await
                .map_err(Self::docker_error("ruleset upload"))?;
        }
        self.docker
            .start_container(name, None)
            .await
            .map_err(Self::docker_error("container start"))?;
        let wait = async {
            let mut wait = self
                .docker
                .wait_container(name, None::<WaitContainerOptions>);
            match wait.next().await {
                Some(Ok(status)) => Ok(status.status_code),
                Some(Err(bollard::errors::Error::DockerContainerWaitError { code, .. })) => {
                    Ok(code)
                }
                Some(Err(e)) => Err(Self::docker_error("container wait")(e)),
                None => Ok(-1),
            }
        };
        let status = tokio::time::timeout(self.timeout, wait)
            .await
            .map_err(|_| NftError::Timeout {
                location: self.location(),
                timeout_secs: self.timeout.as_secs(),
            })??;
        let mut logs = self.docker.logs(
            name,
            Some(LogsOptions {
                stdout: true,
                stderr: true,
                ..Default::default()
            }),
        );
        let mut output = String::new();
        while let Some(chunk) = logs.next().await {
            let chunk = chunk.map_err(Self::docker_error("container logs"))?;
            output.push_str(&String::from_utf8_lossy(&chunk.into_bytes()));
        }
        Ok((status, output))
    }

    async fn run_nft(
        &self,
        script: &str,
        ruleset: Option<&str>,
    ) -> Result<(i64, String), NftError> {
        let _serial = self.serial.lock().await;
        let image = self.ensure_helper_image().await?;
        let name = helper_name("nft");
        let result = self
            .run_container(
                &name,
                &image,
                &["/bin/sh", "-c", script],
                HelperMode::NetAdmin,
                ruleset,
            )
            .await;
        self.remove_container(&name).await;
        result
    }

    /// Runs `script` in a helper on the VM's host PID namespace with
    /// `SYS_PTRACE` only (see [`crate::ports`]).
    pub(crate) async fn run_port_probe(&self, script: &str) -> Result<(i64, String), NftError> {
        let _serial = self.serial.lock().await;
        let image = self.ensure_helper_image().await?;
        let name = helper_name("ports");
        let result = self
            .run_container(
                &name,
                &image,
                &["/bin/sh", "-c", script],
                HelperMode::PortProbe,
                None,
            )
            .await;
        self.remove_container(&name).await;
        result
    }
}

/// What a helper container may do.
#[derive(Debug, Clone, Copy)]
enum HelperMode {
    /// Building the image: no special access.
    Plain,
    /// `nft`: the VM's network namespace with `NET_ADMIN`.
    NetAdmin,
    /// Port resolution: the VM's PID namespace with `SYS_PTRACE`.
    PortProbe,
}

/// A tar archive holding `/netpol.nft`.
fn ruleset_archive(ruleset: &str) -> std::io::Result<Vec<u8>> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(ruleset.len() as u64);
    header.set_mode(0o600);
    header.set_cksum();
    builder.append_data(&mut header, "netpol.nft", ruleset.as_bytes())?;
    builder.into_inner()
}

#[async_trait]
impl NftExecutor for DockerVmNft {
    async fn apply(&self, ruleset: &str) -> Result<(), NftError> {
        let script = format!(
            "v=$(cat {BRIDGE_NF_SYSCTL} 2>/dev/null || echo missing); \
             if [ \"$v\" != 1 ]; then echo \"$v\"; exit {EXIT_BRIDGE_NF_DISABLED}; fi; \
             exec nft -f /netpol.nft"
        );
        let (status, output) = self.run_nft(&script, Some(ruleset)).await?;
        if status == EXIT_BRIDGE_NF_DISABLED {
            return Err(NftError::BridgeNetfilterDisabled {
                location: self.location(),
                value: output.trim().to_string(),
            });
        }
        rejected_unless_ok(self.location(), status, output)
    }

    async fn remove(&self, table: &TableName) -> Result<(), NftError> {
        let (status, output) = self
            .run_nft("exec nft -f /netpol.nft", Some(&removal_ruleset(table)))
            .await?;
        rejected_unless_ok(self.location(), status, output)
    }

    async fn list(&self, table: &TableName) -> Result<Option<String>, NftError> {
        let script = format!("exec nft list table inet {table}");
        let (status, output) = self.run_nft(&script, None).await?;
        listing(self.location(), status, output)
    }

    async fn tables_present(&self, tables: &[String]) -> Result<bool, NftError> {
        let mut seen = self.seen.lock().await;
        if let Some((at, held)) = seen.as_ref() {
            if at.elapsed() < VM_TABLE_CHECK_INTERVAL && held == tables {
                return Ok(true);
            }
        }
        let (status, output) = self.run_nft("exec nft list tables", None).await?;
        let present = lists_every(self.location(), status, output, tables)?;
        *seen = present.then(|| (Instant::now(), tables.to_vec()));
        Ok(present)
    }

    async fn clear_leftover_tables(&self, table: &TableName) -> Result<(), NftError> {
        // Every ruleset reaches the VM through the helper image, so a VM
        // without it never received one: skip building it just to clear
        // nothing.
        if self.docker.inspect_image(&self.image).await.is_err()
            && self.docker.inspect_image(HELPER_IMAGE).await.is_err()
        {
            debug!(image = %self.image, table = %table, "no nft helper image in the Docker VM; no leftover network policy tables to clear");
            return Ok(());
        }
        let (status, output) = self
            .run_nft(
                "exec nft -f /netpol.nft",
                Some(&node_removal_ruleset(table)),
            )
            .await?;
        rejected_unless_ok(self.location(), status, output)
    }

    fn location(&self) -> String {
        "the Docker VM".to_string()
    }
}

fn rejected_unless_ok(location: String, status: i64, output: String) -> Result<(), NftError> {
    if status == 0 {
        Ok(())
    } else {
        Err(NftError::Rejected {
            location,
            status,
            output: output.trim().to_string(),
        })
    }
}

/// Whether the output of `nft list tables` names every one of `tables`.
fn lists_every(
    location: String,
    status: i64,
    output: String,
    tables: &[String],
) -> Result<bool, NftError> {
    if status != 0 {
        return Err(NftError::Rejected {
            location,
            status,
            output: output.trim().to_string(),
        });
    }
    let listed: std::collections::HashSet<&str> = output
        .lines()
        .filter_map(|line| line.trim().strip_prefix("table "))
        .map(str::trim)
        .collect();
    Ok(tables.iter().all(|table| listed.contains(table.as_str())))
}

fn listing(location: String, status: i64, output: String) -> Result<Option<String>, NftError> {
    if status == 0 {
        Ok(Some(output))
    } else if output.contains("No such file or directory") {
        Ok(None)
    } else {
        Err(NftError::Rejected {
            location,
            status,
            output: output.trim().to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn missing(fake: &temps_docker_capture::FakeDocker, method: &str, path: &str, status: u16) {
        fake.respond(
            method.parse().expect("a method"),
            path,
            status,
            serde_json::json!({ "message": "synthetic" }),
        );
    }

    /// The build of an earlier release is not kept in use, unless this one
    /// cannot be made.
    #[tokio::test]
    async fn the_helper_of_an_earlier_release_is_only_a_fallback() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("fake Docker");
        let nft = DockerVmNft::new(fake.docker());
        let image = helper_image();
        assert!(
            HELPER_BASE_IMAGE
                .digest
                .contains(&image[HELPER_IMAGE.len() + 1..]),
            "{image}"
        );
        let present = serde_json::json!({ "Id": "sha256:helper" });
        for name in [image.as_str(), HELPER_IMAGE] {
            fake.respond(
                temps_docker_capture::Method::GET,
                &format!("/images/{name}/json"),
                200,
                present.clone(),
            );
        }
        assert_eq!(nft.ensure_helper_image().await.expect("ready"), image);

        missing(&fake, "GET", &format!("/images/{image}/json"), 404);
        missing(&fake, "POST", "/images/create", 500);
        assert_eq!(
            nft.ensure_helper_image().await.expect("ready"),
            HELPER_IMAGE
        );

        missing(&fake, "GET", &format!("/images/{HELPER_IMAGE}/json"), 404);
        assert!(nft.ensure_helper_image().await.is_err());
    }

    #[test]
    fn helper_names_are_unique() {
        assert_ne!(helper_name("nft"), helper_name("nft"));
        assert!(helper_name("nft").starts_with("temps-netpol-nft-"));
    }

    #[test]
    fn the_ruleset_archive_holds_one_private_file() {
        let bytes = ruleset_archive("table inet t {}\n").unwrap();
        let mut archive = tar::Archive::new(bytes.as_slice());
        let entries: Vec<_> = archive
            .entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.path().unwrap().display().to_string(),
                    e.header().mode().unwrap(),
                    e.size(),
                )
            })
            .collect();
        assert_eq!(entries, [("netpol.nft".to_string(), 0o600, 16)]);
    }

    #[test]
    fn a_missing_table_lists_as_none() {
        let missing = "Error: No such file or directory\nlist table inet t\n".to_string();
        assert_eq!(listing("x".into(), 1, missing).unwrap(), None);
        assert!(matches!(
            listing("x".into(), 1, "syntax error".into()),
            Err(NftError::Rejected { status: 1, .. })
        ));
        assert_eq!(
            listing("x".into(), 0, "table".into()).unwrap(),
            Some("table".into())
        );
    }

    #[test]
    fn a_table_counts_as_present_only_when_listed_by_family_and_name() {
        let wanted = [
            "inet temps_netpol".to_string(),
            "bridge temps_netpol".to_string(),
        ];
        let list = |text: &str| lists_every("x".into(), 0, text.into(), &wanted).unwrap();
        assert!(list(
            "table ip nat\ntable inet temps_netpol\ntable bridge temps_netpol\n"
        ));
        assert!(
            !list("table inet temps_netpol\n"),
            "the bridge table is gone"
        );
        assert!(!list(
            "table inet temps_netpol_hp\ntable bridge temps_netpol\n"
        ));
        assert!(!list(""), "a flushed ruleset lists nothing");
        assert!(matches!(
            lists_every("x".into(), 1, "Operation not permitted".into(), &wanted),
            Err(NftError::Rejected { status: 1, .. })
        ));
    }

    #[test]
    fn errors_say_where_and_how_to_fix() {
        let e = NftError::BridgeNetfilterDisabled {
            location: "the Docker VM".into(),
            value: "0".into(),
        };
        let text = e.to_string();
        assert!(
            text.contains("the Docker VM") && text.contains("br_netfilter"),
            "{text}"
        );
    }
}
