// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `temps agent labels`: change a joined worker's scheduling labels
//! (ADR-091), such as `temps.sh/role=dedicated`.
//!
//! Labels live in the `labels` object of `agent.json`. The node reports
//! them in every heartbeat; this command edits that object (validated, in
//! place, owner-only), then confirms the control plane received the change,
//! which an administrator approves in the console (ADR-124): a current agent
//! reloads it within seconds and records what was received in
//! `labels-status.json`; an older one is restarted through its managed service.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::{Args, Subcommand};
use temps_core::node_labels::{self, NODE_ROLE_LABEL};
use temps_node_agent::labels::{LabelsOrigin, LabelsStatus};

use super::agent_ingress::Target;

/// How long a running agent gets to reload and report the change.
const RELOAD_WAIT: Duration = Duration::from_secs(15);
/// How long a restarted agent gets to start and report.
const RESTART_WAIT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const LABELS_ENV: &str = "TEMPS_NODE_LABELS";

#[derive(Subcommand, Debug, Clone)]
pub enum AgentLabelsCommand {
    /// Show this worker's labels, where they come from, and what the control
    /// plane last received
    List(Target),
    /// Ask for labels to be added or changed (an administrator approves them
    /// in the console), e.g. `temps.sh/role=dedicated gpu=true`
    Set(SetArgs),
    /// Ask for labels to be removed by key, e.g. `temps.sh/role`
    Unset(UnsetArgs),
}

#[derive(Args, Debug, Clone)]
pub struct SetArgs {
    /// Labels as key=value. `temps.sh/role` takes `builder` (build-only
    /// node), `dedicated` (runs only environments that pin it) or `edge`
    /// (takes public traffic, runs nothing)
    #[arg(required = true, value_name = "KEY=VALUE")]
    pub labels: Vec<String>,
    #[command(flatten)]
    pub apply: ApplyArgs,
}

#[derive(Args, Debug, Clone)]
pub struct UnsetArgs {
    /// Label keys to remove
    #[arg(required = true, value_name = "KEY")]
    pub keys: Vec<String>,
    #[command(flatten)]
    pub apply: ApplyArgs,
}

#[derive(Args, Debug, Clone)]
pub struct ApplyArgs {
    /// Do not restart the agent service if the running agent does not pick
    /// the change up by itself (agents older than this release)
    #[arg(long)]
    pub no_restart: bool,
    #[command(flatten)]
    pub target: Target,
}

impl AgentLabelsCommand {
    pub fn execute(&self) -> anyhow::Result<()> {
        match self {
            Self::List(target) => list(target),
            Self::Set(args) => {
                let wanted = node_labels::parse_labels(&args.labels)?;
                change(&args.apply, |labels| {
                    for (key, value) in &wanted {
                        labels.insert(key.clone(), serde_json::Value::String(value.clone()));
                    }
                    node_labels::check_count(labels.len())?;
                    Ok(Vec::new())
                })
            }
            Self::Unset(args) => change(&args.apply, |labels| {
                Ok(args
                    .keys
                    .iter()
                    .map(|key| key.trim())
                    .filter(|key| labels.remove(*key).is_none())
                    .map(str::to_string)
                    .collect())
            }),
        }
    }
}

type Labels = serde_json::Map<String, serde_json::Value>;

/// The worker `agent.json` belongs to, as far as this command needs it.
struct Worker {
    path: PathBuf,
    data_dir: PathBuf,
    config: serde_json::Value,
    identity: FileIdentity,
    /// Held from the read to the write, by commands that change labels.
    _lock: Option<ConfigLock>,
    node_id: Option<i64>,
    control_plane_url: Option<String>,
    node_name: Option<String>,
}

impl Worker {
    /// `agent.json` for `target`; with `lock`, locked until dropped, for a
    /// read-edit-write.
    fn load(target: &Target, lock: bool) -> anyhow::Result<Self> {
        refuse_wrong_user(target)?;
        let path = super::agent_ingress::config_path(target)
            .map_err(|error| anyhow::anyhow!("{error}{}", wrong_user_hint()))?;
        let lock = if lock {
            Some(lock_agent_config(&path)?)
        } else {
            None
        };
        let AgentConfigFile {
            value: config,
            identity,
        } = read_agent_config(&path)?;
        let data_dir = path
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| anyhow::anyhow!("{} has no directory", path.display()))?;
        Ok(Self {
            node_id: config.get("node_id").and_then(serde_json::Value::as_i64),
            control_plane_url: config
                .get("control_plane_url")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            node_name: config
                .get("node_name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            path,
            data_dir,
            config,
            identity,
            _lock: lock,
        })
    }

    fn labels(&self) -> anyhow::Result<Labels> {
        saved_labels(&self.config, &self.path)
    }

    /// The agent's record of what the control plane accepted, if it is about
    /// this node on this control plane (a re-join gets a new node ID, and
    /// node IDs repeat across control planes).
    fn status(&self) -> Option<LabelsStatus> {
        let (status, meta) = temps_node_agent::labels::read_status_file(&self.data_dir)?;
        // Run as root, only a record root wrote counts.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if running_as_root() && meta.uid() != 0 {
                return None;
            }
        }
        #[cfg(not(unix))]
        let _ = meta;
        // A record from before it named its control plane counts by node
        // ID alone, as it always did.
        let url = |url: &str| url.trim_end_matches('/').to_string();
        Some(status).filter(|status| {
            Some(i64::from(status.node_id)) == self.node_id
                && status.control_plane_url.as_deref().is_none_or(|recorded| {
                    self.control_plane_url.as_deref().map(url) == Some(url(recorded))
                })
        })
    }

    /// Whether `labels-status.json` is here but could not be read (larger
    /// than the agent's limit, or not a record): only an agent of this
    /// release writes one, so it is one that reloads by itself. Run as root,
    /// only a file root owns counts.
    fn unreadable_status(&self) -> bool {
        let path = self.data_dir.join(temps_node_agent::labels::STATUS_FILE);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return false;
        };
        #[cfg(unix)]
        let by_root = {
            use std::os::unix::fs::MetadataExt;
            !running_as_root() || meta.uid() == 0
        };
        #[cfg(not(unix))]
        let by_root = true;
        meta.is_file()
            && by_root
            && temps_node_agent::labels::read_status_file(&self.data_dir).is_none()
    }

    /// Whether the agent reloads `agent.json` by itself (ADR-091 D5): it
    /// left a record, readable or not.
    fn reloads(&self) -> bool {
        self.status().is_some() || self.unreadable_status()
    }

    fn display_name(&self) -> String {
        self.node_name
            .clone()
            .unwrap_or_else(|| "this worker".to_string())
    }
}

/// The `labels` object of `config`; absent or null is none.
fn saved_labels(config: &serde_json::Value, path: &Path) -> anyhow::Result<Labels> {
    match config.get("labels") {
        None | Some(serde_json::Value::Null) => Ok(Labels::new()),
        Some(serde_json::Value::Object(labels)) => Ok(labels.clone()),
        Some(_) => anyhow::bail!(
            "'labels' in {} is not an object. Fix it to {{\"key\": \"value\", ...}}, then run \
             this again.",
            path.display()
        ),
    }
}

/// `key=value` lines, sorted by key so the output is stable.
fn render(labels: &Labels) -> Vec<String> {
    let mut lines: Vec<String> = labels
        .iter()
        .map(|(key, value)| match value {
            serde_json::Value::String(value) => format!("{key}={value}"),
            other => format!("{key}={other}"),
        })
        .collect();
    lines.sort();
    lines
}

fn role_line(labels: &Labels) -> &'static str {
    match labels
        .get(NODE_ROLE_LABEL)
        .and_then(serde_json::Value::as_str)
    {
        Some(node_labels::DEDICATED_NODE_ROLE) => {
            "Role: dedicated. It runs only environments that select it under Target nodes; \
             unpinned deployments, label selectors and automatic sandbox placement skip it."
        }
        Some(node_labels::BUILDER_NODE_ROLE) => {
            "Role: builder. It builds images and never hosts application replicas."
        }
        Some(node_labels::EDGE_NODE_ROLE) => {
            "Role: edge. It takes public traffic for every app and never hosts replicas, \
             builds or sandboxes."
        }
        _ => "Role: ordinary worker (no temps.sh/role label).",
    }
}

