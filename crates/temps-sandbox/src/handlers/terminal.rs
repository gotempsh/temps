// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Interactive terminal for a sandbox: `GET /v1/sandboxes/{id}/terminal`.
//!
//! Bridges a browser/CLI WebSocket to the in-sandbox `temps-pty-agent`
//! (ADR-008). The agent owns the PTY and keeps it alive with zero
//! subscribers, so dropping this connection does **not** kill whatever is
//! running in the tab — closing your laptop mid-`claude` and reattaching
//! later resumes the same session, with a replay of recent scrollback.
//!
//! # Protocol on the wire
//!
//! Deliberately the same shape `temps-deployments`' container terminal
//! already speaks, so one xterm.js client works against both:
//!
//! - **Binary frames** — raw PTY bytes, both directions.
//! - **Text frames (client → server)** — JSON control:
//!   `{"type":"resize","cols":N,"rows":N}`
//! - **Text frames (server → client)** — JSON events:
//!   `{"type":"ready","tab_id":"…","existed":bool}` once the tab is open,
//!   `{"type":"exit","code":N}` when the program exits,
//!   `{"type":"error","message":"…"}` for anything that went wrong.
//!
//! The agent's own framed protocol is terminated here rather than passed
//! through, so clients don't need to implement it.
//!
//! # Why the heartbeat exists
//!
//! The expiration sweeper suspends a sandbox that has been idle for
//! `timeout_secs`, and "activity" is otherwise only recorded by exec and
//! filesystem calls. Someone sitting in a terminal talking to an AI CLI
//! makes neither — so without the periodic `touch` below, the sweeper would
//! stop the container out from under a live session, killing the agent and
//! every PTY with it (`/run/temps-pty` is tmpfs). An attached terminal is
//! activity; this is what makes that true.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, State,
    },
    http::StatusCode,
    response::IntoResponse,
};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use temps_auth::{permissions::Permission, RequireAuth};
use temps_core::problemdetails::{self, Problem};
use temps_core::websocket_origin::validate_websocket_origin;
use temps_pty_agent::protocol as pty;
use tokio::io::AsyncWriteExt;
use tokio_util::codec::FramedRead;
use tokio_util::io::StreamReader;
use utoipa::ToSchema;

use super::sandboxes::sandbox_permission_guard;
use super::terminal_session_env as session_env;
use super::SandboxAppState;

/// How often an attached terminal reports activity. Comfortably inside the
/// 60s minimum `timeout_secs` so even the shortest-lived sandbox can't be
/// swept while someone is typing in it.
const ACTIVITY_HEARTBEAT: Duration = Duration::from_secs(20);

/// Scrollback replayed on attach. Matches the agent's default ring size —
/// asking for more just gets clamped agent-side.
const REPLAY_BYTES: u32 = 64 * 1024;

/// Concurrent terminal attachments allowed across the whole process.
///
/// Every attach holds a `docker exec` and a bollard connection for the life
/// of the session, and writes an activity row every [`ACTIVITY_HEARTBEAT`].
/// Unbounded, that is a self-service denial of service from any account with
/// `sandboxes:write` on the 3 vCPU / 4 GB reference host. A global cap is
/// crude but bounds the daemon pressure; callers past it get a 429 telling
/// them to close a session rather than a hang.
const MAX_CONCURRENT_TERMINALS: usize = 32;

/// Permits for [`MAX_CONCURRENT_TERMINALS`]. A process-wide static rather
/// than state on `SandboxAppState` so the bound holds even if a future
/// refactor builds more than one router.
static TERMINAL_SLOTS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_CONCURRENT_TERMINALS);

/// Concurrent terminals a *single* account may hold.
///
/// [`MAX_CONCURRENT_TERMINALS`] alone bounds the host, but it is global: one
/// account opening 32 sessions locks every other user out of the feature with
/// a 429. Nobody drives more than a handful of terminals by hand, so a small
/// per-user sub-cap turns an instance-wide denial of service into a limit the
/// offending account hits by itself.
const MAX_TERMINALS_PER_USER: usize = 4;

/// Live attachment count per user id, guarding [`MAX_TERMINALS_PER_USER`].
/// A plain `Mutex` is fine here: it is taken twice per *session*, never on a
/// data path.
static TERMINALS_PER_USER: std::sync::Mutex<Option<HashMap<i32, usize>>> =
    std::sync::Mutex::new(None);

/// RAII counter for [`TERMINALS_PER_USER`]. Decrements on drop, so every exit
/// path — clean close, error, panic in the session future — returns the slot.
struct UserSlot(i32);

impl UserSlot {
    /// Returns `None` when this user is already at their cap.
    fn acquire(user_id: i32) -> Option<Self> {
        // A poisoned `HashMap<i32, usize>` is not logically corrupt — the
        // critical section is one entry update — so recover rather than turn
        // every future attach into a permanent instance-wide 429 that blames
        // the user's own session count.
        let mut guard = TERMINALS_PER_USER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let counts = guard.get_or_insert_with(HashMap::new);
        let entry = counts.entry(user_id).or_insert(0);
        if *entry >= MAX_TERMINALS_PER_USER {
            return None;
        }
        *entry += 1;
        Some(UserSlot(user_id))
    }
}

impl Drop for UserSlot {
    fn drop(&mut self) {
        // Recover from poisoning here too: bailing out would leak the slot
        // permanently, which is the one outcome worse than a poisoned map.
        let mut guard = TERMINALS_PER_USER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(counts) = guard.as_mut() {
            if let Some(entry) = counts.get_mut(&self.0) {
                *entry = entry.saturating_sub(1);
                // Don't let the map grow one entry per user id forever.
                if *entry == 0 {
                    counts.remove(&self.0);
                }
            }
        }
    }
}

/// Largest WebSocket message accepted from a terminal client.
///
/// A terminal client sends keystrokes and small JSON control frames; 64 KiB is
/// already generous for a paste. axum's default is 64 MiB, which times
/// [`MAX_CONCURRENT_TERMINALS`] is ~2 GiB of attacker-controlled buffering on
/// the 3 vCPU / 4 GB reference host — and the agent-side
/// `MAX_FRAME_BYTES` check only runs *after* the whole message is buffered,
/// so it does not bound this.
const MAX_WS_MESSAGE_BYTES: usize = 64 * 1024;

/// How long a session may sit with no traffic from the client before we close
/// it, and how many unanswered pings that allows.
///
/// Without this a half-open connection (closed laptop, NAT drop, dead Wi-Fi)
/// leaves the heartbeat as the only firing branch, so the session keeps
/// calling `touch` forever: the sandbox is never swept, the `docker exec`
/// stays open, and a global slot is never returned. A live terminal answers
/// pings; a dead one does not.
const MISSED_PONGS_BEFORE_CLOSE: u32 = 3;

/// How long a single write to the agent may block before the session gives up.
///
/// Writes happen in a `select!` handler body, which tokio does not cancel, so
/// an agent that has stopped draining its socket blocks every other branch
/// with it. Bounding the write is what keeps the session ceiling and the ping
/// timeout meaningful.
const AGENT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest `attach_pty` may take before the request is answered with a 504.
///
/// Attaching can include first-use work inside the guest (installing and
/// starting the terminal agent), and a guest that has stopped answering would
/// otherwise hold this request — and its concurrent-terminal slot — open for
/// as long as the client cares to wait. The providers bound their own steps
/// (bootstrap 60 s plus relay start 20 s on microsandbox); this is the
/// backstop above them, so it is deliberately a little larger.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(100);

/// Hard ceiling on a single attachment.
///
/// Authorization is evaluated once, at upgrade, and never revalidated — so a
/// logout, an account deactivation, a password change with
/// `revoke_other_sessions`, or a deleted API key leave this shell working.
/// (The container-exec terminal checks its caller again while it is open, with
/// `temps_auth::refresh_caller`.) Bounding the session bounds that window: the
/// client reconnects transparently and is re-authorized when it does.
const MAX_SESSION_DURATION: Duration = Duration::from_secs(12 * 60 * 60);

/// Longest accepted `tab` identifier, and the character set.
///
/// The agent keys tabs by this string and allocates a PTY plus a 64 KiB
/// scrollback ring per distinct value, so an unbounded one is a memory lever
/// inside the container. It is also interpolated into operator logs, where a
/// newline would forge log lines.
fn validate_tab(tab: &str) -> Result<(), Problem> {
    let ok = !tab.is_empty()
        && tab.len() <= 64
        && tab
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        return Ok(());
    }
    Err(problemdetails::new(StatusCode::BAD_REQUEST)
        .with_title("Invalid Tab Name")
        .with_detail(
            "tab must be 1-64 characters of ASCII letters, digits, '-' or '_'".to_string(),
        ))
}

