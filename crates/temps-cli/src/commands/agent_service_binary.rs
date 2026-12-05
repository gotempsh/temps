// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Where `temps-agent.service` runs Temps from, and whether SELinux lets
//! systemd execute it.
//!
//! `scripts/install.sh` run as root used to put the binary in
//! `/root/.temps/bin`. On an SELinux-enforcing host (Rocky, Alma, RHEL,
//! Fedora) files there are labelled `admin_home_t`, which systemd (`init_t`)
//! may not execute: the unit fails with `status=203/EXEC` on every start. So
//! an install that would point the unit into a home directory copies the
//! binary to [`SYSTEM_BINARY`] instead, where new files are `bin_t`, and
//! leaves a symlink behind so `temps upgrade` run through the old path
//! replaces the binary the service runs. The decisions are pure and tested;
//! the host is read and changed only by the functions at the bottom.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::agent_service::TrustedPath;

/// Where the service runs Temps from when the binary it was installed with
/// lives somewhere systemd may not execute. `/usr/local/bin` exists on every
/// supported distribution and is labelled `bin_t` on SELinux hosts, so a file
/// created in it is too; `temps upgrade` stages its replacement in the same
/// directory, so an upgraded binary keeps that label.
pub(super) const SYSTEM_BINARY: &str = "/usr/local/bin/temps";

/// Directories whose programs systemd can execute on any distribution,
/// SELinux enforcing included (`bin_t`).
const SYSTEM_BIN_DIRS: [&str; 6] = [
    "/usr/bin",
    "/usr/sbin",
    "/usr/local/bin",
    "/usr/local/sbin",
    "/bin",
    "/sbin",
];

/// Guest agents that `temps upgrade` and the sandbox setups look for beside
/// the Temps binary; a relocation brings them along.
const SIBLINGS: [&str; 2] = [
    crate::commands::upgrade::VM_AGENT_BINARY_NAME,
    temps_sandbox_providers::PTY_AGENT_BINARY_NAME,
];

/// Where the service will run Temps from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BinaryPlan {
    /// The binary already lives where systemd can execute it, or the operator
    /// chose it with `--binary`.
    InPlace(PathBuf),
    /// Copy `from` to `to` and run `to`; `from` becomes a symlink to `to`.
    Relocate { from: PathBuf, to: PathBuf },
}

impl BinaryPlan {
    /// The path the unit's `ExecStart=` names.
    pub(super) fn service_binary(&self) -> &Path {
        match self {
            Self::InPlace(binary) => binary,
            Self::Relocate { to, .. } => to,
        }
    }

    /// What a root install must find root's, with every directory above it,
    /// before it runs or copies anything: the binary it runs, or, for a
    /// relocation, both the binary it copies (whoever could swap it would
    /// choose what the copy holds) and the directory the copy goes into.
    pub(super) fn paths_to_trust(&self) -> Vec<(TrustedPath, &Path)> {
        match self {
            Self::InPlace(binary) => vec![(TrustedPath::Binary, binary.as_path())],
            Self::Relocate { from, to } => vec![
                (TrustedPath::Binary, from.as_path()),
                (TrustedPath::BinaryDir, to.parent().unwrap_or(to)),
            ],
        }
    }
}

/// Where the service runs `binary` (canonical) from. An explicit `--binary`
/// is the operator's choice and is kept; otherwise a binary outside the
/// standard system directories (typically `~/.temps/bin`) is relocated to
/// [`SYSTEM_BINARY`].
pub(super) fn plan_service_binary(binary: &Path, explicit: bool) -> BinaryPlan {
    if explicit || in_system_bin_dir(binary) {
        BinaryPlan::InPlace(binary.to_path_buf())
    } else {
        BinaryPlan::Relocate {
            from: binary.to_path_buf(),
            to: PathBuf::from(SYSTEM_BINARY),
        }
    }
}

/// Follow the symlinks in a relocation's target directory, so the ownership
/// check walks the directories the copy really lands in and the unit names
/// the path `temps join` later finds canonical. A target that turns out to be
/// the source itself (`/usr/local/bin` linking to the directory the binary is
/// in) is run in place rather than replaced with a link to itself.
pub(super) fn resolve_target(plan: BinaryPlan) -> Result<BinaryPlan, BinaryInstallError> {
    let BinaryPlan::Relocate { from, to } = plan else {
        return Ok(plan);
    };
    let (Some(dir), Some(name)) = (to.parent(), to.file_name()) else {
        return Err(BinaryInstallError::Inspect {
            source: io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} has no parent directory", to.display()),
            ),
            from,
            to,
        });
    };
    let resolved = match fs::canonicalize(dir) {
        Ok(dir) => dir.join(name),
        Err(source) => return Err(BinaryInstallError::Inspect { from, to, source }),
    };
    Ok(if resolved == from {
        BinaryPlan::InPlace(from)
    } else {
        BinaryPlan::Relocate { from, to: resolved }
    })
}