fn list(target: &Target) -> anyhow::Result<()> {
    let worker = Worker::load(target, false)?;
    let labels = worker.labels()?;
    println!("Labels saved in {}:", worker.path.display());
    if labels.is_empty() {
        println!("  (none)");
    }
    for line in render(&labels) {
        println!("  {line}");
    }
    println!("{}", role_line(&labels));
    let saved = serde_json::Value::Object(labels);
    match worker.status() {
        Some(status) if status.origin == LabelsOrigin::Override => println!(
            "The agent that reported at {} was started with --labels or {LABELS_ENV}, which \
             override agent.json; it reports: {}{}",
            status
                .accepted_at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            status.labels,
            match &status.refused {
                Some(reason) => format!("\n{}", refused(reason)),
                None if status.awaiting_approval => format!("\n{}.", awaiting_approval(&worker)),
                None => String::new(),
            }
        ),
        Some(LabelsStatus {
            labels,
            refused: Some(reason),
            ..
        }) if labels == saved => println!("{}", refused(&reason)),
        Some(status) if status.labels == saved && status.awaiting_approval => println!(
            "{} (reported at {}).",
            awaiting_approval(&worker),
            status
                .accepted_at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        ),
        Some(status) if status.labels == saved => println!(
            "The control plane accepted these labels at {}.",
            status
                .accepted_at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        ),
        Some(status) => println!(
            "Not reported yet: the agent last reported {} at {}. A running agent \
             reports agent.json within seconds; an agent older than this release reports it \
             only after a restart.",
            status.labels,
            status
                .accepted_at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        ),
        None if worker.unreadable_status() => println!(
            "{} could not be read (it may be larger than {} bytes): an agent of this release \
             runs here, but what the control plane accepted cannot be shown. Check the node's \
             Labels in the console under Settings > Nodes.",
            worker
                .data_dir
                .join(temps_node_agent::labels::STATUS_FILE)
                .display(),
            temps_node_agent::labels::MAX_STATUS_BYTES
        ),
        None => println!(
            "No record of what the control plane accepted: the agent is not running, has not \
             reached the control plane yet, or is older than this release. Check the node's \
             Labels in the console under Settings > Nodes."
        ),
    }
    match service_overrides(&worker.data_dir) {
        Ok(found) => {
            for found in found {
                println!("Warning: {found}");
            }
        }
        Err(error) => println!("Warning: {error}."),
    }
    if let Some(note) = shell_override_note() {
        println!("Note: {note}");
    }
    Ok(())
}

/// Edit the saved labels with `edit` (which returns keys it was asked to
/// remove but found absent), write them, and bring the agent onto them.
fn change(
    args: &ApplyArgs,
    edit: impl FnOnce(&mut Labels) -> anyhow::Result<Vec<String>>,
) -> anyhow::Result<()> {
    let mut worker = Worker::load(&args.target, true)?;
    let overrides = service_overrides(&worker.data_dir).map_err(|error| {
        anyhow::anyhow!(
            "{error}, so it is not known whether the agent would use labels saved in \
             agent.json; nothing was changed. Fix that, then run this again."
        )
    })?;
    if let Some(found) = overrides.into_iter().next() {
        anyhow::bail!(
            "{found}. The agent would ignore labels saved in agent.json, so nothing was changed. \
             Remove the override, restart the agent, then run this again."
        );
    }
    if let Some(status) = worker
        .status()
        .filter(|status| status.origin == LabelsOrigin::Override)
    {
        anyhow::bail!(
            "The agent that last reported (at {}) was started with --labels or {LABELS_ENV}, \
             which override agent.json, so it would ignore this change; nothing was changed. \
             Restart it without them, then run this again. If that agent no longer runs, remove \
             {} first.",
            status
                .accepted_at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            worker
                .data_dir
                .join(temps_node_agent::labels::STATUS_FILE)
                .display()
        );
    }
    let Some((after, written_at)) = save_labels(&mut worker, edit)? else {
        return Ok(());
    };
    println!("Saved to {}:", worker.path.display());
    if after.is_empty() {
        println!("  (no labels)");
    }
    for line in render(&after) {
        println!("  {line}");
    }
    println!("{}", role_line(&after));
    if let Some(note) = shell_override_note() {
        println!("Note: {note}");
    }
    apply(
        &worker,
        &serde_json::Value::Object(after),
        written_at,
        args.no_restart,
    )
}

/// The read-edit-write of `change`, under the lock `worker` was loaded
/// with: apply `edit` to the labels as read, replace `agent.json` with the
/// result, then release the lock so another edit may go ahead while this
/// one waits for the agent. `None` when nothing changes; otherwise the new
/// labels and when they were written.
fn save_labels(
    worker: &mut Worker,
    edit: impl FnOnce(&mut Labels) -> anyhow::Result<Vec<String>>,
) -> anyhow::Result<Option<(Labels, chrono::DateTime<chrono::Utc>)>> {
    let before = worker.labels()?;
    let mut after = before.clone();
    let absent = edit(&mut after)?;
    for key in &absent {
        println!("'{key}' is not set on {}.", worker.display_name());
    }
    if after == before {
        println!("Nothing to change: the labels are already as asked.");
        return Ok(None);
    }
    let mut config = worker.config.clone();
    let object = config.as_object_mut().ok_or_else(|| {
        anyhow::anyhow!("{} is not an agent config object", worker.path.display())
    })?;
    object.insert(
        "labels".to_string(),
        serde_json::Value::Object(after.clone()),
    );
    let written_at = chrono::Utc::now();
    write_config_atomically(&worker.path, &config, worker.identity)?;
    worker._lock = None;
    Ok(Some((after, written_at)))
}

/// What the agent's record says about labels written at `since`.
#[derive(Debug, PartialEq)]
enum Confirmation {
    /// The control plane accepted exactly these labels at this time.
    Accepted(chrono::DateTime<chrono::Utc>),
    /// The control plane received exactly these labels and keeps the node's
    /// own until an operator approves them (ADR-124).
    AwaitingApproval,
    /// The control plane received exactly these labels and does not keep them
    /// for approval, for this reason.
    Refused(String),
    /// A newer agent reported, but its labels are pinned by an override.
    Overridden(serde_json::Value),
    /// Nothing yet.
    Pending,
}

fn confirmation(
    status: Option<&LabelsStatus>,
    wanted: &serde_json::Value,
    since: chrono::DateTime<chrono::Utc>,
) -> Confirmation {
    match status {
        Some(status) if status.accepted_at >= since => match status.origin {
            LabelsOrigin::Override => Confirmation::Overridden(status.labels.clone()),
            LabelsOrigin::AgentJson if status.labels == *wanted => match &status.refused {
                Some(reason) => Confirmation::Refused(reason.clone()),
                None if status.awaiting_approval => Confirmation::AwaitingApproval,
                None => Confirmation::Accepted(status.accepted_at),
            },
            LabelsOrigin::AgentJson => Confirmation::Pending,
        },
        _ => Confirmation::Pending,
    }
}