/// Query parameters for the terminal upgrade.
#[derive(Debug, Deserialize, ToSchema)]
pub struct TerminalParams {
    /// Which tab to attach to. Re-using a tab id reattaches to the running
    /// program instead of starting a second one — that is how a `claude`
    /// session survives a disconnect. Defaults to `"main"`.
    #[serde(default)]
    pub tab: Option<String>,
    /// Program to run when the tab is created. Ignored when the tab already
    /// exists. Defaults to an interactive login shell.
    #[serde(default)]
    pub cmd: Option<String>,
    /// Initial terminal width in columns. Defaults to 80.
    #[serde(default)]
    pub cols: Option<u16>,
    /// Initial terminal height in rows. Defaults to 24.
    #[serde(default)]
    pub rows: Option<u16>,
    /// When true, the server waits for one text frame
    /// `{"type":"env","vars":{"NAME":"value",…}}` before opening the tab, and
    /// hands those variables to the program the tab starts (a coding agent's
    /// credential, say). They are never logged or stored, and are ignored
    /// when the tab already exists. Defaults to false.
    #[serde(default)]
    pub session_env: Option<bool>,
}

/// Client → server control message on a text frame.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ClientControl {
    Resize { cols: u16, rows: u16 },
}

/// Server → client event on a text frame.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ServerEvent<'a> {
    Ready {
        tab_id: &'a str,
        existed: bool,
    },
    Exit {
        code: Option<i32>,
        signal: Option<i32>,
    },
    Error {
        message: String,
    },
}

/// Command for the default terminal tab: a login `bash` when the guest has
/// one, a login `sh` otherwise.
///
/// Login so `~/.bashrc` / `/etc/profile` run and the AI CLIs are on PATH; the
/// image seeds PATH there precisely because non-login shells miss them.
///
/// The fallback matters for the microVM backends, whose default image is
/// `alpine:3.20` — no `bash` at all, so a hardcoded `/bin/bash -l` made the
/// tab exit with "not found" the moment it opened. `command -v` is a shell
/// builtin (available in busybox `ash` and `dash` alike), so the probe costs
/// no extra process and never depends on `which` being installed.
fn default_shell_cmd() -> String {
    "if command -v bash >/dev/null 2>&1; then exec bash -l; else exec sh -l; fi".to_string()
}

/// Backend-specific remedy appended to a failed terminal attach.
///
/// The Docker backend's PTY agent ships *inside* the sandbox image, so a
/// failure there points at the image. The microVM backends inject the agent
/// from a binary staged on the host by their setup command, so the same
/// hint would send the user hunting for an image problem that does not exist.
fn terminal_unavailable_hint(backend: temps_sandbox_providers::SandboxBackend) -> &'static str {
    use temps_sandbox_providers::SandboxBackend;
    match backend {
        SandboxBackend::Docker => {
            "Interactive terminals need the temps PTY agent, which ships in the \
             default sandbox image."
        }
        SandboxBackend::Firecracker => {
            "Firecracker terminals need the guest PTY agent staged on the host \
             (`temps firecracker setup --pty-agent-bin <path>`); sandboxes created \
             before it was staged must be recreated."
        }
        SandboxBackend::Microsandbox => {
            "microsandbox terminals need the guest PTY agent staged on the host \
             (`temps microsandbox setup --pty-agent-bin <path>`) and a guest with `/bin/sh`."
        }
        SandboxBackend::Local => {
            "Interactive terminals are not supported by the local sandbox backend."
        }
    }
}

/// Where a Docker sandbox's original environment can be read from inside
/// it: the container's PID 1, started by Docker with exactly the
/// environment Temps gave the container.
const CONTAINER_ENVIRON: &str = "/proc/1/environ";

/// Variables the shell keeps as the terminal agent set them (`TERM`,
/// `PATH`, `HOME`) or maintains itself, never taken from PID 1.
const KEEP_SHELL_VARS: &str = "TERM|PATH|HOME|PWD|OLDPWD|SHLVL|_";

/// Wrap the requested program so the PTY is in a sane line discipline before
/// it starts.
///
/// The in-sandbox agent used to call `cfmakeraw()` when creating the PTY,
/// which clears `ECHO`. Bash's readline assumes something else is echoing, so
/// the user typed completely blind: commands ran, output appeared, keystrokes
/// were invisible.
///
/// That is fixed in the agent, **but the agent binary is compiled into the
/// sandbox image**. Every sandbox built from an image that predates the fix
/// carries the old behaviour, and rebuilding the image is an operator action
/// the person trying to use a terminal should not have to perform first. So
/// the host normalises the terminal itself, which costs one `stty` per tab and
/// works on every image.
///
/// `stty sane` is safe in front of anything: full-screen programs (claude,
/// vim) set their own termios on startup regardless, and starting them from a
/// sane state is what a normal terminal would give them anyway. Failures are
/// swallowed — a sandbox image without `stty` should still get a shell.
///
/// Once no supported image ships the old agent this wrapper can go; until
/// then, removing it silently reintroduces a shell you cannot type into.
///
/// # Why the command is nested rather than spliced
///
/// The obvious form — `stty sane; exec {cmd}` — splices at *statement* level,
/// so any shell operator inside `cmd` binds to the wrapper instead of to the
/// user's program. `--cmd "cd /app && npm start"` became
/// `exec cd /app && npm start`: `exec cd` fails (`cd` is a builtin, not a
/// program), and `npm start` never ran. Nesting in an inner `sh -c` hands the
/// original string to a shell verbatim, so it parses exactly as the caller
/// wrote it.
///
/// # The container's environment
///
/// With `environ` (a Docker sandbox), the shell first exports the
/// container's environment read from it.
///
/// The PTY agent inside sandbox images built before it learned to pass on
/// its own environment starts every shell with only `TERM`, `PATH` and
/// `HOME`. That drops `HTTP(S)_PROXY`/`NO_PROXY` (and their lowercase
/// forms): on a managed sandbox network the only way out is that proxy, so
/// `curl`, `git` and package managers fail with "could not resolve host",
/// and the variables the sandbox owner set are lost too. The agent ships in
/// the image, so the server cannot rely on it; it brings the environment in
/// itself. With a current agent the values are already there and the
/// import changes nothing.
fn wrap_shell(cmd: &str, environ: Option<&str>) -> String {
    let quoted = cmd.replace('\'', r"'\''");
    let import = match environ {
        // Entries in `environ` end with NUL and a value may hold newlines
        // (a PEM certificate), which a shell line cannot. Each entry is read
        // twice, one line per entry: with its newlines as \001 (fd 3) and as
        // \002 (fd 4). A value with no literal \001 is decoded from the
        // first, one with a literal \001 but no \002 from the second, so
        // every value arrives exactly as it was; one holding both is left
        // out rather than imported changed. The trailing `x` keeps a value's
        // own trailing newline through the command substitution.
        Some(path) => format!(
            "if [ -r {path} ]; then __temps_import_soh=$(printf '\\001'); \
             __temps_import_stx=$(printf '\\002'); \
             while IFS= read -r __temps_import_kv <&3 && IFS= read -r __temps_import_kvs <&4; do \
             case \"${{__temps_import_kv%%=*}}\" in \
             {KEEP_SHELL_VARS}|__temps_import_*|\"\"|[0-9]*|*[!A-Za-z0-9_]*) continue ;; esac; \
             eval \"__temps_import_set=\\${{${{__temps_import_kv%%=*}}+x}}\"; \
             [ -n \"$__temps_import_set\" ] && continue; \
             case \"$__temps_import_kvs\" in \
             *\"$__temps_import_soh\"*) \
             case \"$__temps_import_kv\" in *\"$__temps_import_stx\"*) continue ;; esac; \
             __temps_import_kv=$(printf '%sx' \"$__temps_import_kvs\" | tr '\\002' '\\n'); \
             __temps_import_kv=${{__temps_import_kv%x}} ;; \
             *) case \"$__temps_import_kv\" in *\"$__temps_import_soh\"*) \
             __temps_import_kv=$(printf '%sx' \"$__temps_import_kv\" | tr '\\001' '\\n'); \
             __temps_import_kv=${{__temps_import_kv%x}} ;; esac ;; esac; \
             export \"$__temps_import_kv\" 2>/dev/null; \
             done 3<<TEMPS_ENVIRON 4<<TEMPS_ENVIRON_STX\n$(tr '\\n\\000' '\\001\\n' < {path})\nTEMPS_ENVIRON\n\
             $(tr '\\n\\000' '\\002\\n' < {path})\nTEMPS_ENVIRON_STX\n\
             unset __temps_import_kv __temps_import_kvs __temps_import_soh __temps_import_stx \
             __temps_import_set; fi; "
        ),
        None => String::new(),
    };
    format!("{import}stty sane 2>/dev/null; exec /bin/sh -c '{quoted}'")
}