fn in_system_bin_dir(binary: &Path) -> bool {
    binary.parent().is_some_and(|dir| {
        SYSTEM_BIN_DIRS
            .iter()
            .any(|system| Path::new(system) == dir)
    })
}

/// What is at the relocation target before anything is copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Destination {
    Missing,
    /// Holds the same bytes as the binary being installed, executable by
    /// everyone.
    Same,
    /// The same bytes, but not executable (say mode 0644): systemd and the
    /// old command could not run it.
    SameNotExecutable,
    /// A symlink that resolves to the binary being installed.
    LinksToSource,
    /// A different file, which the installed agent unit already runs (an
    /// earlier relocation, since upgraded through another path).
    RunByAgentUnit,
    /// A different file the agent unit does not run: someone else's.
    Foreign,
}

/// What to do at the relocation target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CopyStep {
    Copy,
    /// It already holds this binary.
    Keep,
    /// Leave it alone and stop: it is not ours to replace.
    Refuse,
}

pub(super) fn copy_step(destination: Destination) -> CopyStep {
    match destination {
        Destination::Missing
        | Destination::LinksToSource
        | Destination::SameNotExecutable
        | Destination::RunByAgentUnit => CopyStep::Copy,
        Destination::Same => CopyStep::Keep,
        Destination::Foreign => CopyStep::Refuse,
    }
}

/// Why the binary could not be put where the service runs it from.
#[derive(Debug, thiserror::Error)]
pub(super) enum BinaryInstallError {
    #[error(
        "refusing to replace {}: it is a different program from {} and the agent service does \
         not run it. Run the agent from that one (`sudo {} agent service install`), put this \
         build there yourself (`sudo install -m 0755 {} {}`) and rerun, or pass --binary with a \
         path systemd can execute",
        to.display(), from.display(), to.display(), from.display(), to.display()
    )]
    DestinationTaken { from: PathBuf, to: PathBuf },
    #[error("could not inspect {} before installing {} there: {source}", to.display(), from.display())]
    Inspect {
        from: PathBuf,
        to: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("could not copy {} to {}: {source}", from.display(), to.display())]
    Copy {
        from: PathBuf,
        to: PathBuf,
        #[source]
        source: io::Error,
    },
    /// The binary at the target, kept or just copied, failed the ownership
    /// check; `from` was left as it was.
    #[error("{reason}")]
    Untrusted { to: PathBuf, reason: String },
}

/// What a relocation did, for the install's output.
#[derive(Debug, Default)]
pub(super) struct Relocated {
    pub copied: bool,
    /// The old path now links to the new one.
    pub linked: bool,
    /// Problems that did not stop the install.
    pub warnings: Vec<String>,
}

/// Carry out `plan` (root only). `unit_binary` is what the installed agent
/// unit runs today, if there is one. `trust` is the ownership check for a
/// binary the root service may run: the target must pass it before the old
/// path is replaced with a link to it, and a guest agent before it is copied
/// beside it.
pub(super) fn apply(
    plan: &BinaryPlan,
    unit_binary: Option<&Path>,
    trust: impl Fn(&Path) -> Result<(), String>,
) -> Result<Relocated, BinaryInstallError> {
    let BinaryPlan::Relocate { from, to } = plan else {
        return Ok(Relocated::default());
    };
    let destination = inspect_destination(from, to, unit_binary).map_err(|source| {
        BinaryInstallError::Inspect {
            from: from.clone(),
            to: to.clone(),
            source,
        }
    })?;
    let mut relocated = Relocated::default();
    match copy_step(destination) {
        CopyStep::Refuse => {
            return Err(BinaryInstallError::DestinationTaken {
                from: from.clone(),
                to: to.clone(),
            })
        }
        CopyStep::Keep => {}
        CopyStep::Copy => {
            copy_executable(from, to).map_err(|source| BinaryInstallError::Copy {
                from: from.clone(),
                to: to.clone(),
                source,
            })?;
            relocated.copied = true;
        }
    }
    // A kept copy is whatever was there; check it before the old path, which
    // works today, is pointed at it.
    trust(to).map_err(|reason| BinaryInstallError::Untrusted {
        to: to.clone(),
        reason,
    })?;
    if let Some(warning) = restore_label(to) {
        relocated.warnings.push(warning);
    }
    if let (Some(from_dir), Some(to_dir)) = (from.parent(), to.parent()) {
        for name in SIBLINGS {
            if let Some(warning) = copy_sibling(&from_dir.join(name), &to_dir.join(name), &trust) {
                relocated.warnings.push(warning);
            }
        }
    }
    match link_back(from, to) {
        Ok(()) => relocated.linked = true,
        Err(error) => relocated.warnings.push(format!(
            "could not replace {} with a link to {} ({error}). `temps upgrade` run from {} \
             will not upgrade the service's binary; upgrade with `sudo {} upgrade`",
            from.display(),
            to.display(),
            from.display(),
            to.display()
        )),
    }
    Ok(relocated)
}