fn wait_for(
    worker: &Worker,
    wanted: &serde_json::Value,
    since: chrono::DateTime<chrono::Utc>,
    within: Duration,
) -> Confirmation {
    let deadline = Instant::now() + within;
    loop {
        let found = confirmation(worker.status().as_ref(), wanted, since);
        if found != Confirmation::Pending || Instant::now() >= deadline {
            return found;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn apply(
    worker: &Worker,
    wanted: &serde_json::Value,
    since: chrono::DateTime<chrono::Utc>,
    no_restart: bool,
) -> anyhow::Result<()> {
    // Only an agent of this release or later reloads, and it has left a
    // record after its first heartbeat. Such an agent is never restarted:
    // a restart drops the traffic it serves, and when its report is late
    // (the control plane is unreachable, say) it reports the change as soon
    // as it can on its own.
    if worker.reloads() {
        println!("Waiting for the running agent to report them...");
        if let Some(done) = settled(worker, wait_for(worker, wanted, since, RELOAD_WAIT))? {
            return Ok(done);
        }
        println!(
            "Not reported yet. The agent applies agent.json by itself and reports it on its \
             next successful heartbeat: if the control plane is unreachable, that is when it \
             reconnects. If the agent is not running, start it (`temps agent service status`); \
             if it was downgraded to a release older than this command, restart it, since such \
             an agent reads agent.json only at start. Check with `temps agent labels list`."
        );
        console_hint(worker, wanted);
        return Ok(());
    }
    if no_restart {
        println!(
            "The running agent has not reported the change (it may be older than this release, \
             or stopped). Restart it to apply it now; it reads agent.json at start."
        );
        console_hint(worker, wanted);
        return Ok(());
    }
    use super::agent_service::{restart_after_join, ServiceAfterJoin};
    match restart_after_join(&worker.data_dir) {
        ServiceAfterJoin::Restarted(service) => {
            println!("Restarted {} so it reads the new labels.", service.name);
            if let Some(done) = settled(worker, wait_for(worker, wanted, since, RESTART_WAIT))? {
                return Ok(done);
            }
            println!(
                "The agent restarted but has not reported to the control plane yet; check its \
                 logs: {}",
                service.logs
            );
        }
        ServiceAfterJoin::NotRestarted {
            service,
            reason,
            fix,
        } => {
            println!("Warning: {} was not restarted: {reason}", service.name);
            if let Some(fix) = fix {
                println!("Once that is dealt with, run:\n  {fix}");
            }
        }
        ServiceAfterJoin::Stopped(service) => println!(
            "{} is stopped; it reports the new labels when it starts:\n  {}",
            service.name, service.start
        ),
        ServiceAfterJoin::NotInstalled => {
            println!(
                "No Temps-managed agent service runs from {}. If `temps agent` runs under your \
                 own supervisor, restart it: an agent older than this release reads its labels \
                 only at start.",
                worker.data_dir.display()
            );
        }
    }
    console_hint(worker, wanted);
    Ok(())
}

/// `Some(())` when the wait settled the change one way or the other (an
/// override is an error), `None` to try the next step.
fn settled(worker: &Worker, found: Confirmation) -> anyhow::Result<Option<()>> {
    match found {
        Confirmation::Accepted(at) => {
            println!(
                "The control plane accepted the new labels at {}.",
                at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            );
            console_hint(worker, &serde_json::Value::Null);
            Ok(Some(()))
        }
        Confirmation::AwaitingApproval => {
            println!("{}.", awaiting_approval(worker));
            Ok(Some(()))
        }
        Confirmation::Refused(reason) => anyhow::bail!("{}", refused(&reason)),
        Confirmation::Overridden(labels) => anyhow::bail!(
            "agent.json was saved, but the running agent was started with --labels or \
             {LABELS_ENV}, which override it, and still reports {labels}. Restart it without \
             them to use agent.json."
        ),
        Confirmation::Pending => Ok(None),
    }
}

/// A change the control plane does not keep, so nobody can approve it.
fn refused(reason: &str) -> String {
    format!(
        "The control plane refuses these labels: {reason}. The node keeps the labels it had; \
         change them with `temps agent labels`."
    )
}

/// What a change the control plane has received is waiting for.
fn awaiting_approval(worker: &Worker) -> String {
    format!(
        "The control plane received these labels but does not use them yet: an administrator \
         approves them in the console, Settings > Nodes > {} > Scheduling. Until then the node \
         keeps the labels it had",
        worker.display_name()
    )
}

/// Where to see the result in the console. With `wanted` (not yet
/// confirmed), what the node should show there.
fn console_hint(worker: &Worker, wanted: &serde_json::Value) {
    let node = worker.display_name();
    match wanted.as_object() {
        Some(labels) => {
            println!(
                "To check: in the console, Settings > Nodes > {node} > Scheduling should show \
                 these labels within 30 seconds of the agent running on them, waiting for an \
                 administrator to approve them if they changed:"
            );
            for line in render(labels) {
                println!("  {line}");
            }
            if labels
                .get(NODE_ROLE_LABEL)
                .and_then(serde_json::Value::as_str)
                == Some(node_labels::DEDICATED_NODE_ROLE)
            {
                println!("and, once approved, the node carries a Dedicated badge.");
            }
        }
        None => println!(
            "The console shows them under Settings > Nodes > {node} > Scheduling. Workloads \
             already on the node stay where they are; the labels decide future placements."
        ),
    }
}

/// Which file was read, and its size and modification time then: a write
/// replaces only that file, and only if nobody wrote to it in place since
/// (`temps join`, an editor saving in place).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct FileIdentity {
    dev: u64,
    ino: u64,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

impl FileIdentity {
    fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        #[cfg(not(unix))]
        let (dev, ino) = (0, 0);
        Self {
            dev,
            ino,
            len: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}

/// `agent.json` as read, and which file that was.
pub(super) struct AgentConfigFile {
    pub(super) value: serde_json::Value,
    pub(super) identity: FileIdentity,
}

/// Read `path` as an agent config object: a regular file, never through a
/// symlink, bounded in size. Run as root, the directory holding it and every
/// directory above must be root's alone, and so must the file: otherwise
/// another user could swap files under this command, and turn a root read
/// of another worker's config (with its node token) into a file they own.
pub(super) fn read_agent_config(path: &Path) -> anyhow::Result<AgentConfigFile> {
    refuse_shared_dir_as_root(path)?;
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        anyhow::bail!(
            "{} is a symbolic link, which this command does not follow or replace. Pass \
             --data-dir with the directory holding the real agent.json.",
            path.display()
        );
    }
    let (text, meta) = temps_node_agent::labels::read_regular_file(
        path,
        temps_node_agent::labels::MAX_CONFIG_BYTES,
    )
    .map_err(|e| {
        anyhow::anyhow!(
            "Could not read {}: {e}.{}",
            path.display(),
            wrong_user_hint()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if running_as_root() {
            if let Some(why) = root_edit_problem(meta.uid(), meta.mode()) {
                anyhow::bail!("Refusing to edit {} as root: {why}", path.display());
            }
        }
    }
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("{} is not valid JSON: {e}", path.display()))?;
    if !value.is_object() {
        anyhow::bail!("{} is not an agent config object", path.display());
    }
    Ok(AgentConfigFile {
        value,
        identity: FileIdentity::of(&meta),
    })
}

/// Why a root run must not edit an `agent.json` with owner `uid` and mode
/// `mode` (ADR-091 D7): it must be root's and writable by root alone.
fn root_edit_problem(uid: u32, mode: u32) -> Option<String> {
    if uid != 0 {
        Some(format!(
            "it is owned by uid {uid}. Run this as that user, without sudo."
        ))
    } else if mode & 0o022 != 0 {
        Some(format!(
            "it is writable by its group or by everyone (mode {:04o}), so another user could \
             change it under this command. Make it owner-only (`chmod 600`), then run this again.",
            mode & 0o7777
        ))
    } else {
        None
    }
}

/// Run as root, refuse unless the directory holding `path` and every one
/// above it are root's alone (see [`read_agent_config`]).
fn refuse_shared_dir_as_root(path: &Path) -> anyhow::Result<()> {
    if !running_as_root() {
        return Ok(());
    }
    let dir = path
        .parent()
        .and_then(|dir| std::fs::canonicalize(dir).ok())
        .ok_or_else(|| anyhow::anyhow!("Could not resolve the directory of {}", path.display()))?;
    if let Some(why) = super::agent_service::not_root_controlled(&dir)? {
        anyhow::bail!(
            "Refusing to edit {} as root: {why}, so another user could swap files under this \
             command. Run it as the user who owns {}, without sudo.",
            path.display(),
            dir.display()
        );
    }
    Ok(())
}

/// How long a command waits for another one editing the same `agent.json`.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// Held while a command reads, edits and replaces `agent.json`: two
/// overlapping `temps agent labels` / `temps agent ingress` runs take turns,
/// so neither loses the other's change. Released on drop.
pub(super) struct ConfigLock {
    _file: std::fs::File,
}

/// Lock `path` for a read-edit-write (an exclusive lock on
/// `agent.json.lock` beside it), waiting up to [`LOCK_WAIT`].
pub(super) fn lock_agent_config(path: &Path) -> anyhow::Result<ConfigLock> {
    lock_agent_config_within(path, LOCK_WAIT)
}

fn lock_agent_config_within(path: &Path, wait: Duration) -> anyhow::Result<ConfigLock> {
    refuse_shared_dir_as_root(path)?;
    open_config_lock(path, wait)
}

/// Lock `path`, giving up after `wait`. A wait longer than [`LOCK_WAIT`]
/// says, once, what it is waiting for.
fn open_config_lock(path: &Path, wait: Duration) -> anyhow::Result<ConfigLock> {
    let lock_path = sibling(path, ".lock");
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(&lock_path).map_err(|e| {
        anyhow::anyhow!(
            "Could not open {}: {e}.{}",
            lock_path.display(),
            wrong_user_hint()
        )
    })?;
    let started = Instant::now();
    let mut told = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(ConfigLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < wait => {
                if wait > LOCK_WAIT && !told && started.elapsed() >= LOCK_WAIT {
                    told = true;
                    println!(
                        "Waiting for another `temps agent labels` or `temps agent ingress` \
                         editing {} (it holds {}): let it finish, or stop it, to continue.",
                        path.display(),
                        lock_path.display()
                    );
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
                "Another `temps agent labels` or `temps agent ingress` is editing {} (it holds \
                 {}). Run this again when it has finished.",
                path.display(),
                lock_path.display()
            ),
            Err(std::fs::TryLockError::Error(e)) => {
                anyhow::bail!("Could not lock {}: {e}", lock_path.display())
            }
        }
    }
}

/// Replace the file [`read_agent_config`] read at `path` with `config`: a
/// temporary file in the same directory, owner-only, synced, then renamed
/// over it, but only if `path` is still that file.
///
/// The temporary file has a name of this process's own and is created
/// exclusively: `O_EXCL` never follows a symlink, so one planted in its place
/// is never written through, and another writer's file is never touched.
/// Callers hold [`lock_agent_config`] across the read and this write.
pub(super) fn write_config_atomically(
    path: &Path,
    config: &serde_json::Value,
    read: FileIdentity,
) -> anyhow::Result<()> {
    let text = serde_json::to_string_pretty(config)
        .map_err(|e| anyhow::anyhow!("Could not serialize the agent config: {e}"))?;
    remove_stale_temp_files(path);
    let tmp = write_temp_file(path, &text)?;
    let unchanged = std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.file_type().is_file() && FileIdentity::of(&meta) == read);
    if !unchanged {
        let _ = std::fs::remove_file(&tmp);
        anyhow::bail!(
            "{} changed while it was being edited, so nothing was written. Run this again.",
            path.display()
        );
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        anyhow::anyhow!("Could not replace {}: {e}", path.display())
    })
}

/// Write `text` to a new temporary file beside `path`: a name of this
/// process's own, created exclusively (`O_EXCL` never follows a symlink
/// planted in its place), owner-only and synced. Removed again on failure.
fn write_temp_file(path: &Path, text: &str) -> anyhow::Result<PathBuf> {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let tmp = sibling(path, &format!(".{}.{unique}.tmp", std::process::id()));
    let write = || -> std::io::Result<()> {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // The umask may have taken bits off; never more than 0600.
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()
    };
    if let Err(error) = write() {
        let _ = std::fs::remove_file(&tmp);
        anyhow::bail!(
            "Could not write {}: {error}.{}",
            tmp.display(),
            wrong_user_hint()
        );
    }
    Ok(tmp)
}

/// `path` with `suffix` appended to its file name: `agent.json` gives
/// `agent.json.lock`, and a symlink target `worker.json` gives
/// `worker.json.lock`, so two different files never share a lock or a
/// temporary-file name.
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_else(|| "agent.json".into());
    name.push(suffix);
    path.with_file_name(name)
}

/// Whether `name` is a temporary file [`write_temp_file`] makes for the
/// file named `file`: `<file>.<pid>.<nanos>.tmp`.
fn is_config_temp_name(name: &str, file: &str) -> bool {
    name.strip_prefix(file)
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .and_then(|middle| middle.split_once('.'))
        .is_some_and(|(pid, nanos)| {
            [pid, nanos]
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        })
}

/// Remove temporary files a crashed earlier run left for `path`. Only
/// called under `path`'s lock, so no writer of that file has one in flight;
/// another file's temporary files, and anything but a regular file, are
/// left alone.
fn remove_stale_temp_files(path: &Path) {
    let (Some(dir), Some(file)) = (path.parent(), path.file_name().and_then(|f| f.to_str())) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let stale = name
            .to_str()
            .is_some_and(|name| is_config_temp_name(name, file))
            && entry.file_type().is_ok_and(|kind| kind.is_file());
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// How long `temps join`, which has registered the node by then, waits for
/// an edit holding the config lock: long past any edit, which holds it for
/// milliseconds, but not forever.
const JOIN_LOCK_WAIT: Duration = Duration::from_secs(300);

/// For `temps join` run as root, before it registers anything and again
/// before it writes: the directory `path` (`agent.json`) goes in (or, until
/// it exists, the nearest existing directory above) and every directory
/// above it must be root's alone, and a symlinked `agent.json` must point at
/// a root-owned file in such a directory. Otherwise another user could
/// point `agent.json` at a system file, or hold the config lock, under a
/// root process.
pub(super) fn check_join_target(path: &Path) -> anyhow::Result<()> {
    check_join_target_as(path, running_as_root())
}

fn check_join_target_as(path: &Path, as_root: bool) -> anyhow::Result<()> {
    if !as_root {
        return Ok(());
    }
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut existing = dir;
    while !existing.as_os_str().is_empty() && !existing.exists() {
        existing = existing.parent().unwrap_or_else(|| Path::new("."));
    }
    let existing = if existing.as_os_str().is_empty() {
        Path::new(".")
    } else {
        existing
    };
    let refuse = |dir: &Path, why: String| {
        anyhow::anyhow!(
            "Refusing to save the agent config to {} as root: {why}, so another user could swap \
             files under this root process. Use a data directory only root controls (the \
             default ~/.temps of root, or TEMPS_DATA_DIR), or join as the user who owns {}, \
             without sudo.",
            path.display(),
            dir.display()
        )
    };
    let canonical = std::fs::canonicalize(existing)
        .map_err(|e| anyhow::anyhow!("Could not resolve {}: {e}", existing.display()))?;
    if let Some(why) = super::agent_service::not_root_controlled(&canonical)? {
        return Err(refuse(&canonical, why));
    }
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        let target = std::fs::canonicalize(path).map_err(|e| {
            anyhow::anyhow!(
                "{} is a symbolic link whose target cannot be resolved ({e}). Point it at the \
                 config file, or remove it, then run `temps join` again.",
                path.display()
            )
        })?;
        let target_dir = target.parent().unwrap_or_else(|| Path::new("/"));
        if let Some(why) = super::agent_service::not_root_controlled(target_dir)? {
            return Err(refuse(target_dir, why));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let owner = std::fs::metadata(&target)
                .map_err(|e| anyhow::anyhow!("Could not check {}: {e}", target.display()))?
                .uid();
            if owner != 0 {
                return Err(refuse(
                    target_dir,
                    format!(
                        "{} points at {}, owned by uid {owner}",
                        path.display(),
                        target.display()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// For `temps join`, which replaces `agent.json` with a new enrollment's
/// config (or writes the first one): under the same lock as `temps agent
/// labels` and `temps agent ingress`, through a temporary file renamed over
/// it. An overlapping edit then either finishes first or reads the new
/// file; it can never write the old enrollment back over this one.
pub(super) fn replace_agent_config(path: &Path, text: &str) -> anyhow::Result<()> {
    check_join_target(path)?;
    // The lock beside the canonical directory, where `temps agent labels`
    // and `temps agent ingress` take it.
    let dir = path
        .parent()
        .and_then(|dir| std::fs::canonicalize(dir).ok())
        .ok_or_else(|| anyhow::anyhow!("Could not resolve the directory of {}", path.display()))?;
    let canonical = dir.join("agent.json");
    // A symlinked agent.json (a config kept elsewhere) stays a link: the
    // file it points at gets the new enrollment, as before, so the agent
    // and whatever manages that file keep reading the same one.
    let target =
        if std::fs::symlink_metadata(&canonical).is_ok_and(|meta| meta.file_type().is_symlink()) {
            std::fs::canonicalize(&canonical).map_err(|e| {
                anyhow::anyhow!(
                    "{} is a symbolic link whose target cannot be resolved ({e}). Point it at the \
                 config file, or remove it, then run `temps join` again.",
                    canonical.display()
                )
            })?
        } else {
            canonical.clone()
        };
    // Never without the lock: an edit that already checked the old file
    // would rename its copy over this one. Join has registered the node, so
    // it waits for such an edit far longer than an edit would. Through a
    // symlink, the file written is the target, and an edit of it (`--data-dir`
    // with the target's directory) locks beside the target: that lock is
    // taken too, after the link's, so both kinds of edit take turns with
    // this write.
    let lock = |path: &Path| {
        open_config_lock(path, JOIN_LOCK_WAIT).map_err(|error| {
            anyhow::anyhow!(
                "{error} The node is registered on the control plane, but this worker's config \
                 was not saved: stop that command, then run `temps join` again with a new join \
                 token."
            )
        })
    };
    let _lock = lock(&canonical)?;
    let _target_lock = if sibling(&target, ".lock") == sibling(&canonical, ".lock") {
        None
    } else {
        Some(lock(&target)?)
    };
    remove_stale_temp_files(&canonical);
    if target != canonical {
        remove_stale_temp_files(&target);
    }
    let tmp = write_temp_file(&target, text)?;
    std::fs::rename(&tmp, &target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        anyhow::anyhow!("Could not replace {}: {e}", target.display())
    })
}

#[cfg(unix)]
fn running_as_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(not(unix))]
fn running_as_root() -> bool {
    false
}

/// On a Mac the agent runs as the user who joined (ADR-090): under `sudo`,
/// `~` is root's and the LaunchAgent is out of reach.
fn refuse_wrong_user(target: &Target) -> anyhow::Result<()> {
    if cfg!(target_os = "macos") && running_as_root() && target.data_dir.is_none() {
        anyhow::bail!(
            "On a Mac the agent runs as the user who joined, with its config in that user's \
             ~/.temps. Run `temps agent labels` without sudo."
        );
    }
    Ok(())
}

/// Appended to a read or write failure: who usually owns `agent.json`.
fn wrong_user_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        " Run this as the user who joined this Mac, without sudo."
    } else if running_as_root() {
        ""
    } else {
        " The agent service usually runs as root: try again with sudo."
    }
}

/// A `TEMPS_NODE_LABELS` in this shell matters only to a `temps agent`
/// started from it, never to the service.
fn shell_override_note() -> Option<String> {
    #[allow(
        clippy::disallowed_methods,
        reason = "diagnostic only: reports an override a foreground agent would read"
    )]
    let value = std::env::var(LABELS_ENV).ok()?;
    Some(format!(
        "{LABELS_ENV}={value} is set in this shell. A `temps agent` started from here would \
         use it instead of agent.json; the installed service does not see it."
    ))
}

/// Overrides of `agent.json` labels in the installed agent service, if that
/// service runs the agent from `data_dir` (canonical): one for another
/// directory does not read this `agent.json`. `Err` when the service could
/// not be checked: a change is then refused rather than written blind.
fn service_overrides(data_dir: &Path) -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    if cfg!(target_os = "macos") {
        if let Some(home) = dirs::home_dir() {
            let plist = super::agent_launchd::plist_path(&home);
            if let Ok(text) = std::fs::read_to_string(&plist) {
                let elsewhere = super::agent_launchd::installed_data_dir(&text)
                    .is_some_and(|dir| !same_dir(&dir, data_dir));
                if !elsewhere {
                    found.extend(
                        plist_override(&text).map(|what| format!("{} {what}", plist.display())),
                    );
                }
            }
        }
    } else if cfg!(target_os = "linux") && Path::new("/run/systemd/system").is_dir() {
        found.extend(systemd_override(
            super::agent_service::systemctl_query,
            data_dir,
        )?);
    }
    Ok(found)
}

/// Whether `dir` is `data_dir` (canonical), resolving `dir` when it exists.
fn same_dir(dir: &Path, data_dir: &Path) -> bool {
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()) == data_dir
}

