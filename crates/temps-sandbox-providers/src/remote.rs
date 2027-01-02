// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Remote sandbox provider (ADR-048).
//!
//! The control plane drives a sandbox that lives on a worker node through
//! the worker agent's `/agent/sandboxes/*` API. The worker runs the same
//! `DockerSandboxProvider` the control plane uses locally, so this type is
//! a thin HTTP client: every call serialises its arguments, the worker
//! replays them against its local provider, and the result comes back.
//!
//! The wire types live here (not in the worker crate) so both ends compile
//! against one definition.
//!
//! Limits, each surfaced as an explicit
//! [`AgentError::SandboxUnsupportedOnNode`] instead of a silent fallback.
//! The terminal, the agent runtime and preview ports travel over a
//! byte-channel WebSocket; disk resize, image identity, the runtime check and
//! harness recovery are forwarded, and the node's own driver then decides (a
//! Docker node still cannot resize a disk). Snapshots and restore, workspace
//! volumes, the Firecracker backend, application networks, the model/git/MCP
//! relays and image rebuilds are refused.
//!
//! Exec output: an exec with a line callback (`exec_streamed`, and the other
//! exec variants when given a callback) goes through
//! `/agent/sandboxes/exec-stream`, which answers newline-delimited JSON
//! [`RemoteExecFrame`]s as the command produces output, so callbacks see
//! lines live, as they do for a local sandbox. That call has no total
//! timeout — a dev server may run for days — only an idle timeout: the
//! worker sends a heartbeat frame while the command is quiet, and a stream
//! that stays silent for longer than [`EXEC_STREAM_IDLE_TIMEOUT`] means the
//! node is gone. An exec without a callback keeps the single-response
//! `/agent/sandboxes/exec` call.
//!
//! Trust boundary: a worker node is less trusted than the control plane.
//! Everything read back from one is bounded — response bodies are read with
//! a byte cap per operation, and worker-written error text is sanitised
//! (control characters dropped, length capped) before it can reach an API
//! client or a terminal. Transport errors never echo the node's internal URL.

mod capacity;

use async_trait::async_trait;
use base64::Engine;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;

use super::{
    ExecStream, KillSignal, OnStreamEventCallback, PtyAttachment, RuntimeCompatibility,
    SandboxBackend, SandboxCreateConfig, SandboxExecResult, SandboxHandle, SandboxProvider,
    SnapshotArtifact,
};
use temps_agent_core::error::AgentError;
use temps_agent_core::OnEventCallback;

/// Name reported by [`RemoteSandboxProvider::name`].
pub const REMOTE_PROVIDER_NAME: &str = "remote";

/// Timeout for lifecycle calls (create pulls the image on first use).
const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Timeout for a single-response `exec` (no line callback). Matches the
/// longest command the sandbox API accepts. Streamed execs have no total
/// timeout, only [`EXEC_STREAM_IDLE_TIMEOUT`].
const EXEC_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// Timeout for cheap calls (liveness, file IO, recovery lookups).
const SHORT_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the worker waits on a quiet command before it sends a
/// [`RemoteExecFrame::Heartbeat`], so the control plane can tell a quiet
/// command from a dead node.
pub const EXEC_STREAM_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
/// Longest silence (no frame at all, heartbeats included) the control plane
/// accepts on an exec stream before it reports the node unavailable. Four
/// missed heartbeats.
const EXEC_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

// ── Size limits shared by both ends ─────────────────────────────────────

/// Most exec output (per stream) a worker returns to the control plane. The
/// worker keeps the tail of anything longer, so one noisy command cannot
/// make the response unbounded.
pub const WORKER_EXEC_OUTPUT_LIMIT: usize = 16 * 1024 * 1024;

/// Largest file a worker reads out of a sandbox for the control plane. The
/// worker refuses bigger files before buffering them (a 400 naming the
/// sandbox, path and this limit). Local sandboxes have no such limit.
pub const WORKER_READ_FILE_MAX_BYTES: u64 = 100 * 1024 * 1024;

/// Largest error body read from a worker. Error bodies are one short message.
const ERROR_BODY_CAP: usize = 16 * 1024;

/// Cap for responses that carry a few fields (handles, status, `{ok}`).
const SMALL_RESPONSE_CAP: usize = 1024 * 1024;
/// A worker mounts each drive within 30 seconds and lets one it unmounts
/// finish its uploads for up to a minute; a sync of a few drives fits.
const DRIVES_SYNC_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Cap for an exec response: two streams of up to
/// [`WORKER_EXEC_OUTPUT_LIMIT`] bytes each, plus their truncation markers.
/// JSON escapes a control byte as `\u00XX` (6 bytes), so the worst case is
/// six times the raw output.
const EXEC_RESPONSE_CAP: usize = 2 * 6 * WORKER_EXEC_OUTPUT_LIMIT + 1024 * 1024;

/// Cap for a read-file response: the base64 of a
/// [`WORKER_READ_FILE_MAX_BYTES`] file (4/3 overhead) plus the JSON frame.
const READ_FILE_RESPONSE_CAP: usize =
    (WORKER_READ_FILE_MAX_BYTES as usize).div_ceil(3) * 4 + 1024 * 1024;

/// Most output bytes a worker puts in one exec-stream frame. A longer line
/// is sent as several continuation frames (see [`RemoteExecFrame`]), so one
/// frame — and the control plane's frame buffer — stays bounded without
/// cutting the line.
pub const WORKER_EXEC_LINE_LIMIT: usize = 64 * 1024;

/// Most bytes the control plane buffers for one exec-stream frame: a
/// [`WORKER_EXEC_LINE_LIMIT`] line of control bytes (each escaped as
/// `\u00XX`, 6 bytes) plus the truncation marker and the JSON frame.
const EXEC_FRAME_CAP: usize = 6 * WORKER_EXEC_LINE_LIMIT + 4 * 1024;

/// Largest byte-channel frame either side accepts (terminal and agent
/// runtime frames are small; this bounds what one frame can make a side
/// buffer).
pub const BYTE_CHANNEL_MAX_FRAME: usize = 1024 * 1024;

/// Bytes the control plane reads from a byte channel's caller per frame.
const BYTE_CHANNEL_BUFFER: usize = 64 * 1024;

/// Longest worker-written message kept in an error. Same bound the sandbox
/// service applies to eviction reasons.
pub const MAX_WORKER_MESSAGE_CHARS: usize = 512;

// The caps must fit everything a worker may legitimately send: two full
// exec streams of control bytes (each escaped as `\u00XX`), the base64 of
// the largest readable file, and a full-length error message.
const _: () = {
    assert!(EXEC_RESPONSE_CAP > 2 * 6 * WORKER_EXEC_OUTPUT_LIMIT);
    assert!(READ_FILE_RESPONSE_CAP > (WORKER_READ_FILE_MAX_BYTES as usize).div_ceil(3) * 4);
    assert!(ERROR_BODY_CAP >= 4 * MAX_WORKER_MESSAGE_CHARS);
    assert!(EXEC_FRAME_CAP > 6 * WORKER_EXEC_LINE_LIMIT + 256);
    // A quiet command must never look like a dead node.
    assert!(EXEC_STREAM_IDLE_TIMEOUT.as_secs() >= 3 * EXEC_STREAM_HEARTBEAT_INTERVAL.as_secs());
};

/// Make text written by a worker node safe to put in an error that reaches
/// an API client or a terminal: control characters (ESC included, so no
/// terminal escape sequences) become spaces, and the text is capped at
/// [`MAX_WORKER_MESSAGE_CHARS`] characters, marked with `…` when cut.
pub fn sanitize_worker_message(message: &str) -> String {
    let mut out: String = message
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_WORKER_MESSAGE_CHARS)
        .collect();
    if message.chars().count() > MAX_WORKER_MESSAGE_CHARS {
        out.push('…');
    }
    out
}

// ── Wire types ──────────────────────────────────────────────────────────

/// `POST /agent/sandboxes` — create a sandbox on the worker.
///
/// There is deliberately no host path in this request: the worker derives
/// the sandbox work directory from `label` under its own data directory, so
/// the control plane can never ask a worker to bind-mount an arbitrary path.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteCreateRequest {
    pub run_id: i32,
    /// Container suffix (`temps-sandbox-<label>`). Validated by the worker
    /// with [`is_valid_sandbox_label`].
    pub label: String,
    /// An older worker still receives the configured limits. Updated workers
    /// use these flags to distinguish inherited limits from user input.
    #[serde(default)]
    pub cpu_is_default: bool,
    #[serde(default)]
    pub memory_is_default: bool,
    pub image: Option<String>,
    pub cpu_limit: Option<f64>,
    pub memory_limit_mb: Option<u64>,
    pub pids_limit: Option<i64>,
    pub disk_size_mb: Option<u64>,
    pub network_mode: Option<String>,
    /// Which destinations the sandbox may reach. Absent = `internet`.
    #[serde(default)]
    pub egress_policy: super::SandboxEgressPolicy,
    pub env_vars: HashMap<String, String>,
    pub idle_timeout_secs: u64,
    pub backend: Option<SandboxBackend>,
    /// Drives to mount, which the worker already holds
    /// (`POST /agent/drives/sync`). Absent = none.
    #[serde(default)]
    pub drives: Vec<temps_workload::DriveMount>,
}