/// Copy the guest agent `sibling` (beside the source) to `target` (beside
/// the copy). Sandbox setup uses a guest agent it finds beside Temps instead
/// of the release's, so one that cannot be trusted is not copied, and a
/// failed copy does not leave an older one there. Returns a warning when it
/// did not copy.
fn copy_sibling(
    sibling: &Path,
    target: &Path,
    trust: &impl Fn(&Path) -> Result<(), String>,
) -> Option<String> {
    // Follow a symlink: what is copied is what it points at, so that is what
    // must be root's.
    let resolved = fs::canonicalize(sibling)
        .ok()
        .filter(|path| path.is_file())?;
    // Keep a copy already there only if it is a real, executable file only
    // root can change: an identical symlink to someone's file, or one they
    // own, would let them change the agent later.
    let keep = fs::symlink_metadata(target).is_ok_and(|metadata| executable_by_everyone(&metadata))
        && trust(target).is_ok()
        && same_contents(&resolved, target).unwrap_or(false);
    if keep {
        return None;
    }
    let problem = match trust(&resolved) {
        Err(reason) => format!("did not copy {}: {reason}", sibling.display()),
        Ok(()) => match copy_executable(&resolved, target) {
            Ok(()) => return None,
            Err(error) => format!(
                "could not copy {} to {} ({error})",
                sibling.display(),
                target.display()
            ),
        },
    };
    Some(match fs::remove_file(target) {
        Ok(()) => format!(
            "{problem}; removed the older {} so sandbox setup fetches it from the release",
            target.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            format!("{problem}; sandbox setup fetches it from the release instead")
        }
        Err(error) => format!(
            "{problem}, and the older {} could not be removed ({error}): sandbox setup would \
             use it, so remove it to have the release's fetched instead",
            target.display()
        ),
    })
}

fn inspect_destination(
    from: &Path,
    to: &Path,
    unit_binary: Option<&Path>,
) -> io::Result<Destination> {
    let metadata = match fs::symlink_metadata(to) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Destination::Missing),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() {
        if fs::canonicalize(to).is_ok_and(|target| target == from) {
            return Ok(Destination::LinksToSource);
        }
    } else if same_contents(from, to)? {
        return Ok(if executable_by_everyone(&metadata) {
            Destination::Same
        } else {
            Destination::SameNotExecutable
        });
    }
    Ok(if unit_binary == Some(to) {
        Destination::RunByAgentUnit
    } else {
        Destination::Foreign
    })
}

/// Whether `a` and `b` hold the same bytes, read in chunks so comparing the
/// Temps binary does not load it into memory. A missing `b` is "no".
fn same_contents(a: &Path, b: &Path) -> io::Result<bool> {
    use std::io::Read;
    let mut fb = match fs::File::open(b) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut fa = fs::File::open(a)?;
    if fa.metadata()?.len() != fb.metadata()?.len() {
        return Ok(false);
    }
    let (mut chunk_a, mut chunk_b) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let read = fa.read(&mut chunk_a)?;
        if read == 0 {
            return Ok(true);
        }
        fb.read_exact(&mut chunk_b[..read])?;
        if chunk_a[..read] != chunk_b[..read] {
            return Ok(false);
        }
    }
}

/// Copy `from` over `to` atomically: staged beside `to` (so it takes that
/// directory's SELinux label), mode 0755, synced, then renamed.
fn copy_executable(from: &Path, to: &Path) -> io::Result<()> {
    let dir = to.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no parent directory", to.display()),
        )
    })?;
    let mut staged = tempfile::Builder::new()
        .prefix(".temps-agent-install.")
        .tempfile_in(dir)?;
    let mut source = fs::File::open(from)?;
    io::copy(&mut source, staged.as_file_mut())?;
    set_executable(staged.as_file())?;
    staged.as_file().sync_all()?;
    staged.persist(to).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(unix)]
fn executable_by_everyone(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.is_file() && metadata.permissions().mode() & 0o111 == 0o111
}

#[cfg(not(unix))]
fn executable_by_everyone(metadata: &fs::Metadata) -> bool {
    metadata.is_file()
}