/// The words of a `systemctl show` value. systemd quotes a word holding
/// whitespace or quotes as a whole, in double quotes with `\` escapes
/// (`"TEMPS_NODE_LABELS=zone=west coast"`); single quotes are honoured too.
fn show_words(value: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => word.extend(chars.next()),
            (Some(_), c) => word.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                in_word = true;
            }
            (None, '\\') => {
                word.extend(chars.next());
                in_word = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            (None, c) => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

/// Largest environment file read: they hold a few variables.
const MAX_ENVIRONMENT_FILE_BYTES: u64 = 1024 * 1024;

/// An environment file's text, read as a bounded regular file (a FIFO or a
/// huge file is refused, not waited on). A symlink is resolved first, as
/// systemd follows it.
fn read_environment_file(file: &Path) -> std::io::Result<String> {
    let resolved = std::fs::canonicalize(file)?;
    temps_node_agent::labels::read_regular_file(&resolved, MAX_ENVIRONMENT_FILE_BYTES)
        .map(|(text, _)| text)
}

/// The files an `EnvironmentFile=` entry names: systemd accepts a wildcard
/// pattern as well as a path.
fn environment_files(pattern: &str) -> Result<Vec<PathBuf>, String> {
    if !pattern.contains(['*', '?', '[']) {
        return Ok(vec![PathBuf::from(pattern)]);
    }
    let matches = glob::glob(pattern).map_err(|error| {
        format!("Could not expand the environment file pattern {pattern}: {error}")
    })?;
    matches
        .map(|entry| {
            entry.map_err(|error| {
                format!("Could not check a file matching the environment file pattern {pattern}: {error}")
            })
        })
        .collect()
}

/// What in a LaunchAgent plist overrides `agent.json` labels.
fn plist_override(plist: &str) -> Option<&'static str> {
    if plist.contains(&format!("<key>{LABELS_ENV}</key>")) {
        Some("sets TEMPS_NODE_LABELS for the agent, which overrides agent.json")
    } else if plist.contains("<string>--labels") {
        Some("starts the agent with --labels, which overrides agent.json")
    } else {
        None
    }
}