/// `POST /agent/drives/sync`: the drives this worker must hold, all of
/// them. It mounts what is missing and unmounts the rest. The body carries
/// S3 credentials, so it is always sealed to the node.
#[derive(Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteDrivesSyncRequest {
    pub drives: Vec<temps_workload_drives::DriveSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteDrivesSyncResponse {
    /// One status per drive asked for.
    pub drives: Vec<temps_workload_drives::DriveMountStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteHandleRequest {
    pub handle: SandboxHandle,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoteServiceAccessRequest {
    pub handle: SandboxHandle,
    pub command: crate::service_access::ServiceAccessCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteDestroyRequest {
    pub handle: SandboxHandle,
    pub purge_volumes: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteExecRequest {
    pub handle: SandboxHandle,
    pub cmd: Vec<String>,
    pub env: HashMap<String, String>,
    /// Run as this user (`exec_as_user`). Ignored when `as_root` is set.
    pub user: Option<String>,
    pub as_root: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteExecResponse {
    pub exit_code: i32,
    /// Standard output; at most [`WORKER_EXEC_OUTPUT_LIMIT`] bytes (the
    /// tail is kept, with a marker saying how much was dropped).
    pub stdout: String,
    /// Standard error, bounded like `stdout`.
    pub stderr: String,
}

/// One newline-delimited JSON frame of `POST /agent/sandboxes/exec-stream`.
///
/// The stream carries output lines as the command produces them, heartbeats
/// while it is quiet, and ends with exactly one `exit` or `error` frame. A
/// stream that ends without either was cut short (the worker or its agent
/// went away).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RemoteExecFrame {
    /// Standard output: one line without its newline, or one piece of it.
    /// A frame carries at most [`WORKER_EXEC_LINE_LIMIT`] bytes, so a longer
    /// line is sent as several frames, all but the last with `more` set,
    /// and rebuilt on the control plane.
    Stdout {
        line: String,
        /// The next `stdout` frame continues this line.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        more: bool,
    },
    /// Standard error, framed like `stdout`.
    Stderr {
        line: String,
        /// The next `stderr` frame continues this line.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        more: bool,
    },
    /// The command is still running and has been quiet for
    /// [`EXEC_STREAM_HEARTBEAT_INTERVAL`].
    Heartbeat,
    /// The command finished with this exit code (any value; a non-zero exit
    /// is not an error).
    Exit { exit_code: i32 },
    /// The exec failed on the worker after the stream started. `status` is
    /// the HTTP status the same failure gets on the single-response routes,
    /// so the control plane maps both the same way.
    Error { status: u16, error: String },
}

impl RemoteExecFrame {
    /// The output frames for one `line`: a single frame, or pieces of at
    /// most [`WORKER_EXEC_LINE_LIMIT`] bytes split on character boundaries,
    /// every piece but the last marked `more`. Nothing is dropped here; the
    /// control plane caps a rebuilt line at [`WORKER_EXEC_OUTPUT_LIMIT`].
    pub fn output_frames(stream: ExecStream, line: String) -> Vec<Self> {
        let frame = |line: String, more: bool| match stream {
            ExecStream::Stdout => Self::Stdout { line, more },
            ExecStream::Stderr => Self::Stderr { line, more },
        };
        if line.len() <= WORKER_EXEC_LINE_LIMIT {
            return vec![frame(line, false)];
        }
        let mut frames = Vec::with_capacity(line.len().div_ceil(WORKER_EXEC_LINE_LIMIT));
        let mut rest = line.as_str();
        while rest.len() > WORKER_EXEC_LINE_LIMIT {
            let mut end = WORKER_EXEC_LINE_LIMIT;
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            frames.push(frame(rest[..end].to_string(), true));
            rest = &rest[end..];
        }
        frames.push(frame(rest.to_string(), false));
        frames
    }
}

/// Rebuilds one stream's lines from exec-stream frames, keeping a line to
/// at most `limit` bytes (the per-stream output limit) however many
/// continuation frames a worker sends.
struct LineAssembler {
    text: String,
    dropped: usize,
    limit: usize,
}

impl LineAssembler {
    fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            dropped: 0,
            limit,
        }
    }

    /// Add one frame's piece; returns the whole line once `more` is false.
    fn push(&mut self, piece: &str, more: bool) -> Option<String> {
        let room = self.limit.saturating_sub(self.text.len());
        if self.dropped > 0 {
            // The line was already cut: keep it the line's start, never the
            // start plus scraps from further on.
            self.dropped += piece.len();
        } else if piece.len() <= room {
            self.text.push_str(piece);
        } else {
            let mut end = room;
            while !piece.is_char_boundary(end) {
                end -= 1;
            }
            self.text.push_str(&piece[..end]);
            self.dropped += piece.len() - end;
        }
        if more {
            return None;
        }
        let mut line = std::mem::take(&mut self.text);
        if self.dropped > 0 {
            line.push_str(&format!(
                " [{} more bytes of this line truncated on the control plane]",
                self.dropped
            ));
            self.dropped = 0;
        }
        Some(line)
    }

    /// A line the stream ended in the middle of.
    fn flush(&mut self) -> Option<String> {
        (!self.text.is_empty() || self.dropped > 0).then(|| self.push("", false))?
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteReadFileRequest {
    pub handle: SandboxHandle,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteFileContents {
    /// Base64 (standard alphabet) file bytes; the file is at most
    /// [`WORKER_READ_FILE_MAX_BYTES`].
    pub contents_b64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteWriteFileRequest {
    pub handle: SandboxHandle,
    pub path: String,
    pub contents_b64: String,
    pub mode: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteWriteDirectoryRequest {
    pub handle: SandboxHandle,
    pub target_path: String,
    /// Base64 tar archive of the directory contents (paths relative to the
    /// directory root), as built by [`tar_directory`]. The worker accepts
    /// only regular-file and directory entries with relative paths.
    pub tar_b64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteKillRequest {
    pub handle: SandboxHandle,
    pub pattern: String,
    pub signal: KillSignal,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteRecoverRequest {
    /// Sandbox label, without the `temps-sandbox-` prefix.
    pub container_name: String,
}

/// `POST /agent/sandboxes/release-orphaned`: release the isolated network and
/// egress proxy a sandbox whose container no longer exists left on the node.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteReleaseOrphanedRequest {
    /// Sandbox label, without the `temps-sandbox-` prefix.
    pub container_name: String,
}

/// `POST /agent/sandboxes/status` takes an empty JSON object.
#[derive(Debug, Clone, Default, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteStatusRequest {}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteAliveResponse {
    pub alive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteStatusResponse {
    pub capacity: Option<crate::SandboxHostCapacity>,
    pub available: bool,
    pub image_ready: bool,
    pub image: String,
}

/// Body of a successful call that returns nothing else.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteOkResponse {
    pub ok: bool,
}

/// Error body returned by every `/agent/sandboxes/*` endpoint on failure.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteErrorBody {
    pub error: String,
}

// ── ADR-055 phase 6: driver operations forwarded to the node ────────────

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteResizeDiskRequest {
    pub handle: SandboxHandle,
    pub new_size_mb: u64,
}

/// `POST /agent/sandboxes/egress-policy` — replace a sandbox's egress
/// policy on the node.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteEgressPolicyRequest {
    pub handle: SandboxHandle,
    pub policy: super::SandboxEgressPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteImageIdentityResponse {
    pub image: String,
}

/// `POST /agent/sandboxes/image-prepare` and `/agent/sandboxes/image-prepare-status`:
/// the image to pull ahead of a create, or to report on.
#[derive(Debug, Clone, Default, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteImagePrepareRequest {
    /// Exact reference to prepare. `None` = the image a create on this node
    /// uses when the request names none.
    #[serde(default)]
    pub image: Option<String>,
}

/// `POST /agent/sandboxes/image-remove`: remove an image the control plane
/// prepared earlier and no longer uses as the default. Never forced.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteImageRemoveRequest {
    pub image: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteImageRemoveResponse {
    pub outcome: crate::ImageRemoval,
}

/// [`RuntimeCompatibility`] on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RemoteRuntimeCompatibility {
    Compatible,
    Unavailable { reason: String },
    Incompatible { reason: String },
}

impl From<RuntimeCompatibility> for RemoteRuntimeCompatibility {
    fn from(value: RuntimeCompatibility) -> Self {
        match value {
            RuntimeCompatibility::Compatible => Self::Compatible,
            RuntimeCompatibility::Unavailable { reason } => Self::Unavailable { reason },
            RuntimeCompatibility::Incompatible { reason } => Self::Incompatible { reason },
        }
    }
}

impl RemoteRuntimeCompatibility {
    /// Back to the provider type, with worker-written reasons sanitised.
    fn into_local(self) -> RuntimeCompatibility {
        match self {
            Self::Compatible => RuntimeCompatibility::Compatible,
            Self::Unavailable { reason } => RuntimeCompatibility::Unavailable {
                reason: sanitize_worker_message(&reason),
            },
            Self::Incompatible { reason } => RuntimeCompatibility::Incompatible {
                reason: sanitize_worker_message(&reason),
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteRecoverHarnessRequest {
    pub handle: SandboxHandle,
    pub epoch: u64,
}

/// Which byte channel `GET /agent/sandboxes/byte-channel` opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RemoteByteChannel {
    /// The interactive terminal's PTY agent (`attach_pty`).
    Terminal,
    /// The retained agent runtime's daemon (`connect_agent_runtime`).
    AgentRuntime,
    /// TCP `port` on the sandbox's loopback (`connect_port`): a preview URL
    /// of a sandbox on this node, relayed by the control plane's ingress.
    Port,
}

impl RemoteByteChannel {
    fn as_str(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::AgentRuntime => "agent_runtime",
            Self::Port => "port",
        }
    }
}

/// Query of `GET /agent/sandboxes/byte-channel`. Only the sandbox *name*
/// travels; the worker resolves the container itself.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct RemoteByteChannelQuery {
    /// Sandbox container name (`temps-sandbox-<label>`).
    pub sandbox: String,
    pub channel: RemoteByteChannel,
    /// The sandbox port a `port` channel connects to; required for it and
    /// ignored by the other channels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Every binary frame the control plane sends is sealed to the node (see
    /// `temps_core::sealed_request`). The node confirms it with the
    /// `x-temps-sealed-input` response header, or refuses the channel.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sealed_input: bool,
}

/// The one text frame a node sends on a byte channel: the guest side failed,
/// and the channel ends after it.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoteByteChannelError {
    pub error: String,
}

/// Container-name prefix every sandbox container carries. The worker only
/// operates on handles whose name has this prefix *and* whose container
/// carries [`super::docker::SANDBOX_CONTAINER_LABEL`], so the sandbox API can
/// never be pointed at an application, service or sidecar container.
pub const SANDBOX_CONTAINER_PREFIX: &str = "temps-sandbox-";

/// Label prefix reserved for the sandbox egress proxy sidecar
/// (`temps-sandbox-egress-proxy-v2-…`); no sandbox may use it.
const RESERVED_LABEL_PREFIX: &str = "egress-proxy";

/// A sandbox label is the container suffix and the name of the worker-side
/// work directory, so it must be a single safe path segment. Labels that
/// would make the container name collide with the egress proxy sidecar's
/// are refused.
pub fn is_valid_sandbox_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 64
        && !label.starts_with(RESERVED_LABEL_PREFIX)
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// True when `handle` names a sandbox container this API may operate on.
/// A name check only: the worker also requires the sandbox label on the
/// container it resolves.
pub fn is_sandbox_handle(handle: &SandboxHandle) -> bool {
    handle
        .sandbox_name
        .strip_prefix(SANDBOX_CONTAINER_PREFIX)
        .is_some_and(is_valid_sandbox_label)
}

/// Build the `write-directory` archive for `dir` in memory: one entry per
/// regular file, with its path relative to `dir`. Symlinks are resolved on
/// this side and only while they stay inside `dir` (the same rule the local
/// Docker provider applies), so the worker receives plain files only.
pub fn tar_directory(dir: &std::path::Path) -> Result<Vec<u8>, std::io::Error> {
    // `dir` is its own containment root: callers whose links may reach a
    // wider tree stage it first (`docker::stage_directory_upload`).
    let files = super::docker::directory_upload_files(dir, dir)?.files;
    let mut builder = tar::Builder::new(Vec::new());
    builder.mode(tar::HeaderMode::Deterministic);
    for (path, relative) in files {
        builder.append_path_with_name(&path, &relative)?;
    }
    builder.into_inner()
}

// ── Client ──────────────────────────────────────────────────────────────

/// Drives sandboxes on one worker node through its agent API.
pub struct RemoteSandboxProvider {
    node_id: i32,
    node_name: String,
    agent_url: String,
    token: String,
    client: reqwest::Client,
    defaults: RemoteSandboxDefaults,
    /// See [`EXEC_STREAM_IDLE_TIMEOUT`]; shortened by tests.
    exec_stream_idle_timeout: Duration,
    /// TLS for byte-channel WebSockets: the same cluster CA and
    /// control-plane identity as `client`. `None` for `http://` agents
    /// (tests) — sandbox calls to a real node are always `https://`.
    ws_connector: Option<tokio_tungstenite::Connector>,
    /// How environment variables may reach this node. Refuses them until
    /// [`Self::with_sealing`] says otherwise.
    sealing: temps_core::sealed_request::NodeSealing,
}

/// Control-plane sandbox defaults applied when a create request leaves them
/// unset, so a sandbox gets the operator's configured image and limits
/// wherever it runs — the worker's own provider only knows built-in defaults.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RemoteSandboxDefaults {
    pub image: Option<super::DefaultImage>,
    pub cpu_limit: Option<f64>,
    pub memory_limit_mb: Option<u64>,
    /// The operator's sandbox network mode. The worker's own provider is
    /// built with defaults, so without this a worker sandbox would get the
    /// default (`full`) even where the operator chose `none`.
    pub network_mode: Option<String>,
}

/// Why a response body could not be read within its cap.
enum BodyReadError {
    TooLarge,
    Transport(reqwest::Error),
}

/// Read `response`'s body, giving up as soon as it exceeds `cap` bytes, so a
/// misbehaving worker cannot make the control plane buffer without bound.
async fn read_body_capped(
    mut response: reqwest::Response,
    cap: usize,
) -> Result<Vec<u8>, BodyReadError> {
    if response
        .content_length()
        .is_some_and(|declared| declared > cap as u64)
    {
        return Err(BodyReadError::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(BodyReadError::Transport)? {
        if body.len() + chunk.len() > cap {
            return Err(BodyReadError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// What a transport error was, without the URL (which names the node's
/// internal address and port) or anything else from the error's text.
fn describe_transport_error(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "the request to the node's agent timed out"
    } else if error.is_connect() {
        "could not connect to the node's agent"
    } else if error.is_body() || error.is_decode() {
        "the connection to the node's agent failed while reading its answer"
    } else if error.is_redirect() {
        "the node's agent answered with a redirect"
    } else {
        "the request to the node's agent failed"
    }
}

/// The last `limit` bytes of one exec stream, rebuilt from its lines, for
/// the [`SandboxExecResult`] an exec stream returns. Trimmed in batches (at
/// a quarter over the limit) so a long-running command costs amortised O(1)
/// per byte and at most 1.25 × `limit` of memory.
struct OutputTail {
    text: String,
    dropped: usize,
    limit: usize,
}

impl OutputTail {
    fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            dropped: 0,
            limit,
        }
    }

    fn push_line(&mut self, line: &str) {
        self.text.push_str(line);
        self.text.push('\n');
        if self.text.len() > self.limit + self.limit / 4 {
            self.trim();
        }
    }

    fn trim(&mut self) {
        if self.text.len() <= self.limit {
            return;
        }
        let mut start = self.text.len() - self.limit;
        while !self.text.is_char_boundary(start) {
            start += 1;
        }
        self.text.drain(..start);
        self.dropped += start;
    }

    /// The kept tail, marked like the worker marks a truncated exec response.
    fn finish(mut self) -> String {
        self.trim();
        if self.dropped == 0 {
            self.text
        } else {
            format!(
                "[{} earlier bytes truncated on the control plane]\n{}",
                self.dropped, self.text
            )
        }
    }
}

/// Forward only stdout lines to a stdout-only callback, the way the local
/// provider's `exec`/`exec_as_root`/`exec_as_user` treat their callback.
fn stdout_only(cb: OnEventCallback) -> OnStreamEventCallback {
    std::sync::Arc::new(move |stream: ExecStream, line: String| {
        let cb = cb.clone();
        let fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
            Box::pin(async move {
                if stream == ExecStream::Stdout {
                    cb(line).await;
                }
            });
        fut
    })
}

impl RemoteSandboxProvider {
    /// `client` must already carry the node transport configuration (mTLS
    /// identity + cluster CA for `https://` agents), as built by
    /// `temps_config::node_client::build_node_http_client`.
    pub fn new(
        node_id: i32,
        node_name: String,
        agent_url: String,
        token: String,
        client: reqwest::Client,
    ) -> Self {
        Self {
            node_id,
            node_name,
            agent_url: agent_url.trim_end_matches('/').to_string(),
            token,
            client,
            defaults: RemoteSandboxDefaults::default(),
            exec_stream_idle_timeout: EXEC_STREAM_IDLE_TIMEOUT,
            ws_connector: None,
            sealing: Default::default(),
        }
    }

    /// How requests carrying values reach this node (see
    /// [`temps_core::sealed_request`]); from the node row's
    /// `request_sealing()`.
    pub fn with_sealing(mut self, sealing: temps_core::sealed_request::NodeSealing) -> Self {
        self.sealing = sealing;
        self
    }

    /// Attach `body`: encrypted to the node when it carries values, so nothing
    /// is sent if it cannot be, otherwise as JSON.
    fn with_body<B: Serialize + ?Sized>(
        &self,
        request: reqwest::RequestBuilder,
        path: &str,
        body: &B,
        carries_values: bool,
    ) -> Result<reqwest::RequestBuilder, temps_core::sealed_request::SealRequestError> {
        if !carries_values {
            return Ok(request.json(body));
        }
        let sealed = self.sealing.seal_json(&self.node_name, path, body)?;
        Ok(request
            .header(
                reqwest::header::CONTENT_TYPE,
                temps_core::sealed_request::SEALED_REQUEST_CONTENT_TYPE,
            )
            .body(sealed))
    }

    pub fn with_defaults(mut self, defaults: RemoteSandboxDefaults) -> Self {
        self.defaults = defaults;
        self
    }

    /// TLS for byte-channel WebSockets to an `https://` agent.
    pub fn with_ws_connector(mut self, connector: Option<tokio_tungstenite::Connector>) -> Self {
        self.ws_connector = connector;
        self
    }

    /// Open a byte channel (terminal or agent runtime) through
    /// `GET /agent/sandboxes/byte-channel`. The node attaches before it
    /// upgrades, so a missing sandbox or a failed attach comes back as an
    /// HTTP status mapped like every other call.
    async fn open_byte_channel(
        &self,
        handle: &SandboxHandle,
        channel: RemoteByteChannel,
        port: Option<u16>,
        sealed_input: bool,
        operation: &'static str,
    ) -> Result<PtyAttachment, AgentError> {
        use futures::{SinkExt, StreamExt};
        use tokio::io::AsyncReadExt;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
        use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};

        // The name goes into the query unencoded; sandbox names are
        // `[A-Za-z0-9_-]` by construction, anything else is refused here.
        if !is_sandbox_handle(handle) {
            return Err(AgentError::Validation {
                message: format!(
                    "'{}' is not a sandbox container on worker node '{}'",
                    handle.sandbox_name, self.node_name
                ),
            });
        }
        let seal_path = temps_core::sealed_request::byte_channel_seal_path(&handle.sandbox_name);
        if sealed_input {
            // Refused here, before the node hears of it, when the node has no
            // usable key or is reached without TLS.
            self.sealing
                .seal(&self.node_name, &seal_path, &[])
                .map_err(|error| self.failed(Some(handle), operation, error.to_string()))?;
        }
        let base = if let Some(rest) = self.agent_url.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = self.agent_url.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            return Err(self.unavailable(format!(
                "the node's agent address is not an http(s) URL ({operation})"
            )));
        };
        let mut url = format!(
            "{base}/agent/sandboxes/byte-channel?sandbox={}&channel={}",
            handle.sandbox_name,
            channel.as_str()
        );
        if let Some(port) = port {
            url.push_str(&format!("&port={port}"));
        }
        if sealed_input {
            url.push_str("&sealed_input=true");
        }
        let mut request = url.into_client_request().map_err(|e| {
            tracing::warn!(node_id = self.node_id, error = %e, "Invalid byte-channel URL");
            self.unavailable(format!("the node's agent address is invalid ({operation})"))
        })?;
        let authorization = format!("Bearer {}", self.token).parse().map_err(|_| {
            self.unavailable(format!(
                "the node's agent token is not a valid header ({operation})"
            ))
        })?;
        request.headers_mut().insert(AUTHORIZATION, authorization);
        let config = WebSocketConfig::default().max_message_size(Some(BYTE_CHANNEL_MAX_FRAME));

        let connected = tokio::time::timeout(
            SHORT_TIMEOUT,
            tokio_tungstenite::connect_async_tls_with_config(
                request,
                Some(config),
                false,
                self.ws_connector.clone(),
            ),
        )
        .await
        .map_err(|_| {
            self.unavailable(format!(
                "no answer within {}s ({operation})",
                SHORT_TIMEOUT.as_secs()
            ))
        })?;
        let (mut socket, response) = match connected {
            Ok(connection) => connection,
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                let status = reqwest::StatusCode::from_u16(response.status().as_u16())
                    .unwrap_or(reqwest::StatusCode::BAD_GATEWAY);
                let message = response
                    .body()
                    .as_deref()
                    .filter(|body| body.len() <= ERROR_BODY_CAP)
                    .and_then(|body| serde_json::from_slice::<RemoteErrorBody>(body).ok())
                    .map(|body| sanitize_worker_message(&body.error));
                return Err(self.status_error(status, message, Some(handle), operation));
            }
            Err(error) => {
                tracing::warn!(
                    node_id = self.node_id,
                    node_name = %self.node_name,
                    operation,
                    error = %error,
                    "Sandbox byte channel to worker node failed to connect"
                );
                return Err(self.unavailable(format!("connection failed ({operation})")));
            }
        };
        let opens_sealed = response
            .headers()
            .get(temps_core::sealed_request::SEALED_INPUT_HEADER)
            .is_some_and(|value| value.as_bytes() == b"1");
        if sealed_input && !opens_sealed {
            let _ = socket.close(None).await;
            return Err(self.failed(
                Some(handle),
                operation,
                temps_core::sealed_request::older_agent_message(&self.node_name),
            ));
        }
        tracing::info!(
            node_id = self.node_id,
            sandbox = %handle.sandbox_name,
            channel = channel.as_str(),
            sealed_input,
            "Opened a sandbox byte channel on a worker node"
        );

        let (mut sink, stream) = socket.split();
        let node_name = self.node_name.clone();
        let sandbox = handle.sandbox_name.clone();
        let output = futures::stream::unfold(Some(stream), move |state| {
            let node_name = node_name.clone();
            let sandbox = sandbox.clone();
            async move {
                let mut stream = state?;
                loop {
                    let failed = |reason: String| AgentError::SandboxExecFailed {
                        run_id: 0,
                        sandbox_id: sandbox.clone(),
                        reason: format!(
                            "{operation} on worker node '{node_name}' failed: {reason}"
                        ),
                    };
                    match stream.next().await {
                        None | Some(Ok(Message::Close(_))) => return None,
                        Some(Ok(Message::Binary(bytes))) => return Some((Ok(bytes), Some(stream))),
                        Some(Ok(Message::Text(text))) => {
                            let reason = serde_json::from_str::<RemoteByteChannelError>(&text)
                                .map(|frame| sanitize_worker_message(&frame.error))
                                .unwrap_or_else(|_| {
                                    "the node sent an invalid channel frame".into()
                                });
                            return Some((Err(failed(reason)), None));
                        }
                        Some(Ok(Message::Ping(_)))
                        | Some(Ok(Message::Pong(_)))
                        | Some(Ok(Message::Frame(_))) => continue,
                        Some(Err(error)) => {
                            return Some((
                                Err(failed(format!("the channel broke: {error}"))),
                                None,
                            ));
                        }
                    }
                }
            }
        });

        // Bytes written to `input` travel as binary frames; dropping it
        // closes the socket, which shuts the guest side's stdin.
        let (input, mut from_caller) = tokio::io::duplex(BYTE_CHANNEL_BUFFER);
        let sealing = sealed_input.then(|| self.sealing.clone());
        let node_name = self.node_name.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; BYTE_CHANNEL_BUFFER];
            loop {
                match from_caller.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let frame = match &sealing {
                            None => bytes::Bytes::copy_from_slice(&buf[..n]),
                            Some(sealing) => {
                                match sealing.seal(&node_name, &seal_path, &buf[..n]) {
                                    Ok(sealed) => sealed.into(),
                                    Err(error) => {
                                        tracing::error!(
                                            node = %node_name,
                                            %error,
                                            "Closed a sandbox byte channel: its input could not be encrypted"
                                        );
                                        break;
                                    }
                                }
                            }
                        };
                        if sink.send(Message::Binary(frame)).await.is_err() {
                            return;
                        }
                    }
                }
            }
            let _ = sink.send(Message::Close(None)).await;
        });

        Ok(PtyAttachment {
            output: Box::pin(output),
            input: Box::pin(input),
        })
    }

    #[cfg(test)]
    fn with_exec_stream_idle_timeout(mut self, timeout: Duration) -> Self {
        self.exec_stream_idle_timeout = timeout;
        self
    }

    pub fn node_id(&self) -> i32 {
        self.node_id
    }

    pub fn node_name(&self) -> &str {
        &self.node_name
    }

    /// The node cannot serve the request. `reason` must already be safe to
    /// show a sandbox owner: no internal addresses, worker text sanitised.
    fn unavailable(&self, reason: impl std::fmt::Display) -> AgentError {
        AgentError::SandboxProviderUnavailable {
            provider: format!("node '{}'", self.node_name),
            reason: format!(
                "worker node '{}' (id {}) is unavailable: {}",
                self.node_name, self.node_id, reason
            ),
        }
    }

    /// A transport failure. The full error (with the agent URL) is logged
    /// for the operator; the returned error only names the node and the
    /// kind of failure, because it can reach non-admin sandbox owners.
    fn transport_unavailable(&self, operation: &str, error: reqwest::Error) -> AgentError {
        tracing::warn!(
            node_id = self.node_id,
            node_name = %self.node_name,
            operation,
            error = %error,
            "Sandbox call to worker node failed in transport"
        );
        self.unavailable(format!(
            "{} ({})",
            describe_transport_error(&error),
            operation
        ))
    }

    /// The operation failed on the worker. Remote handles carry no agent
    /// run id, so `run_id` is 0; the sandbox, node and operation are in the
    /// error itself.
    fn failed(
        &self,
        handle: Option<&SandboxHandle>,
        operation: &str,
        reason: String,
    ) -> AgentError {
        AgentError::SandboxExecFailed {
            run_id: 0,
            sandbox_id: handle.map(|h| h.sandbox_name.clone()).unwrap_or_default(),
            reason: format!(
                "{} on worker node '{}' failed: {}",
                operation, self.node_name, reason
            ),
        }
    }

    /// A feature that only works for sandboxes on the control plane yet.
    /// `sandbox` is the container name (or label, before one exists); empty
    /// for node-level features.
    fn unsupported(&self, sandbox: &str, feature: &str) -> AgentError {
        AgentError::SandboxUnsupportedOnNode {
            sandbox_id: sandbox.to_string(),
            node_name: self.node_name.clone(),
            feature: feature.to_string(),
        }
    }

    /// POST `body` to `path`, returning the decoded JSON response, read with
    /// at most `response_cap` bytes. Transport failures and 502/503/504 (the
    /// node, not the request, is the problem — e.g. its Docker daemon is
    /// down) become `SandboxProviderUnavailable`; any other non-2xx answer
    /// carries the worker's (sanitised) error message.
    async fn call<B: Serialize + ?Sized, R: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        timeout: Duration,
        handle: Option<&SandboxHandle>,
        operation: &str,
        response_cap: usize,
    ) -> Result<R, AgentError> {
        self.call_body(path, body, false, timeout, handle, operation, response_cap)
            .await
    }

    /// [`Self::call`] for a body that may carry values.
    #[allow(
        clippy::too_many_arguments,
        reason = "`call` plus whether the body carries values; a struct would only rename them"
    )]
    async fn call_body<B: Serialize + ?Sized, R: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        carries_values: bool,
        timeout: Duration,
        handle: Option<&SandboxHandle>,
        operation: &str,
        response_cap: usize,
    ) -> Result<R, AgentError> {
        let url = format!("{}{}", self.agent_url, path);
        let send = || async {
            self.with_body(
                self.client
                    .post(&url)
                    .bearer_auth(&self.token)
                    .timeout(timeout),
                path,
                body,
                carries_values,
            )
            .map_err(|error| self.failed(handle, operation, error.to_string()))?
            .send()
            .await
            .map_err(|e| self.transport_unavailable(operation, e))
        };
        let response = if path == "/agent/sandboxes/service-access" {
            tokio::time::timeout(timeout, capacity::send(send))
                .await
                .map_err(|_| {
                    self.failed(handle, operation, "worker request deadline exceeded".into())
                })??
        } else {
            send().await?
        };
        if carries_values && response.status() == reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE {
            return Err(self.failed(
                handle,
                operation,
                temps_core::sealed_request::older_agent_message(&self.node_name),
            ));
        }
        if !response.status().is_success() {
            return Err(self.error_response(response, handle, operation).await);
        }
        let bytes = match read_body_capped(response, response_cap).await {
            Ok(bytes) => bytes,
            Err(BodyReadError::TooLarge) => {
                tracing::warn!(
                    node_id = self.node_id,
                    node_name = %self.node_name,
                    operation,
                    limit_bytes = response_cap,
                    "Worker node response exceeded its size limit"
                );
                return Err(self.failed(
                    handle,
                    operation,
                    format!(
                        "the node's response exceeded the {} byte limit for {}",
                        response_cap, operation
                    ),
                ));
            }
            Err(BodyReadError::Transport(e)) => {
                return Err(self.transport_unavailable(operation, e));
            }
        };
        serde_json::from_slice::<R>(&bytes).map_err(|e| {
            self.failed(
                handle,
                operation,
                format!("the node answered with an invalid response: {}", e),
            )
        })
    }

    /// Read a non-2xx answer's (capped) error body and map it to the error
    /// callers act on.
    async fn error_response(
        &self,
        response: reqwest::Response,
        handle: Option<&SandboxHandle>,
        operation: &str,
    ) -> AgentError {
        let status = response.status();
        let message = match read_body_capped(response, ERROR_BODY_CAP).await {
            Ok(bytes) => serde_json::from_slice::<RemoteErrorBody>(&bytes)
                .ok()
                .map(|b| sanitize_worker_message(&b.error)),
            Err(BodyReadError::TooLarge) => Some(format!(
                "HTTP {} with an error body over the {} byte limit (discarded)",
                status.as_u16(),
                ERROR_BODY_CAP
            )),
            Err(BodyReadError::Transport(e)) => {
                tracing::warn!(
                    node_id = self.node_id,
                    node_name = %self.node_name,
                    operation,
                    status = status.as_u16(),
                    error = %e,
                    "Failed to read a worker node's error body"
                );
                None
            }
        };
        self.status_error(status, message, handle, operation)
    }

    /// Map a non-2xx answer to the error callers act on.
    fn status_error(
        &self,
        status: reqwest::StatusCode,
        message: Option<String>,
        handle: Option<&SandboxHandle>,
        operation: &str,
    ) -> AgentError {
        match (status, message) {
            (
                reqwest::StatusCode::BAD_GATEWAY
                | reqwest::StatusCode::SERVICE_UNAVAILABLE
                | reqwest::StatusCode::GATEWAY_TIMEOUT,
                message,
            ) => self.unavailable(message.unwrap_or_else(|| format!("HTTP {}", status.as_u16()))),
            // The node refused our credentials: nothing on this side can
            // fix that, the node has to be enrolled again.
            (reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN, _) => self
                .unavailable(
                    "the node rejected the control plane's credentials; \
                     re-join it with `temps join`",
                ),
            // The worker reports a missing container with an error body;
            // callers treat that as "already gone", as they do locally.
            // `SandboxNotFound` is what every caller matches for that, so it
            // is kept here even though a remote handle has no run id; the
            // container and node are logged.
            (reqwest::StatusCode::NOT_FOUND, Some(_)) => {
                tracing::debug!(
                    node_id = self.node_id,
                    node_name = %self.node_name,
                    operation,
                    sandbox = handle.map(|h| h.sandbox_name.as_str()).unwrap_or_default(),
                    "Sandbox container does not exist on its worker node"
                );
                AgentError::SandboxNotFound {
                    run_id: 0,
                    sandbox: format!(
                        "{} on worker node '{}'",
                        handle
                            .map(|h| h.sandbox_name.as_str())
                            .unwrap_or("container"),
                        self.node_name
                    ),
                }
            }
            (reqwest::StatusCode::BAD_REQUEST, Some(message)) => AgentError::Validation {
                message: format!(
                    "{} on worker node '{}': {}",
                    operation, self.node_name, message
                ),
            },
            // The worker refused to replace a live sandbox (create). The
            // caller must not clean up: the conflicting sandbox isn't its own.
            (reqwest::StatusCode::CONFLICT, message) => AgentError::SandboxConflictOnNode {
                sandbox: handle
                    .map(|h| h.sandbox_name.clone())
                    .unwrap_or_else(|| operation.to_string()),
                node_name: self.node_name.clone(),
                reason: message.unwrap_or_else(|| "HTTP 409".to_string()),
            },
            // The worker can't serve this operation for its sandboxes.
            (reqwest::StatusCode::UNPROCESSABLE_ENTITY, message) => {
                tracing::debug!(
                    node_id = self.node_id,
                    node_name = %self.node_name,
                    operation,
                    message = message.as_deref().unwrap_or_default(),
                    "Worker node does not support a sandbox operation"
                );
                self.unsupported(
                    handle.map(|h| h.sandbox_name.as_str()).unwrap_or_default(),
                    operation,
                )
            }
            // The sandbox's backend on the worker cannot enforce a restricted
            // egress policy.
            (reqwest::StatusCode::NOT_IMPLEMENTED, message) => {
                tracing::debug!(
                    node_id = self.node_id,
                    node_name = %self.node_name,
                    operation,
                    message = message.as_deref().unwrap_or_default(),
                    "Worker node cannot enforce a restricted egress policy"
                );
                AgentError::SandboxEgressPolicyUnsupported {
                    sandbox: format!(
                        "{} on worker node '{}'",
                        handle.map(|h| h.sandbox_name.as_str()).unwrap_or("sandbox"),
                        self.node_name
                    ),
                    backend: handle
                        .map(|h| h.backend.to_string())
                        .unwrap_or_else(|| "worker's".to_string()),
                }
            }
            (_, Some(message)) => self.failed(handle, operation, message),
            // A worker agent older than ADR-048 has no sandbox routes, so
            // axum answers a bare 404 with no error body.
            (reqwest::StatusCode::NOT_FOUND, None) => self.unavailable(
                "the agent on this node does not support sandboxes; upgrade temps on the node",
            ),
            (_, None) => self.failed(handle, operation, format!("HTTP {}", status.as_u16())),
        }
    }

    fn stamp(&self, mut handle: SandboxHandle) -> SandboxHandle {
        handle.node_id = Some(self.node_id);
        handle
    }

    /// Strip the routing stamp before sending a handle back to the worker —
    /// on the worker the sandbox is local.
    fn local_handle(handle: &SandboxHandle) -> SandboxHandle {
        let mut h = handle.clone();
        h.node_id = None;
        h
    }

    /// A handle-based call whose answer is just `{ok}`.
    async fn call_ok<B: Serialize + ?Sized>(
        &self,
        path: &str,
        body: &B,
        timeout: Duration,
        handle: &SandboxHandle,
        operation: &str,
    ) -> Result<(), AgentError> {
        let _: RemoteOkResponse = self
            .call(
                path,
                body,
                timeout,
                Some(handle),
                operation,
                SMALL_RESPONSE_CAP,
            )
            .await?;
        Ok(())
    }

    /// [`Self::call_ok`] encrypted to the node: for files, which is how secrets
    /// and credentials reach a sandbox.
    async fn upload_ok<B: Serialize + ?Sized>(
        &self,
        path: &str,
        body: &B,
        timeout: Duration,
        handle: &SandboxHandle,
        operation: &str,
    ) -> Result<(), AgentError> {
        let _: RemoteOkResponse = self
            .call_body(
                path,
                body,
                true,
                timeout,
                Some(handle),
                operation,
                SMALL_RESPONSE_CAP,
            )
            .await?;
        Ok(())
    }

    /// [`Self::call`] for the image-preparation routes, which agents older
    /// than this control plane do not have: their bare 404 is `Ok(None)`, so
    /// the caller can say the node needs an upgrade instead of failing.
    async fn image_call<B: Serialize + ?Sized, R: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        operation: &str,
    ) -> Result<Option<R>, AgentError> {
        let url = format!("{}{}", self.agent_url, path);
        let response = self
            .client
            .post(&url)
            .bearer_auth(&self.token)
            .timeout(SHORT_TIMEOUT)
            .json(body)
            .send()
            .await
            .map_err(|e| self.transport_unavailable(operation, e))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(self.error_response(response, None, operation).await);
        }
        let bytes = match read_body_capped(response, SMALL_RESPONSE_CAP).await {
            Ok(bytes) => bytes,
            Err(BodyReadError::TooLarge) => {
                return Err(self.failed(
                    None,
                    operation,
                    format!(
                        "the node's response exceeded the {} byte limit for {}",
                        SMALL_RESPONSE_CAP, operation
                    ),
                ))
            }
            Err(BodyReadError::Transport(e)) => {
                return Err(self.transport_unavailable(operation, e))
            }
        };
        serde_json::from_slice::<R>(&bytes).map(Some).map_err(|e| {
            self.failed(
                None,
                operation,
                format!("the node answered with an invalid response: {}", e),
            )
        })
    }

    /// The operator's configured image, if this control plane says one.
    fn default_image_reference(&self) -> Option<String> {
        self.defaults
            .image
            .as_ref()
            .map(|image| image.reference.clone())
    }

    /// The image a create on this node uses when the request names none:
    /// the operator's configured image, else the node's own default.
    fn prepare_target(&self, image: Option<&str>) -> Option<String> {
        image
            .filter(|image| !image.is_empty())
            .map(str::to_string)
            .or_else(|| self.default_image_reference())
    }

    /// Status for a node whose agent predates image preparation.
    fn agent_too_old(&self, image: Option<String>) -> crate::ImagePrepareStatus {
        crate::ImagePrepareStatus::unsupported(
            image.unwrap_or_default(),
            format!(
                "node '{}' runs an agent older than this control plane and cannot pull \
                 sandbox images ahead of a create; upgrade the node's temps binary",
                self.node_name
            ),
        )
    }

    /// Ask the node to prepare (`start`) or report on an image, keeping the
    /// node's answer within what the control plane shows.
    async fn image_prepare_call(
        &self,
        image: Option<&str>,
        backend: Option<SandboxBackend>,
        start: bool,
    ) -> Result<crate::ImagePrepareStatus, AgentError> {
        let image = self.prepare_target(image);
        if let Some(backend) = backend.filter(|b| *b != SandboxBackend::Docker) {
            return Ok(crate::ImagePrepareStatus::unsupported(
                image.unwrap_or_default(),
                format!(
                    "node '{}' runs Docker sandboxes only; the '{backend}' backend has no image to pull",
                    self.node_name
                ),
            ));
        }
        let (path, operation) = if start {
            ("/agent/sandboxes/image-prepare", "image prepare")
        } else {
            (
                "/agent/sandboxes/image-prepare-status",
                "image prepare status",
            )
        };
        let body = RemoteImagePrepareRequest {
            image: image.clone(),
        };
        match self
            .image_call::<_, crate::ImagePrepareStatus>(path, &body, operation)
            .await?
        {
            Some(mut status) => {
                status.image = sanitize_worker_message(&status.image);
                status.error = status.error.as_deref().map(sanitize_worker_message);
                status.detail = status.detail.as_deref().map(sanitize_worker_message);
                Ok(status)
            }
            None => Ok(self.agent_too_old(image)),
        }
    }

    async fn status(&self) -> Result<RemoteStatusResponse, AgentError> {
        self.call(
            "/agent/sandboxes/status",
            &RemoteStatusRequest {},
            SHORT_TIMEOUT,
            None,
            "status",
            SMALL_RESPONSE_CAP,
        )
        .await
    }

    async fn run_exec(
        &self,
        handle: &SandboxHandle,
        cmd: Vec<String>,
        env: HashMap<String, String>,
        user: Option<String>,
        as_root: bool,
    ) -> Result<SandboxExecResult, AgentError> {
        let body = RemoteExecRequest {
            handle: Self::local_handle(handle),
            cmd,
            env,
            user,
            as_root,
        };
        // Sealed however empty the environment: the command line can hold a
        // credential as well.
        let r: RemoteExecResponse = self
            .call_body(
                "/agent/sandboxes/exec",
                &body,
                true,
                EXEC_TIMEOUT,
                Some(handle),
                "exec",
                EXEC_RESPONSE_CAP,
            )
            .await?;
        Ok(SandboxExecResult {
            exit_code: r.exit_code,
            stdout: r.stdout,
            stderr: r.stderr,
        })
    }

    /// Run a command through `/agent/sandboxes/exec-stream`, handing every
    /// output line to `on_event` as the worker sends it, and return when the
    /// command exits. There is no total timeout (a dev server may run for
    /// days); a stream silent for longer than the idle timeout — heartbeats
    /// included — means the node is gone. Dropping the returned future
    /// closes the connection, which stops the exec on the worker the same
    /// way dropping a local exec does (the process itself is stopped with
    /// `kill_processes`).
    async fn run_exec_streamed(
        &self,
        handle: &SandboxHandle,
        cmd: Vec<String>,
        env: HashMap<String, String>,
        user: Option<String>,
        as_root: bool,
        on_event: Option<OnStreamEventCallback>,
    ) -> Result<SandboxExecResult, AgentError> {
        const OPERATION: &str = "exec";
        let body = RemoteExecRequest {
            handle: Self::local_handle(handle),
            cmd,
            env,
            user,
            as_root,
        };
        let path = "/agent/sandboxes/exec-stream";
        let url = format!("{}{path}", self.agent_url);
        let request = self
            .with_body(
                self.client.post(&url).bearer_auth(&self.token),
                path,
                &body,
                true,
            )
            .map_err(|error| self.failed(Some(handle), OPERATION, error.to_string()))?;
        // Only the wait for the response head is bounded here: the worker
        // answers it once it has resolved the sandbox, before the command
        // produces anything.
        let response = tokio::time::timeout(SHORT_TIMEOUT, request.send())
            .await
            .map_err(|_| {
                tracing::warn!(
                    node_id = self.node_id,
                    node_name = %self.node_name,
                    sandbox = %handle.sandbox_name,
                    timeout_secs = SHORT_TIMEOUT.as_secs(),
                    "Worker node did not start a streamed sandbox exec in time"
                );
                self.unavailable(format!(
                    "the node's agent did not start the command within {}s ({})",
                    SHORT_TIMEOUT.as_secs(),
                    OPERATION
                ))
            })?
            .map_err(|e| self.transport_unavailable(OPERATION, e))?;
        if response.status() == reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE {
            return Err(self.failed(
                Some(handle),
                OPERATION,
                temps_core::sealed_request::older_agent_message(&self.node_name),
            ));
        }
        if !response.status().is_success() {
            return Err(self.error_response(response, Some(handle), OPERATION).await);
        }
        self.read_exec_stream(response, handle, on_event).await
    }

    /// Consume an exec-stream body: see [`RemoteExecFrame`].
    async fn read_exec_stream(
        &self,
        mut response: reqwest::Response,
        handle: &SandboxHandle,
        on_event: Option<OnStreamEventCallback>,
    ) -> Result<SandboxExecResult, AgentError> {
        const OPERATION: &str = "exec";
        let idle = self.exec_stream_idle_timeout;
        let mut pending: Vec<u8> = Vec::new();
        let mut stdout = OutputTail::new(WORKER_EXEC_OUTPUT_LIMIT);
        let mut stderr = OutputTail::new(WORKER_EXEC_OUTPUT_LIMIT);
        let mut stdout_line = LineAssembler::new(WORKER_EXEC_OUTPUT_LIMIT);
        let mut stderr_line = LineAssembler::new(WORKER_EXEC_OUTPUT_LIMIT);
        loop {
            let chunk = match tokio::time::timeout(idle, response.chunk()).await {
                Ok(Ok(Some(chunk))) => chunk,
                Ok(Ok(None)) => {
                    tracing::warn!(
                        node_id = self.node_id,
                        node_name = %self.node_name,
                        sandbox = %handle.sandbox_name,
                        "Worker node ended a sandbox exec stream without an exit status"
                    );
                    return Err(self.unavailable(format!(
                        "the node's agent closed the output stream of sandbox '{}' before \
                         the command finished ({})",
                        handle.sandbox_name, OPERATION
                    )));
                }
                Ok(Err(e)) => return Err(self.transport_unavailable(OPERATION, e)),
                Err(_) => {
                    tracing::warn!(
                        node_id = self.node_id,
                        node_name = %self.node_name,
                        sandbox = %handle.sandbox_name,
                        idle_secs = idle.as_secs(),
                        "Worker node sent nothing on a sandbox exec stream, not even a heartbeat"
                    );
                    return Err(self.unavailable(format!(
                        "the node's agent sent nothing for {}s while a command ran in sandbox \
                         '{}' ({}); the command may still be running there",
                        idle.as_secs(),
                        handle.sandbox_name,
                        OPERATION
                    )));
                }
            };
            pending.extend_from_slice(&chunk);
            while let Some(end) = pending.iter().position(|b| *b == b'\n') {
                // Checked before the frame is parsed or handed on: a frame
                // that arrives whole with its newline must not get past the
                // bound that only partial frames would otherwise meet.
                if end > EXEC_FRAME_CAP {
                    return Err(self.oversized_exec_frame(handle));
                }
                let frame_bytes: Vec<u8> = pending.drain(..=end).collect();
                let frame_bytes = &frame_bytes[..end];
                if frame_bytes.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let frame: RemoteExecFrame = serde_json::from_slice(frame_bytes).map_err(|e| {
                    self.failed(
                        Some(handle),
                        OPERATION,
                        format!("the node sent an invalid exec frame: {}", e),
                    )
                })?;
                match frame {
                    RemoteExecFrame::Stdout { line, more } => {
                        if let Some(line) = stdout_line.push(&line, more) {
                            stdout.push_line(&line);
                            if let Some(cb) = &on_event {
                                cb(ExecStream::Stdout, line).await;
                            }
                        }
                    }
                    RemoteExecFrame::Stderr { line, more } => {
                        if let Some(line) = stderr_line.push(&line, more) {
                            stderr.push_line(&line);
                            if let Some(cb) = &on_event {
                                cb(ExecStream::Stderr, line).await;
                            }
                        }
                    }
                    RemoteExecFrame::Heartbeat => {}
                    RemoteExecFrame::Exit { exit_code } => {
                        for (stream, assembler, tail) in [
                            (ExecStream::Stdout, &mut stdout_line, &mut stdout),
                            (ExecStream::Stderr, &mut stderr_line, &mut stderr),
                        ] {
                            if let Some(line) = assembler.flush() {
                                tail.push_line(&line);
                                if let Some(cb) = &on_event {
                                    cb(stream, line).await;
                                }
                            }
                        }
                        return Ok(SandboxExecResult {
                            exit_code,
                            stdout: stdout.finish(),
                            stderr: stderr.finish(),
                        });
                    }
                    RemoteExecFrame::Error { status, error } => {
                        // A success status can't describe a failure; treat
                        // anything unusable as "the operation failed".
                        let status = reqwest::StatusCode::from_u16(status)
                            .ok()
                            .filter(|s| !s.is_success())
                            .unwrap_or(reqwest::StatusCode::INTERNAL_SERVER_ERROR);
                        return Err(self.status_error(
                            status,
                            Some(sanitize_worker_message(&error)),
                            Some(handle),
                            OPERATION,
                        ));
                    }
                }
            }
            if pending.len() > EXEC_FRAME_CAP {
                return Err(self.oversized_exec_frame(handle));
            }
        }
    }

    fn oversized_exec_frame(&self, handle: &SandboxHandle) -> AgentError {
        tracing::warn!(
            node_id = self.node_id,
            node_name = %self.node_name,
            sandbox = %handle.sandbox_name,
            limit_bytes = EXEC_FRAME_CAP,
            "Worker node sent an exec frame over its size limit"
        );
        self.failed(
            Some(handle),
            "exec",
            format!(
                "the node sent an exec frame over the {} byte limit",
                EXEC_FRAME_CAP
            ),
        )
    }
}

