// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A Mac worker's edge container (ADR-123).
//!
//! The edge ([`crate::edge`]) dials workloads at `<mesh address>:<host
//! port>`, which only the Docker app's VM routes. So on a Mac it runs as
//! `temps agent edge` in its own container, in the VM's host network next to
//! the mesh sidecar, from the Linux build of the agent's own version:
//!
//! - no capability, no Docker socket, no host path, `no-new-privileges`, a
//!   read-only root; its state lives in one named volume;
//! - it reads the node's credentials from that volume, written there by the
//!   agent before it starts (mode `0400`);
//! - its tunnel origin listens on `127.0.0.1`, where the control plane's
//!   tunnel configuration sends connectors. The Docker apps forward that to
//!   the Mac's loopback, which workloads reach through `host-gateway`, so
//!   the origin admits only processes in the edge's own PID namespace (its
//!   connectors; see `connectors::peer_process`).
//!
//! Every container, image and volume here carries [`ROLE_LABEL`] with
//! [`EDGE_ROLE`]; one without it is never changed or removed.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use super::{
    docker, docker_ok, docker_within, strings, DockerEndpoint, MacWorkerError, ROLE_LABEL,
};

/// The edge container's name in the VM.
pub const EDGE_CONTAINER: &str = "temps-mac-edge";
/// [`ROLE_LABEL`] value on the edge's container, image and volume.
pub const EDGE_ROLE: &str = "edge";
/// The volume holding the edge's state and credentials.
pub const EDGE_VOLUME: &str = "temps-mac-edge-data";
/// Where the volume is mounted, and the edge's `TEMPS_DATA_DIR`.
pub const EDGE_DATA_DIR: &str = "/var/lib/temps";
/// Image repository of the edge image; the tag is content-addressed.
pub const EDGE_IMAGE_REPOSITORY: &str = "temps-mac-edge";
const SPEC_LABEL: &str = "sh.temps.mac-worker.spec";

/// How long Docker waits for the edge to stop before killing it: the edge
/// gives its connectors their 35-second stop grace (ADR-123).
pub const EDGE_STOP_TIMEOUT: Duration = Duration::from_secs(40);

/// Building the image copies the ~270 MB binary into the VM and installs
/// CA certificates; it takes longer than an ordinary Docker call.
const BUILD_TIMEOUT: Duration = Duration::from_secs(900);