/// What in the loaded systemd unit (drop-ins and environment files
/// included) overrides `agent.json` labels. `query` runs `systemctl`; a
/// failed query, or an environment file that exists but cannot be read, is
/// an `Err`: the override cannot be ruled out.
fn systemd_override(
    query: impl Fn(&[&str]) -> Result<String, String>,
    data_dir: &Path,
) -> Result<Option<String>, String> {
    let service = "temps-agent.service";
    let show = query(&[
        "show",
        service,
        "-p",
        "Environment",
        "-p",
        "ExecStart",
        "-p",
        "EnvironmentFiles",
    ])
    .map_err(|error| {
        format!(
            "Could not check {service} for a {LABELS_ENV} or --labels override \
             (`systemctl show {service}` failed: {error})"
        )
    })?;
    // The environment files, in order, each read once: one that exists but
    // cannot be read is an error, since it could set either variable.
    let mut env_files: Vec<(PathBuf, String)> = Vec::new();
    for value in show
        .lines()
        .filter_map(|line| line.strip_prefix("EnvironmentFiles="))
    {
        // One `EnvironmentFiles=/path (ignore_errors=no)` line per entry;
        // the path may hold spaces.
        let pattern = value
            .rsplit_once(" (ignore_errors=")
            .map_or(value, |(path, _)| path);
        if !pattern.starts_with('/') {
            continue;
        }
        for file in environment_files(pattern)? {
            match read_environment_file(&file) {
                Ok(text) => env_files.push((file, text)),
                // A missing optional file sets nothing.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "Could not read {}, an environment file of {service}, to check it for \
                         {LABELS_ENV}: {error}.{}",
                        file.display(),
                        wrong_user_hint()
                    ))
                }
            }
        }
    }
    // A unit running the agent from another directory does not read this
    // agent.json, so its labels do not override it. As in systemd, the
    // environment files override `Environment=`, and a later assignment
    // wins. With no TEMPS_DATA_DIR at all the directory is not known, and
    // the unit is checked.
    let unit_dir = env_files
        .iter()
        .filter_map(|(_, text)| env_file_value(text, "TEMPS_DATA_DIR"))
        .next_back()
        .or_else(|| {
            show.lines()
                .filter_map(|line| line.strip_prefix("Environment="))
                .flat_map(show_words)
                .filter_map(|part| part.strip_prefix("TEMPS_DATA_DIR=").map(str::to_string))
                .next_back()
        })
        .map(PathBuf::from);
    if unit_dir.is_some_and(|dir| !same_dir(&dir, data_dir)) {
        return Ok(None);
    }
    for line in show.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "Environment"
                if show_words(value)
                    .iter()
                    .any(|part| part.starts_with("TEMPS_NODE_LABELS=")) =>
            {
                return Ok(Some(format!(
                    "{service} sets {LABELS_ENV} (see `systemctl cat {service}`), which \
                     overrides agent.json"
                )));
            }
            "ExecStart"
                if show_words(value)
                    .iter()
                    .any(|arg| arg == "--labels" || arg.starts_with("--labels=")) =>
            {
                return Ok(Some(format!(
                    "{service} starts the agent with --labels (see `systemctl cat {service}`), \
                     which overrides agent.json"
                )));
            }
            _ => {}
        }
    }
    if let Some((file, _)) = env_files
        .iter()
        .find(|(_, text)| env_file_value(text, LABELS_ENV).is_some())
    {
        return Ok(Some(format!(
            "{}, an environment file of {service}, sets {LABELS_ENV}, which overrides agent.json",
            file.display()
        )));
    }
    Ok(None)
}

/// The value the last assignment of `name` in an environment file gives
/// it, parsed as systemd parses the file (see [`env_file_assignments`]).
fn env_file_value(text: &str, name: &str) -> Option<String> {
    env_file_assignments(text)
        .into_iter()
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value)
        .next_back()
}