#[async_trait]
impl SandboxProvider for RemoteSandboxProvider {
    async fn host_capacity(
        &self,
        _node_id: Option<i32>,
        _backend: Option<SandboxBackend>,
    ) -> Result<Option<crate::SandboxHostCapacity>, AgentError> {
        Ok(self.status().await?.capacity)
    }
    async fn service_access(
        &self,
        handle: &SandboxHandle,
        command: crate::service_access::ServiceAccessCommand,
    ) -> Result<crate::service_access::ServiceAccessReply, AgentError> {
        let carries_values = matches!(
            command,
            crate::service_access::ServiceAccessCommand::Apply { .. }
        );
        self.call_body(
            "/agent/sandboxes/service-access",
            &RemoteServiceAccessRequest {
                handle: Self::local_handle(handle),
                command,
            },
            carries_values,
            Duration::from_secs(30),
            Some(handle),
            "service access",
            SMALL_RESPONSE_CAP,
        )
        .await
    }
    async fn create(&self, config: SandboxCreateConfig) -> Result<SandboxHandle, AgentError> {
        config.validate_allow_docker(SandboxBackend::Docker)?;
        let label = config
            .container_name_override
            .clone()
            .unwrap_or_else(|| config.run_id.to_string());
        if !is_valid_sandbox_label(&label) {
            return Err(AgentError::Validation {
                message: format!("invalid sandbox label '{}'", label),
            });
        }
        if config.workspace_volume.is_some() {
            return Err(self.unsupported(&label, "Workspace volumes"));
        }
        if config.backend == Some(SandboxBackend::Firecracker) {
            return Err(self.unsupported(&label, "The firecracker backend"));
        }
        let egress_policy =
            config
                .egress_policy
                .normalized()
                .map_err(|e| AgentError::Validation {
                    message: format!("sandbox '{}': {}", label, e),
                })?;
        let body = RemoteCreateRequest {
            run_id: config.run_id,
            label,
            // An empty image means "not set", as on the control plane's own
            // provider; forwarding "" would let the worker fall back to its
            // built-in default instead of the operator's configured image.
            image: config
                .image
                .filter(|image| !image.is_empty())
                .or_else(|| self.default_image_reference()),
            cpu_is_default: config.cpu_limit.is_none(),
            memory_is_default: config.memory_limit_mb.is_none(),
            cpu_limit: config.cpu_limit.or(self.defaults.cpu_limit),
            memory_limit_mb: config.memory_limit_mb.or(self.defaults.memory_limit_mb),
            pids_limit: config.pids_limit,
            disk_size_mb: config.disk_size_mb,
            network_mode: config
                .network_mode
                .or_else(|| self.defaults.network_mode.clone()),
            egress_policy: egress_policy.clone(),
            env_vars: config.env_vars,
            idle_timeout_secs: config.idle_timeout.as_secs(),
            backend: config.backend,
            drives: config.drives,
        };
        // Only `env_vars` can hold a value in this body.
        let carries_values = !body.env_vars.is_empty();
        let handle: SandboxHandle = self
            .call_body(
                "/agent/sandboxes",
                &body,
                carries_values,
                LIFECYCLE_TIMEOUT,
                None,
                "create",
                SMALL_RESPONSE_CAP,
            )
            .await
            .map_err(|e| match e {
                AgentError::SandboxExecFailed { reason, .. } => AgentError::SandboxCreationFailed {
                    run_id: config.run_id,
                    provider: format!("{} (node '{}')", REMOTE_PROVIDER_NAME, self.node_name),
                    reason,
                },
                other => other,
            })?;
        let handle = self.stamp(handle);
        if egress_policy.is_restricted() {
            // A node running an older temps drops the field it does not know
            // and would start the sandbox with open egress. Re-applying the
            // policy through the operation that must exist on a node that
            // understands it fails closed instead.
            if let Err(e) = self.set_egress_policy(&handle, &egress_policy).await {
                if let Err(cleanup) = self.destroy(&handle, true).await {
                    tracing::warn!(
                        node_id = self.node_id,
                        node_name = %self.node_name,
                        sandbox = %handle.sandbox_name,
                        error = %cleanup,
                        "Failed to remove a sandbox whose egress policy the node did not confirm"
                    );
                }
                return Err(AgentError::SandboxCreationFailed {
                    run_id: config.run_id,
                    provider: format!("{} (node '{}')", REMOTE_PROVIDER_NAME, self.node_name),
                    reason: format!(
                        "the node did not confirm the sandbox's restricted egress policy, \
                         so the sandbox was removed: {}",
                        e
                    ),
                });
            }
        }
        Ok(handle)
    }