/// Attach an interactive terminal to a sandbox.
#[utoipa::path(
    tag = "Sandboxes",
    get,
    path = "/v1/sandboxes/{id}/terminal",
    params(
        ("id" = String, Path, description = "Sandbox public ID"),
        ("tab" = Option<String>, Query, description = "Tab to attach to (default \"main\"); reusing an id reattaches to the running program"),
        ("cmd" = Option<String>, Query, description = "Program to launch when the tab is created (default: login shell)"),
        ("cols" = Option<u16>, Query, description = "Initial columns (default 80)"),
        ("rows" = Option<u16>, Query, description = "Initial rows (default 24)"),
        ("session_env" = Option<bool>, Query, description = "Wait for a first text frame {\"type\":\"env\",\"vars\":{...}} and pass those variables to the program the tab starts (never logged or stored)"),
    ),
    responses(
        (status = 101, description = "WebSocket established; PTY attached"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Sandbox not found"),
        (status = 409, description = "Terminal unavailable: the sandbox is not running, or its backend's guest terminal agent is missing (the problem detail names the fix)"),
        (status = 429, description = "Too many concurrent terminals for this instance or account"),
        (status = 504, description = "The sandbox's guest did not accept a terminal in time"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn terminal(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<SandboxAppState>>,
    Path(id): Path<String>,
    axum::extract::Query(params): axum::extract::Query<TerminalParams>,
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, Problem> {
    validate_websocket_origin(&headers)?;
    // This endpoint launches a PTY and forwards `?cmd=` to the agent, which
    // spawns it via `/bin/sh -c` — it is arbitrary code execution inside the
    // sandbox, exactly like the /exec routes. It must therefore require
    // `SandboxesExec`, not the lifecycle/file-write `SandboxesWrite` scope,
    // or a token deliberately granted `sandboxes:write` without
    // `sandboxes:exec` gets execution anyway and the split is meaningless.
    sandbox_permission_guard(&auth, Permission::SandboxesExec, Permission::ProjectsWrite)?;

    let tab = params.tab.clone().unwrap_or_else(|| "main".to_string());
    validate_tab(&tab)?;

    // Take a slot before doing any work. Held for the whole session by moving
    // the permit into the upgrade closure; dropped when the session ends.
    let permit = TERMINAL_SLOTS.try_acquire().map_err(|_| {
        problemdetails::new(StatusCode::TOO_MANY_REQUESTS)
            .with_title("Too Many Terminals")
            .with_detail(format!(
                "This instance already has {} terminal sessions open. \
                 Close one and retry.",
                MAX_CONCURRENT_TERMINALS
            ))
    })?;

    // Per-user sub-cap, so one account cannot take every global slot and lock
    // the whole instance out of the feature.
    let user_slot = UserSlot::acquire(auth.user_id()).ok_or_else(|| {
        problemdetails::new(StatusCode::TOO_MANY_REQUESTS)
            .with_title("Too Many Terminals")
            .with_detail(format!(
                "You already have {} terminal sessions open. \
                 Close one and retry.",
                MAX_TERMINALS_PER_USER
            ))
    })?;

    // Resolve *before* the upgrade so ownership failures, a missing sandbox,
    // or a stopped ephemeral one surface as a real HTTP status instead of a
    // WebSocket that opens and immediately dies. This also wakes a suspended
    // workspace (ADR-036), which is exactly what should happen when someone
    // opens a terminal on it.
    let caller = crate::handlers::sandboxes::sandbox_caller(&auth);
    let (row, internal_id) = state
        .sandbox_service
        .resolve_for(
            &id,
            caller,
            crate::services::sandbox_service::SandboxAction::Exec,
        )
        .await?;

    // A VM that is down surfaces as a 409 naming the sandbox, its backend and
    // how to bring it back, not as a 404 for an id that is still listed.
    let handle = state
        .sandbox_service
        .live_handle(&row)
        .await
        .map_err(Problem::from)?;

    // A session that brings its own variables sends credentials through this
    // channel, so on a worker node its input is encrypted to that node, or
    // the attach is refused here, before the client sends them.
    let await_session_env = params.session_env.unwrap_or(false);
    let provider = state.sandbox_service.registry().provider();
    let attachment = bounded_attach(
        &id,
        ATTACH_TIMEOUT,
        attach_for_session(provider, &handle, await_session_env),
    )
    .await?
    .map_err(|e| attach_failure_problem(&id, handle.backend, e))?;

    let service = state.sandbox_service.clone();
    let timeout_secs = row.timeout_secs;
    // A Docker sandbox's shell gets the container's environment even from
    // an image whose terminal agent predates passing it on (see
    // `wrap_shell`). A microVM's PID 1 is its guest init, not the sandbox's
    // entrypoint, so nothing is imported there.
    let environ = (handle.backend == temps_sandbox_providers::SandboxBackend::Docker)
        .then_some(CONTAINER_ENVIRON);
    let cmd = wrap_shell(&params.cmd.unwrap_or_else(default_shell_cmd), environ);
    let cols = params.cols.unwrap_or(80);
    let rows = params.rows.unwrap_or(24);
    // Take the working directory from the provider handle, not the DB row.
    // The handle is what the backend actually created; rows written before
    // the work_dir fix carry a "/workspace" that does not exist in the
    // image, and spawning a shell there fails with a bare
    // "spawn_failed: No such file or directory".
    let work_dir = handle.work_dir.to_string_lossy().to_string();

    Ok(ws
        .max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            // Held for the session's lifetime; released when this future ends,
            // however it ends.
            let _permit = permit;
            let _user_slot = user_slot;
            let session = TerminalSession {
                socket,
                attachment,
                service,
                caller,
                sandbox_id: id,
                internal_id,
                timeout_secs,
                tab,
                cmd,
                cols,
                rows,
                work_dir,
                await_session_env,
            };
            session.run().await;
        }))
}

struct TerminalSession {
    socket: WebSocket,
    attachment: temps_sandbox_providers::PtyAttachment,
    service: Arc<crate::services::sandbox_service::SandboxService>,
    caller: crate::services::sandbox_service::SandboxCaller,
    sandbox_id: String,
    internal_id: i32,
    timeout_secs: i32,
    tab: String,
    cmd: String,
    cols: u16,
    rows: u16,
    work_dir: String,
    await_session_env: bool,
}

impl TerminalSession {
    async fn run(self) {
        let TerminalSession {
            socket,
            attachment,
            service,
            caller,
            sandbox_id,
            internal_id,
            timeout_secs,
            tab,
            cmd,
            cols,
            rows,
            work_dir,
            await_session_env,
        } = self;

        let (mut ws_tx, mut ws_rx) = socket.split();
        let mut agent_in = attachment.input;

        // Map the provider's typed errors into io::Error so the frame reader
        // can consume the stream. The message is preserved — it's what the
        // user sees if the relay dies.
        let agent_bytes = attachment
            .output
            .map(|chunk| chunk.map_err(|e| std::io::Error::other(e.to_string())));
        // `FramedRead` + `FrameCodec`, never `read_frame`: this stream is
        // multiplexed in the `select!` below against client input and the
        // activity heartbeat, so the read is cancelled constantly. The codec
        // buffers across polls; `read_frame`'s `read_exact` pair would drop
        // whatever it had already consumed and desynchronise the stream on
        // the first keystroke that landed mid-frame.
        let mut agent_out = FramedRead::new(StreamReader::new(agent_bytes), pty::FrameCodec);

        // Variables for the program this tab starts, sent by the client as
        // its first frame. Validated before the tab opens so a bad frame
        // never starts an agent without its credential. Values are never
        // logged; only how many arrived.
        let env = if await_session_env {
            match session_env::receive_session_env(&mut ws_rx, session_env::SESSION_ENV_TIMEOUT)
                .await
            {
                Ok(vars) => {
                    tracing::debug!(
                        "Terminal on sandbox {} tab '{}' received {} session variable(s)",
                        sandbox_id,
                        tab,
                        vars.len()
                    );
                    (!vars.is_empty()).then(|| session_env::session_shell_env(vars))
                }
                Err(e) => {
                    send_error(&mut ws_tx, e.to_string()).await;
                    let _ = agent_in.shutdown().await;
                    let _ = ws_tx.close().await;
                    return;
                }
            }
        } else {
            None
        };

        // OPEN the tab. Reattaches when it already exists, which is what
        // makes a long-running CLI survive disconnection.
        let open = pty::OpenRequest {
            tab_id: tab.clone(),
            kind: "shell".to_string(),
            cmd,
            cols,
            rows,
            replay_bytes: REPLAY_BYTES,
            label: Some(tab.clone()),
            cwd: Some(work_dir),
            env,
        };
        if let Err(e) = pty::write_json_frame(&mut agent_in, pty::OP_OPEN, &open).await {
            send_error(&mut ws_tx, format!("failed to open terminal tab: {}", e)).await;
            return;
        }

        tracing::info!(
            "Terminal attached to sandbox {} (internal {}), tab '{}'",
            sandbox_id,
            internal_id,
            tab
        );

        let mut heartbeat = tokio::time::interval(ACTIVITY_HEARTBEAT);
        // The first tick fires immediately: attaching is itself activity, and
        // it means a sandbox seconds from expiry is rescued on connect.
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        // Liveness. `touch` on a tick keeps the sweeper off a sandbox someone
        // is using — but only a *live* client should get that. Each tick pings
        // and counts; any frame from the client (including the pong) clears
        // the count. After MISSED_PONGS_BEFORE_CLOSE unanswered pings we treat
        // the peer as gone, stop touching, and let the sandbox suspend
        // normally. Without this a half-open socket pins the container
        // forever, which is exactly the idle timeout this PR set out to fix.
        let mut unanswered_pings: u32 = 0;
        let deadline = tokio::time::sleep(MAX_SESSION_DURATION);
        tokio::pin!(deadline);
        // A project member's terminal on a workspace shared with them closes
        // when their grant no longer lets them run commands there.
        let access_ended = service.access_ended(
            &sandbox_id,
            caller,
            crate::services::sandbox_service::SandboxAction::Exec,
            crate::handlers::shared_streams::SHARED_STREAM_RECHECK,
        );
        tokio::pin!(access_ended);

        loop {
            tokio::select! {
                // Bounded session: the client reconnects and is re-authorized.
                _ = &mut deadline => {
                    send_error(
                        &mut ws_tx,
                        "terminal session reached its maximum duration; reconnect to continue"
                            .to_string(),
                    )
                    .await;
                    break;
                }

                _ = &mut access_ended => {
                    send_error(
                        &mut ws_tx,
                        "your access to this workspace ended; the terminal was detached"
                            .to_string(),
                    )
                    .await;
                    break;
                }

                // Keep the sweeper honest while someone is attached.
                _ = heartbeat.tick() => {
                    if unanswered_pings >= MISSED_PONGS_BEFORE_CLOSE {
                        tracing::debug!(
                            "Terminal on sandbox {} tab '{}' stopped answering pings; closing",
                            sandbox_id,
                            tab
                        );
                        break;
                    }
                    service.touch(internal_id, timeout_secs).await;
                    // A closed receive window must not wedge the whole select!
                    // loop (no more heartbeats, no more reads). Time it out
                    // and drop the session instead.
                    match tokio::time::timeout(
                        ACTIVITY_HEARTBEAT,
                        ws_tx.send(Message::Ping(Vec::new().into())),
                    )
                    .await
                    {
                        Ok(Ok(())) => unanswered_pings += 1,
                        _ => break,
                    }
                }

                // Agent → client. Cancellation-safe: see the codec above.
                frame = agent_out.next() => {
                    match frame {
                        Some(Ok((op, payload))) => {
                            if !forward_agent_frame(&mut ws_tx, op, payload).await {
                                break;
                            }
                        }
                        // Clean EOF: the relay exited (container stopped, or
                        // the agent went away). Nothing more to read.
                        None => break,
                        Some(Err(e)) => {
                            send_error(&mut ws_tx, format!("terminal stream failed: {}", e)).await;
                            break;
                        }
                    }
                }

                // Client → agent.
                msg = ws_rx.next() => {
                    // Anything at all from the peer proves it is alive.
                    unanswered_pings = 0;
                    match msg {
                        Some(Ok(Message::Binary(data))) => {
                            // Bounded: this write is in a handler body, which
                            // `select!` does not cancel, so an agent that has
                            // stopped draining its socket would otherwise wedge
                            // the whole loop — the deadline and heartbeat
                            // branches stop being polled, defeating both
                            // MAX_SESSION_DURATION and the ping timeout while
                            // still holding a global permit and a docker exec.
                            // A tab whose program never reads stdin (say
                            // `?cmd=sleep 3600`) fills the PTY buffer and does
                            // exactly that.
                            match tokio::time::timeout(
                                AGENT_WRITE_TIMEOUT,
                                pty::write_frame(&mut agent_in, pty::OP_INPUT, &data),
                            )
                            .await
                            {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => {
                                    send_error(
                                        &mut ws_tx,
                                        format!("could not forward input: {}", e),
                                    )
                                    .await;
                                    break;
                                }
                                Err(_) => {
                                    send_error(
                                        &mut ws_tx,
                                        "the program in this tab stopped reading input; \
                                         detaching. Reattach to try again."
                                            .to_string(),
                                    )
                                    .await;
                                    break;
                                }
                            }
                        }
                        Some(Ok(Message::Text(text))) => {
                            if !handle_client_control(&mut agent_in, &text).await {
                                break;
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                        Some(Err(e)) => {
                            // Where an oversized paste actually lands: the
                            // WebSocket cap (MAX_WS_MESSAGE_BYTES) is enforced
                            // by the *reader*, so the message never reaches the
                            // frame writer's size check. Without this the
                            // terminal simply vanished, which is the behaviour
                            // the message cap was supposed to replace.
                            send_error(
                                &mut ws_tx,
                                format!(
                                    "connection closed: {} (input is limited to {} KiB per message)",
                                    e,
                                    MAX_WS_MESSAGE_BYTES / 1024
                                ),
                            )
                            .await;
                            break;
                        }
                    }
                }
            }
        }

        // DETACH rather than KILL: the tab and its program stay alive for the
        // next attach. This is the whole point — a dropped connection must
        // not cost the user their session.
        let _ = pty::write_frame(&mut agent_in, pty::OP_DETACH, &[]).await;
        let _ = agent_in.shutdown().await;
        let _ = ws_tx.close().await;

        // One last activity record so a sandbox isn't swept moments after a
        // long session ends.
        service.touch(internal_id, timeout_secs).await;

        tracing::debug!(
            "Terminal detached from sandbox {}, tab '{}'",
            sandbox_id,
            tab
        );
    }
}

/// Translate one agent frame onto the WebSocket. Returns false when the
/// session should end.
async fn forward_agent_frame(
    ws_tx: &mut futures::stream::SplitSink<WebSocket, Message>,
    op: u8,
    payload: Vec<u8>,
) -> bool {
    match op {
        pty::OP_OUTPUT => ws_tx.send(Message::Binary(payload.into())).await.is_ok(),
        pty::OP_OPENED => {
            let opened: Option<pty::OpenedResponse> = serde_json::from_slice(&payload)
                .inspect_err(|e| {
                    // Falling back to a default silently makes a
                    // protocol-version mismatch look like normal
                    // operation. Say which frame failed.
                    tracing::warn!(
                        "terminal: could not decode OPENED frame from the pty agent: {}",
                        e
                    );
                })
                .ok();
            let (tab_id, existed) = opened
                .as_ref()
                .map(|o| (o.tab_id.as_str(), o.existed))
                .unwrap_or(("", false));
            send_event(ws_tx, ServerEvent::Ready { tab_id, existed }).await
        }
        pty::OP_EXIT => {
            let exit: Option<pty::ExitEvent> = serde_json::from_slice(&payload)
                .inspect_err(|e| {
                    // Falling back to a default silently makes a
                    // protocol-version mismatch look like normal
                    // operation. Say which frame failed.
                    tracing::warn!(
                        "terminal: could not decode EXIT frame from the pty agent: {}",
                        e
                    );
                })
                .ok();
            let (code, signal) = exit.map(|e| (e.code, e.signal)).unwrap_or((None, None));
            send_event(ws_tx, ServerEvent::Exit { code, signal }).await;
            // The program is gone; nothing left to relay.
            false
        }
        pty::OP_ERROR => {
            let err: Option<pty::ErrorPayload> = serde_json::from_slice(&payload)
                .inspect_err(|e| {
                    // Falling back to a default silently makes a
                    // protocol-version mismatch look like normal
                    // operation. Say which frame failed.
                    tracing::warn!(
                        "terminal: could not decode ERROR frame from the pty agent: {}",
                        e
                    );
                })
                .ok();
            let message = err
                .map(|e| format!("{}: {}", e.code, e.message))
                .unwrap_or_else(|| "terminal agent reported an error".to_string());
            send_event(ws_tx, ServerEvent::Error { message }).await;
            false
        }
        // TABS/PONG are for clients that enumerate or ping; this endpoint
        // drives a single tab, so they're not interesting. Ignore rather
        // than error — a newer agent may send frames we don't know yet.
        _ => true,
    }
}

/// Apply a client control message. Returns false when the session should end.
async fn handle_client_control(
    agent_in: &mut std::pin::Pin<Box<dyn tokio::io::AsyncWrite + Send>>,
    text: &str,
) -> bool {
    match serde_json::from_str::<ClientControl>(text) {
        Ok(ClientControl::Resize { cols, rows }) => {
            let payload = pty::encode_resize(cols, rows);
            pty::write_frame(agent_in, pty::OP_RESIZE, &payload)
                .await
                .is_ok()
        }
        // An unparsable control message is a client bug, not a reason to
        // drop someone's shell. Ignore it and keep going.
        Err(e) => {
            tracing::debug!("Ignoring unparsable terminal control message: {}", e);
            true
        }
    }
}

async fn send_event(
    ws_tx: &mut futures::stream::SplitSink<WebSocket, Message>,
    event: ServerEvent<'_>,
) -> bool {
    match serde_json::to_string(&event) {
        Ok(text) => ws_tx.send(Message::Text(text.into())).await.is_ok(),
        Err(_) => true,
    }
}

async fn send_error(ws_tx: &mut futures::stream::SplitSink<WebSocket, Message>, message: String) {
    tracing::warn!("Sandbox terminal error: {}", message);
    send_event(ws_tx, ServerEvent::Error { message }).await;
    let _ = ws_tx.close().await;
}

/// The 504 for a guest that did not accept a terminal in time. Shared by the
/// handler's own deadline and by providers that report their own step
/// timeouts, so a stalled guest always looks the same to a client — and is
/// never answered with the 409 "terminal unavailable" setup advice, which
/// would send the operator to fix something that is not broken.
fn attach_timeout_problem(sandbox_id: &str, what: &str) -> Problem {
    problemdetails::new(StatusCode::GATEWAY_TIMEOUT)
        .with_title("Terminal Attach Timed Out")
        .with_detail(format!(
            "Sandbox {} did not accept a terminal: {}. Its guest may be overloaded or \
             unresponsive; retry in a moment, or restart the sandbox if this persists.",
            sandbox_id, what
        ))
}

/// Map a provider's `attach_pty` failure to the response a client should see.
///
/// Four different situations, four different answers:
/// - the sandbox lives on a worker node, where terminals are not available
///   yet (ADR-048): the node-specific 422, not a hunt for an image problem;
/// - the guest stalled past a provider deadline: a 504 to retry or restart;
/// - the provider could not offer a terminal on this sandbox: a 409 whose
///   detail carries the provider's own cause plus where to fix it;
/// - an agent-run, definition or secret error, which a sandbox provider never
///   produces: a 500 with no setup advice, since there is nothing to set up.
///
/// Every `AgentError` variant is named so that a new one has to be placed in
/// one of these groups instead of silently becoming setup advice.
fn attach_failure_problem(
    sandbox_id: &str,
    backend: temps_sandbox_providers::SandboxBackend,
    error: temps_agent_core::error::AgentError,
) -> Problem {
    use temps_agent_core::error::AgentError;

    match error {
        unsupported @ AgentError::SandboxUnsupportedOnNode { .. } => {
            Problem::from(crate::error::from_agent_error(sandbox_id, unsupported))
        }
        // A sandbox addressed to a control plane that runs no workloads
        // (ADR 063): say so, rather than suggesting an image problem.
        no_host @ AgentError::NoLocalSandboxHost { .. } => {
            Problem::from(crate::error::from_agent_error(sandbox_id, no_host))
        }
        // The VM died between the liveness check and the attach: the same
        // problem (type, title, how to recover) the liveness check returns.
        not_running @ AgentError::SandboxNotRunning { .. } => {
            Problem::from(crate::error::from_agent_error(sandbox_id, not_running))
        }
        timeout @ AgentError::SandboxTerminalTimeout { .. } => {
            tracing::warn!(
                sandbox_id = %sandbox_id,
                error = %timeout,
                "terminal attach timed out in the guest"
            );
            attach_timeout_problem(sandbox_id, &timeout.to_string())
        }
        unavailable @ (AgentError::SandboxExecFailed { .. }
        | AgentError::SandboxCreationFailed { .. }
        | AgentError::SandboxNotFound { .. }
        | AgentError::SandboxProviderUnavailable { .. }
        | AgentError::SandboxNodeUnavailable { .. }
        | AgentError::SandboxConflictOnNode { .. }
        | AgentError::SandboxEgressPolicyUnsupported { .. }
        | AgentError::ServiceAccessUnavailable { .. }
        | AgentError::SandboxCpuLimit { .. }
        | AgentError::Validation { .. }
        | AgentError::ImmutableSandboxImageRebuild { .. }
        | AgentError::SnapshotSizeLimitExceeded { .. }
        | AgentError::Io(_)
        | AgentError::Database(_)) => problemdetails::new(StatusCode::CONFLICT)
            .with_title("Terminal Unavailable")
            .with_detail(format!(
                "Could not attach a terminal to sandbox {}: {}. {}",
                sandbox_id,
                unavailable,
                terminal_unavailable_hint(backend)
            )),
        unexpected @ (AgentError::ConfigNotFound { .. }
        | AgentError::AgentNotFound { .. }
        | AgentError::RunNotFound { .. }
        | AgentError::RunCancelled { .. }
        | AgentError::ProjectNotFound { .. }
        | AgentError::InvalidErrorGroup { .. }
        | AgentError::BudgetExceeded { .. }
        | AgentError::CooldownActive { .. }
        | AgentError::AiCliNotInstalled { .. }
        | AgentError::AiCliFailed { .. }
        | AgentError::AiCliReportedError { .. }
        | AgentError::AiCliTimeout { .. }
        | AgentError::AgentModelFailed { .. }
        | AgentError::AgentTimedOut { .. }
        | AgentError::AgentWroteNoReport { .. }
        | AgentError::AgentReportUnfinished { .. }
        | AgentError::GitError { .. }
        | AgentError::EncryptionError { .. }
        | AgentError::StoredValueUnreadable { .. }
        | AgentError::SecretNotFound { .. }
        | AgentError::SkillDefinitionNotFound { .. }
        | AgentError::McpDefinitionNotFound { .. }
        | AgentError::McpConfigFieldNotFound { .. }
        | AgentError::SkillDefinitionAlreadyExists { .. }
        | AgentError::McpDefinitionAlreadyExists { .. }
        | AgentError::DockerSocketWriteRequiresAdmin { .. }) => {
            tracing::error!(
                sandbox_id = %sandbox_id,
                error = %unexpected,
                "sandbox provider returned an error it never produces for a terminal attach"
            );
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Terminal Attach Failed")
                .with_detail(format!(
                    "Could not attach a terminal to sandbox {}: {}",
                    sandbox_id, unexpected
                ))
        }
    }
}

/// Attach the terminal's byte channel: the sealed one when the client is
/// about to send variables through it, the plain one otherwise.
async fn attach_for_session(
    provider: &dyn temps_sandbox_providers::SandboxProvider,
    handle: &temps_sandbox_providers::SandboxHandle,
    await_session_env: bool,
) -> Result<temps_sandbox_providers::PtyAttachment, temps_agent_core::error::AgentError> {
    if await_session_env {
        provider.attach_pty_sealed(handle).await
    } else {
        provider.attach_pty(handle).await
    }
}

/// Run an `attach_pty` future under `deadline`, answering 504 when the guest
/// does not respond in time. The inner result is returned untouched so the
/// caller keeps its backend-specific mapping.
async fn bounded_attach<T>(
    sandbox_id: &str,
    deadline: Duration,
    attach: impl std::future::Future<Output = Result<T, temps_agent_core::error::AgentError>>,
) -> Result<Result<T, temps_agent_core::error::AgentError>, Problem> {
    tokio::time::timeout(deadline, attach).await.map_err(|_| {
        tracing::warn!(
            sandbox_id = %sandbox_id,
            deadline_secs = deadline.as_secs(),
            "terminal attach timed out"
        );
        attach_timeout_problem(
            sandbox_id,
            &format!("no answer within {}s", deadline.as_secs()),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cross-origin page must not be able to open this socket with the
    /// user's cookie (browsers apply no CORS to WebSocket handshakes), so the
    /// Origin check has to run before any lookup or upgrade work.
    #[test]
    fn websocket_handlers_validate_origin_before_any_work() {
        let source = include_str!("terminal.rs");
        let name = "terminal";
        let start = source
            .find(&format!("pub async fn {name}("))
            .unwrap_or_else(|| panic!("{name} handler not found in source"));
        let body_start = start + source[start..].find(") -> ").unwrap_or(0);
        let body = &source[body_start..];
        let check = body
            .find("validate_websocket_origin(&headers)?")
            .unwrap_or_else(|| panic!("{name} must call validate_websocket_origin"));
        let first_await = body.find(".await").unwrap_or(usize::MAX);
        assert!(
            check < first_await,
            "{name} must validate the Origin before its first await"
        );
    }

    #[test]
    fn default_shell_is_a_login_shell() {
        // Non-login shells don't source ~/.bashrc, and that's where the image
        // puts claude/codex/opencode on PATH. Losing the `-l` makes every AI
        // CLI mysteriously "not found" inside the terminal.
        assert!(default_shell_cmd().contains("-l"));
    }

    #[test]
    fn heartbeat_stays_inside_the_shortest_idle_window() {
        // MIN_TIMEOUT_SECS is 60. A heartbeat at or above that would let the
        // sweeper stop a sandbox between two beats of a live session.
        assert!(ACTIVITY_HEARTBEAT.as_secs() < 60);
        // ...and not so chatty that an idle terminal hammers the database.
        assert!(ACTIVITY_HEARTBEAT.as_secs() >= 5);
    }

    #[test]
    fn client_resize_control_parses() {
        let parsed: ClientControl =
            serde_json::from_str(r#"{"type":"resize","cols":120,"rows":40}"#).expect("resize");
        match parsed {
            ClientControl::Resize { cols, rows } => {
                assert_eq!(cols, 120);
                assert_eq!(rows, 40);
            }
        }
    }

    #[test]
    fn server_events_are_tagged_for_xterm_clients() {
        let ready = serde_json::to_string(&ServerEvent::Ready {
            tab_id: "main",
            existed: true,
        })
        .expect("serialize");
        assert!(ready.contains(r#""type":"ready""#), "{}", ready);
        assert!(ready.contains(r#""existed":true"#), "{}", ready);

        let exit = serde_json::to_string(&ServerEvent::Exit {
            code: Some(0),
            signal: None,
        })
        .expect("serialize");
        assert!(exit.contains(r#""type":"exit""#), "{}", exit);
    }

    #[test]
    fn shell_command_is_wrapped_so_the_pty_echoes() {
        // The regression guard for a terminal you cannot type into. Images
        // predating the agent's `cfmakeraw` removal start the PTY with ECHO
        // off; without this wrapper the user types blind on every one of
        // them, and rebuilding the image is not something they can do from
        // inside a shell that does not work.
        let wrapped = wrap_shell(&default_shell_cmd(), None);
        assert!(wrapped.starts_with("stty sane"), "{wrapped}");
        assert!(wrapped.contains("exec bash -l"), "{wrapped}");
        assert!(wrapped.contains("exec sh -l"), "{wrapped}");
        // The default has no single quotes, so wrapping it leaves the inner
        // command in one piece for the nested `sh -c`.
        assert_eq!(wrapped.matches('\'').count(), 2, "{wrapped}");
    }

    /// What the shell sees: `script` from [`wrap_shell`] importing `environ`,
    /// run as an old agent runs it (only TERM, PATH, HOME set).
    fn shell_env_after_import(environ: &[(&str, &str)]) -> String {
        shell_output_after_import(environ, "env", &[])
    }

    /// What `cmd` prints in that shell, started with `inherited` on top of
    /// TERM, PATH and HOME (a newer agent passes the environment on).
    fn shell_output_after_import(
        environ: &[(&str, &str)],
        cmd: &str,
        inherited: &[(&str, &str)],
    ) -> String {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("environ");
        let mut bytes = Vec::new();
        for (key, value) in environ {
            bytes.extend_from_slice(format!("{key}={value}").as_bytes());
            bytes.push(0);
        }
        std::fs::write(&path, bytes).expect("write environ");
        let script = wrap_shell(cmd, Some(path.to_str().expect("utf-8 path")));
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&script)
            .env_clear()
            .env("TERM", "xterm-256color")
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/home/temps")
            .envs(inherited.iter().copied())
            .output()
            .expect("run the wrapped shell");
        assert!(output.status.success(), "{script}: {output:?}");
        String::from_utf8(output.stdout).expect("utf-8")
    }

    /// A value with newlines (a PEM certificate) arrives whole, whether the
    /// shell had nothing or already had the right value from a newer agent,
    /// and its neighbours are untouched. A line inside it that looks like an
    /// assignment is not mistaken for one.
    #[test]
    fn multi_line_values_are_imported_whole() {
        let cert = "-----BEGIN CERTIFICATE-----\nMIIBszCCAVmgAwIBAgIU\nNOT_A_VAR=inside\n-----END CERTIFICATE-----\n";
        let environ = [("BEFORE", "one"), ("CERT", cert), ("AFTER", "two")];
        let cmd =
            "printf '[%s][%s][%s][%s]' \"$BEFORE\" \"$CERT\" \"$AFTER\" \"${NOT_A_VAR-unset}\"";
        let expected = format!("[one][{cert}][two][unset]");
        assert_eq!(shell_output_after_import(&environ, cmd, &[]), expected);
        assert_eq!(
            shell_output_after_import(&environ, cmd, &[("CERT", cert)]),
            expected,
            "an inherited value is not cut to its first line"
        );
    }

    /// A shell from an old terminal agent gets the container's proxy and
    /// owner variables, keeps the agent's TERM, PATH and HOME, and values
    /// with spaces, quotes and `=` survive.
    #[test]
    fn the_shell_imports_the_container_environment() {
        let env = shell_env_after_import(&[
            ("HTTP_PROXY", "http://temps-sandbox-egress-proxy:3128"),
            ("http_proxy", "http://temps-sandbox-egress-proxy:3128"),
            ("https_proxy", "http://temps-sandbox-egress-proxy:3128"),
            ("no_proxy", "localhost,127.0.0.1,::1"),
            ("OWNER_SETTING", "a value with spaces, 'quotes' and = signs"),
            ("PATH", "/minimal"),
            ("HOME", "/"),
            ("TERM", "linux"),
        ]);
        for expected in [
            "http_proxy=http://temps-sandbox-egress-proxy:3128",
            "https_proxy=http://temps-sandbox-egress-proxy:3128",
            "HTTP_PROXY=http://temps-sandbox-egress-proxy:3128",
            "no_proxy=localhost,127.0.0.1,::1",
            "OWNER_SETTING=a value with spaces, 'quotes' and = signs",
            "PATH=/usr/bin:/bin",
            "HOME=/home/temps",
            "TERM=xterm-256color",
        ] {
            assert!(
                env.lines().any(|l| l == expected),
                "missing {expected} in:\n{env}"
            );
        }
    }

    /// The import's own working variables never touch the owner's: a
    /// variable called `kv`, `temps_set` or `temps_soh`, inherited or
    /// imported, reaches the shell as it was.
    #[test]
    fn the_import_leaves_the_owners_variables_alone() {
        let out = shell_output_after_import(
            &[("temps_soh", "imported-soh"), ("OTHER", "x")],
            "printf '[%s][%s][%s]' \"$kv\" \"$temps_set\" \"$temps_soh\"",
            &[("kv", "production"), ("temps_set", "kept")],
        );
        assert_eq!(out, "[production][kept][imported-soh]");
    }

    /// A variable the shell already has (a newer agent passes the
    /// environment on) is left as it is: a value that arrived whole is
    /// never replaced by one decoded from `environ`. One the shell lacks is
    /// still imported.
    #[test]
    fn an_inherited_value_is_never_replaced() {
        let value = "a\u{1}b";
        let out = shell_output_after_import(
            &[("SAMPLE", value), ("MISSING", "imported")],
            "printf '[%s][%s]' \"$SAMPLE\" \"$MISSING\"",
            &[("SAMPLE", value)],
        );
        assert_eq!(out, format!("[{value}][imported]"));
    }

    /// A value's own control bytes survive the import when the shell lacks
    /// it: a literal SOH is never turned into a newline, with or without
    /// real newlines beside it. A value holding both SOH and STX cannot be
    /// told apart from its encodings and is left out, never imported
    /// changed; its neighbours are untouched.
    #[test]
    fn literal_control_bytes_are_imported_exactly() {
        let soh = "a\u{1}b";
        let soh_and_newlines = "line one\n\u{1}tagged\nline three\n";
        let ambiguous = "x\u{1}y\u{2}z\n";
        let out = shell_output_after_import(
            &[
                ("SOH", soh),
                ("MIXED", soh_and_newlines),
                ("AMBIGUOUS", ambiguous),
                ("AFTER", "kept"),
            ],
            "printf '[%s][%s][%s][%s]' \"$SOH\" \"$MIXED\" \"${AMBIGUOUS-unset}\" \"$AFTER\"",
            &[],
        );
        assert_eq!(out, format!("[{soh}][{soh_and_newlines}][unset][kept]"));
    }

    /// A name a process environment can hold but a shell cannot export
    /// (`2FA_ENABLED`, a leading digit) is skipped: exporting it would end
    /// a POSIX shell before the terminal's command runs.
    #[test]
    fn a_name_the_shell_cannot_export_is_skipped() {
        let out = shell_output_after_import(
            &[("2FA_ENABLED", "true"), ("1HOST", "x"), ("KEPT", "yes")],
            "echo \"ran:$KEPT\"",
            &[],
        );
        assert_eq!(out, "ran:yes\n");
    }

    #[test]
    fn a_missing_environ_still_gives_a_shell() {
        let script = wrap_shell("echo ok", Some("/nonexistent/environ"));
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&script)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .output()
            .expect("run");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "ok\n");
    }

    /// Run `default_shell_cmd()` under `/bin/sh -c` with `PATH` restricted to
    /// a directory holding only the named stand-in programs, each of which
    /// prints `<name>:<args>` instead of starting a shell.
    fn run_default_shell_with(programs: &[&str]) -> String {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        for name in programs {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\necho {name}:\"$@\"\n")).expect("write");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(default_shell_cmd())
            .env_clear()
            .env("PATH", dir.path())
            .output()
            .expect("run /bin/sh");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn default_shell_prefers_bash_when_the_guest_has_it() {
        assert_eq!(run_default_shell_with(&["bash", "sh"]), "bash:-l");
    }

    #[test]
    fn default_shell_falls_back_to_sh_on_a_guest_without_bash() {
        // The alpine microVM images: a tab that ran `bash -l` died with
        // "not found" before the user saw a prompt.
        assert_eq!(run_default_shell_with(&["sh"]), "sh:-l");
    }

    #[test]
    fn wrapping_preserves_shell_operators_in_a_custom_command() {
        // The regression this nesting exists to prevent. Splicing at
        // statement level bound the caller's operators to the *wrapper*:
        // `exec cd /app && npm start` ran `exec cd` (which fails — `cd` is a
        // builtin, not a program) and never reached `npm start`.
        let wrapped = wrap_shell("cd /app && npm start", None);
        assert!(
            wrapped.contains("'cd /app && npm start'"),
            "the command must reach an inner shell intact: {wrapped}"
        );
        assert!(
            !wrapped.contains("exec cd /app"),
            "must not splice the command at statement level: {wrapped}"
        );
    }

    #[test]
    fn wrapping_escapes_embedded_single_quotes() {
        // Otherwise a quote in the command closes our quoting early and the
        // rest is reinterpreted by the outer shell.
        let wrapped = wrap_shell("echo 'hi there'", None);
        assert!(wrapped.contains(r"'\''hi there'\''"), "{wrapped}");
        // The wrapper's own quoting must still be balanced.
        assert_eq!(
            wrapped.matches('\'').count() % 2,
            0,
            "unbalanced quoting: {wrapped}"
        );
    }

    #[test]
    fn wrapping_preserves_a_custom_command_verbatim() {
        // `--cmd claude` must still start claude, arguments intact.
        let wrapped = wrap_shell("claude --resume", None);
        assert!(wrapped.ends_with("'claude --resume'"), "{wrapped}");
        // `exec` matters: the wrapper shell must be replaced, not left as a
        // parent, or signals and exit codes get an extra hop.
        assert!(wrapped.contains("; exec "), "{wrapped}");
    }

    #[test]
    fn wrapping_tolerates_images_without_stty() {
        // A minimal image with no `stty` must still get a shell, not a tab
        // that dies on the first command.
        assert!(
            wrap_shell("sh", None).contains("2>/dev/null"),
            "stty failure must be swallowed"
        );
    }

    #[test]
    fn terminal_hints_point_each_backend_at_its_own_fix() {
        use temps_sandbox_providers::SandboxBackend;
        let docker = terminal_unavailable_hint(SandboxBackend::Docker);
        assert!(docker.contains("sandbox image"), "{docker}");

        // The microVM backends have no image-borne agent; sending their
        // users to the sandbox image would be a dead end.
        let firecracker = terminal_unavailable_hint(SandboxBackend::Firecracker);
        assert!(
            firecracker.contains("temps firecracker setup"),
            "{firecracker}"
        );
        assert!(!firecracker.contains("sandbox image"), "{firecracker}");

        let microsandbox = terminal_unavailable_hint(SandboxBackend::Microsandbox);
        assert!(
            microsandbox.contains("temps microsandbox setup"),
            "{microsandbox}"
        );
        assert!(!microsandbox.contains("sandbox image"), "{microsandbox}");

        assert!(terminal_unavailable_hint(SandboxBackend::Local).contains("not supported"));
    }

    #[test]
    fn tab_accepts_ordinary_names() {
        for ok in ["main", "claude", "tab-2", "my_work_1", &"a".repeat(64)] {
            assert!(validate_tab(ok).is_ok(), "should accept {ok:?}");
        }
    }

    #[test]
    fn tab_rejects_log_forging_and_unbounded_names() {
        // A newline would forge lines in the operator's structured log, and
        // each distinct tab costs a PTY plus a 64 KiB ring in the agent.
        for bad in [
            "",
            "has space",
            "new\nline",
            "semi;colon",
            "../escape",
            "unicodé",
        ] {
            assert!(validate_tab(bad).is_err(), "should reject {bad:?}");
        }
        assert!(
            validate_tab(&"a".repeat(65)).is_err(),
            "should reject over-long tab names"
        );
    }

    #[test]
    fn terminal_slot_cap_is_bounded_and_nonzero() {
        // Zero would make every attach 429; unbounded would let one account
        // exhaust dockerd on the reference host.
        const _: () = assert!(MAX_CONCURRENT_TERMINALS > 0);
        const _: () = assert!(MAX_CONCURRENT_TERMINALS <= 128);
        assert_eq!(TERMINAL_SLOTS.available_permits(), MAX_CONCURRENT_TERMINALS);
    }

    #[tokio::test]
    async fn attach_that_never_completes_is_answered_with_504() {
        let problem = bounded_attach::<()>(
            "sbx_test",
            Duration::from_millis(20),
            std::future::pending(),
        )
        .await
        .expect_err("a hung attach must time out");
        let body = format!("{problem:?}");
        assert!(
            body.contains("504") || body.contains("GATEWAY_TIMEOUT"),
            "{body}"
        );
        assert!(body.contains("sbx_test"), "{body}");
    }

    #[test]
    fn provider_step_timeouts_are_504_not_409() {
        use temps_agent_core::error::AgentError;
        use temps_sandbox_providers::SandboxBackend;

        // A Firecracker handshake (10s) and a microsandbox bootstrap (60s)
        // both fail well before the handler's 100s deadline. They must not
        // surface as "terminal unavailable" with setup advice.
        for backend in [SandboxBackend::Firecracker, SandboxBackend::Microsandbox] {
            let problem = attach_failure_problem(
                "sbx_test",
                backend,
                AgentError::terminal_timeout(
                    "sbx_test",
                    "agent handshake on vsock port 5000",
                    Duration::from_secs(10),
                ),
            );
            assert_eq!(problem.status_code, StatusCode::GATEWAY_TIMEOUT);
            let body = format!("{problem:?}");
            assert!(body.contains("Terminal Attach Timed Out"), "{body}");
            assert!(body.contains("vsock port 5000"), "{body}");
            assert!(
                !body.contains("setup"),
                "a stalled guest is not a setup problem: {body}"
            );
        }
    }

    /// A VM that dies between the liveness check and the attach gets the same
    /// problem as one found dead by the liveness check, not the generic
    /// "Terminal Unavailable" with backend setup advice.
    #[test]
    fn a_vm_lost_during_attach_is_the_vm_not_running_problem() {
        use temps_agent_core::error::AgentError;
        use temps_sandbox_providers::SandboxBackend;

        let problem = attach_failure_problem(
            "sbx_test",
            SandboxBackend::Firecracker,
            AgentError::SandboxNotRunning {
                run_id: 0,
                sandbox_id: "sbx_test".into(),
                container: "temps-sandbox-test".into(),
                backend: "firecracker".into(),
                reason: "its firecracker process exited".into(),
            },
        );
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(
            problem.body.get("type").and_then(|v| v.as_str()),
            Some("https://temps.sh/probs/sandbox-vm-not-running")
        );
        let body = format!("{problem:?}");
        assert!(body.contains("sandbox resume sbx_test"), "{body}");
        assert!(!body.contains("Terminal Unavailable"), "{body}");
    }

    #[test]
    fn missing_terminal_support_stays_409_with_the_backend_hint() {
        use temps_agent_core::error::AgentError;
        use temps_sandbox_providers::SandboxBackend;

        let problem = attach_failure_problem(
            "sbx_test",
            SandboxBackend::Firecracker,
            AgentError::SandboxExecFailed {
                run_id: 0,
                sandbox_id: "sbx_test".into(),
                reason: "no terminal listener answered on vsock port 5000".into(),
            },
        );
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        let body = format!("{problem:?}");
        assert!(body.contains("Terminal Unavailable"), "{body}");
        assert!(body.contains("no terminal listener"), "{body}");
        assert!(
            body.contains(terminal_unavailable_hint(SandboxBackend::Firecracker)),
            "{body}"
        );
    }

    #[test]
    fn errors_a_provider_never_produces_are_500_without_setup_advice() {
        use temps_agent_core::error::AgentError;
        use temps_sandbox_providers::SandboxBackend;

        let problem = attach_failure_problem(
            "sbx_test",
            SandboxBackend::Microsandbox,
            AgentError::RunNotFound { run_id: 7 },
        );
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        let body = format!("{problem:?}");
        assert!(body.contains("sbx_test"), "{body}");
        assert!(
            !body.contains(terminal_unavailable_hint(SandboxBackend::Microsandbox)),
            "{body}"
        );
    }

    #[tokio::test]
    async fn attach_result_passes_through_inside_the_deadline() {
        let ok = bounded_attach("sbx_test", Duration::from_secs(5), async { Ok(7u8) })
            .await
            .expect("no timeout");
        assert_eq!(ok.expect("attach ok"), 7);
    }

    #[test]
    fn attach_deadline_covers_the_providers_own_bounds() {
        // Microsandbox: 60 s bootstrap + 20 s relay start. The backstop must
        // sit above that or it would pre-empt the provider's better error.
        assert!(ATTACH_TIMEOUT > Duration::from_secs(80));
    }

    #[test]
    fn replay_request_is_bounded() {
        // The agent clamps this, but sending an absurd value would be a
        // pointless round trip. 64 KiB matches the agent's ring size.
        assert_eq!(REPLAY_BYTES, 64 * 1024);
    }

    /// A provider on a worker node that says which attach it was asked for.
    struct AttachRecorder;

    #[async_trait::async_trait]
    impl temps_sandbox_providers::SandboxProvider for AttachRecorder {
        async fn attach_pty(
            &self,
            handle: &temps_sandbox_providers::SandboxHandle,
        ) -> Result<temps_sandbox_providers::PtyAttachment, temps_agent_core::error::AgentError>
        {
            Err(not_exercised(handle, "plain attach"))
        }

        async fn attach_pty_sealed(
            &self,
            handle: &temps_sandbox_providers::SandboxHandle,
        ) -> Result<temps_sandbox_providers::PtyAttachment, temps_agent_core::error::AgentError>
        {
            Err(not_exercised(handle, "sealed attach"))
        }

        async fn create(
            &self,
            config: temps_sandbox_providers::SandboxCreateConfig,
        ) -> Result<temps_sandbox_providers::SandboxHandle, temps_agent_core::error::AgentError>
        {
            Err(temps_agent_core::error::AgentError::Validation {
                message: format!("not exercised: create for run {}", config.run_id),
            })
        }

        async fn exec(
            &self,
            handle: &temps_sandbox_providers::SandboxHandle,
            _command: Vec<String>,
            _environment: HashMap<String, String>,
            _on_output: Option<temps_agent_core::OnEventCallback>,
        ) -> Result<temps_sandbox_providers::SandboxExecResult, temps_agent_core::error::AgentError>
        {
            Err(not_exercised(handle, "exec"))
        }

        async fn is_alive(
            &self,
            _handle: &temps_sandbox_providers::SandboxHandle,
        ) -> Result<bool, temps_agent_core::error::AgentError> {
            Ok(true)
        }

        async fn write_file(
            &self,
            handle: &temps_sandbox_providers::SandboxHandle,
            _path: &str,
            _contents: &[u8],
            _mode: u32,
        ) -> Result<(), temps_agent_core::error::AgentError> {
            Err(not_exercised(handle, "write_file"))
        }

        async fn read_file(
            &self,
            handle: &temps_sandbox_providers::SandboxHandle,
            _path: &str,
        ) -> Result<Vec<u8>, temps_agent_core::error::AgentError> {
            Err(not_exercised(handle, "read_file"))
        }

        async fn write_directory(
            &self,
            handle: &temps_sandbox_providers::SandboxHandle,
            _local_dir: &std::path::Path,
            _target_path: &str,
        ) -> Result<(), temps_agent_core::error::AgentError> {
            Err(not_exercised(handle, "write_directory"))
        }

        async fn kill_processes(
            &self,
            handle: &temps_sandbox_providers::SandboxHandle,
            _pattern: &str,
            _signal: temps_sandbox_providers::KillSignal,
        ) -> Result<(), temps_agent_core::error::AgentError> {
            Err(not_exercised(handle, "kill_processes"))
        }

        async fn destroy(
            &self,
            handle: &temps_sandbox_providers::SandboxHandle,
            _purge_volumes: bool,
        ) -> Result<(), temps_agent_core::error::AgentError> {
            Err(not_exercised(handle, "destroy"))
        }

        async fn recover(
            &self,
            _run_id: i32,
        ) -> Result<
            Option<temps_sandbox_providers::SandboxHandle>,
            temps_agent_core::error::AgentError,
        > {
            Ok(None)
        }

        fn name(&self) -> &str {
            "attach-recorder"
        }

        async fn is_available(&self) -> bool {
            true
        }

        async fn image_status(
            &self,
        ) -> Result<(bool, String), temps_agent_core::error::AgentError> {
            Ok((true, String::new()))
        }

        async fn rebuild_image(&self) -> Result<String, temps_agent_core::error::AgentError> {
            Ok(String::new())
        }
    }

    fn not_exercised(
        handle: &temps_sandbox_providers::SandboxHandle,
        what: &str,
    ) -> temps_agent_core::error::AgentError {
        temps_agent_core::error::AgentError::Validation {
            message: format!("{what} asked of {}", handle.sandbox_name),
        }
    }

    /// The client of a `session_env` terminal sends credentials as its first
    /// frame, so on a worker node that terminal must be the sealed one, and
    /// an ordinary terminal must stay the plain one (which older worker
    /// agents still serve).
    #[tokio::test]
    async fn a_terminal_that_awaits_session_variables_asks_for_the_sealed_attach() {
        let handle = temps_sandbox_providers::SandboxHandle {
            node_id: Some(7),
            sandbox_id: "c".into(),
            sandbox_name: "temps-sandbox-x".into(),
            work_dir: std::path::PathBuf::from("/workspace"),
            backend: temps_sandbox_providers::SandboxBackend::Docker,
            image: String::new(),
            conditions: Vec::new(),
        };
        for (await_session_env, asked) in [(true, "sealed attach"), (false, "plain attach")] {
            let Err(error) = attach_for_session(&AttachRecorder, &handle, await_session_env).await
            else {
                panic!("the recorder attached (session_env={await_session_env})");
            };
            assert_eq!(
                error.to_string(),
                not_exercised(&handle, asked).to_string(),
                "session_env={await_session_env}"
            );
        }
    }
}