/// The assignments in an environment file, as systemd reads them: lines
/// starting with `#` or `;` are comments; `export ` before a name is
/// ignored; a value may be in double quotes (with `\` escapes), in single
/// quotes, or bare (`\` escapes the next character); a `\` at the end of a
/// line continues it on the next; whitespace around a bare value is dropped.
fn env_file_assignments(text: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut chars = text.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let Some(&first) = chars.peek() else {
            break;
        };
        if first == '#' || first == ';' {
            for c in chars.by_ref() {
                if c == '\n' {
                    break;
                }
            }
            continue;
        }
        let mut key = String::new();
        while let Some(c) = chars.next_if(|c| *c != '=' && *c != '\n') {
            key.push(c);
        }
        if chars.next() != Some('=') {
            continue;
        }
        let key = key.trim();
        let key = key.strip_prefix("export ").map_or(key, str::trim_start);
        let mut value = String::new();
        let mut quote: Option<char> = None;
        while chars.next_if(|c| *c == ' ' || *c == '\t').is_some() {}
        while let Some(c) = chars.next() {
            match (quote, c) {
                (None, '\n') => break,
                (Some(q), c) if c == q => quote = None,
                (Some('"') | None, '\\') => match chars.next() {
                    // A continued line.
                    Some('\n') | None => {}
                    Some(escaped) => value.push(escaped),
                },
                (Some(_), c) => value.push(c),
                (None, '"' | '\'') => quote = Some(c),
                (None, c) => value.push(c),
            }
        }
        let value = if quote.is_none() {
            value.trim_end().to_string()
        } else {
            value
        };
        found.push((key.to_string(), value));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration as ChronoDuration, Utc};

    const PLANE: &str = "https://cp.example.test";

    fn status(labels: serde_json::Value, origin: LabelsOrigin, age_secs: i64) -> LabelsStatus {
        LabelsStatus {
            node_id: 3,
            control_plane_url: Some(PLANE.to_string()),
            labels,
            origin,
            accepted_at: Utc::now() - ChronoDuration::seconds(age_secs),
            awaiting_approval: false,
            refused: None,
        }
    }

    #[test]
    fn only_a_record_of_the_new_labels_written_after_the_change_confirms_it() {
        let wanted = serde_json::json!({"temps.sh/role": "dedicated"});
        let since = Utc::now() - ChronoDuration::seconds(5);
        assert_eq!(confirmation(None, &wanted, since), Confirmation::Pending);
        // An old record of the same labels proves nothing about this write.
        let old = status(wanted.clone(), LabelsOrigin::AgentJson, 60);
        assert_eq!(
            confirmation(Some(&old), &wanted, since),
            Confirmation::Pending
        );
        let other = status(serde_json::json!({}), LabelsOrigin::AgentJson, 0);
        assert_eq!(
            confirmation(Some(&other), &wanted, since),
            Confirmation::Pending
        );
        let fresh = status(wanted.clone(), LabelsOrigin::AgentJson, 0);
        assert_eq!(
            confirmation(Some(&fresh), &wanted, since),
            Confirmation::Accepted(fresh.accepted_at)
        );
        let waiting = LabelsStatus {
            awaiting_approval: true,
            ..fresh
        };
        assert_eq!(
            confirmation(Some(&waiting), &wanted, since),
            Confirmation::AwaitingApproval
        );
        let not_kept = LabelsStatus {
            awaiting_approval: false,
            refused: Some("too many".to_string()),
            ..waiting
        };
        assert_eq!(
            confirmation(Some(&not_kept), &wanted, since),
            Confirmation::Refused("too many".to_string())
        );
    }

    #[test]
    fn a_fresh_report_from_a_pinned_agent_is_an_override() {
        let wanted = serde_json::json!({"gpu": "true"});
        let since = Utc::now() - ChronoDuration::seconds(5);
        let pinned = status(serde_json::json!({"zone": "a"}), LabelsOrigin::Override, 0);
        assert_eq!(
            confirmation(Some(&pinned), &wanted, since),
            Confirmation::Overridden(serde_json::json!({"zone": "a"}))
        );
        let worker = Worker {
            path: PathBuf::from("/x/agent.json"),
            data_dir: PathBuf::from("/x"),
            config: serde_json::json!({}),
            identity: FileIdentity::default(),
            _lock: None,
            node_id: Some(3),
            control_plane_url: Some(PLANE.to_string()),
            node_name: None,
        };
        let error = settled(&worker, Confirmation::Overridden(serde_json::json!({})))
            .unwrap_err()
            .to_string();
        assert!(error.contains("TEMPS_NODE_LABELS"), "{error}");
    }

    /// ADR-091 D6: an agent known to be pinned refuses the change before
    /// agent.json is touched.
    #[test]
    fn a_pinned_agents_record_refuses_the_change_before_writing() {
        if skip_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.json");
        let original =
            format!(r#"{{"node_id":3,"control_plane_url":"{PLANE}","labels":{{"zone":"a"}}}}"#);
        std::fs::write(&path, &original).unwrap();
        // A record from the same node ID on another control plane is not
        // this worker's.
        let mut elsewhere = status(serde_json::json!({"zone": "b"}), LabelsOrigin::AgentJson, 1);
        elsewhere.control_plane_url = Some("https://other.example.test".to_string());
        temps_node_agent::labels::record_accepted(dir.path(), &elsewhere).unwrap();
        assert!(Worker::load(
            &Target {
                data_dir: Some(dir.path().to_path_buf())
            },
            false
        )
        .unwrap()
        .status()
        .is_none());
        temps_node_agent::labels::record_accepted(
            dir.path(),
            &status(serde_json::json!({"zone": "a"}), LabelsOrigin::Override, 60),
        )
        .unwrap();
        let args = ApplyArgs {
            no_restart: true,
            target: Target {
                data_dir: Some(dir.path().to_path_buf()),
            },
        };
        let error = change(&args, |labels| {
            labels.insert("gpu".to_string(), serde_json::json!("true"));
            Ok(Vec::new())
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("nothing was changed"), "{error}");
        assert!(error.contains("labels-status.json"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn systemctl_show_values_split_into_words_as_systemd_quotes_them() {
        assert_eq!(
            show_words(r#"A=1 "B=two words" "C=say \"hi\"" 'D=x y'  E="#),
            ["A=1", "B=two words", r#"C=say "hi""#, "D=x y", "E="]
        );
        assert!(show_words("  ").is_empty());
    }

    #[test]
    fn overrides_in_the_systemd_unit_are_found() {
        let show = |text: &'static str| move |_: &[&str]| Ok::<_, String>(text.to_string());
        let root = Path::new("/root/.temps");
        let spaced_dir = Path::new("/srv/my temps");
        assert_eq!(
            systemd_override(show(
                "LoadState=loaded\nEnvironment=TEMPS_DATA_DIR=/root/.temps\nExecStart={ path=/usr/local/bin/temps ; argv[]=/usr/local/bin/temps agent ; }\nEnvironmentFiles=\n"
            ), root),
            Ok(None)
        );
        let env = systemd_override(
            show("Environment=TEMPS_DATA_DIR=/root/.temps TEMPS_NODE_LABELS=zone=a\n"),
            root,
        )
        .unwrap()
        .unwrap();
        assert!(env.contains("sets TEMPS_NODE_LABELS"), "{env}");
        // systemd uses the last TEMPS_DATA_DIR: a drop-in pointing the unit
        // at this worker makes its override this worker's.
        let redirected = systemd_override(
            show("Environment=TEMPS_DATA_DIR=/srv/other TEMPS_DATA_DIR=/root/.temps TEMPS_NODE_LABELS=zone=a\n"),
            root,
        )
        .unwrap();
        assert!(redirected.is_some());
        // An environment file overrides Environment=, as in systemd: one
        // pointing the unit at this worker makes its override this worker's.
        let files = tempfile::tempdir().unwrap();
        let redirect = files.path().join("redirect.env");
        std::fs::write(&redirect, "TEMPS_DATA_DIR=\"/root/.temps\"\n").unwrap();
        let text = format!(
            "Environment=TEMPS_DATA_DIR=/srv/other TEMPS_NODE_LABELS=zone=a\nEnvironmentFiles={} (ignore_errors=no)\n",
            redirect.display()
        );
        assert!(systemd_override(move |_: &[&str]| Ok(text.clone()), root)
            .unwrap()
            .is_some());
        // The environment file both moves the unit to this worker and pins
        // its labels: found, though Environment= names another directory.
        let moved = files.path().join("moved.env");
        std::fs::write(
            &moved,
            "TEMPS_DATA_DIR=/root/.temps\nTEMPS_NODE_LABELS=zone=a\n",
        )
        .unwrap();
        let text = format!(
            "Environment=TEMPS_DATA_DIR=/old\nEnvironmentFiles={} (ignore_errors=no)\n",
            moved.display()
        );
        let found = systemd_override(move |_: &[&str]| Ok(text.clone()), root)
            .unwrap()
            .unwrap();
        assert!(found.contains("moved.env"), "{found}");
        // An unrelated environment file does not hide which worker the unit
        // runs: a pinned worker A does not block editing worker B.
        let logging = files.path().join("logging.env");
        std::fs::write(&logging, "RUST_LOG=info\n").unwrap();
        let text = format!(
            "Environment=TEMPS_DATA_DIR=/srv/worker-a TEMPS_NODE_LABELS=zone=a\nEnvironmentFiles={} (ignore_errors=no)\n",
            logging.display()
        );
        assert_eq!(
            systemd_override(
                move |_: &[&str]| Ok(text.clone()),
                Path::new("/srv/worker-b")
            ),
            Ok(None)
        );
        assert_eq!(
            env_file_value(
                "A=1\nexport TEMPS_DATA_DIR='/x'\nTEMPS_DATA_DIR=/y\n",
                "TEMPS_DATA_DIR"
            ),
            Some("/y".to_string())
        );
        // systemd's syntax: escapes, quotes, continued lines, comments.
        for (text, want) in [
            ("TEMPS_DATA_DIR=/srv/my\\ temps\n", "/srv/my temps"),
            ("TEMPS_DATA_DIR=\"/srv/my temps\"\n", "/srv/my temps"),
            ("TEMPS_DATA_DIR='/srv/a\\b'\n", "/srv/a\\b"),
            ("TEMPS_DATA_DIR=\"/srv/\\\"q\\\"\"\n", "/srv/\"q\""),
            ("TEMPS_DATA_DIR=/srv/\\\nworker\n", "/srv/worker"),
            ("TEMPS_DATA_DIR = /srv/x   \n", "/srv/x"),
            (
                "# TEMPS_DATA_DIR=/no\n; TEMPS_DATA_DIR=/no\nTEMPS_DATA_DIR=/yes",
                "/yes",
            ),
        ] {
            assert_eq!(
                env_file_value(text, "TEMPS_DATA_DIR").as_deref(),
                Some(want),
                "{text:?}"
            );
        }
        assert_eq!(
            env_file_value("# TEMPS_DATA_DIR=/no\n", "TEMPS_DATA_DIR"),
            None
        );
        // An escaped space in the unit's directory: the override is this
        // worker's, not skipped as another directory's.
        let escaped = files.path().join("escaped.env");
        std::fs::write(&escaped, "TEMPS_DATA_DIR=/srv/my\\ temps\n").unwrap();
        let text = format!(
            "Environment=TEMPS_NODE_LABELS=zone=a\nEnvironmentFiles={} (ignore_errors=no)\n",
            escaped.display()
        );
        assert!(
            systemd_override(move |_: &[&str]| Ok(text.clone()), spaced_dir)
                .unwrap()
                .is_some()
        );

        // A unit running the agent from another directory does not read
        // this agent.json: its override is not this worker's.
        assert_eq!(
            systemd_override(
                show("Environment=TEMPS_DATA_DIR=/root/.temps TEMPS_NODE_LABELS=zone=a\n"),
                Path::new("/srv/second-worker")
            ),
            Ok(None)
        );
        // systemd quotes an assignment whose value holds a space.
        let quoted = systemd_override(show(
            "Environment=\"TEMPS_DATA_DIR=/srv/my temps\" \"TEMPS_NODE_LABELS=zone=west coast\"\n",
        ), spaced_dir)
        .unwrap()
        .unwrap();
        assert!(quoted.contains("sets TEMPS_NODE_LABELS"), "{quoted}");
        assert_eq!(
            systemd_override(
                show("Environment=\"TEMPS_DATA_DIR=/srv/my temps\"\n"),
                spaced_dir
            ),
            Ok(None)
        );
        let flag = systemd_override(show(
            "ExecStart={ path=/usr/local/bin/temps ; argv[]=/usr/local/bin/temps agent --labels zone=a ; }\n",
        ), root)
        .unwrap()
        .unwrap();
        assert!(flag.contains("--labels"), "{flag}");
        let quoted_flag = systemd_override(show(
            "ExecStart={ path=/usr/local/bin/temps ; argv[]=/usr/local/bin/temps agent \"--labels=zone=west coast\" ; }\n",
        ), root)
        .unwrap()
        .unwrap();
        assert!(quoted_flag.contains("--labels"), "{quoted_flag}");
        // An environment file, in a directory whose name holds a space.
        let dir = tempfile::tempdir().unwrap();
        let spaced = dir.path().join("unit env");
        std::fs::create_dir(&spaced).unwrap();
        let file = spaced.join("agent.env");
        std::fs::write(&file, "RUST_LOG=info\nexport TEMPS_NODE_LABELS=zone=a\n").unwrap();
        let text = format!("EnvironmentFiles={} (ignore_errors=no)\n", file.display());
        let from_file = systemd_override(move |_: &[&str]| Ok(text.clone()), root)
            .unwrap()
            .unwrap();
        assert!(from_file.contains("environment file"), "{from_file}");
        // systemd also takes a wildcard pattern: the files it matches count.
        let pattern = format!(
            "EnvironmentFiles={} (ignore_errors=yes)\n",
            spaced.join("*.env").display()
        );
        let from_pattern = systemd_override(move |_: &[&str]| Ok(pattern.clone()), root)
            .unwrap()
            .unwrap();
        assert!(from_pattern.contains("agent.env"), "{from_pattern}");
        // An optional file that does not exist sets nothing.
        let missing = format!(
            "EnvironmentFiles={} (ignore_errors=yes)\n",
            spaced.join("absent.env").display()
        );
        assert_eq!(
            systemd_override(move |_: &[&str]| Ok(missing.clone()), root),
            Ok(None)
        );
        // A FIFO named as an environment file is refused, not waited on.
        #[cfg(unix)]
        {
            let fifo = spaced.join("fifo.env");
            let c_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            // SAFETY: a valid NUL-terminated path; mkfifo has no other preconditions.
            assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
            let text = format!("EnvironmentFiles={} (ignore_errors=no)\n", fifo.display());
            let error = systemd_override(move |_: &[&str]| Ok(text.clone()), root).unwrap_err();
            assert!(error.contains("fifo.env"), "{error}");
        }
        // systemctl failing is not "no override": the change is refused.
        let error = systemd_override(|_: &[&str]| Err("timed out".to_string()), root).unwrap_err();
        assert!(error.contains("timed out"), "{error}");
    }

    #[test]
    fn overrides_in_the_launch_agent_are_found() {
        let plist = super::super::agent_launchd::render_plist(
            Path::new("/opt/temps/bin/temps"),
            Path::new("/Users/me/.temps"),
            Path::new("/usr/local/bin/docker"),
            Path::new("/Users/me/Library/Logs/Temps/agent.log"),
        )
        .unwrap();
        assert_eq!(
            plist_override(&plist),
            None,
            "the plist Temps writes pins nothing"
        );
        let with_env = plist.replace(
            "<key>PATH</key>",
            "<key>TEMPS_NODE_LABELS</key>\n    <string>zone=a</string>\n    <key>PATH</key>",
        );
        assert!(plist_override(&with_env)
            .unwrap()
            .contains("TEMPS_NODE_LABELS"));
        let with_flag = plist.replace(
            "<string>agent</string>",
            "<string>agent</string>\n    <string>--labels</string>",
        );
        assert!(plist_override(&with_flag).unwrap().contains("--labels"));
    }

    #[test]
    fn saved_labels_are_read_as_an_object() {
        let path = Path::new("/x/agent.json");
        assert!(saved_labels(&serde_json::json!({}), path)
            .unwrap()
            .is_empty());
        assert_eq!(
            saved_labels(&serde_json::json!({"labels": {"gpu": "true"}}), path)
                .unwrap()
                .len(),
            1
        );
        let error = saved_labels(&serde_json::json!({"labels": "gpu"}), path)
            .unwrap_err()
            .to_string();
        assert!(error.contains("not an object"), "{error}");
        assert_eq!(
            render(
                &saved_labels(&serde_json::json!({"labels": {"n": 1, "a": "b"}}), path).unwrap()
            ),
            vec!["a=b".to_string(), "n=1".to_string()]
        );
    }

    #[test]
    fn the_config_is_replaced_whole_owner_only_and_keeps_other_fields() {
        if skip_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.json");
        std::fs::write(&path, r#"{"token":"t","labels":{}}"#).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        // Another writer's temporary file is not this run's to touch.
        std::fs::write(path.with_extension("json.tmp"), "junk").unwrap();
        let file = read_agent_config(&path).unwrap();
        let mut config = file.value.clone();
        config["labels"] = serde_json::json!({"temps.sh/role": "dedicated"});
        write_config_atomically(&path, &config, file.identity).unwrap();
        let back = read_agent_config(&path).unwrap().value;
        assert_eq!(back["token"], "t");
        assert_eq!(back["labels"]["temps.sh/role"], "dedicated");
        assert_eq!(
            std::fs::read_to_string(path.with_extension("json.tmp")).unwrap(),
            "junk"
        );
        assert_eq!(
            own_temp_files(dir.path()),
            0,
            "nothing of this run's is left"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_planted_symlink_is_never_read_or_written_through() {
        if skip_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.json");
        std::fs::write(&victim, r#"{"token":"secret of another node"}"#).unwrap();
        let path = dir.path().join("agent.json");
        std::fs::write(&path, "{}").unwrap();
        // A symlink where the temporary file goes is replaced, not followed.
        std::os::unix::fs::symlink(&victim, path.with_extension("json.tmp")).unwrap();
        let file = read_agent_config(&path).unwrap();
        write_config_atomically(&path, &serde_json::json!({"labels": {}}), file.identity).unwrap();
        assert!(std::fs::read_to_string(&victim)
            .unwrap()
            .contains("another node"));
        assert!(std::fs::read_to_string(&path).unwrap().contains("labels"));
        // agent.json itself a symlink: not even read.
        let linked = dir.path().join("linked").join("agent.json");
        std::fs::create_dir(linked.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&victim, &linked).unwrap();
        let error = read_agent_config(&linked).err().unwrap().to_string();
        assert!(error.contains("symbolic link"), "{error}");
        assert!(!error.contains("another node"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_config_swapped_after_it_was_read_is_not_replaced() {
        if skip_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.json");
        std::fs::write(&path, r#"{"labels":{}}"#).unwrap();
        let file = read_agent_config(&path).unwrap();
        // Someone renames another file over agent.json in between.
        let other = dir.path().join("other.json");
        std::fs::write(&other, r#"{"mine":true}"#).unwrap();
        std::fs::rename(&other, &path).unwrap();
        let error = write_config_atomically(&path, &file.value, file.identity)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("changed while it was being edited"),
            "{error}"
        );
        assert!(std::fs::read_to_string(&path).unwrap().contains("mine"));
        assert_eq!(own_temp_files(dir.path()), 0);
    }

    #[test]
    fn a_config_written_in_place_after_it_was_read_is_not_replaced() {
        if skip_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.json");
        std::fs::write(&path, r#"{"labels":{}}"#).unwrap();
        let file = read_agent_config(&path).unwrap();
        // Rewritten in place (same inode), as `std::fs::write` does.
        std::fs::write(&path, r#"{"labels":{},"token":"new"}"#).unwrap();
        let error = write_config_atomically(&path, &file.value, file.identity)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("changed while it was being edited"),
            "{error}"
        );
        assert!(std::fs::read_to_string(&path).unwrap().contains("new"));
    }

    #[test]
    fn leftover_temp_files_are_removed_and_a_join_replaces_the_config_under_the_lock() {
        if skip_as_root() {
            return;
        }
        assert!(is_config_temp_name(
            "agent.json.42.1700000000000000000.tmp",
            "agent.json"
        ));
        // Another file's temporary file is not this one's.
        assert!(!is_config_temp_name("worker.json.42.17.tmp", "agent.json"));
        assert!(is_config_temp_name("worker.json.42.17.tmp", "worker.json"));
        assert_eq!(
            sibling(Path::new("/d/agent.conf"), ".lock"),
            Path::new("/d/agent.conf.lock")
        );
        for name in [
            "agent.json.tmp",
            "agent.json.x.1.tmp",
            "agent.json.1.2",
            "other.1.2.tmp",
        ] {
            assert!(!is_config_temp_name(name, "agent.json"), "{name}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.json");
        std::fs::write(&path, r#"{"labels":{},"token":"old"}"#).unwrap();
        let stale = dir.path().join("agent.json.42.17.tmp");
        std::fs::write(&stale, "{").unwrap();
        let unrelated = dir.path().join("agent.json.notes.tmp");
        std::fs::write(&unrelated, "keep").unwrap();
        let file = read_agent_config(&path).unwrap();
        write_config_atomically(&path, &file.value, file.identity).unwrap();
        assert!(!stale.exists(), "a crashed run's temp file is removed");
        assert!(
            unrelated.exists(),
            "only this command's temp files are removed"
        );

        // An edit that read the old enrollment, then a join: the edit can no
        // longer write the old config back.
        let edit = read_agent_config(&path).unwrap();
        replace_agent_config(&path, r#"{"labels":{},"token":"new"}"#).unwrap();
        assert!(write_config_atomically(&path, &edit.value, edit.identity).is_err());
        assert!(std::fs::read_to_string(&path).unwrap().contains("new"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // A join waits for an edit holding the lock, past the time an edit
        // would give up, and never writes without it.
        let held = lock_agent_config(&path).unwrap();
        let writer = {
            let path = path.clone();
            std::thread::spawn(move || replace_agent_config(&path, r#"{"token":"third"}"#))
        };
        std::thread::sleep(LOCK_WAIT + Duration::from_millis(500));
        assert!(!writer.is_finished(), "join is still waiting for the lock");
        assert!(std::fs::read_to_string(&path).unwrap().contains("new"));
        drop(held);
        writer.join().unwrap().unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("third"));
    }

    #[test]
    fn a_root_edit_takes_only_an_owner_only_root_config() {
        assert_eq!(root_edit_problem(0, 0o100600), None);
        assert_eq!(root_edit_problem(0, 0o100644), None);
        assert!(root_edit_problem(1000, 0o100600)
            .unwrap()
            .contains("uid 1000"));
        for mode in [0o100660, 0o100606, 0o100666] {
            let why = root_edit_problem(0, mode).unwrap();
            assert!(why.contains("chmod 600"), "{mode:o}: {why}");
        }
    }

    /// A record the agent wrote but the CLI cannot read (larger than its
    /// limit) still means the agent reloads by itself: `set` waits for it
    /// rather than restart it.
    #[test]
    fn an_unreadable_record_still_means_the_agent_reloads() {
        if skip_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("agent.json"),
            format!(r#"{{"node_id":3,"control_plane_url":"{PLANE}","labels":{{}}}}"#),
        )
        .unwrap();
        let target = Target {
            data_dir: Some(dir.path().to_path_buf()),
        };
        let worker = Worker::load(&target, false).unwrap();
        assert!(!worker.reloads(), "no record: an older agent");
        let status_path = dir.path().join(temps_node_agent::labels::STATUS_FILE);
        let huge = "x".repeat(temps_node_agent::labels::MAX_STATUS_BYTES as usize + 1);
        std::fs::write(&status_path, format!(r#"{{"node_id":3,"pad":"{huge}"}}"#)).unwrap();
        assert!(worker.status().is_none());
        assert!(worker.unreadable_status());
        assert!(worker.reloads());
        // A readable record of another node is not this agent's.
        let mut other = status(serde_json::json!({}), LabelsOrigin::AgentJson, 1);
        other.node_id = 9;
        temps_node_agent::labels::record_accepted(dir.path(), &other).unwrap();
        assert!(!worker.reloads());
    }

    #[cfg(unix)]
    #[test]
    fn a_root_join_saves_only_where_root_alone_controls_the_directory() {
        // A user's directory (the temporary one here): refused as root,
        // before anything is registered.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker").join("agent.json");
        let error = check_join_target_as(&path, true).unwrap_err().to_string();
        assert!(
            error.contains("Refusing to save the agent config"),
            "{error}"
        );
        assert!(check_join_target_as(&path, false).is_ok());
        // A directory still to be created under a root-owned one is checked
        // by its nearest existing parent.
        let under_root = Path::new("/etc/temps-join-check-absent/agent.json");
        if std::fs::metadata("/etc").is_ok_and(|meta| {
            use std::os::unix::fs::MetadataExt;
            meta.uid() == 0 && meta.mode() & 0o022 == 0
        }) {
            check_join_target_as(under_root, true).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_join_keeps_a_symlinked_config_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let managed = dir.path().join("managed");
        std::fs::create_dir(&managed).unwrap();
        let real = managed.join("agent.json");
        std::fs::write(&real, r#"{"token":"old"}"#).unwrap();
        let worker = dir.path().join("worker");
        std::fs::create_dir(&worker).unwrap();
        let link = worker.join("agent.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // An edit of the target directly (`--data-dir managed`) holds the
        // target's lock: the join waits for it, though it locks the link's
        // directory too.
        let held = lock_agent_config(&real).unwrap();
        let writer = {
            let link = link.clone();
            std::thread::spawn(move || replace_agent_config(&link, r#"{"token":"new"}"#))
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(!writer.is_finished(), "join waits for the target's lock");
        assert!(std::fs::read_to_string(&real).unwrap().contains("old"));
        drop(held);
        writer.join().unwrap().unwrap();
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(std::fs::read_to_string(&real).unwrap().contains("new"));
        // A link to another file in the same directory: two locks, not the
        // same one twice (which would wait on itself).
        let conf = worker.join("agent.conf");
        std::fs::write(&conf, r#"{"token":"old"}"#).unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&conf, &link).unwrap();
        let started = std::time::Instant::now();
        replace_agent_config(&link, r#"{"token":"same-dir"}"#).unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(std::fs::read_to_string(&conf).unwrap().contains("same-dir"));
        // A link to `worker.json` beside another worker's own agent.json:
        // join cleans up only `worker.json`'s leftovers, never the temporary
        // file an edit of that agent.json (under its own lock) has in flight.
        let worker_json = managed.join("worker.json");
        std::fs::write(&worker_json, r#"{"token":"old"}"#).unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&worker_json, &link).unwrap();
        let in_flight = managed.join("agent.json.7.8.tmp");
        std::fs::write(&in_flight, "{").unwrap();
        let leftover = managed.join("worker.json.7.8.tmp");
        std::fs::write(&leftover, "{").unwrap();
        replace_agent_config(&link, r#"{"token":"worker"}"#).unwrap();
        assert!(in_flight.exists(), "another file's temp file is left alone");
        assert!(!leftover.exists(), "this file's leftover is removed");
        assert!(std::fs::read_to_string(&worker_json)
            .unwrap()
            .contains("worker"));
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // A dangling link is an error naming it, not a silent new file.
        std::fs::remove_file(&real).unwrap();
        let error = replace_agent_config(&link, "{}").unwrap_err().to_string();
        assert!(error.contains("symbolic link"), "{error}");
    }

    /// A root run refuses the world-writable temporary directory these tests
    /// use, by design (see `read_agent_config`).
    fn skip_as_root() -> bool {
        let root = running_as_root();
        if root {
            eprintln!("skipped: runs as root");
        }
        root
    }

    /// Temporary files [`write_config_atomically`] names after its process.
    fn own_temp_files(dir: &Path) -> usize {
        let prefix = format!("agent.json.{}.", std::process::id());
        std::fs::read_dir(dir)
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&prefix)
            })
            .count()
    }

    /// Two `temps agent labels set` runs overlapping: the second reads
    /// agent.json only after the first has replaced it, so neither loses
    /// the other's label and neither removes the other's temporary file.
    #[test]
    fn overlapping_label_edits_both_survive() {
        if skip_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.json");
        std::fs::write(&path, r#"{"node_id":3,"token":"t","labels":{}}"#).unwrap();
        let target = Target {
            data_dir: Some(dir.path().to_path_buf()),
        };
        let (editing, started) = std::sync::mpsc::channel();
        let first = {
            let target = target.clone();
            std::thread::spawn(move || {
                let mut worker = Worker::load(&target, true).unwrap();
                save_labels(&mut worker, |labels| {
                    // The second edit starts while this one holds its
                    // snapshot of the labels.
                    editing.send(()).unwrap();
                    std::thread::sleep(Duration::from_millis(300));
                    labels.insert("gpu".to_string(), serde_json::json!("true"));
                    Ok(Vec::new())
                })
                .unwrap()
            })
        };
        started.recv().unwrap();
        let mut worker = Worker::load(&target, true).unwrap();
        let second = save_labels(&mut worker, |labels| {
            labels.insert("zone".to_string(), serde_json::json!("a"));
            Ok(Vec::new())
        })
        .unwrap();
        assert!(first.join().unwrap().is_some());
        assert!(second.is_some());
        let saved = read_agent_config(&path).unwrap().value;
        assert_eq!(
            saved["labels"],
            serde_json::json!({"gpu": "true", "zone": "a"})
        );
        assert_eq!(saved["token"], "t");
        assert_eq!(own_temp_files(dir.path()), 0);
    }

    #[test]
    fn overlapping_edits_take_turns_on_the_lock() {
        if skip_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.json");
        std::fs::write(&path, r#"{"labels":{}}"#).unwrap();
        let held = lock_agent_config(&path).unwrap();
        let error = lock_agent_config_within(&path, Duration::from_millis(300))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("is editing"), "{error}");
        drop(held);
        assert!(lock_agent_config_within(&path, Duration::from_millis(300)).is_ok());
    }

    #[test]
    fn a_failed_write_leaves_the_config_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        // The parent of the temp file does not exist: open fails.
        let path = dir.path().join("missing").join("agent.json");
        let identity = FileIdentity::default();
        let error = write_config_atomically(&path, &serde_json::json!({}), identity)
            .unwrap_err()
            .to_string();
        assert!(error.contains("Could not write"), "{error}");
    }
}