    async fn image_identity(&self, handle: &SandboxHandle) -> Result<String, AgentError> {
        let response: RemoteImageIdentityResponse = self
            .call(
                "/agent/sandboxes/image-identity",
                &RemoteHandleRequest {
                    handle: Self::local_handle(handle),
                },
                SHORT_TIMEOUT,
                Some(handle),
                "image identity",
                SMALL_RESPONSE_CAP,
            )
            .await?;
        Ok(sanitize_worker_message(&response.image))
    }

    async fn check_agent_runtime(
        &self,
        handle: &SandboxHandle,
    ) -> Result<RuntimeCompatibility, AgentError> {
        let response: RemoteRuntimeCompatibility = self
            .call(
                "/agent/sandboxes/agent-runtime-check",
                &RemoteHandleRequest {
                    handle: Self::local_handle(handle),
                },
                SHORT_TIMEOUT,
                Some(handle),
                "agent runtime check",
                SMALL_RESPONSE_CAP,
            )
            .await?;
        Ok(response.into_local())
    }

    async fn recover_agent_harness(
        &self,
        handle: &SandboxHandle,
        epoch: u64,
    ) -> Result<(), AgentError> {
        self.call_ok(
            "/agent/sandboxes/recover-agent-harness",
            &RemoteRecoverHarnessRequest {
                handle: Self::local_handle(handle),
                epoch,
            },
            LIFECYCLE_TIMEOUT,
            handle,
            "agent harness recovery",
        )
        .await
    }

    async fn exec(
        &self,
        handle: &SandboxHandle,
        cmd: Vec<String>,
        env: HashMap<String, String>,
        on_output: Option<OnEventCallback>,
    ) -> Result<SandboxExecResult, AgentError> {
        match on_output {
            Some(cb) => {
                self.run_exec_streamed(handle, cmd, env, None, false, Some(stdout_only(cb)))
                    .await
            }
            None => self.run_exec(handle, cmd, env, None, false).await,
        }
    }

    async fn exec_as_root(
        &self,
        handle: &SandboxHandle,
        cmd: Vec<String>,
        env: HashMap<String, String>,
        on_output: Option<OnEventCallback>,
    ) -> Result<SandboxExecResult, AgentError> {
        match on_output {
            Some(cb) => {
                self.run_exec_streamed(handle, cmd, env, None, true, Some(stdout_only(cb)))
                    .await
            }
            None => self.run_exec(handle, cmd, env, None, true).await,
        }
    }

    async fn exec_as_user(
        &self,
        handle: &SandboxHandle,
        user: &str,
        cmd: Vec<String>,
        env: HashMap<String, String>,
        on_output: Option<OnEventCallback>,
    ) -> Result<SandboxExecResult, AgentError> {
        let user = Some(user.to_string());
        match on_output {
            Some(cb) => {
                self.run_exec_streamed(handle, cmd, env, user, false, Some(stdout_only(cb)))
                    .await
            }
            None => self.run_exec(handle, cmd, env, user, false).await,
        }
    }

    async fn exec_streamed(
        &self,
        handle: &SandboxHandle,
        cmd: Vec<String>,
        env: HashMap<String, String>,
        on_event: Option<OnStreamEventCallback>,
    ) -> Result<SandboxExecResult, AgentError> {
        self.run_exec_streamed(handle, cmd, env, None, false, on_event)
            .await
    }

    async fn is_alive(&self, handle: &SandboxHandle) -> Result<bool, AgentError> {
        let body = RemoteHandleRequest {
            handle: Self::local_handle(handle),
        };
        let r: RemoteAliveResponse = self
            .call(
                "/agent/sandboxes/alive",
                &body,
                SHORT_TIMEOUT,
                Some(handle),
                "is_alive",
                SMALL_RESPONSE_CAP,
            )
            .await?;
        Ok(r.alive)
    }

    async fn write_file(
        &self,
        handle: &SandboxHandle,
        path: &str,
        contents: &[u8],
        mode: u32,
    ) -> Result<(), AgentError> {
        let body = RemoteWriteFileRequest {
            handle: Self::local_handle(handle),
            path: path.to_string(),
            contents_b64: base64::engine::general_purpose::STANDARD.encode(contents),
            mode,
        };
        self.upload_ok(
            "/agent/sandboxes/write-file",
            &body,
            SHORT_TIMEOUT,
            handle,
            "write_file",
        )
        .await
    }

    async fn read_file(&self, handle: &SandboxHandle, path: &str) -> Result<Vec<u8>, AgentError> {
        let body = RemoteReadFileRequest {
            handle: Self::local_handle(handle),
            path: path.to_string(),
        };
        let r: RemoteFileContents = self
            .call(
                "/agent/sandboxes/read-file",
                &body,
                SHORT_TIMEOUT,
                Some(handle),
                "read_file",
                READ_FILE_RESPONSE_CAP,
            )
            .await?;
        base64::engine::general_purpose::STANDARD
            .decode(r.contents_b64)
            .map_err(|e| {
                self.failed(
                    Some(handle),
                    "read_file",
                    format!("invalid base64 for '{}': {}", path, e),
                )
            })
    }

    async fn write_directory(
        &self,
        handle: &SandboxHandle,
        local_dir: &std::path::Path,
        target_path: &str,
    ) -> Result<(), AgentError> {
        let dir = local_dir.to_path_buf();
        let archive = tokio::task::spawn_blocking(move || tar_directory(&dir))
            .await
            .map_err(|e| {
                self.failed(
                    Some(handle),
                    "write_directory",
                    format!("archive task for {} failed: {}", local_dir.display(), e),
                )
            })?
            .map_err(|e| {
                self.failed(
                    Some(handle),
                    "write_directory",
                    format!("archive {}: {}", local_dir.display(), e),
                )
            })?;
        let body = RemoteWriteDirectoryRequest {
            handle: Self::local_handle(handle),
            target_path: target_path.to_string(),
            tar_b64: base64::engine::general_purpose::STANDARD.encode(archive),
        };
        self.upload_ok(
            "/agent/sandboxes/write-directory",
            &body,
            LIFECYCLE_TIMEOUT,
            handle,
            "write_directory",
        )
        .await
    }

    async fn kill_processes(
        &self,
        handle: &SandboxHandle,
        pattern: &str,
        signal: KillSignal,
    ) -> Result<(), AgentError> {
        let body = RemoteKillRequest {
            handle: Self::local_handle(handle),
            pattern: pattern.to_string(),
            signal,
        };
        self.call_ok(
            "/agent/sandboxes/kill-processes",
            &body,
            SHORT_TIMEOUT,
            handle,
            "kill_processes",
        )
        .await
    }

    async fn destroy(&self, handle: &SandboxHandle, purge_volumes: bool) -> Result<(), AgentError> {
        let body = RemoteDestroyRequest {
            handle: Self::local_handle(handle),
            purge_volumes,
        };
        self.call_ok(
            "/agent/sandboxes/destroy",
            &body,
            LIFECYCLE_TIMEOUT,
            handle,
            "destroy",
        )
        .await
    }

    async fn stop(&self, handle: &SandboxHandle) -> Result<(), AgentError> {
        let body = RemoteHandleRequest {
            handle: Self::local_handle(handle),
        };
        self.call_ok(
            "/agent/sandboxes/stop",
            &body,
            LIFECYCLE_TIMEOUT,
            handle,
            "stop",
        )
        .await
    }

    async fn start(&self, handle: &SandboxHandle) -> Result<(), AgentError> {
        let body = RemoteHandleRequest {
            handle: Self::local_handle(handle),
        };
        self.call_ok(
            "/agent/sandboxes/start",
            &body,
            LIFECYCLE_TIMEOUT,
            handle,
            "start",
        )
        .await
    }

    async fn recover(&self, _run_id: i32) -> Result<Option<SandboxHandle>, AgentError> {
        // Agent-run sandboxes are always local; standalone sandboxes recover
        // by name.
        Ok(None)
    }

    async fn recover_by_name(
        &self,
        container_name: &str,
    ) -> Result<Option<SandboxHandle>, AgentError> {
        let body = RemoteRecoverRequest {
            container_name: container_name.to_string(),
        };
        let handle: Option<SandboxHandle> = self
            .call(
                "/agent/sandboxes/recover",
                &body,
                SHORT_TIMEOUT,
                None,
                "recover",
                SMALL_RESPONSE_CAP,
            )
            .await?;
        Ok(handle.map(|h| self.stamp(h)))
    }

    async fn release_orphaned_resources(&self, container_name: &str) -> Result<(), AgentError> {
        let body = RemoteReleaseOrphanedRequest {
            container_name: container_name.to_string(),
        };
        let _: RemoteOkResponse = self
            .call(
                "/agent/sandboxes/release-orphaned",
                &body,
                LIFECYCLE_TIMEOUT,
                None,
                "release orphaned resources",
                SMALL_RESPONSE_CAP,
            )
            .await?;
        Ok(())
    }

    fn supports_backend(&self, backend: SandboxBackend) -> bool {
        super::WORKER_SANDBOX_BACKENDS.contains(&backend)
    }

    async fn attach_pty(&self, handle: &SandboxHandle) -> Result<PtyAttachment, AgentError> {
        self.open_byte_channel(
            handle,
            RemoteByteChannel::Terminal,
            None,
            false,
            "terminal attach",
        )
        .await
    }

    async fn attach_pty_sealed(&self, handle: &SandboxHandle) -> Result<PtyAttachment, AgentError> {
        self.open_byte_channel(
            handle,
            RemoteByteChannel::Terminal,
            None,
            true,
            "terminal attach",
        )
        .await
    }

    async fn take_snapshot(
        &self,
        handle: &SandboxHandle,
        _label: Option<String>,
        _max_size_bytes: u64,
    ) -> Result<SnapshotArtifact, AgentError> {
        Err(self.unsupported(&handle.sandbox_name, "Snapshots"))
    }

    async fn create_from_snapshot(
        &self,
        _artifact: &SnapshotArtifact,
        config: SandboxCreateConfig,
    ) -> Result<SandboxHandle, AgentError> {
        let label = config
            .container_name_override
            .clone()
            .unwrap_or_else(|| config.run_id.to_string());
        Err(self.unsupported(&label, "Restoring a snapshot"))
    }

    async fn configure_application_network(
        &self,
        handle: &SandboxHandle,
        _network_name: &str,
        _service_containers: &[String],
    ) -> Result<(), AgentError> {
        Err(self.unsupported(&handle.sandbox_name, "Application service networking"))
    }