#[cfg(unix)]
fn set_executable(file: &fs::File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn set_executable(_file: &fs::File) -> io::Result<()> {
    Ok(())
}

/// Replace `from` with a symlink to `to`, atomically.
#[cfg(unix)]
fn link_back(from: &Path, to: &Path) -> io::Result<()> {
    let temporary = from.with_file_name(format!(".temps-agent-link.{}", std::process::id()));
    let _ = fs::remove_file(&temporary);
    std::os::unix::fs::symlink(to, &temporary)?;
    fs::rename(&temporary, from).inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })
}

#[cfg(not(unix))]
fn link_back(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "symlinks need a Unix host",
    ))
}

/// Reset `path` to its default SELinux label when `restorecon` is installed
/// (it is on a stock Rocky/RHEL host). A file created in `/usr/local/bin`
/// already inherits `bin_t`; this covers a directory relabelled by hand.
/// Returns a warning when it ran and failed.
fn restore_label(path: &Path) -> Option<String> {
    if selinux_mode(&read_enforce()) == SelinuxMode::Disabled {
        return None;
    }
    let program = ["/usr/sbin/restorecon", "/sbin/restorecon"]
        .into_iter()
        .find(|candidate| Path::new(candidate).is_file())?;
    let mut command = std::process::Command::new(program);
    command.arg(path);
    match temps_wireguard::vm::output_within(command, None, Duration::from_secs(15)) {
        Ok(Some(output)) if output.status.success() => None,
        Ok(Some(output)) => Some(format!(
            "restorecon {} failed ({}): {}",
            path.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Ok(None) => Some(format!("restorecon {} timed out", path.display())),
        Err(error) => Some(format!("could not run restorecon: {error}")),
    }
}

/// The host's SELinux mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SelinuxMode {
    Disabled,
    Permissive,
    Enforcing,
}

/// The contents of `/sys/fs/selinux/enforce`, or `None` without SELinux.
fn read_enforce() -> Option<String> {
    fs::read_to_string("/sys/fs/selinux/enforce").ok()
}

pub(super) fn selinux_mode(enforce: &Option<String>) -> SelinuxMode {
    match enforce.as_deref().map(str::trim) {
        Some("1") => SelinuxMode::Enforcing,
        Some(_) => SelinuxMode::Permissive,
        None => SelinuxMode::Disabled,
    }
}

/// The SELinux type in a context such as `system_u:object_r:bin_t:s0`.
pub(super) fn context_type(context: &str) -> Option<&str> {
    context
        .trim_end_matches('\0')
        .split(':')
        .nth(2)
        .filter(|kind| !kind.is_empty())
}

/// Whether systemd (`init_t`) may execute a file of an SELinux type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Executability {
    Executable,
    NotExecutable,
    /// A type this check does not know; the start check still catches a
    /// denial.
    Unknown,
}

pub(super) fn executability(kind: &str) -> Executability {
    const EXECUTABLE: [&str; 3] = ["bin_t", "usr_t", "shell_exec_t"];
    // What home directories, temporary and unlabelled files get.
    const NOT_EXECUTABLE: [&str; 8] = [
        "admin_home_t",
        "user_home_t",
        "user_home_dir_t",
        "home_root_t",
        "tmp_t",
        "user_tmp_t",
        "default_t",
        "unlabeled_t",
    ];
    if EXECUTABLE.contains(&kind) || kind.ends_with("_exec_t") {
        Executability::Executable
    } else if NOT_EXECUTABLE.contains(&kind) {
        Executability::NotExecutable
    } else {
        Executability::Unknown
    }
}

/// A binary's SELinux standing on this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BinaryLabel {
    pub mode: SelinuxMode,
    /// Its full context, when SELinux labels it.
    pub context: Option<String>,
}

impl BinaryLabel {
    pub(super) fn kind(&self) -> Option<&str> {
        self.context.as_deref().and_then(context_type)
    }

    /// SELinux is enforcing and the label is one systemd may not execute.
    pub(super) fn blocks_systemd(&self) -> bool {
        self.mode == SelinuxMode::Enforcing
            && self.kind().map(executability) == Some(Executability::NotExecutable)
    }
}

/// Read `binary`'s label from the host. Needs no SELinux tools: the mode
/// comes from selinuxfs and the context from the `security.selinux` xattr.
pub(super) fn probe_label(binary: &Path) -> BinaryLabel {
    let mode = selinux_mode(&read_enforce());
    let context = match mode {
        SelinuxMode::Disabled => None,
        SelinuxMode::Permissive | SelinuxMode::Enforcing => file_context(binary),
    };
    BinaryLabel { mode, context }
}