/// The edge image: the base the release image uses (the release binary
/// links its glibc), CA certificates for connector downloads and provider
/// APIs, and the Linux `temps` binary next to this file in the build
/// context.
pub const EDGE_DOCKERFILE: &str = "\
# Temps edge for macOS workers (ADR-123)
FROM debian:bookworm-slim@sha256:3783cc01769c7b2b1b83a5c5ad96c815348e28ed7da68e2e3687004faa906251
RUN apt-get update \\
 && apt-get install -y --no-install-recommends ca-certificates \\
 && rm -rf /var/lib/apt/lists/* \\
 && mkdir -p /var/lib/temps
COPY temps /usr/local/bin/temps
LABEL sh.temps.mac-worker.role=\"edge\"
ENTRYPOINT [\"/usr/local/bin/temps\"]
";

/// The Linux `temps` binary the edge image is built from, with its hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeBinary {
    pub path: PathBuf,
    pub sha256: String,
}

impl EdgeBinary {
    /// Hash `path` once; the supervisor keeps the result for as long as the
    /// binary does not change.
    pub fn hash(path: &Path) -> Result<Self, MacWorkerError> {
        let failed = |reason: String| MacWorkerError::EdgeBinary {
            path: path.to_path_buf(),
            reason,
        };
        let mut file = std::fs::File::open(path).map_err(|e| failed(e.to_string()))?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 1 << 16];
        loop {
            let read = file.read(&mut buffer).map_err(|e| failed(e.to_string()))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(Self {
            path: path.to_path_buf(),
            sha256: hex::encode(hasher.finalize()),
        })
    }

    /// The image tag: a changed binary or Dockerfile is a new image, and an
    /// unchanged one is never rebuilt.
    pub fn image_tag(&self) -> String {
        let digest = temps_core::crypto::sha256_hex(&format!("{EDGE_DOCKERFILE}|{}", self.sha256));
        format!("{EDGE_IMAGE_REPOSITORY}:{}", &digest[..12])
    }
}

/// One file the edge reads from its data directory, written into the volume
/// before the container starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeFile {
    /// A plain file name in [`EDGE_DATA_DIR`].
    pub name: &'static str,
    pub contents: Vec<u8>,
}

/// Everything the edge container is created from.
#[derive(Debug, Clone)]
pub struct EdgeSpec {
    pub binary: EdgeBinary,
    pub files: Vec<EdgeFile>,
}

impl EdgeSpec {
    /// A fingerprint of the image, the arguments and every file: a container
    /// carrying another one is replaced, so new credentials or a new agent
    /// version reach the edge.
    pub fn fingerprint(&self) -> String {
        let mut spec = format!("{}|{}", self.binary.image_tag(), self.args(None).join(" "));
        for file in &self.files {
            spec.push('|');
            spec.push_str(file.name);
            spec.push('=');
            spec.push_str(&hex::encode(Sha256::digest(&file.contents)));
        }
        temps_core::crypto::sha256_hex(&spec)[..16].to_string()
    }

    /// `docker run` arguments for the edge (after `--host <host>`).
    pub fn run_args(&self) -> Vec<String> {
        self.args(Some(&self.fingerprint()))
    }

    fn args(&self, fingerprint: Option<&str>) -> Vec<String> {
        let mut args = strings(&[
            "run",
            "--detach",
            "--name",
            EDGE_CONTAINER,
            // Back after a VM restart before the agent is, serving the last
            // route snapshot from its volume.
            "--restart",
            "unless-stopped",
            // Room for the connectors' stop grace (EDGE_STOP_TIMEOUT).
            "--stop-timeout",
            "40",
            // The VM's network namespace: the mesh address, every published
            // port and the sidecar's egress forwarder are local there.
            "--network",
            "host",
            // No capability at all: it only listens on unprivileged ports
            // and dials. No device, no host path, no Docker socket.
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--read-only",
            "--tmpfs",
            "/tmp:rw,noexec,nosuid,size=16m",
            "--memory",
            "384m",
            "--pids-limit",
            "512",
            "--log-opt",
            "max-size=5m",
            "--log-opt",
            "max-file=2",
        ]);
        args.push("--volume".into());
        args.push(format!("{EDGE_VOLUME}:{EDGE_DATA_DIR}"));
        for (key, value) in [("TEMPS_DATA_DIR", EDGE_DATA_DIR), ("HOME", EDGE_DATA_DIR)] {
            args.push("--env".into());
            args.push(format!("{key}={value}"));
        }
        args.push("--label".into());
        args.push(format!("{ROLE_LABEL}={EDGE_ROLE}"));
        if let Some(fingerprint) = fingerprint {
            args.push("--label".into());
            args.push(format!("{SPEC_LABEL}={fingerprint}"));
        }
        args.push(self.binary.image_tag());
        for arg in ["agent", "edge", "--origin-peers", "edge-processes"] {
            args.push(arg.into());
        }
        args
    }
}

/// What [`ensure_edge`] found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeAction {
    AlreadyRunning,
    Started,
    Created,
    Replaced,
}

/// Make the edge container exist, run, and match `spec`. `build_dir` is a
/// directory on the Mac the image's build context is assembled in when the
/// image is missing; it is emptied afterwards.
pub fn ensure_edge(
    endpoint: &DockerEndpoint,
    spec: &EdgeSpec,
    build_dir: &Path,
) -> Result<EdgeAction, MacWorkerError> {
    let tag = ensure_edge_image(endpoint, &spec.binary, build_dir)?;
    let fingerprint = spec.fingerprint();
    let mut replaced = false;
    match inspect_edge(endpoint)? {
        None => {}
        Some(found) if found.role != EDGE_ROLE => {
            return Err(MacWorkerError::ForeignEdgeResource {
                kind: "container",
                name: EDGE_CONTAINER,
            })
        }
        Some(found) if found.spec == fingerprint => {
            if found.running {
                return Ok(EdgeAction::AlreadyRunning);
            }
            docker_ok(endpoint, &strings(&["start", EDGE_CONTAINER]), None)?;
            return Ok(EdgeAction::Started);
        }
        Some(_) => {
            stop_and_remove(endpoint)?;
            replaced = true;
        }
    }
    ensure_edge_volume(endpoint)?;
    for file in &spec.files {
        write_edge_file(endpoint, &tag, file)?;
    }
    docker_ok(endpoint, &spec.run_args(), None)?;
    if let Err(error) = remove_old_edge_images(endpoint, &tag) {
        tracing::warn!(%error, "could not remove earlier edge images from the Docker app's VM");
    }
    Ok(if replaced {
        EdgeAction::Replaced
    } else {
        EdgeAction::Created
    })
}

/// Remove the edge container, if it is ours. Its volume stays, so a new
/// edge starts from the last route snapshot.
pub fn remove_edge(endpoint: &DockerEndpoint) -> Result<bool, MacWorkerError> {
    match inspect_edge(endpoint)? {
        None => Ok(false),
        Some(found) if found.role != EDGE_ROLE => Err(MacWorkerError::ForeignEdgeResource {
            kind: "container",
            name: EDGE_CONTAINER,
        }),
        Some(_) => {
            stop_and_remove(endpoint)?;
            Ok(true)
        }
    }
}

/// Stop the edge with its stop grace, so its tunnels finish the requests
/// they carry, then remove it.
fn stop_and_remove(endpoint: &DockerEndpoint) -> Result<(), MacWorkerError> {
    let grace = EDGE_STOP_TIMEOUT.as_secs().to_string();
    if let Err(error) = docker_ok(
        endpoint,
        &strings(&["stop", "--time", &grace, EDGE_CONTAINER]),
        None,
    ) {
        tracing::warn!(%error, "the edge did not stop cleanly; removing it anyway");
    }
    docker_ok(endpoint, &strings(&["rm", "--force", EDGE_CONTAINER]), None).map(|_| ())
}

struct Inspected {
    role: String,
    spec: String,
    running: bool,
}

fn inspect_edge(endpoint: &DockerEndpoint) -> Result<Option<Inspected>, MacWorkerError> {
    let format = format!(
        "{{{{index .Config.Labels \"{ROLE_LABEL}\"}}}}|{{{{index .Config.Labels \"{SPEC_LABEL}\"}}}}|{{{{.State.Running}}}}"
    );
    let output = docker(
        endpoint,
        &strings(&["container", "inspect", "--format", &format, EDGE_CONTAINER]),
        None,
    )?;
    if !output.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut fields = text.trim().split('|');
    Ok(Some(Inspected {
        role: fields.next().unwrap_or_default().to_string(),
        spec: fields.next().unwrap_or_default().to_string(),
        running: fields.next() == Some("true"),
    }))
}

/// Build the edge image in the VM unless it is already there.
pub fn ensure_edge_image(
    endpoint: &DockerEndpoint,
    binary: &EdgeBinary,
    build_dir: &Path,
) -> Result<String, MacWorkerError> {
    let tag = binary.image_tag();
    let format = format!("{{{{index .Config.Labels \"{ROLE_LABEL}\"}}}}");
    let present = docker(
        endpoint,
        &strings(&["image", "inspect", "--format", &format, &tag]),
        None,
    )?;
    if present.status.success() {
        // Our tag on an image we did not build: never run it as the edge.
        if String::from_utf8_lossy(&present.stdout).trim() != EDGE_ROLE {
            return Err(MacWorkerError::ForeignEdgeResource {
                kind: "image",
                name: EDGE_IMAGE_REPOSITORY,
            });
        }
        return Ok(tag);
    }
    tracing::info!(image = %tag, binary = %binary.path.display(), "building the edge image in the Docker app's VM");
    let context = build_dir.join(&binary.sha256[..12]);
    let assemble = || -> std::io::Result<()> {
        std::fs::create_dir_all(&context)?;
        std::fs::write(context.join("Dockerfile"), EDGE_DOCKERFILE)?;
        std::fs::copy(&binary.path, context.join("temps"))?;
        Ok(())
    };
    let built = assemble()
        .map_err(|error| MacWorkerError::EdgeBinary {
            path: binary.path.clone(),
            reason: format!(
                "could not prepare the build context in {}: {error}",
                context.display()
            ),
        })
        // The tag names the digest: the bytes in the image must be those.
        // A binary rebuilt since it was hashed is hashed again next pass.
        .and_then(|()| {
            let copied = EdgeBinary::hash(&context.join("temps"))?;
            if copied.sha256 == binary.sha256 {
                Ok(())
            } else {
                Err(MacWorkerError::EdgeBinary {
                    path: binary.path.clone(),
                    reason: "the file changed after it was hashed; it is hashed again on the \
                             next check"
                        .into(),
                })
            }
        })
        .and_then(|()| {
            let context = context.to_string_lossy().into_owned();
            let output = docker_within(
                endpoint,
                &strings(&["build", "--quiet", "--tag", &tag, &context]),
                None,
                BUILD_TIMEOUT,
            )?;
            if output.status.success() {
                Ok(())
            } else {
                Err(MacWorkerError::Docker {
                    operation: "build".into(),
                    host: endpoint.host.clone(),
                    reason: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                })
            }
        });
    let _ = std::fs::remove_dir_all(&context);
    built.map(|()| tag)
}

fn ensure_edge_volume(endpoint: &DockerEndpoint) -> Result<(), MacWorkerError> {
    let format = format!("{{{{index .Labels \"{ROLE_LABEL}\"}}}}");
    let inspected = docker(
        endpoint,
        &strings(&["volume", "inspect", "--format", &format, EDGE_VOLUME]),
        None,
    )?;
    if inspected.status.success() {
        if String::from_utf8_lossy(&inspected.stdout).trim() != EDGE_ROLE {
            return Err(MacWorkerError::ForeignEdgeResource {
                kind: "volume",
                name: EDGE_VOLUME,
            });
        }
        return Ok(());
    }
    docker_ok(
        endpoint,
        &strings(&[
            "volume",
            "create",
            "--label",
            &format!("{ROLE_LABEL}={EDGE_ROLE}"),
            EDGE_VOLUME,
        ]),
        None,
    )
    .map(|_| ())
}

/// `docker run` arguments for the one-off container that writes `name` into
/// the volume from its standard input: no network, no capability, and the
/// file is `0400` before it gets its final name.
pub fn write_file_args(tag: &str, name: &str) -> Vec<String> {
    const SCRIPT: &str = "set -eu; umask 077; \
         target=\"$1/$2\"; cat > \"$target.part\"; chmod 0400 \"$target.part\"; \
         mv -f \"$target.part\" \"$target\"";
    let mut args = strings(&[
        "run",
        "--rm",
        "--interactive",
        "--network",
        "none",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--read-only",
    ]);
    args.push("--label".into());
    args.push(format!("{ROLE_LABEL}=edge-setup"));
    args.push("--volume".into());
    args.push(format!("{EDGE_VOLUME}:{EDGE_DATA_DIR}"));
    args.push("--entrypoint".into());
    args.push("/bin/sh".into());
    args.push(tag.into());
    args.push("-c".into());
    args.push(SCRIPT.into());
    args.push("edge-setup".into());
    args.push(EDGE_DATA_DIR.into());
    args.push(name.into());
    args
}

fn write_edge_file(
    endpoint: &DockerEndpoint,
    tag: &str,
    file: &EdgeFile,
) -> Result<(), MacWorkerError> {
    if file.name.is_empty() || file.name.contains('/') || file.name.starts_with('.') {
        return Err(MacWorkerError::Config {
            path: PathBuf::from(file.name),
            reason: "an edge file name must be a plain file name".into(),
        });
    }
    docker_ok(
        endpoint,
        &write_file_args(tag, file.name),
        Some(&file.contents),
    )
    .map(|_| ())
}

/// Remove edge images other than `current`. Only images carrying the edge
/// label are listed, so nothing Temps did not build is touched; one a
/// container still uses is refused by Docker and left.
fn remove_old_edge_images(endpoint: &DockerEndpoint, current: &str) -> Result<(), MacWorkerError> {
    let listed = docker_ok(
        endpoint,
        &strings(&[
            "image",
            "ls",
            "--filter",
            &format!("label={ROLE_LABEL}={EDGE_ROLE}"),
            "--filter",
            &format!("reference={EDGE_IMAGE_REPOSITORY}"),
            "--format",
            "{{.Repository}}:{{.Tag}}",
        ]),
        None,
    )?;
    for image in listed.lines().map(str::trim) {
        if image.is_empty() || image == current || !image.starts_with(EDGE_IMAGE_REPOSITORY) {
            continue;
        }
        let _ = docker(endpoint, &strings(&["image", "rm", image]), None);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binary(sha: &str) -> EdgeBinary {
        EdgeBinary {
            path: PathBuf::from("/tmp/temps-linux"),
            sha256: sha.repeat(64 / sha.len()),
        }
    }

    fn spec(sha: &str, token: &str) -> EdgeSpec {
        EdgeSpec {
            binary: binary(sha),
            files: vec![EdgeFile {
                name: "agent.json",
                contents: format!("{{\"token\":\"{token}\"}}").into_bytes(),
            }],
        }
    }

    #[test]
    fn the_edge_container_has_no_capability_socket_or_host_path() {
        let args = spec("a", "t").run_args();
        let text = args.join(" ");
        assert!(text.contains("--network host"), "{text}");
        assert!(text.contains("--cap-drop ALL"), "{text}");
        assert!(!text.contains("--cap-add"), "{text}");
        assert!(!text.contains("--privileged"), "{text}");
        assert!(text.contains("--security-opt no-new-privileges"), "{text}");
        assert!(text.contains("--read-only"), "{text}");
        assert!(!text.contains("docker.sock"), "{text}");
        // The only mount is the named volume: nothing from the Mac's home.
        let mounts: Vec<&String> = args
            .iter()
            .zip(args.iter().skip(1))
            .filter(|(flag, _)| *flag == "--volume" || *flag == "-v" || *flag == "--mount")
            .map(|(_, value)| value)
            .collect();
        assert_eq!(mounts, vec![&format!("{EDGE_VOLUME}:{EDGE_DATA_DIR}")]);
        assert!(
            text.contains(&format!("{ROLE_LABEL}={EDGE_ROLE}")),
            "{text}"
        );
        assert!(
            text.ends_with("agent edge --origin-peers edge-processes"),
            "{text}"
        );
    }

    /// Docker waits long enough on `docker stop` for the edge to give its
    /// connectors their stop grace.
    #[test]
    fn the_edge_container_stops_with_room_for_the_connectors_grace() {
        let args = spec("a", "t").run_args();
        let at = args.iter().position(|a| a == "--stop-timeout").unwrap();
        assert_eq!(args[at + 1], EDGE_STOP_TIMEOUT.as_secs().to_string());
        assert!(EDGE_STOP_TIMEOUT > Duration::from_secs(35));
    }

    #[test]
    fn the_image_tag_changes_with_the_binary() {
        assert_ne!(binary("a").image_tag(), binary("b").image_tag());
        assert_eq!(binary("a").image_tag(), binary("a").image_tag());
        assert!(binary("a").image_tag().starts_with("temps-mac-edge:"));
    }

    #[test]
    fn new_credentials_or_a_new_binary_replace_the_container() {
        let current = spec("a", "one").fingerprint();
        assert_eq!(current, spec("a", "one").fingerprint());
        assert_ne!(current, spec("a", "two").fingerprint());
        assert_ne!(current, spec("b", "one").fingerprint());
    }

    #[test]
    fn the_fingerprint_is_carried_as_a_label_but_not_hashed_into_itself() {
        let spec = spec("a", "t");
        let args = spec.run_args();
        assert!(args.contains(&format!("{SPEC_LABEL}={}", spec.fingerprint())));
        assert_eq!(spec.fingerprint(), spec.fingerprint());
    }

    #[test]
    fn a_file_is_written_without_network_or_capability_and_read_only_to_its_owner() {
        let args = write_file_args("temps-mac-edge:abc", "agent.json");
        let text = args.join(" ");
        assert!(text.contains("--network none"), "{text}");
        assert!(text.contains("--cap-drop ALL"), "{text}");
        assert!(text.contains("--interactive"), "{text}");
        assert!(text.contains("chmod 0400"), "{text}");
        assert!(text.contains("umask 077"), "{text}");
        // The name is an argument, never spliced into the script.
        assert_eq!(args.last().map(String::as_str), Some("agent.json"));
    }

    #[test]
    fn the_edge_binary_hash_matches_its_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("temps");
        std::fs::write(&path, b"edge").unwrap();
        let hashed = EdgeBinary::hash(&path).unwrap();
        assert_eq!(hashed.sha256, hex::encode(Sha256::digest(b"edge")));
        let missing = EdgeBinary::hash(&dir.path().join("absent")).unwrap_err();
        assert!(missing.to_string().contains("absent"), "{missing}");
    }
}