    async fn git_relay_base_url(
        &self,
        handle: &SandboxHandle,
        _control_plane_url: &str,
    ) -> Result<String, AgentError> {
        Err(self.unsupported(&handle.sandbox_name, "The git relay"))
    }

    // The relays below reach the control plane from inside the sandbox,
    // which is not verified from worker nodes yet (ADR-048 §6). Refuse
    // instead of handing out a URL the worker may not be able to reach.
    async fn model_relay_base_url(
        &self,
        handle: &SandboxHandle,
        _control_plane_url: &str,
    ) -> Result<String, AgentError> {
        Err(self.unsupported(&handle.sandbox_name, "The model relay"))
    }

    async fn harness_mcp_url(
        &self,
        handle: &SandboxHandle,
        _control_plane_url: &str,
        _registered_url: &str,
    ) -> Result<String, AgentError> {
        Err(self.unsupported(&handle.sandbox_name, "The harness MCP relay"))
    }

    async fn connect_agent_runtime(
        &self,
        handle: &SandboxHandle,
    ) -> Result<PtyAttachment, AgentError> {
        self.open_byte_channel(
            handle,
            RemoteByteChannel::AgentRuntime,
            None,
            false,
            "agent runtime connect",
        )
        .await
    }

    async fn connect_port(
        &self,
        handle: &SandboxHandle,
        port: u16,
    ) -> Result<PtyAttachment, AgentError> {
        self.open_byte_channel(
            handle,
            RemoteByteChannel::Port,
            Some(port),
            false,
            "port connect",
        )
        .await
    }

    async fn resize_disk(
        &self,
        handle: &SandboxHandle,
        new_size_mb: u64,
    ) -> Result<(), AgentError> {
        self.call_ok(
            "/agent/sandboxes/resize-disk",
            &RemoteResizeDiskRequest {
                handle: Self::local_handle(handle),
                new_size_mb,
            },
            LIFECYCLE_TIMEOUT,
            handle,
            "disk resize",
        )
        .await
    }

    async fn set_egress_policy(
        &self,
        handle: &SandboxHandle,
        policy: &super::SandboxEgressPolicy,
    ) -> Result<(), AgentError> {
        self.call_ok(
            "/agent/sandboxes/egress-policy",
            &RemoteEgressPolicyRequest {
                handle: Self::local_handle(handle),
                policy: policy.clone(),
            },
            LIFECYCLE_TIMEOUT,
            handle,
            "egress policy update",
        )
        .await
    }

    fn name(&self) -> &str {
        REMOTE_PROVIDER_NAME
    }

    async fn is_available(&self) -> bool {
        self.status().await.map(|s| s.available).unwrap_or(false)
    }

    async fn default_image(
        &self,
        config: &SandboxCreateConfig,
    ) -> Result<Option<super::DefaultImage>, AgentError> {
        match &self.defaults.image {
            Some(image) => Ok(Some(image.clone())),
            None => Err(AgentError::SandboxProviderUnavailable {
                provider: self.node_name.clone(),
                reason: format!(
                    "the control plane does not say which image a sandbox runs there when none \
                     is named (requested backend: {:?})",
                    config.backend
                ),
            }),
        }
    }

    async fn image_status(&self) -> Result<(bool, String), AgentError> {
        let r = self.status().await?;
        Ok((r.image_ready, sanitize_worker_message(&r.image)))
    }

    async fn rebuild_image(&self) -> Result<String, AgentError> {
        Err(self.unsupported("", "Rebuilding the sandbox image"))
    }

    async fn prepare_image(
        &self,
        image: Option<&str>,
        backend: Option<SandboxBackend>,
    ) -> Result<crate::ImagePrepareStatus, AgentError> {
        self.image_prepare_call(image, backend, true).await
    }

    async fn image_prepare_status(
        &self,
        image: Option<&str>,
        backend: Option<SandboxBackend>,
    ) -> Result<crate::ImagePrepareStatus, AgentError> {
        self.image_prepare_call(image, backend, false).await
    }

    async fn sync_drives(
        &self,
        drives: &[temps_workload_drives::DriveSpec],
    ) -> Result<Vec<temps_workload_drives::DriveMountStatus>, AgentError> {
        let response: RemoteDrivesSyncResponse = self
            .call_body(
                "/agent/drives/sync",
                &RemoteDrivesSyncRequest {
                    drives: drives.to_vec(),
                },
                // S3 credentials: sealed to the node, or not sent.
                true,
                DRIVES_SYNC_TIMEOUT,
                None,
                "drive sync",
                SMALL_RESPONSE_CAP,
            )
            .await?;
        Ok(response.drives)
    }

    async fn drive_capability(&self) -> temps_workload_drives::DriveHostCapability {
        let answer: Result<temps_workload_drives::DriveHostCapability, AgentError> = self
            .call(
                "/agent/drives/capability",
                &serde_json::json!({}),
                SHORT_TIMEOUT,
                None,
                "drive capability",
                SMALL_RESPONSE_CAP,
            )
            .await;
        answer.unwrap_or_else(|error| {
            temps_workload_drives::DriveHostCapability::unavailable(error.to_string(), None)
        })
    }

    async fn remove_prepared_image(&self, image: &str) -> Result<crate::ImageRemoval, AgentError> {
        let response: Option<RemoteImageRemoveResponse> = self
            .image_call(
                "/agent/sandboxes/image-remove",
                &RemoteImageRemoveRequest {
                    image: image.to_string(),
                },
                "image remove",
            )
            .await?;
        Ok(response.map_or(crate::ImageRemoval::Unsupported, |r| r.outcome))
    }
}

#[cfg(test)]
mod tests {
    mod service_access_capacity;
    use super::*;

    #[test]
    fn labels_are_single_safe_path_segments() {
        assert!(is_valid_sandbox_label("abc123_XYZ-9"));
        assert!(!is_valid_sandbox_label(""));
        assert!(!is_valid_sandbox_label("../etc"));
        assert!(!is_valid_sandbox_label("a/b"));
        assert!(!is_valid_sandbox_label("a b"));
        assert!(!is_valid_sandbox_label(&"a".repeat(65)));
    }

    #[test]
    fn labels_cannot_name_the_egress_proxy_sidecar() {
        // `temps-sandbox-egress-proxy-v2-temps-sandbox-x` is the sidecar.
        assert!(!is_valid_sandbox_label("egress-proxy-v2-temps-sandbox-x"));
        assert!(!is_valid_sandbox_label("egress-proxy"));
        assert!(!is_sandbox_handle(&handle(
            "temps-sandbox-egress-proxy-v2-temps-sandbox-abc"
        )));
        // Only the prefix is reserved.
        assert!(is_valid_sandbox_label("my-egress-proxy"));
    }

    fn handle(name: &str) -> SandboxHandle {
        SandboxHandle {
            node_id: None,
            sandbox_id: "cid".into(),
            sandbox_name: name.into(),
            work_dir: "/workspace".into(),
            backend: SandboxBackend::Docker,
            image: String::new(),
            conditions: Vec::new(),
        }
    }

    #[test]
    fn only_sandbox_containers_are_addressable() {
        assert!(is_sandbox_handle(&handle("temps-sandbox-abc123")));
        assert!(!is_sandbox_handle(&handle("temps-sandbox-")));
        assert!(!is_sandbox_handle(&handle("my-app-web-1")));
        assert!(!is_sandbox_handle(&handle("temps-sandbox-../x")));
    }

    #[test]
    fn handle_round_trips_with_node_stamp() {
        let mut h = handle("temps-sandbox-abc");
        h.node_id = Some(7);
        let json = serde_json::to_string(&h).unwrap();
        let back: SandboxHandle = serde_json::from_str(&json).unwrap();
        assert_eq!(back.node_id, Some(7));
        // Handles serialised before ADR-048 have no node_id → local.
        let legacy = r#"{"sandbox_id":"c","sandbox_name":"n","work_dir":"/w","backend":"docker","image":""}"#;
        let back: SandboxHandle = serde_json::from_str(legacy).unwrap();
        assert_eq!(back.node_id, None);
    }

    #[test]
    fn status_request_is_an_empty_object() {
        assert_eq!(
            serde_json::to_string(&RemoteStatusRequest {}).unwrap(),
            "{}"
        );
    }