#[cfg(target_os = "linux")]
fn file_context(path: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let name = c"security.selinux";
    let mut buffer = vec![0u8; 256];
    // SAFETY: both strings are NUL-terminated and outlive the call, and the
    // buffer pointer and length describe a live allocation the kernel writes
    // at most `buffer.len()` bytes into.
    let length = unsafe {
        libc::getxattr(
            path.as_ptr(),
            name.as_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    let length = usize::try_from(length).ok()?;
    buffer.truncate(length);
    let context = String::from_utf8(buffer).ok()?;
    let context = context.trim_end_matches('\0').trim();
    (!context.is_empty()).then(|| context.to_string())
}

#[cfg(not(target_os = "linux"))]
fn file_context(_path: &Path) -> Option<String> {
    None
}

/// The fix for a binary systemd may not execute, as commands: copy it to
/// [`SYSTEM_BINARY`] and reinstall the service for the same data directory
/// (`None` when it is not known), or, for a binary already there, restore
/// its label and restart.
pub(super) fn relocation_fix(binary: &Path, data_dir: Option<&Path>) -> String {
    use super::agent_service::{shell_quoted, SERVICE_NAME};
    if binary == Path::new(SYSTEM_BINARY) {
        return format!(
            "sudo restorecon -v {SYSTEM_BINARY} && sudo systemctl restart {SERVICE_NAME}"
        );
    }
    let data_dir = data_dir
        .map(|dir| format!(" --data-dir {}", shell_quoted(dir)))
        .unwrap_or_default();
    format!(
        "sudo install -m 0755 {binary} {SYSTEM_BINARY} && sudo {SYSTEM_BINARY} agent service \
         install --binary {SYSTEM_BINARY}{data_dir}",
        binary = shell_quoted(binary)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_binary_in_a_home_directory_is_relocated_to_a_system_path() {
        for home in ["/root/.temps/bin/temps", "/home/someone/.temps/bin/temps"] {
            let plan = plan_service_binary(Path::new(home), false);
            assert_eq!(
                plan,
                BinaryPlan::Relocate {
                    from: PathBuf::from(home),
                    to: PathBuf::from("/usr/local/bin/temps"),
                }
            );
            assert_eq!(plan.service_binary(), Path::new("/usr/local/bin/temps"));
        }
    }

    #[test]
    fn a_binary_in_a_system_directory_stays_where_it_is() {
        for system in ["/usr/local/bin/temps", "/usr/bin/temps", "/usr/sbin/temps"] {
            let plan = plan_service_binary(Path::new(system), false);
            assert_eq!(plan, BinaryPlan::InPlace(PathBuf::from(system)));
            assert_eq!(plan.service_binary(), Path::new(system));
        }
        // Only the directory itself counts, not a subdirectory of it.
        assert!(matches!(
            plan_service_binary(Path::new("/usr/local/bin/extra/temps"), false),
            BinaryPlan::Relocate { .. }
        ));
    }

    #[test]
    fn an_explicit_binary_is_the_operators_choice() {
        let plan = plan_service_binary(Path::new("/root/.temps/bin/temps"), true);
        assert_eq!(
            plan,
            BinaryPlan::InPlace(PathBuf::from("/root/.temps/bin/temps"))
        );
    }

    #[test]
    fn only_a_target_that_is_ours_or_absent_is_overwritten() {
        assert_eq!(copy_step(Destination::Missing), CopyStep::Copy);
        assert_eq!(copy_step(Destination::LinksToSource), CopyStep::Copy);
        assert_eq!(copy_step(Destination::RunByAgentUnit), CopyStep::Copy);
        assert_eq!(copy_step(Destination::SameNotExecutable), CopyStep::Copy);
        assert_eq!(copy_step(Destination::Same), CopyStep::Keep);
        assert_eq!(copy_step(Destination::Foreign), CopyStep::Refuse);
    }

    fn trusted(_path: &Path) -> Result<(), String> {
        Ok(())
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_relocation_trusts_the_binary_it_copies_and_the_directory_it_copies_into() {
        let plan = plan_service_binary(Path::new("/home/someone/.temps/bin/temps"), false);
        assert_eq!(
            plan.paths_to_trust(),
            vec![
                (
                    TrustedPath::Binary,
                    Path::new("/home/someone/.temps/bin/temps")
                ),
                (TrustedPath::BinaryDir, Path::new("/usr/local/bin")),
            ]
        );
        let in_place = plan_service_binary(Path::new("/usr/bin/temps"), false);
        assert_eq!(
            in_place.paths_to_trust(),
            vec![(TrustedPath::Binary, Path::new("/usr/bin/temps"))]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_target_directory_is_resolved_and_one_that_is_the_source_runs_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let real_bin = root.join("opt/temps/bin");
        fs::create_dir_all(&real_bin).unwrap();
        let linked_bin = root.join("local-bin");
        std::os::unix::fs::symlink(&real_bin, &linked_bin).unwrap();
        let home = root.join("home/.temps/bin/temps");

        // The copy lands in the directory the link points at: that is what
        // the ownership check walks and what the unit names.
        let plan = resolve_target(BinaryPlan::Relocate {
            from: home.clone(),
            to: linked_bin.join("temps"),
        })
        .unwrap();
        assert_eq!(
            plan,
            BinaryPlan::Relocate {
                from: home,
                to: real_bin.join("temps"),
            }
        );

        // The source already is the target: replacing it with a link to
        // itself would destroy it.
        let source = real_bin.join("temps");
        fs::write(&source, b"build").unwrap();
        let plan = resolve_target(BinaryPlan::Relocate {
            from: source.clone(),
            to: linked_bin.join("temps"),
        })
        .unwrap();
        assert_eq!(plan, BinaryPlan::InPlace(source.clone()));
        assert_eq!(fs::read(&source).unwrap(), b"build");

        let error = resolve_target(BinaryPlan::Relocate {
            from: source,
            to: root.join("missing/temps"),
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("missing/temps"), "{error}");
    }

    #[test]
    fn the_target_is_classified_from_the_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("source");
        let to = dir.path().join("target");
        fs::write(&from, b"new build").unwrap();
        let from = fs::canonicalize(&from).unwrap();

        assert_eq!(
            inspect_destination(&from, &to, None).unwrap(),
            Destination::Missing
        );
        fs::write(&to, b"new build").unwrap();
        #[cfg(unix)]
        {
            set_mode(&to, 0o644);
            assert_eq!(
                inspect_destination(&from, &to, None).unwrap(),
                Destination::SameNotExecutable
            );
            set_mode(&to, 0o755);
        }
        assert_eq!(
            inspect_destination(&from, &to, None).unwrap(),
            Destination::Same
        );
        fs::write(&to, b"old build").unwrap();
        assert_eq!(
            inspect_destination(&from, &to, None).unwrap(),
            Destination::Foreign
        );
        assert_eq!(
            inspect_destination(&from, &to, Some(&to)).unwrap(),
            Destination::RunByAgentUnit
        );
        fs::remove_file(&to).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&from, &to).unwrap();
            assert_eq!(
                inspect_destination(&from, &to, None).unwrap(),
                Destination::LinksToSource
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_relocation_copies_the_binary_and_links_the_old_path_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let home_bin = dir.path().join("home/.temps/bin");
        let system_bin = dir.path().join("usr/local/bin");
        fs::create_dir_all(&home_bin).unwrap();
        fs::create_dir_all(&system_bin).unwrap();
        let from = home_bin.join("temps");
        fs::write(&from, b"temps build").unwrap();
        fs::write(home_bin.join("temps-vm-agent"), b"guest agent").unwrap();
        let to = system_bin.join("temps");
        let plan = BinaryPlan::Relocate {
            from: from.clone(),
            to: to.clone(),
        };

        let relocated = apply(&plan, None, trusted).unwrap();

        assert!(relocated.copied && relocated.linked, "{relocated:?}");
        assert_eq!(fs::read(&to).unwrap(), b"temps build");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&to).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(fs::read_link(&from).unwrap(), to);
        assert_eq!(
            fs::read(system_bin.join("temps-vm-agent")).unwrap(),
            b"guest agent"
        );
        // Running it again finds the link and changes nothing.
        let again = apply(&plan, None, trusted).unwrap();
        assert!(!again.copied, "{again:?}");
    }

    /// A source `temps` in `home/.temps/bin` and an empty `usr/local/bin`,
    /// under `dir` resolved (install plans a canonical source).
    #[cfg(unix)]
    fn relocation_fixture(dir: &Path) -> (PathBuf, PathBuf) {
        let dir = fs::canonicalize(dir).unwrap();
        let home_bin = dir.join("home/.temps/bin");
        let system_bin = dir.join("usr/local/bin");
        fs::create_dir_all(&home_bin).unwrap();
        fs::create_dir_all(&system_bin).unwrap();
        let from = home_bin.join("temps");
        fs::write(&from, b"temps build").unwrap();
        set_mode(&from, 0o755);
        (from, system_bin.join("temps"))
    }

    #[cfg(unix)]
    #[test]
    fn a_target_that_links_to_the_source_is_replaced_by_a_real_copy() {
        // Left by an earlier install that linked the other way: keeping the
        // link and then linking the source back would make a loop.
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = relocation_fixture(dir.path());
        std::os::unix::fs::symlink(&from, &to).unwrap();
        let plan = BinaryPlan::Relocate {
            from: from.clone(),
            to: to.clone(),
        };

        let relocated = apply(&plan, None, trusted).unwrap();

        assert!(relocated.copied && relocated.linked, "{relocated:?}");
        let target = fs::symlink_metadata(&to).unwrap();
        assert!(target.file_type().is_file(), "{target:?}");
        assert_eq!(fs::read(&to).unwrap(), b"temps build");
        assert_eq!(fs::read_link(&from).unwrap(), to);
        assert_eq!(fs::read(&from).unwrap(), b"temps build");
    }

    #[cfg(unix)]
    #[test]
    fn an_identical_target_that_is_not_executable_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = relocation_fixture(dir.path());
        fs::write(&to, b"temps build").unwrap();
        set_mode(&to, 0o644);
        let plan = BinaryPlan::Relocate {
            from: from.clone(),
            to: to.clone(),
        };

        let relocated = apply(&plan, None, trusted).unwrap();

        assert!(relocated.copied, "{relocated:?}");
        assert_eq!(mode(&to), 0o755);
        assert_eq!(fs::read_link(&from).unwrap(), to);
    }

    #[cfg(unix)]
    #[test]
    fn an_untrusted_target_is_refused_before_the_source_is_linked_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = relocation_fixture(dir.path());
        fs::write(&to, b"temps build").unwrap();
        set_mode(&to, 0o755);
        let plan = BinaryPlan::Relocate {
            from: from.clone(),
            to: to.clone(),
        };
        let checked = to.clone();

        let error = apply(&plan, None, |path| {
            if path == checked {
                Err(format!("{} is owned by uid 1000", path.display()))
            } else {
                Ok(())
            }
        })
        .unwrap_err();

        assert!(
            matches!(&error, BinaryInstallError::Untrusted { to: path, .. } if *path == to),
            "{error}"
        );
        assert!(error.to_string().contains("uid 1000"), "{error}");
        // The old path still is the working binary.
        let source = fs::symlink_metadata(&from).unwrap();
        assert!(source.file_type().is_file(), "{source:?}");
        assert_eq!(fs::read(&from).unwrap(), b"temps build");
    }

    #[cfg(unix)]
    #[test]
    fn an_untrusted_guest_agent_is_not_copied_and_an_older_one_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = relocation_fixture(dir.path());
        let elsewhere = dir.path().join("writable/temps-vm-agent");
        fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        fs::write(&elsewhere, b"swapped agent").unwrap();
        let elsewhere = fs::canonicalize(&elsewhere).unwrap();
        // The guest agent beside the source links out of it.
        std::os::unix::fs::symlink(&elsewhere, from.with_file_name("temps-vm-agent")).unwrap();
        let stale = to.with_file_name("temps-vm-agent");
        fs::write(&stale, b"older agent").unwrap();
        let plan = BinaryPlan::Relocate {
            from: from.clone(),
            to: to.clone(),
        };

        let relocated = apply(&plan, None, |path| {
            if path == elsewhere {
                Err(format!("{} is writable by others", path.display()))
            } else {
                Ok(())
            }
        })
        .unwrap();

        assert!(relocated.copied && relocated.linked, "{relocated:?}");
        assert!(!stale.exists(), "the older guest agent was left in use");
        let warning = relocated.warnings.join("\n");
        assert!(warning.contains("writable by others"), "{warning}");
        assert!(warning.contains("fetches it from the release"), "{warning}");
    }

    #[cfg(unix)]
    #[test]
    fn an_identical_guest_agent_at_the_target_is_kept_only_when_trusted() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = relocation_fixture(dir.path());
        let sibling = from.with_file_name("temps-pty-agent");
        fs::write(&sibling, b"guest agent").unwrap();
        let target = to.with_file_name("temps-pty-agent");
        let theirs = to.parent().unwrap().parent().unwrap().join("theirs");
        fs::write(&theirs, b"guest agent").unwrap();
        // The same bytes, through a link to a file someone else can change.
        std::os::unix::fs::symlink(&theirs, &target).unwrap();

        assert_eq!(copy_sibling(&sibling, &target, &trusted), None);

        let copied = fs::symlink_metadata(&target).unwrap();
        assert!(copied.file_type().is_file(), "{copied:?}");
        assert_eq!(fs::read(&target).unwrap(), b"guest agent");

        // A real, executable, trusted copy is kept as it is...
        assert_eq!(copy_sibling(&sibling, &target, &trusted), None);
        assert_eq!(fs::metadata(&target).unwrap().ino(), copied.ino());

        // ...and one that fails the ownership check is replaced.
        let checked = target.clone();
        let untrusted_target = move |path: &Path| {
            if path == checked {
                Err("owned by uid 1000".to_string())
            } else {
                Ok(())
            }
        };
        assert_eq!(copy_sibling(&sibling, &target, &untrusted_target), None);
        assert_ne!(fs::metadata(&target).unwrap().ino(), copied.ino());
        assert_eq!(fs::read(&target).unwrap(), b"guest agent");
    }

    #[test]
    fn a_relocation_refuses_to_replace_someone_elses_binary() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("temps");
        let to = dir.path().join("taken");
        fs::write(&from, b"this build").unwrap();
        fs::write(&to, b"another program").unwrap();
        let plan = BinaryPlan::Relocate {
            from: from.clone(),
            to: to.clone(),
        };

        let error = apply(&plan, None, trusted).unwrap_err().to_string();

        assert!(error.contains("refusing to replace"), "{error}");
        assert!(error.contains(&to.display().to_string()), "{error}");
        assert!(error.contains("--binary"), "{error}");
        assert_eq!(fs::read(&to).unwrap(), b"another program");
        assert_eq!(fs::read(&from).unwrap(), b"this build");
    }

    #[test]
    fn a_file_context_is_read_without_selinux_tools() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("temps");
        fs::write(&file, b"build").unwrap();
        // Unlabelled (no SELinux, as on CI) reads as None; a labelled file
        // must carry a type.
        if let Some(context) = file_context(&file) {
            assert!(context_type(&context).is_some(), "{context}");
        }
        assert_eq!(file_context(&dir.path().join("missing")), None);
    }

    #[test]
    fn the_selinux_mode_comes_from_selinuxfs() {
        assert_eq!(selinux_mode(&None), SelinuxMode::Disabled);
        assert_eq!(selinux_mode(&Some("1\n".into())), SelinuxMode::Enforcing);
        assert_eq!(selinux_mode(&Some("0\n".into())), SelinuxMode::Permissive);
    }

    #[test]
    fn the_type_is_read_from_a_context() {
        assert_eq!(
            context_type("unconfined_u:object_r:admin_home_t:s0\0"),
            Some("admin_home_t")
        );
        assert_eq!(context_type("system_u:object_r:bin_t:s0"), Some("bin_t"));
        assert_eq!(context_type("garbage"), None);
    }

    #[test]
    fn home_directory_labels_are_not_executable_by_systemd() {
        assert_eq!(executability("admin_home_t"), Executability::NotExecutable);
        assert_eq!(executability("user_home_t"), Executability::NotExecutable);
        assert_eq!(executability("tmp_t"), Executability::NotExecutable);
        assert_eq!(executability("bin_t"), Executability::Executable);
        assert_eq!(
            executability("container_runtime_exec_t"),
            Executability::Executable
        );
        assert_eq!(executability("var_lib_t"), Executability::Unknown);
    }

    #[test]
    fn only_an_enforcing_host_with_a_home_label_blocks_systemd() {
        let label = |mode, context: &str| BinaryLabel {
            mode,
            context: Some(context.to_string()),
        };
        let home = "unconfined_u:object_r:admin_home_t:s0";
        assert!(label(SelinuxMode::Enforcing, home).blocks_systemd());
        assert!(!label(SelinuxMode::Permissive, home).blocks_systemd());
        assert!(!label(SelinuxMode::Enforcing, "system_u:object_r:bin_t:s0").blocks_systemd());
        let unlabelled = BinaryLabel {
            mode: SelinuxMode::Disabled,
            context: None,
        };
        assert!(!unlabelled.blocks_systemd());
    }

    #[test]
    fn the_fix_copies_to_the_system_path_and_reinstalls_for_the_same_data_dir() {
        let fix = relocation_fix(Path::new("/root/.temps/bin/temps"), None);
        assert_eq!(
            fix,
            "sudo install -m 0755 /root/.temps/bin/temps /usr/local/bin/temps && sudo \
             /usr/local/bin/temps agent service install --binary /usr/local/bin/temps"
        );
        let fix = relocation_fix(
            Path::new("/root/.temps/bin/temps"),
            Some(Path::new("/srv/worker data")),
        );
        assert!(
            fix.ends_with(
                "agent service install --binary /usr/local/bin/temps --data-dir '/srv/worker data'"
            ),
            "{fix}"
        );
    }

    #[test]
    fn the_fix_for_the_system_binary_relabels_it_in_place() {
        // Copying /usr/local/bin/temps onto itself fails, and `&&` would skip
        // the rest.
        let fix = relocation_fix(Path::new(SYSTEM_BINARY), Some(Path::new("/srv/worker")));
        assert_eq!(
            fix,
            "sudo restorecon -v /usr/local/bin/temps && sudo systemctl restart \
             temps-agent.service"
        );
    }
}