    fn archive_entries(bytes: &[u8]) -> Vec<(String, tar::EntryType, Vec<u8>)> {
        use std::io::Read;
        let mut archive = tar::Archive::new(bytes);
        archive
            .entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let name = e.path().unwrap().to_string_lossy().into_owned();
                let kind = e.header().entry_type();
                let mut data = Vec::new();
                e.read_to_end(&mut data).unwrap();
                (name, kind, data)
            })
            .collect()
    }

    #[test]
    fn directory_archive_preserves_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/a.txt"), b"hi").unwrap();
        let bytes = tar_directory(dir.path()).unwrap();
        let entries = archive_entries(&bytes);
        assert!(
            entries
                .iter()
                .any(|(n, _, d)| n == "sub/a.txt" && d.as_slice() == b"hi"),
            "{entries:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn directory_archive_resolves_inner_links_and_drops_escaping_ones() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"host secret").unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("real")).unwrap();
        std::fs::write(dir.path().join("real/skill.md"), b"skill").unwrap();
        // Inside the tree: kept, as a plain file with the target's bytes.
        std::os::unix::fs::symlink("real/skill.md", dir.path().join("alias.md")).unwrap();
        std::os::unix::fs::symlink("real", dir.path().join("linked-dir")).unwrap();
        // Escaping the tree: dropped.
        std::os::unix::fs::symlink(outside.path().join("secret"), dir.path().join("leak")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("leak-dir")).unwrap();
        std::os::unix::fs::symlink("/", dir.path().join("root")).unwrap();

        let entries = archive_entries(&tar_directory(dir.path()).unwrap());
        let names: Vec<&str> = entries.iter().map(|(n, _, _)| n.as_str()).collect();
        assert!(
            entries
                .iter()
                .all(|(_, kind, _)| *kind == tar::EntryType::Regular),
            "only regular files cross the wire: {entries:?}"
        );
        assert!(names.contains(&"real/skill.md"), "{names:?}");
        assert!(names.contains(&"alias.md"), "{names:?}");
        assert!(names.contains(&"linked-dir/skill.md"), "{names:?}");
        assert!(
            !names
                .iter()
                .any(|n| n.starts_with("leak") || n.starts_with("root")),
            "{names:?}"
        );
        assert!(entries
            .iter()
            .all(|(_, _, d)| d.as_slice() != b"host secret"));
    }

    #[test]
    fn worker_messages_lose_control_characters_and_are_capped() {
        assert_eq!(
            sanitize_worker_message("\u{1b}[31mred\u{1b}[0m\r\nnext"),
            " [31mred [0m  next"
        );
        let long = "x".repeat(MAX_WORKER_MESSAGE_CHARS + 10);
        let out = sanitize_worker_message(&long);
        assert_eq!(out.chars().count(), MAX_WORKER_MESSAGE_CHARS + 1);
        assert!(out.ends_with('…'));
        assert_eq!(sanitize_worker_message("short"), "short");
    }

    type Seen = std::sync::Arc<tokio::sync::Mutex<Option<serde_json::Value>>>;
    type Reply = std::sync::Arc<(u16, Option<serde_json::Value>)>;

    /// The key of every fake worker built with [`serve`] and client built with
    /// [`provider_at`]: `(private, public)`.
    fn test_node_key() -> &'static (String, String) {
        static KEY: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
        KEY.get_or_init(|| temps_core::worker_ingress::generate_ingress_key().unwrap())
    }

    /// What the real agent's middleware does, so a fake worker's handlers see
    /// the JSON a sealed request holds.
    async fn open_sealed_for_test(
        request: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        use axum::http::{header::CONTENT_TYPE, HeaderValue};
        use temps_core::sealed_request::{open_request, SEALED_REQUEST_CONTENT_TYPE};
        let sealed = request
            .headers()
            .get(CONTENT_TYPE)
            .is_some_and(|value| value == SEALED_REQUEST_CONTENT_TYPE);
        if !sealed {
            return next.run(request).await;
        }
        let path = request.uri().path().to_string();
        let (mut parts, body) = request.into_parts();
        let envelope = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let opened = open_request(&test_node_key().0, &path, &envelope).unwrap();
        parts
            .headers
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        parts.headers.remove(axum::http::header::CONTENT_LENGTH);
        next.run(axum::extract::Request::from_parts(
            parts,
            axum::body::Body::from(opened),
        ))
        .await
    }

    async fn serve(app: axum::Router) -> String {
        serve_raw(app.layer(axum::middleware::from_fn(open_sealed_for_test))).await
    }

    /// [`serve`] for a fake worker that looks at the bytes on the wire.
    async fn serve_raw(app: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    /// A fake worker agent answering every sandbox route with one scripted
    /// response, recording the last request body.
    async fn fake_agent(status: u16, body: Option<serde_json::Value>) -> (String, Seen) {
        use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
        let seen: Seen = Default::default();
        let reply: Reply = std::sync::Arc::new((status, body));
        let app =
            axum::Router::new()
                .fallback(
                    |State((seen, reply)): State<(Seen, Reply)>,
                     Json(req): Json<serde_json::Value>| async move {
                        *seen.lock().await = Some(req);
                        let status = StatusCode::from_u16(reply.0).unwrap();
                        match &reply.1 {
                            Some(body) => (status, Json(body.clone())).into_response(),
                            None => status.into_response(),
                        }
                    },
                )
                .with_state((seen.clone(), reply));
        (serve(app).await, seen)
    }

    /// A fake worker answering with raw bytes. `chunked` streams the body
    /// without a Content-Length, so only the read loop can enforce a cap.
    async fn fake_agent_raw(status: u16, body: Vec<u8>, chunked: bool) -> String {
        use axum::{body::Body, http::StatusCode, response::Response};
        let body = std::sync::Arc::new(body);
        let app = axum::Router::new().fallback(move || {
            let body = body.clone();
            async move {
                let payload = if chunked {
                    let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
                        body.chunks(1024).map(|c| Ok(c.to_vec())).collect();
                    Body::from_stream(futures::stream::iter(chunks))
                } else {
                    Body::from(body.as_ref().clone())
                };
                Response::builder()
                    .status(StatusCode::from_u16(status).unwrap())
                    .header("content-type", "application/json")
                    .body(payload)
                    .unwrap()
            }
        });
        serve(app).await
    }

    #[tokio::test]
    async fn preparing_an_image_sends_the_operator_default_and_relays_the_status() {
        let (url, seen) = fake_agent(
            200,
            Some(serde_json::json!({
                "image": "img:op",
                "state": "pulling",
                "bytes_done": 10,
                "bytes_total": 100,
                "detail": "downloading"
            })),
        )
        .await;
        let provider = provider_at(&url).with_defaults(RemoteSandboxDefaults {
            image: Some(operators_image("img:op")),
            ..Default::default()
        });
        let status = provider.prepare_image(None, None).await.unwrap();
        assert_eq!(status.state, crate::ImagePrepareState::Pulling);
        assert_eq!(status.bytes_done, Some(10));
        assert_eq!(
            seen.lock().await.clone().unwrap(),
            serde_json::json!({ "image": "img:op" }),
            "the node must prepare exactly the image a create there would use"
        );
    }

    #[tokio::test]
    async fn an_agent_without_image_preparation_is_reported_as_needing_an_upgrade() {
        // An older agent has no such route: a bare 404.
        let (url, _) = fake_agent(404, None).await;
        let provider = provider_at(&url);
        let status = provider
            .image_prepare_status(Some("img:1"), None)
            .await
            .unwrap();
        assert_eq!(status.state, crate::ImagePrepareState::Unsupported);
        let reason = status.error.unwrap_or_default();
        assert!(
            reason.contains("worker-2") && reason.contains("upgrade"),
            "{reason}"
        );
        assert_eq!(
            provider.remove_prepared_image("img:0").await.unwrap(),
            crate::ImageRemoval::Unsupported
        );
    }

    #[tokio::test]
    async fn a_microvm_backend_is_not_prepared_on_a_worker() {
        let (url, seen) = fake_agent(500, None).await;
        let provider = provider_at(&url);
        let status = provider
            .prepare_image(None, Some(SandboxBackend::Firecracker))
            .await
            .unwrap();
        assert_eq!(status.state, crate::ImagePrepareState::Unsupported);
        assert!(seen.lock().await.is_none(), "the node was not called");
    }

    #[tokio::test]
    async fn releasing_orphaned_resources_asks_the_worker_by_bare_label() {
        let (url, seen) = fake_agent(200, Some(serde_json::json!({ "ok": true }))).await;
        provider_at(&url)
            .release_orphaned_resources("abc")
            .await
            .expect("worker acknowledged the release");
        assert_eq!(
            seen.lock().await.clone(),
            Some(serde_json::json!({ "container_name": "abc" }))
        );
    }

    #[tokio::test]
    async fn releasing_orphaned_resources_surfaces_a_worker_failure() {
        let (url, _seen) = fake_agent(
            503,
            Some(serde_json::json!({ "error": "the Docker daemon on this node is down" })),
        )
        .await;
        let error = provider_at(&url)
            .release_orphaned_resources("abc")
            .await
            .expect_err("a worker that cannot release must not report success");
        assert!(
            matches!(error, AgentError::SandboxProviderUnavailable { .. }),
            "{error:?}"
        );
    }

    fn provider_at(url: &str) -> RemoteSandboxProvider {
        RemoteSandboxProvider::new(
            2,
            "worker-2".into(),
            url.into(),
            "tok".into(),
            temps_core::http_client::client(),
        )
        .with_sealing(temps_core::sealed_request::NodeSealing::Key(
            test_node_key().1.clone(),
        ))
    }

    fn remote_handle() -> SandboxHandle {
        let mut h = handle("temps-sandbox-abc");
        h.node_id = Some(2);
        h
    }

    fn operators_image(reference: &str) -> crate::DefaultImage {
        crate::DefaultImage {
            reference: reference.to_string(),
            chosen_by_operator: true,
        }
    }

    fn create_config() -> SandboxCreateConfig {
        SandboxCreateConfig {
            drives: Vec::new(),
            node_id: Some(2),
            run_id: 1,
            container_name_override: Some("abc".into()),
            host_work_dir: std::path::PathBuf::from("/unused"),
            workspace_volume: None,
            image: None,
            cpu_limit: None,
            memory_limit_mb: None,
            pids_limit: None,
            disk_size_mb: None,
            allow_docker: false,
            egress_policy: Default::default(),
            network_mode: None,
            env_vars: Default::default(),
            idle_timeout: Duration::from_secs(60),
            backend: None,
            owner_user_id: None,
        }
    }

    #[tokio::test]
    async fn node_level_statuses_mean_the_node_is_unavailable() {
        for status in [502, 503, 504] {
            let (url, _) = fake_agent(
                status,
                Some(serde_json::json!({"error": "no Docker daemon connection"})),
            )
            .await;
            let err = provider_at(&url)
                .is_alive(&remote_handle())
                .await
                .unwrap_err();
            match err {
                AgentError::SandboxProviderUnavailable { reason, .. } => {
                    assert!(reason.contains("worker-2"), "{reason}");
                    assert!(reason.contains("no Docker daemon"), "{reason}");
                }
                other => panic!("{status}: expected unavailable, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn bare_404_asks_to_upgrade_the_node() {
        let (url, _) = fake_agent(404, None).await;
        let err = provider_at(&url)
            .is_alive(&remote_handle())
            .await
            .unwrap_err();
        assert!(
            matches!(&err, AgentError::SandboxProviderUnavailable { reason, .. } if reason.contains("upgrade temps")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn worker_errors_carry_the_worker_message() {
        let (url, _) = fake_agent(
            500,
            Some(serde_json::json!({"error": "docker exec failed: out of memory"})),
        )
        .await;
        let err = provider_at(&url)
            .read_file(&remote_handle(), "/x")
            .await
            .unwrap_err();
        assert!(
            matches!(&err, AgentError::SandboxExecFailed { reason, .. }
                if reason.contains("out of memory") && reason.contains("worker-2") && reason.contains("read_file")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn worker_statuses_map_to_the_matching_errors() {
        let body = || Some(serde_json::json!({"error": "detail"}));
        let (missing, _) = fake_agent(404, body()).await;
        let err = provider_at(&missing)
            .stop(&remote_handle())
            .await
            .unwrap_err();
        assert!(matches!(err, AgentError::SandboxNotFound { .. }), "{err:?}");

        let (invalid, _) = fake_agent(400, body()).await;
        let err = provider_at(&invalid)
            .stop(&remote_handle())
            .await
            .unwrap_err();
        assert!(
            matches!(&err, AgentError::Validation { message }
                if message.contains("detail") && message.contains("worker-2") && message.contains("stop")),
            "{err:?}"
        );

        for status in [401, 403] {
            let (refused, _) = fake_agent(status, body()).await;
            let err = provider_at(&refused)
                .stop(&remote_handle())
                .await
                .unwrap_err();
            assert!(
                matches!(&err, AgentError::SandboxProviderUnavailable { reason, .. } if reason.contains("re-join")),
                "{status}: {err:?}"
            );
        }

        let (conflict, _) = fake_agent(409, body()).await;
        let err = provider_at(&conflict)
            .create(create_config())
            .await
            .unwrap_err();
        // A conflict is its own error: the caller must not tear anything
        // down for it (the conflicting sandbox is not the caller's).
        assert!(
            matches!(&err, AgentError::SandboxConflictOnNode { node_name, reason, .. }
                if node_name == "worker-2" && reason.contains("detail")),
            "{err:?}"
        );

        let (unsupported, _) = fake_agent(422, body()).await;
        let err = provider_at(&unsupported)
            .stop(&remote_handle())
            .await
            .unwrap_err();
        assert!(
            matches!(&err, AgentError::SandboxUnsupportedOnNode { node_name, feature, .. }
                if node_name == "worker-2" && feature == "stop"),
            "{err:?}"
        );

        let (bare_500, _) = fake_agent(500, None).await;
        let err = provider_at(&bare_500)
            .stop(&remote_handle())
            .await
            .unwrap_err();
        assert!(
            matches!(&err, AgentError::SandboxExecFailed { reason, .. } if reason.contains("HTTP 500")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn transport_failure_means_the_node_is_unavailable() {
        // Nothing listens on port 9 (discard) on loopback in the test env.
        let err = provider_at("http://127.0.0.1:9")
            .is_alive(&remote_handle())
            .await
            .unwrap_err();
        assert!(
            matches!(err, AgentError::SandboxProviderUnavailable { .. }),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn transport_errors_never_reveal_the_agent_url() {
        for url in [
            "http://127.0.0.1:9",
            "http://internal-node-address.invalid:7443",
        ] {
            let err = provider_at(url)
                .is_alive(&remote_handle())
                .await
                .unwrap_err();
            let text = err.to_string();
            assert!(!text.contains("127.0.0.1"), "{text}");
            assert!(!text.contains("internal-node-address"), "{text}");
            assert!(!text.contains(":9"), "{text}");
            assert!(!text.contains("7443"), "{text}");
            assert!(!text.contains("http"), "{text}");
            assert!(text.contains("worker-2"), "{text}");
            assert!(text.contains("is_alive"), "{text}");
        }
    }

    #[tokio::test]
    async fn worker_error_text_is_sanitized() {
        let hostile = format!("\u{1b}]0;pwned\u{7}\u{1b}[2J{}", "y".repeat(2000));
        let (url, _) = fake_agent(500, Some(serde_json::json!({ "error": hostile }))).await;
        let err = provider_at(&url).stop(&remote_handle()).await.unwrap_err();
        let text = err.to_string();
        assert!(!text.chars().any(|c| c.is_control()), "{text:?}");
        assert!(text.contains('…'), "{text}");
        assert!(
            text.chars().count() < MAX_WORKER_MESSAGE_CHARS + 300,
            "{}",
            text.len()
        );
    }

    #[tokio::test]
    async fn oversized_error_bodies_are_not_buffered() {
        for chunked in [false, true] {
            let body = serde_json::to_vec(&serde_json::json!({
                "error": "z".repeat(ERROR_BODY_CAP * 4)
            }))
            .unwrap();
            let url = fake_agent_raw(500, body, chunked).await;
            let err = provider_at(&url).stop(&remote_handle()).await.unwrap_err();
            let text = err.to_string();
            assert!(text.contains("discarded"), "chunked={chunked}: {text}");
            assert!(!text.contains("zzzz"), "chunked={chunked}: {text}");
        }
    }

    #[tokio::test]
    async fn oversized_responses_fail_naming_the_node_and_operation() {
        for chunked in [false, true] {
            let body = serde_json::to_vec(&serde_json::json!({
                "alive": true,
                "padding": "p".repeat(8 * 1024),
            }))
            .unwrap();
            let url = fake_agent_raw(200, body, chunked).await;
            let provider = provider_at(&url);
            let handle = remote_handle();
            let err = provider
                .call::<_, RemoteAliveResponse>(
                    "/agent/sandboxes/alive",
                    &RemoteHandleRequest {
                        handle: handle.clone(),
                    },
                    SHORT_TIMEOUT,
                    Some(&handle),
                    "is_alive",
                    1024,
                )
                .await
                .unwrap_err();
            match err {
                AgentError::SandboxExecFailed { reason, .. } => {
                    assert!(reason.contains("worker-2"), "{reason}");
                    assert!(reason.contains("is_alive"), "{reason}");
                    assert!(reason.contains("1024 byte limit"), "{reason}");
                }
                other => panic!("chunked={chunked}: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn responses_within_their_cap_still_decode() {
        let body = serde_json::to_vec(&serde_json::json!({ "alive": true })).unwrap();
        let url = fake_agent_raw(200, body, true).await;
        assert!(provider_at(&url).is_alive(&remote_handle()).await.unwrap());
    }

    fn assert_unsupported(err: AgentError, feature: &str) {
        match &err {
            AgentError::SandboxUnsupportedOnNode {
                node_name,
                feature: f,
                ..
            } => {
                assert_eq!(node_name, "worker-2");
                assert!(f.contains(feature), "{f}");
                let text = err.to_string();
                assert!(text.contains("worker-2"), "{text}");
                assert!(!text.contains("provider 'remote'"), "{text}");
            }
            other => panic!("expected unsupported-on-node for {feature}, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn unsupported_features_are_named_errors_without_calling_the_node() {
        let (url, seen) = fake_agent(200, Some(serde_json::json!({"ok": true}))).await;
        let provider = provider_at(&url);

        assert_unsupported(provider.rebuild_image().await.unwrap_err(), "sandbox image");

        let mut with_volume = create_config();
        with_volume.workspace_volume = Some("vol".into());
        assert_unsupported(
            provider.create(with_volume).await.unwrap_err(),
            "Workspace volumes",
        );
        let mut firecracker = create_config();
        firecracker.backend = Some(SandboxBackend::Firecracker);
        assert_unsupported(
            provider.create(firecracker).await.unwrap_err(),
            "firecracker",
        );

        assert!(seen.lock().await.is_none(), "no request reached the node");
    }

    // ── Driver operations forwarded to the node ─────────────────────────

    /// A fake worker serving the phase-6 routes, recording `(path, body)`.
    async fn fake_driver_agent() -> (
        String,
        std::sync::Arc<tokio::sync::Mutex<Vec<(String, serde_json::Value)>>>,
    ) {
        use axum::{extract::State, http::Uri, Json};
        type Calls = std::sync::Arc<tokio::sync::Mutex<Vec<(String, serde_json::Value)>>>;
        let calls: Calls = Default::default();
        let app = axum::Router::new()
            .fallback(
                |State(calls): State<Calls>, uri: Uri, Json(req): Json<serde_json::Value>| async move {
                    let path = uri.path().to_string();
                    calls.lock().await.push((path.clone(), req));
                    match path.as_str() {
                        "/agent/sandboxes/image-identity" => {
                            Json(serde_json::json!({"image": "sha256:0123abcd"}))
                        }
                        "/agent/sandboxes/agent-runtime-check" => Json(serde_json::json!({
                            "status": "unavailable",
                            "reason": "daemon\u{1b}[31m not running"
                        })),
                        _ => Json(serde_json::json!({"ok": true})),
                    }
                },
            )
            .with_state(calls.clone());
        (serve(app).await, calls)
    }

    #[tokio::test]
    async fn resize_identity_runtime_check_and_harness_recovery_are_forwarded() {
        let (url, calls) = fake_driver_agent().await;
        let provider = provider_at(&url);
        let h = remote_handle();

        provider
            .resize_disk(&h, 4096)
            .await
            .expect("resize forwarded");
        assert_eq!(
            provider.image_identity(&h).await.expect("identity"),
            "sha256:0123abcd"
        );
        match provider
            .check_agent_runtime(&h)
            .await
            .expect("runtime check")
        {
            RuntimeCompatibility::Unavailable { reason } => {
                assert!(
                    !reason.contains('\u{1b}'),
                    "worker text is sanitised: {reason}"
                );
                assert!(reason.contains("not running"), "{reason}");
            }
            other => panic!("expected unavailable, got {other:?}"),
        }
        provider
            .recover_agent_harness(&h, 7)
            .await
            .expect("harness recovery forwarded");

        let calls = calls.lock().await;
        let paths: Vec<&str> = calls.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "/agent/sandboxes/resize-disk",
                "/agent/sandboxes/image-identity",
                "/agent/sandboxes/agent-runtime-check",
                "/agent/sandboxes/recover-agent-harness",
            ]
        );
        assert_eq!(calls[0].1["new_size_mb"], 4096);
        assert_eq!(calls[3].1["epoch"], 7);
        for (path, body) in calls.iter() {
            // The node's sandbox is local there: no routing stamp travels.
            assert!(
                body["handle"]["node_id"].is_null(),
                "{path} sent a stamped handle: {body}"
            );
            assert_eq!(
                body["handle"]["sandbox_name"], "temps-sandbox-abc",
                "{path}"
            );
        }
    }

    fn restricted_policy() -> crate::SandboxEgressPolicy {
        crate::SandboxEgressPolicy::restricted(vec![crate::EgressRule::host(
            "api.example.com",
            &[443],
        )])
    }

    type EgressReply = std::sync::Arc<(u16, Option<serde_json::Value>)>;

    /// A fake worker that creates `temps-sandbox-<label>` and answers the
    /// egress-policy route with `egress_status` (a bare status when the body
    /// is `None`, like a node whose agent predates the route).
    async fn fake_create_agent(
        egress_status: u16,
        egress_body: Option<serde_json::Value>,
    ) -> (
        String,
        std::sync::Arc<tokio::sync::Mutex<Vec<(String, serde_json::Value)>>>,
    ) {
        use axum::{extract::State, http::StatusCode, http::Uri, response::IntoResponse, Json};
        type Calls = std::sync::Arc<tokio::sync::Mutex<Vec<(String, serde_json::Value)>>>;
        let calls: Calls = Default::default();
        let egress: EgressReply = std::sync::Arc::new((egress_status, egress_body));
        let app = axum::Router::new()
            .fallback(
                |State((calls, egress)): State<(Calls, EgressReply)>,
                 uri: Uri,
                 Json(req): Json<serde_json::Value>| async move {
                    let path = uri.path().to_string();
                    calls.lock().await.push((path.clone(), req.clone()));
                    match path.as_str() {
                        "/agent/sandboxes" => {
                            let label = req["label"].as_str().unwrap_or_default();
                            let created = handle(&format!("temps-sandbox-{label}"));
                            Json(serde_json::to_value(created).unwrap()).into_response()
                        }
                        "/agent/sandboxes/egress-policy" => {
                            let status = StatusCode::from_u16(egress.0).unwrap();
                            match &egress.1 {
                                Some(body) => (status, Json(body.clone())).into_response(),
                                None => status.into_response(),
                            }
                        }
                        _ => Json(serde_json::json!({"ok": true})).into_response(),
                    }
                },
            )
            .with_state((calls.clone(), egress));
        (serve(app).await, calls)
    }

    #[tokio::test]
    async fn a_restricted_create_sends_the_policy_and_has_the_node_confirm_it() {
        let (url, calls) = fake_create_agent(200, Some(serde_json::json!({"ok": true}))).await;
        let provider = provider_at(&url);
        let mut config = create_config();
        config.egress_policy =
            crate::SandboxEgressPolicy::restricted(vec![crate::EgressRule::host(
                "API.example.com.",
                &[443],
            )]);
        let handle = provider.create(config).await.unwrap();
        assert_eq!(handle.node_id, Some(2));
        let calls = calls.lock().await;
        let paths: Vec<&str> = calls.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            vec!["/agent/sandboxes", "/agent/sandboxes/egress-policy"]
        );
        // Normalized before it leaves the control plane.
        let sent = &calls[0].1["egress_policy"];
        assert_eq!(sent["mode"], "restricted");
        assert_eq!(sent["rules"][0]["host"], "api.example.com");
        assert_eq!(calls[1].1["policy"], *sent);
        assert!(calls[1].1["handle"]["node_id"].is_null());
    }

    #[tokio::test]
    async fn an_internet_create_needs_no_confirmation() {
        let (url, calls) = fake_create_agent(500, None).await;
        let provider = provider_at(&url);
        provider.create(create_config()).await.unwrap();
        let calls = calls.lock().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1["egress_policy"]["mode"], "internet");
    }

    #[tokio::test]
    async fn a_node_that_cannot_confirm_a_restricted_policy_gets_its_sandbox_removed() {
        // An agent without the route: axum's bare 404.
        let (url, calls) = fake_create_agent(404, None).await;
        let provider = provider_at(&url);
        let mut config = create_config();
        config.egress_policy = restricted_policy();
        let err = provider.create(config).await.unwrap_err();
        assert!(
            matches!(err, AgentError::SandboxCreationFailed { .. }),
            "{err:?}"
        );
        let text = err.to_string();
        assert!(text.contains("did not confirm"), "{text}");
        assert!(text.contains("worker-2"), "{text}");
        let calls = calls.lock().await;
        let paths: Vec<&str> = calls.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "/agent/sandboxes",
                "/agent/sandboxes/egress-policy",
                "/agent/sandboxes/destroy"
            ]
        );
        assert_eq!(calls[2].1["handle"]["sandbox_name"], "temps-sandbox-abc");
    }

    #[tokio::test]
    async fn an_invalid_policy_never_reaches_the_node() {
        let (url, calls) = fake_create_agent(200, None).await;
        let provider = provider_at(&url);
        let mut config = create_config();
        config.egress_policy =
            crate::SandboxEgressPolicy::restricted(vec![crate::EgressRule::host(
                "a.*.example.com",
                &[],
            )]);
        let err = provider.create(config).await.unwrap_err();
        assert!(matches!(err, AgentError::Validation { .. }), "{err:?}");
        assert!(err.to_string().contains("a.*.example.com"), "{err}");
        assert!(calls.lock().await.is_empty());
    }

    #[tokio::test]
    async fn set_egress_policy_is_forwarded_and_a_501_is_the_typed_refusal() {
        let (url, calls) = fake_driver_agent().await;
        let provider = provider_at(&url);
        let policy = restricted_policy().normalized().unwrap();
        provider
            .set_egress_policy(&remote_handle(), &policy)
            .await
            .unwrap();
        let calls = calls.lock().await;
        assert_eq!(calls[0].0, "/agent/sandboxes/egress-policy");
        assert_eq!(
            calls[0].1["policy"]["rules"][0]["ports"],
            serde_json::json!([443])
        );
        assert!(calls[0].1["handle"]["node_id"].is_null());

        let (url, _) = fake_agent(
            501,
            Some(serde_json::json!({"error": "cannot enforce a restricted egress policy"})),
        )
        .await;
        let err = provider_at(&url)
            .set_egress_policy(&remote_handle(), &policy)
            .await
            .unwrap_err();
        match &err {
            AgentError::SandboxEgressPolicyUnsupported { sandbox, backend } => {
                assert!(sandbox.contains("temps-sandbox-abc"), "{sandbox}");
                assert!(sandbox.contains("worker-2"), "{sandbox}");
                assert_eq!(backend, "docker");
            }
            other => panic!("expected the typed refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_node_driver_refusal_maps_like_any_worker_failure() {
        // A Docker node cannot resize a disk: its driver's refusal comes back
        // as the worker's error, naming the node, not as a silent success.
        let (url, _seen) = fake_agent(
            500,
            Some(serde_json::json!({
                "error": "resize_disk is not supported by sandbox provider 'docker'"
            })),
        )
        .await;
        let provider = provider_at(&url);
        let err = provider
            .resize_disk(&remote_handle(), 2048)
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("worker-2"), "{text}");
        assert!(
            text.contains("not supported by sandbox provider 'docker'"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn what_no_node_serves_is_refused_without_calling_it() {
        let (url, seen) = fake_agent(200, Some(serde_json::json!({"ok": true}))).await;
        let provider = provider_at(&url);
        let h = remote_handle();
        assert_unsupported(
            provider.take_snapshot(&h, None, 1024).await.unwrap_err(),
            "Snapshots",
        );
        assert_unsupported(
            provider
                .configure_application_network(&h, "app-net", &[])
                .await
                .unwrap_err(),
            "Application service networking",
        );
        assert_unsupported(
            provider
                .git_relay_base_url(&h, "https://cp.example.test")
                .await
                .unwrap_err(),
            "git relay",
        );
        assert_unsupported(
            provider
                .model_relay_base_url(&h, "https://cp.example.test")
                .await
                .unwrap_err(),
            "model relay",
        );
        assert_unsupported(
            provider
                .harness_mcp_url(&h, "https://cp.example.test", "https://cp.example.test/mcp")
                .await
                .unwrap_err(),
            "harness MCP relay",
        );
        assert_unsupported(provider.rebuild_image().await.unwrap_err(), "sandbox image");
        let mut with_volume = create_config();
        with_volume.workspace_volume = Some("vol".into());
        assert_unsupported(
            provider.create(with_volume).await.unwrap_err(),
            "Workspace volumes",
        );
        assert!(seen.lock().await.is_none(), "no request reached the node");
    }

    /// A fake worker whose byte channel echoes each binary frame back as
    /// `echo:<bytes>`, then answers an `fail` frame with the error frame.
    async fn fake_byte_channel_agent(
        missing: bool,
    ) -> (String, std::sync::Arc<tokio::sync::Mutex<Vec<String>>>) {
        use axum::extract::ws::{Message, WebSocketUpgrade};
        use axum::extract::{Query, State};
        use axum::response::IntoResponse;
        use futures::{SinkExt, StreamExt};
        type Queries = std::sync::Arc<tokio::sync::Mutex<Vec<String>>>;
        let queries: Queries = Default::default();
        let app = axum::Router::new()
            .route(
                "/agent/sandboxes/byte-channel",
                axum::routing::get(
                    move |State(queries): State<Queries>,
                          headers: axum::http::HeaderMap,
                          Query(query): Query<RemoteByteChannelQuery>,
                          ws: WebSocketUpgrade| async move {
                        let auth = headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        let port = query.port.map(|p| format!(" port={p}")).unwrap_or_default();
                        queries.lock().await.push(format!(
                            "{} {}{} {}",
                            query.sandbox,
                            query.channel.as_str(),
                            port,
                            auth
                        ));
                        if missing {
                            return (
                                axum::http::StatusCode::NOT_FOUND,
                                axum::Json(serde_json::json!({
                                    "error": "sandbox container 'temps-sandbox-abc' does not exist on this node"
                                })),
                            )
                                .into_response();
                        }
                        ws.on_upgrade(|socket| async move {
                            let (mut tx, mut rx) = socket.split();
                            while let Some(Ok(message)) = rx.next().await {
                                match message {
                                    Message::Binary(bytes) if bytes.as_ref() == b"fail" => {
                                        let _ = tx
                                            .send(Message::Text(
                                                r#"{"error":"PTY agent relay error: gone"}"#.into(),
                                            ))
                                            .await;
                                        return;
                                    }
                                    Message::Binary(bytes) => {
                                        let mut echo = b"echo:".to_vec();
                                        echo.extend_from_slice(&bytes);
                                        if tx.send(Message::Binary(echo.into())).await.is_err() {
                                            return;
                                        }
                                    }
                                    Message::Close(_) => return,
                                    _ => {}
                                }
                            }
                        })
                        .into_response()
                    },
                ),
            )
            .with_state(queries.clone());
        (serve(app).await, queries)
    }

    #[tokio::test]
    async fn the_terminal_is_tunnelled_over_a_byte_channel() {
        use futures::StreamExt;
        use tokio::io::AsyncWriteExt;
        let (url, queries) = fake_byte_channel_agent(false).await;
        let provider = provider_at(&url);
        let mut pty = provider
            .attach_pty(&remote_handle())
            .await
            .expect("terminal attached");
        pty.input.write_all(b"ls\n").await.expect("write");
        pty.input.flush().await.expect("flush");
        let echoed = tokio::time::timeout(Duration::from_secs(10), pty.output.next())
            .await
            .expect("an answer in time")
            .expect("a frame")
            .expect("bytes");
        assert_eq!(echoed.as_ref(), b"echo:ls\n");

        // A guest-side failure arrives as the error frame and ends the stream.
        pty.input.write_all(b"fail").await.expect("write");
        pty.input.flush().await.expect("flush");
        let failed = tokio::time::timeout(Duration::from_secs(10), pty.output.next())
            .await
            .expect("an answer in time")
            .expect("a frame");
        let text = failed.unwrap_err().to_string();
        assert!(text.contains("worker-2"), "{text}");
        assert!(text.contains("PTY agent relay error: gone"), "{text}");
        assert!(pty.output.next().await.is_none(), "the channel ends");

        assert_eq!(
            *queries.lock().await,
            vec!["temps-sandbox-abc terminal Bearer tok".to_string()]
        );
    }

    #[tokio::test]
    async fn a_terminal_with_credentials_sends_nothing_to_a_node_that_cannot_open_them() {
        use temps_core::sealed_request::NodeSealing;
        // No key, or no TLS: refused before the node is contacted.
        for (sealing, says) in [
            (NodeSealing::NoKey, "worker-2"),
            (NodeSealing::PlainHttp, "worker-2"),
            (NodeSealing::Key("not a key".into()), "worker-2"),
        ] {
            let (url, queries) = fake_byte_channel_agent(false).await;
            let provider = provider_at(&url).with_sealing(sealing.clone());
            let Err(error) = provider.attach_pty_sealed(&remote_handle()).await else {
                panic!("attached although {sealing:?} cannot protect the credentials");
            };
            assert!(error.to_string().contains(says), "{error}");
            assert!(queries.lock().await.is_empty(), "{sealing:?} was dialled");
        }
        // An agent from before sealed input upgrades without confirming it.
        let (url, _queries) = fake_byte_channel_agent(false).await;
        let Err(error) = provider_at(&url).attach_pty_sealed(&remote_handle()).await else {
            panic!("attached to an agent that does not open sealed input");
        };
        assert!(error.to_string().contains("too old"), "{error}");
        assert!(error.to_string().contains("worker-2"), "{error}");
    }

    #[tokio::test]
    async fn the_agent_runtime_opens_over_the_same_channel() {
        let (url, queries) = fake_byte_channel_agent(false).await;
        let provider = provider_at(&url);
        provider
            .connect_agent_runtime(&remote_handle())
            .await
            .expect("runtime connected");
        assert_eq!(
            *queries.lock().await,
            vec!["temps-sandbox-abc agent_runtime Bearer tok".to_string()]
        );
    }

    #[tokio::test]
    async fn a_preview_port_is_relayed_over_the_same_channel() {
        use futures::StreamExt;
        use tokio::io::AsyncWriteExt;
        let (url, queries) = fake_byte_channel_agent(false).await;
        let provider = provider_at(&url);
        let mut channel = provider
            .connect_port(&remote_handle(), 3000)
            .await
            .expect("port connected");
        channel
            .input
            .write_all(b"GET / HTTP/1.1\r\n\r\n")
            .await
            .expect("write");
        channel.input.flush().await.expect("flush");
        let echoed = tokio::time::timeout(Duration::from_secs(10), channel.output.next())
            .await
            .expect("an answer in time")
            .expect("a frame")
            .expect("bytes");
        assert_eq!(echoed.as_ref(), b"echo:GET / HTTP/1.1\r\n\r\n");
        assert_eq!(
            *queries.lock().await,
            vec!["temps-sandbox-abc port port=3000 Bearer tok".to_string()]
        );
    }

    #[tokio::test]
    async fn a_byte_channel_to_a_missing_sandbox_is_not_found() {
        let (url, _queries) = fake_byte_channel_agent(true).await;
        let provider = provider_at(&url);
        match provider.attach_pty(&remote_handle()).await {
            Err(AgentError::SandboxNotFound { sandbox, .. }) => {
                assert!(sandbox.contains("worker-2"), "{sandbox}");
            }
            Err(other) => panic!("expected not found, got {other:?}"),
            Ok(_) => panic!("expected not found, got a channel"),
        }
    }

    #[tokio::test]
    async fn a_byte_channel_is_never_opened_for_a_non_sandbox_name() {
        let (url, queries) = fake_byte_channel_agent(false).await;
        let provider = provider_at(&url);
        let mut h = remote_handle();
        h.sandbox_name = "temps-sandbox-abc&channel=agent_runtime".into();
        assert!(matches!(
            provider.attach_pty(&h).await,
            Err(AgentError::Validation { .. })
        ));
        assert!(
            queries.lock().await.is_empty(),
            "no request reached the node"
        );
    }

    #[test]
    fn runtime_compatibility_round_trips_on_the_wire() {
        for value in [
            RuntimeCompatibility::Compatible,
            RuntimeCompatibility::Unavailable {
                reason: "daemon not running".into(),
            },
            RuntimeCompatibility::Incompatible {
                reason: "protocol 1 < 2".into(),
            },
        ] {
            let wire = RemoteRuntimeCompatibility::from(value.clone());
            let json = serde_json::to_string(&wire).expect("serializes");
            let back: RemoteRuntimeCompatibility =
                serde_json::from_str(&json).expect("deserializes");
            assert_eq!(back.into_local(), value, "{json}");
        }
    }

    // ── Streamed exec ──────────────────────────────────────────────────

    /// One step of a fake worker's exec stream.
    enum Step {
        Frame(RemoteExecFrame),
        Raw(Vec<u8>),
        Sleep(Duration),
        Wait(std::sync::Arc<tokio::sync::Notify>),
        Hang,
    }

    type Paths = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    /// A fake worker whose `exec-stream` route plays `steps`, and whose
    /// single-response `exec` route answers `single`. Records which routes
    /// were called.
    async fn fake_stream_agent(steps: Vec<Step>) -> (String, Paths) {
        use axum::{body::Body, response::Response, routing::post, Json};
        let paths: Paths = Default::default();
        let steps = std::sync::Arc::new(std::sync::Mutex::new(Some(steps)));
        let (p1, p2) = (paths.clone(), paths.clone());
        let app = axum::Router::new()
            .route(
                "/agent/sandboxes/exec-stream",
                post(move |Json(_req): Json<RemoteExecRequest>| {
                    let steps = steps.lock().unwrap().take().unwrap_or_default();
                    p1.lock().unwrap().push("exec-stream".into());
                    async move {
                        let body =
                            futures::stream::unfold(steps.into_iter(), |mut it| async move {
                                loop {
                                    match it.next()? {
                                        Step::Frame(f) => {
                                            let mut b = serde_json::to_vec(&f).unwrap();
                                            b.push(b'\n');
                                            return Some((Ok::<_, std::io::Error>(b), it));
                                        }
                                        Step::Raw(b) => return Some((Ok(b), it)),
                                        Step::Sleep(d) => tokio::time::sleep(d).await,
                                        Step::Wait(n) => n.notified().await,
                                        Step::Hang => std::future::pending::<()>().await,
                                    }
                                }
                            });
                        Response::builder()
                            .header("content-type", "application/x-ndjson")
                            .body(Body::from_stream(body))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/agent/sandboxes/exec",
                post(move |Json(_req): Json<RemoteExecRequest>| {
                    p2.lock().unwrap().push("exec".into());
                    async move {
                        Json(RemoteExecResponse {
                            exit_code: 0,
                            stdout: "single\n".into(),
                            stderr: String::new(),
                        })
                    }
                }),
            );
        (serve(app).await, paths)
    }

    fn out(line: &str) -> Step {
        Step::Frame(RemoteExecFrame::Stdout {
            line: line.into(),
            more: false,
        })
    }

    fn err_line(line: &str) -> Step {
        Step::Frame(RemoteExecFrame::Stderr {
            line: line.into(),
            more: false,
        })
    }

    fn exit(exit_code: i32) -> Step {
        Step::Frame(RemoteExecFrame::Exit { exit_code })
    }

    type Lines = tokio::sync::mpsc::UnboundedReceiver<(ExecStream, String)>;

    fn recording_callback() -> (OnStreamEventCallback, Lines) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let cb: OnStreamEventCallback = std::sync::Arc::new(move |stream, line| {
            let tx = tx.clone();
            Box::pin(async move {
                let _ = tx.send((stream, line));
            })
        });
        (cb, rx)
    }

    #[tokio::test]
    async fn exec_streamed_delivers_lines_while_the_command_runs() {
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let (url, paths) = fake_stream_agent(vec![
            out("server listening"),
            // The command keeps running until the test has seen the first
            // line: output must arrive live, not after exit.
            Step::Wait(release.clone()),
            err_line("warning: slow"),
            Step::Frame(RemoteExecFrame::Heartbeat),
            exit(3),
        ])
        .await;
        let (cb, mut lines) = recording_callback();
        let provider = provider_at(&url);
        let run = tokio::spawn(async move {
            provider
                .exec_streamed(
                    &remote_handle(),
                    vec!["npm".into(), "run".into(), "dev".into()],
                    HashMap::new(),
                    Some(cb),
                )
                .await
        });
        let first = tokio::time::timeout(Duration::from_secs(5), lines.recv())
            .await
            .expect("the first line arrives before the command exits")
            .unwrap();
        assert_eq!(first, (ExecStream::Stdout, "server listening".to_string()));
        assert!(!run.is_finished());
        release.notify_one();
        let result = run.await.unwrap().unwrap();
        assert_eq!(result.exit_code, 3);
        assert_eq!(result.stdout, "server listening\n");
        assert_eq!(result.stderr, "warning: slow\n");
        assert_eq!(
            lines.recv().await.unwrap(),
            (ExecStream::Stderr, "warning: slow".to_string())
        );
        assert_eq!(*paths.lock().unwrap(), vec!["exec-stream".to_string()]);
    }

    #[tokio::test]
    async fn quiet_commands_are_kept_alive_by_heartbeats() {
        let mut steps = Vec::new();
        for _ in 0..8 {
            steps.push(Step::Sleep(Duration::from_millis(100)));
            steps.push(Step::Frame(RemoteExecFrame::Heartbeat));
        }
        steps.push(exit(0));
        let (url, _) = fake_stream_agent(steps).await;
        // Total runtime (~800 ms) is well past the idle timeout; only
        // silence counts.
        let result = provider_at(&url)
            .with_exec_stream_idle_timeout(Duration::from_millis(400))
            .exec_streamed(&remote_handle(), vec!["sleep".into()], HashMap::new(), None)
            .await
            .unwrap();
        assert_eq!(result.exit_code, 0);
    }

    #[tokio::test]
    async fn a_silent_exec_stream_means_the_node_is_unavailable() {
        let (url, _) = fake_stream_agent(vec![out("started"), Step::Hang]).await;
        let err = provider_at(&url)
            .with_exec_stream_idle_timeout(Duration::from_millis(200))
            .exec_streamed(&remote_handle(), vec!["x".into()], HashMap::new(), None)
            .await
            .err()
            .expect("the exec fails");
        match &err {
            AgentError::SandboxProviderUnavailable { reason, .. } => {
                assert!(reason.contains("worker-2"), "{reason}");
                assert!(reason.contains("sent nothing"), "{reason}");
                assert!(reason.contains("temps-sandbox-abc"), "{reason}");
            }
            other => panic!("expected unavailable, got {other:?}"),
        }
        let text = err.to_string();
        assert!(
            !text.contains("127.0.0.1") && !text.contains("http"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn an_exec_stream_cut_short_is_not_a_success() {
        let (url, _) = fake_stream_agent(vec![out("partial")]).await;
        let err = provider_at(&url)
            .exec_streamed(&remote_handle(), vec!["x".into()], HashMap::new(), None)
            .await
            .err()
            .expect("the exec fails");
        assert!(
            matches!(&err, AgentError::SandboxProviderUnavailable { reason, .. }
                if reason.contains("before the command finished")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn exec_stream_error_frames_map_like_error_statuses() {
        let error = |status: u16, error: &str| {
            Step::Frame(RemoteExecFrame::Error {
                status,
                error: error.into(),
            })
        };
        let (gone, _) = fake_stream_agent(vec![error(404, "container vanished")]).await;
        let err = provider_at(&gone)
            .exec_streamed(&remote_handle(), vec!["x".into()], HashMap::new(), None)
            .await
            .err()
            .expect("the exec fails");
        assert!(matches!(err, AgentError::SandboxNotFound { .. }), "{err:?}");

        let hostile = format!("\u{1b}[2Jdocker exec failed {}", "y".repeat(2000));
        let (failed, _) = fake_stream_agent(vec![out("a"), error(500, &hostile)]).await;
        let err = provider_at(&failed)
            .exec_streamed(&remote_handle(), vec!["x".into()], HashMap::new(), None)
            .await
            .err()
            .expect("the exec fails");
        let text = err.to_string();
        assert!(
            matches!(&err, AgentError::SandboxExecFailed { reason, .. }
                if reason.contains("docker exec failed") && reason.contains("worker-2")),
            "{err:?}"
        );
        assert!(!text.chars().any(|c| c.is_control()), "{text:?}");
        assert!(text.contains('…'), "{text}");

        // A "success" status cannot describe a failure.
        let (odd, _) = fake_stream_agent(vec![error(200, "odd")]).await;
        let err = provider_at(&odd)
            .exec_streamed(&remote_handle(), vec!["x".into()], HashMap::new(), None)
            .await
            .err()
            .expect("the exec fails");
        assert!(
            matches!(&err, AgentError::SandboxExecFailed { reason, .. } if reason.contains("odd")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn exec_stream_refusals_before_streaming_keep_their_status() {
        let (url, _) = fake_agent(
            404,
            Some(serde_json::json!({"error": "sandbox container 'temps-sandbox-abc' does not exist"})),
        )
        .await;
        let err = provider_at(&url)
            .exec_streamed(&remote_handle(), vec!["x".into()], HashMap::new(), None)
            .await
            .err()
            .expect("the exec fails");
        assert!(matches!(err, AgentError::SandboxNotFound { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn oversized_or_invalid_exec_frames_are_refused() {
        // No newline ever: only the frame cap stops the buffering.
        let (url, _) = fake_stream_agent(vec![Step::Raw(vec![b'a'; EXEC_FRAME_CAP + 1])]).await;
        let err = provider_at(&url)
            .exec_streamed(&remote_handle(), vec!["x".into()], HashMap::new(), None)
            .await
            .err()
            .expect("the exec fails");
        assert!(
            matches!(&err, AgentError::SandboxExecFailed { reason, .. } if reason.contains("byte limit")),
            "{err:?}"
        );

        let (url, _) = fake_stream_agent(vec![Step::Raw(b"{\"type\":\"bogus\"}\n".to_vec())]).await;
        let err = provider_at(&url)
            .exec_streamed(&remote_handle(), vec!["x".into()], HashMap::new(), None)
            .await
            .err()
            .expect("the exec fails");
        assert!(
            matches!(&err, AgentError::SandboxExecFailed { reason, .. } if reason.contains("invalid exec frame")),
            "{err:?}"
        );
    }

    /// A whole oversized frame, newline included, arriving in one chunk must
    /// be refused before it is parsed or reaches the callback.
    #[tokio::test]
    async fn a_complete_oversized_exec_frame_is_refused_before_it_is_used() {
        let line = "x".repeat(EXEC_FRAME_CAP);
        let mut frame = serde_json::to_vec(&RemoteExecFrame::Stdout { line, more: false }).unwrap();
        frame.push(b'\n');
        let (url, _) = fake_stream_agent(vec![Step::Raw(frame), exit(0)]).await;
        let (cb, mut lines) = recording_callback();
        let err = provider_at(&url)
            .exec_streamed(&remote_handle(), vec!["x".into()], HashMap::new(), Some(cb))
            .await
            .err()
            .expect("the exec fails");
        assert!(
            matches!(&err, AgentError::SandboxExecFailed { reason, .. } if reason.contains("byte limit")),
            "{err:?}"
        );
        assert!(lines.try_recv().is_err(), "nothing reached the callback");
    }

    #[tokio::test]
    async fn long_lines_are_rebuilt_from_continuation_frames() {
        let long = format!(
            "{}é{}",
            "a".repeat(WORKER_EXEC_LINE_LIMIT - 1),
            "b".repeat(70_000)
        );
        let mut steps: Vec<Step> = RemoteExecFrame::output_frames(ExecStream::Stdout, long.clone())
            .into_iter()
            .map(Step::Frame)
            .collect();
        steps.push(err_line("warn"));
        // A line cut off by the end of the command still arrives.
        steps.push(Step::Frame(RemoteExecFrame::Stdout {
            line: "partial".into(),
            more: true,
        }));
        steps.push(exit(0));
        let (url, _) = fake_stream_agent(steps).await;
        let (cb, mut lines) = recording_callback();
        let result = provider_at(&url)
            .exec_streamed(&remote_handle(), vec!["x".into()], HashMap::new(), Some(cb))
            .await
            .unwrap();
        assert_eq!(lines.recv().await, Some((ExecStream::Stdout, long.clone())));
        assert_eq!(
            lines.recv().await,
            Some((ExecStream::Stderr, "warn".into()))
        );
        assert_eq!(
            lines.recv().await,
            Some((ExecStream::Stdout, "partial".into()))
        );
        assert_eq!(result.stdout, format!("{long}\npartial\n"));
    }

    #[test]
    fn a_rebuilt_line_is_capped_at_the_stream_limit() {
        let mut assembler = LineAssembler::new(10);
        assert_eq!(assembler.push("aaaaaaaa", true), None);
        // "é" straddles the limit and is dropped whole.
        assert_eq!(assembler.push("bé", true), None);
        let line = assembler.push("ccc", false).unwrap();
        assert_eq!(
            line,
            "aaaaaaaab [5 more bytes of this line truncated on the control plane]"
        );
        assert_eq!(assembler.flush(), None);
        assert_eq!(assembler.push("next", false).as_deref(), Some("next"));
    }

    #[tokio::test]
    async fn exec_streams_only_with_a_callback_and_then_only_stdout() {
        let (url, paths) = fake_stream_agent(vec![out("o"), err_line("e"), exit(0)]).await;
        let provider = provider_at(&url);
        // No callback: the single-response route, as before.
        let result = provider
            .exec(&remote_handle(), vec!["x".into()], HashMap::new(), None)
            .await
            .unwrap();
        assert_eq!(result.stdout, "single\n");

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_cb = seen.clone();
        let cb: OnEventCallback = std::sync::Arc::new(move |line| {
            seen_cb.lock().unwrap().push(line);
            Box::pin(async {})
        });
        let result = provider
            .exec(&remote_handle(), vec!["x".into()], HashMap::new(), Some(cb))
            .await
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), vec!["o".to_string()]);
        assert_eq!(result.stderr, "e\n");
        assert_eq!(
            *paths.lock().unwrap(),
            vec!["exec".to_string(), "exec-stream".to_string()]
        );
    }

    #[test]
    fn long_output_lines_are_split_on_the_worker_not_cut() {
        let line = format!("{}é tail", "x".repeat(WORKER_EXEC_LINE_LIMIT - 1));
        let frames = RemoteExecFrame::output_frames(ExecStream::Stdout, line.clone());
        // The two-byte character straddling the limit moves to the next piece.
        assert_eq!(
            frames,
            vec![
                RemoteExecFrame::Stdout {
                    line: "x".repeat(WORKER_EXEC_LINE_LIMIT - 1),
                    more: true,
                },
                RemoteExecFrame::Stdout {
                    line: "é tail".into(),
                    more: false,
                },
            ]
        );
        assert_eq!(
            RemoteExecFrame::output_frames(ExecStream::Stderr, "short".into()),
            vec![RemoteExecFrame::Stderr {
                line: "short".into(),
                more: false,
            }]
        );
        // `more` is only on the wire when set, so a plain line keeps its shape.
        assert_eq!(
            serde_json::to_string(&frames[1]).unwrap(),
            r#"{"type":"stdout","line":"é tail"}"#
        );
        assert_eq!(
            serde_json::to_string(&frames[0]).unwrap(),
            format!(
                r#"{{"type":"stdout","line":"{}","more":true}}"#,
                "x".repeat(WORKER_EXEC_LINE_LIMIT - 1)
            )
        );
        let frame = serde_json::to_string(&RemoteExecFrame::Heartbeat).unwrap();
        assert_eq!(frame, r#"{"type":"heartbeat"}"#);
    }

    #[test]
    fn exec_stream_output_keeps_a_bounded_tail() {
        let mut tail = OutputTail::new(10);
        tail.push_line("short");
        assert_eq!(OutputTail::new(10).finish(), "");
        for i in 0..100 {
            tail.push_line(&format!("line{i}"));
            assert!(tail.text.len() <= 10 + 10 / 4 + 7, "{}", tail.text.len());
        }
        let out = tail.finish();
        assert!(out.ends_with("line99\n"), "{out}");
        assert!(out.starts_with("["), "{out}");
        assert!(out.contains("truncated on the control plane"), "{out}");
    }

    #[tokio::test]
    async fn create_applies_the_operator_defaults_including_network_mode() {
        let created = serde_json::to_value(remote_handle()).unwrap();
        let (url, seen) = fake_agent(200, Some(created)).await;
        let provider = provider_at(&url).with_defaults(RemoteSandboxDefaults {
            image: Some(operators_image("img:1")),
            cpu_limit: Some(1.5),
            memory_limit_mb: Some(512),
            network_mode: Some("none".into()),
        });
        assert_eq!(
            provider.default_image(&create_config()).await.unwrap(),
            Some(operators_image("img:1"))
        );
        provider.create(create_config()).await.unwrap();
        let body = seen.lock().await.clone().unwrap();
        assert_eq!(body["network_mode"], "none");
        assert_eq!(body["image"], "img:1");
        assert_eq!(body["memory_limit_mb"], 512);
    }

    #[tokio::test]
    async fn create_treats_an_empty_image_as_unset() {
        let created = serde_json::to_value(remote_handle()).unwrap();
        for (requested, expected) in [(Some(""), "img:1"), (Some("custom:2"), "custom:2")] {
            let (url, seen) = fake_agent(200, Some(created.clone())).await;
            let provider = provider_at(&url).with_defaults(RemoteSandboxDefaults {
                image: Some(operators_image("img:1")),
                ..Default::default()
            });
            let mut config = create_config();
            config.image = requested.map(str::to_string);
            provider.create(config).await.unwrap();
            let body = seen.lock().await.clone().unwrap();
            assert_eq!(body["image"], expected, "requested {requested:?}");
        }
    }

    /// The content type and raw body a fake worker last received.
    type RecordedRequest = std::sync::Arc<tokio::sync::Mutex<Option<(String, Vec<u8>)>>>;

    /// A fake worker on every route that records the raw request.
    async fn recording_agent(status: u16) -> (String, RecordedRequest) {
        use axum::http::{header::CONTENT_TYPE, HeaderMap, StatusCode};
        let seen: RecordedRequest = Default::default();
        let recorded = seen.clone();
        let app =
            axum::Router::new().fallback(move |headers: HeaderMap, body: axum::body::Bytes| {
                let recorded = recorded.clone();
                async move {
                    let content_type = headers
                        .get(CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    *recorded.lock().await = Some((content_type, body.to_vec()));
                    StatusCode::from_u16(status).unwrap()
                }
            });
        (serve_raw(app).await, seen)
    }

    fn secret_env() -> HashMap<String, String> {
        HashMap::from([("API_KEY".to_string(), "sandbox-secret-value".to_string())])
    }

    #[tokio::test]
    async fn sandbox_create_and_exec_environments_cross_the_wire_encrypted() {
        use temps_core::sealed_request::{open_request, NodeSealing, SEALED_REQUEST_CONTENT_TYPE};
        let (private, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let (url, seen) = recording_agent(500).await;
        let provider = provider_at(&url).with_sealing(NodeSealing::Key(public));

        let mut config = create_config();
        config.env_vars = secret_env();
        let _ = provider.create(config).await;
        let (content_type, body) = seen.lock().await.take().unwrap();
        assert_eq!(content_type, SEALED_REQUEST_CONTENT_TYPE);
        assert!(!String::from_utf8_lossy(&body).contains("sandbox-secret-value"));
        let opened = open_request(&private, "/agent/sandboxes", &body).unwrap();
        assert!(String::from_utf8(opened)
            .unwrap()
            .contains("sandbox-secret-value"));

        let _ = provider
            .run_exec(
                &remote_handle(),
                vec!["env".to_string()],
                secret_env(),
                None,
                false,
            )
            .await;
        let (content_type, body) = seen.lock().await.take().unwrap();
        assert_eq!(content_type, SEALED_REQUEST_CONTENT_TYPE);
        assert!(!String::from_utf8_lossy(&body).contains("sandbox-secret-value"));
        assert!(open_request(&private, "/agent/sandboxes/exec", &body).is_ok());

        let _ = provider
            .run_exec_streamed(
                &remote_handle(),
                vec!["env".to_string()],
                secret_env(),
                None,
                false,
                None,
            )
            .await;
        let (content_type, body) = seen.lock().await.take().unwrap();
        assert_eq!(content_type, SEALED_REQUEST_CONTENT_TYPE);
        assert!(!String::from_utf8_lossy(&body).contains("sandbox-secret-value"));
        assert!(open_request(&private, "/agent/sandboxes/exec-stream", &body).is_ok());
    }

    #[tokio::test]
    async fn a_sandbox_environment_is_not_sent_to_a_node_without_a_key() {
        let provider = provider_at("http://127.0.0.1:9")
            .with_sealing(temps_core::sealed_request::NodeSealing::NoKey);
        let mut config = create_config();
        config.env_vars = secret_env();
        let error = provider.create(config).await.unwrap_err().to_string();
        assert!(error.contains("no encryption key"), "{error}");

        let error = provider
            .run_exec(
                &remote_handle(),
                vec!["env".to_string()],
                secret_env(),
                None,
                false,
            )
            .await
            .err()
            .expect("the exec must be refused")
            .to_string();
        assert!(error.contains("no encryption key"), "{error}");
    }

    const SANDBOX_SECRET: &str = "sandbox-secret-only-the-node-may-read";

    /// Assert the recorded request is sealed for `path`, hides the secret, and
    /// holds `expected` once opened.
    async fn assert_sealed_for(seen: &RecordedRequest, private: &str, path: &str, expected: &str) {
        use temps_core::sealed_request::{open_request, SEALED_REQUEST_CONTENT_TYPE};
        let (content_type, body) = seen.lock().await.take().unwrap();
        assert_eq!(content_type, SEALED_REQUEST_CONTENT_TYPE, "{path}");
        assert!(
            !String::from_utf8_lossy(&body).contains(SANDBOX_SECRET),
            "{path}: the secret is readable on the wire"
        );
        let opened = String::from_utf8(open_request(private, path, &body).unwrap()).unwrap();
        assert!(opened.contains(expected), "{path}: {opened}");
    }

    #[tokio::test]
    async fn a_credential_in_a_sandbox_command_crosses_the_wire_encrypted() {
        use temps_core::sealed_request::NodeSealing;
        let (private, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let command = || vec!["login".to_string(), SANDBOX_SECRET.to_string()];

        let (url, seen) = recording_agent(500).await;
        let _ = provider_at(&url)
            .with_sealing(NodeSealing::Key(public.clone()))
            .run_exec(&remote_handle(), command(), HashMap::new(), None, false)
            .await;
        assert_sealed_for(&seen, &private, "/agent/sandboxes/exec", SANDBOX_SECRET).await;

        let (url, seen) = recording_agent(500).await;
        let _ = provider_at(&url)
            .with_sealing(NodeSealing::Key(public))
            .exec_streamed(&remote_handle(), command(), HashMap::new(), None)
            .await;
        assert_sealed_for(
            &seen,
            &private,
            "/agent/sandboxes/exec-stream",
            SANDBOX_SECRET,
        )
        .await;
    }

    #[tokio::test]
    async fn a_secret_file_written_into_a_sandbox_crosses_the_wire_encrypted() {
        use base64::Engine;
        use temps_core::sealed_request::NodeSealing;
        let (private, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let (url, seen) = recording_agent(500).await;

        let _ = provider_at(&url)
            .with_sealing(NodeSealing::Key(public))
            .write_file(
                &remote_handle(),
                "/home/temps/.auth.json",
                SANDBOX_SECRET.as_bytes(),
                0o600,
            )
            .await;

        // Base64 in the body, so a raw search of the opened body would not find it.
        let encoded = base64::engine::general_purpose::STANDARD.encode(SANDBOX_SECRET);
        assert_sealed_for(&seen, &private, "/agent/sandboxes/write-file", &encoded).await;
    }

    #[tokio::test]
    async fn a_directory_of_resolved_secrets_crosses_the_wire_encrypted() {
        use temps_core::sealed_request::NodeSealing;
        let (private, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let (url, seen) = recording_agent(500).await;
        let staging = tempfile::tempdir().unwrap();
        std::fs::write(staging.path().join("settings.json"), SANDBOX_SECRET).unwrap();

        let _ = provider_at(&url)
            .with_sealing(NodeSealing::Key(public))
            .write_directory(&remote_handle(), staging.path(), "/home/temps/.claude")
            .await;

        assert_sealed_for(
            &seen,
            &private,
            "/agent/sandboxes/write-directory",
            "/home/temps/.claude",
        )
        .await;
    }

    #[tokio::test]
    async fn sandbox_files_are_not_sent_to_a_node_that_cannot_receive_them_sealed() {
        use temps_core::sealed_request::NodeSealing;
        let staging = tempfile::tempdir().unwrap();
        for (sealing, expected) in [
            (NodeSealing::NoKey, "no encryption key"),
            (NodeSealing::PlainHttp, "plain http://"),
        ] {
            let provider = provider_at("http://127.0.0.1:9").with_sealing(sealing);
            let error = provider
                .write_file(&remote_handle(), "/x", SANDBOX_SECRET.as_bytes(), 0o600)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
            let error = provider
                .write_directory(&remote_handle(), staging.path(), "/x")
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn a_sandbox_created_without_values_stays_plain() {
        let (url, seen) = recording_agent(500).await;
        let _ = provider_at(&url).create(create_config()).await;
        let (content_type, _) = seen.lock().await.take().unwrap();
        assert_eq!(content_type, "application/json");
    }

    #[tokio::test]
    async fn an_older_agent_gets_an_upgrade_message_for_a_sandbox() {
        use temps_core::sealed_request::NodeSealing;
        let (_, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let (url, _) = recording_agent(415).await;
        let mut config = create_config();
        config.env_vars = secret_env();
        let error = provider_at(&url)
            .with_sealing(NodeSealing::Key(public))
            .create(config)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("too old"), "{error}");
    }
    fn access_delivery() -> crate::service_access::ServiceAccessCommand {
        use temps_service_access_runtime::{PolicyEnvelope, SessionDelivery, WorkerAuthority};
        crate::service_access::ServiceAccessCommand::Apply {
            expected: crate::service_access::ServiceAccessTarget {
                incarnation: "test-incarnation".into(),
                container_id: remote_handle().sandbox_id,
            },
            delivery: Box::new(SessionDelivery {
                github_git: false,
                authority: WorkerAuthority {
                    boot_id: uuid::Uuid::new_v4(),
                    node_id: uuid::Uuid::new_v4(),
                    snapshot_verify_key: [1; 32],
                },
                policy: PolicyEnvelope {
                    body: "sealed-policy".into(),
                    signature: "signature".into(),
                    key_id: "key".into(),
                },
                session: SANDBOX_SECRET.into(),
                version: 1,
            }),
        }
    }
    #[tokio::test]
    async fn service_access_delivery_is_sealed_and_never_falls_back_to_plaintext() {
        use temps_core::sealed_request::NodeSealing;
        let (private, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let (url, seen) = recording_agent(500).await;
        let _ = provider_at(&url)
            .with_sealing(NodeSealing::Key(public))
            .service_access(&remote_handle(), access_delivery())
            .await;
        assert_sealed_for(
            &seen,
            &private,
            "/agent/sandboxes/service-access",
            SANDBOX_SECRET,
        )
        .await;
        for (sealing, expected) in [
            (NodeSealing::NoKey, "no encryption key"),
            (NodeSealing::PlainHttp, "plain http://"),
        ] {
            let error = provider_at("http://127.0.0.1:9")
                .with_sealing(sealing)
                .service_access(&remote_handle(), access_delivery())
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains(SANDBOX_SECRET));
        }
    }
}
