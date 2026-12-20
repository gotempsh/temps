// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! microsandbox microVM sandbox backend (ADR-050). Experimental.
//!
//! Each sandbox is a libkrun microVM driven through the `microsandbox` Rust
//! SDK, linked as a library. The SDK pulls OCI images natively (no Docker),
//! boots the guest with its own bundled kernel (`libkrunfw`), and talks to
//! an in-guest agent for exec and filesystem operations. Networking is the
//! SDK's userspace stack with a host-side policy engine — no TAP devices,
//! no root setup.
//!
//! The SDK runs each VM in a separate `msb` runtime process (the VMM). That
//! process is resolved from — and installed into, by `temps microsandbox
//! setup` — a Temps-owned state directory, never from the user's
//! `~/.microsandbox`:
//!
//!   <data_dir>/microsandbox/          SDK home (MSB_HOME equivalent), 0700
//!     config.json                     SDK config (Temps-owned; absent = defaults)
//!     bin/msb, lib/libkrunfw.*        pinned runtime pair
//!     db/, sandboxes/, cache/, ...    SDK-managed state
//!
//! Every SDK call is bound to an explicitly-built [`LocalBackend`] — the
//! SDK's ambient default backend also honours `MSB_BACKEND` / `MSB_API_KEY`
//! / `MSB_PROFILE`, any of which could otherwise route a sandbox to a remote
//! service. Nothing here reads those.
//!
//! This backend complements Firecracker (ADR-029); it does not replace it.
//! libkrun runs the guest and the VMM in one security context, so a guest
//! that escapes into the VMM holds whatever the VMM process can reach. See
//! ADR-050 for the confinement applied today and what is deferred.
//!
//! The SDK-backed provider lives in [`sdk`] and is compiled for every target
//! except musl and Intel macOS, where the SDK's VMM crate does not build;
//! there the backend reports itself unavailable with that reason. Everything
//! here — status, host probing, configuration — is target-independent.

use std::path::{Path, PathBuf};

use super::{TerminalCapability, PTY_AGENT_BINARY_NAME};
use temps_agent_core::error::AgentError;

#[cfg(not(any(target_env = "musl", all(target_os = "macos", target_arch = "x86_64"))))]
mod sdk;
#[cfg(not(any(target_env = "musl", all(target_os = "macos", target_arch = "x86_64"))))]
pub use sdk::MicrosandboxSandboxProvider;

/// VM name prefix — the routing provider dispatches recovery on this, and it
/// keeps Temps-owned sandboxes distinguishable in the SDK's own registry.
pub const MSB_SANDBOX_NAME_PREFIX: &str = "temps-msbsandbox-";

/// Provider name used in logs and error messages.
pub const PROVIDER_NAME: &str = "microsandbox";

/// SDK crate version this backend is built and tested against. The runtime
/// pair (`msb` + `libkrunfw`) installed by `temps microsandbox setup` is the
/// matching release; the SDK refuses a mismatched pair.
///
/// Must equal the exact `microsandbox` version pinned in the workspace
/// `Cargo.toml`. A test in `sdk.rs` compares it with the
/// SDK's own default runtime version so a dependency bump that forgets this
/// constant fails CI instead of shipping a backend that installs a runtime
/// the SDK then rejects.
pub const MICROSANDBOX_VERSION: &str = "0.8.5";

/// Console page that shows backend status and setup instructions.
pub const SETUP_PATH: &str = "/agent-sandbox/sandbox";

/// Command that installs the runtime pair for this backend.
pub const SETUP_COMMAND: &str = "temps microsandbox setup";

/// The fix for a missing or unusable guest terminal agent. Plain
/// [`SETUP_COMMAND`] is not enough: without a `temps-pty-agent` next to the
/// running executable it only warns, so the operator also has to say where
/// the static Linux build is.
pub const TERMINAL_SETUP_COMMAND: &str = "temps microsandbox setup --pty-agent-bin <path>";

/// Working directory inside the guest. Shared with the Firecracker backend
/// (`temps_vm_agent::WORK_DIR`) so callers see one layout for both microVM
/// backends.
pub const WORK_DIR: &str = temps_vm_agent::WORK_DIR;

/// Why the microsandbox backend can't run on this host. Every variant names
/// what was checked so the console can render an actionable onboarding
/// state instead of a bare "unavailable".
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MicrosandboxUnavailable {
    #[error(
        "microsandbox is not supported on {os}/{arch}: it requires Linux with KVM or macOS on Apple Silicon"
    )]
    UnsupportedPlatform { os: String, arch: String },

    #[error("hardware virtualization is unavailable on this host: {detail}")]
    HypervisorUnavailable { detail: String },

    #[error(
        "microsandbox runtime v{version} (msb + libkrunfw) is not installed under {home}: {detail}. Run `{SETUP_COMMAND}`"
    )]
    RuntimeNotInstalled {
        home: String,
        version: String,
        detail: String,
    },

    #[error(
        "the microsandbox runtime at {msb_path} is {installed}, but this build of Temps needs v{expected} (msb + libkrunfw). Run `{SETUP_COMMAND}` to upgrade it"
    )]
    RuntimeVersionMismatch {
        msb_path: String,
        installed: String,
        expected: String,
    },

    /// [`Self::RuntimeVersionMismatch`] for a runtime the operator selected
    /// outside the Temps runtime home (`MSB_PATH`, the SDK configuration or an
    /// explicit installer source). The setup command only installs into that
    /// home, so it cannot fix this one and is not offered.
    #[error(
        "the microsandbox runtime at {msb_path} is {installed}, but this build of Temps needs v{expected} (msb + libkrunfw). It is selected through {origin} rather than the Temps runtime home, which `{SETUP_COMMAND}` does not change: point that override at a v{expected} runtime or remove it"
    )]
    OverriddenRuntimeVersionMismatch {
        msb_path: String,
        installed: String,
        expected: String,
        origin: String,
    },

    #[error("microsandbox configuration under {home} could not be loaded: {detail}")]
    InvalidConfiguration { home: String, detail: String },

    #[error(
        "this build of temps targets {target} libc, which the microsandbox runtime does not support; run the glibc Linux or macOS release binary instead of the container image"
    )]
    UnsupportedBuild { target: String },
}

impl MicrosandboxUnavailable {
    /// Whether this host was set up for microsandbox and the runtime has
    /// since become unusable, as opposed to never having been set up. A
    /// runtime left at an older version by a Temps upgrade is the common
    /// case: the backend is not registered, so sandboxes created on it cannot
    /// be reached until `temps microsandbox setup` runs again. Startup reports
    /// this as a warning; a host that never used microsandbox stays quiet.
    pub fn was_set_up(&self) -> bool {
        match self {
            Self::RuntimeVersionMismatch { .. }
            | Self::OverriddenRuntimeVersionMismatch { .. }
            | Self::InvalidConfiguration { .. } => true,
            Self::UnsupportedPlatform { .. }
            | Self::HypervisorUnavailable { .. }
            | Self::RuntimeNotInstalled { .. }
            | Self::UnsupportedBuild { .. } => false,
        }
    }
}

impl From<MicrosandboxUnavailable> for AgentError {
    fn from(error: MicrosandboxUnavailable) -> Self {
        AgentError::SandboxProviderUnavailable {
            provider: PROVIDER_NAME.to_string(),
            reason: error.to_string(),
        }
    }
}

/// Backend readiness for the settings/status API. Always reported: when the
/// backend is not configured it says why and where to set it up, so the
/// console can onboard instead of hiding the option.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
pub struct MicrosandboxCapability {
    /// Whether sandboxes can be created on this backend right now.
    pub configured: bool,
    /// Why the backend is unavailable, when `configured` is false.
    pub reason: Option<String>,
    /// Console path that shows status and setup instructions.
    pub setup_path: Option<String>,
    /// Shell command that installs the runtime, when installing it is the fix.
    pub setup_command: Option<String>,
    /// Runtime version this build of Temps expects.
    pub runtime_version: String,
    /// Whether `temps sandbox shell` / the terminal endpoint can attach to
    /// microsandbox sandboxes. Independent of `configured`: the guest
    /// terminal agent is a separate artifact staged on the host.
    pub terminal: TerminalCapability,
}

impl MicrosandboxCapability {
    fn from_probe(
        probe: Result<(), MicrosandboxUnavailable>,
        setup_command: &str,
        terminal: TerminalCapability,
    ) -> Self {
        match probe {
            Ok(()) => Self {
                configured: true,
                reason: None,
                setup_path: None,
                setup_command: None,
                runtime_version: MICROSANDBOX_VERSION.to_string(),
                terminal,
            },
            Err(error) => {
                // Only a missing or outdated runtime under the Temps runtime
                // home is fixed by the setup command. A host without a
                // hypervisor needs a different machine or BIOS/VM setting, and
                // an outdated runtime the operator selected through an
                // override needs that override changed; the reason explains
                // both (ADR-050: only advertise a fix that works).
                let setup_command = matches!(
                    error,
                    MicrosandboxUnavailable::RuntimeNotInstalled { .. }
                        | MicrosandboxUnavailable::RuntimeVersionMismatch { .. }
                        | MicrosandboxUnavailable::InvalidConfiguration { .. }
                )
                .then(|| setup_command.to_string());
                Self {
                    configured: false,
                    reason: Some(error.to_string()),
                    setup_path: Some(SETUP_PATH.to_string()),
                    setup_command,
                    runtime_version: MICROSANDBOX_VERSION.to_string(),
                    terminal,
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct MicrosandboxSandboxConfig {
    /// Temps data directory (`$TEMPS_DATA_DIR` / `~/.temps`).
    pub data_dir: PathBuf,
    pub default_vcpus: u8,
    pub default_memory_mib: u32,
}

impl MicrosandboxSandboxConfig {
    pub fn from_data_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            default_vcpus: 1,
            default_memory_mib: 512,
        }
    }

    /// SDK home: runtime pair, image cache, SDK database and VM state.
    pub fn home(&self) -> PathBuf {
        self.data_dir.join("microsandbox")
    }

    /// Static Linux `temps-pty-agent` that is written into a guest the first
    /// time a terminal is opened on it. Staged by `temps microsandbox setup`.
    pub fn pty_agent_bin(&self) -> PathBuf {
        self.home().join("guest").join(PTY_AGENT_BINARY_NAME)
    }
}

/// What the hypervisor probe saw on this host.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Hypervisor {
    Available,
    Unavailable(String),
}

/// Decide whether `os`/`arch` with the given hypervisor state can run
/// microsandbox. Pure so every branch is unit-tested.
fn classify_host(
    os: &str,
    arch: &str,
    hypervisor: Hypervisor,
) -> Result<(), MicrosandboxUnavailable> {
    let supported = matches!((os, arch), ("linux", _) | ("macos", "aarch64"));
    if !supported {
        return Err(MicrosandboxUnavailable::UnsupportedPlatform {
            os: os.to_string(),
            arch: arch.to_string(),
        });
    }
    match hypervisor {
        Hypervisor::Available => Ok(()),
        Hypervisor::Unavailable(detail) => {
            Err(MicrosandboxUnavailable::HypervisorUnavailable { detail })
        }
    }
}

#[cfg(target_os = "linux")]
fn probe_hypervisor() -> Hypervisor {
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
    {
        Ok(_) => Hypervisor::Available,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Hypervisor::Unavailable(
            "/dev/kvm does not exist (enable KVM, or nested virtualization on a VM host)"
                .to_string(),
        ),
        Err(e) => Hypervisor::Unavailable(format!(
            "/dev/kvm is not readable and writable by this user ({}); add the user to the kvm group",
            e
        )),
    }
}

#[cfg(target_os = "macos")]
fn probe_hypervisor() -> Hypervisor {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: the name is a NUL-terminated literal and `value`/`size`
    // describe a correctly sized, writable c_int buffer.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.hv_support".as_ptr(),
            (&mut value as *mut libc::c_int).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && value == 1 {
        Hypervisor::Available
    } else {
        Hypervisor::Unavailable(
            "Hypervisor.framework is not available (sysctl kern.hv_support != 1)".to_string(),
        )
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn probe_hypervisor() -> Hypervisor {
    Hypervisor::Unavailable("no supported hypervisor on this platform".to_string())
}

pub(crate) fn host_virtualization() -> Result<(), MicrosandboxUnavailable> {
    classify_host(
        std::env::consts::OS,
        std::env::consts::ARCH,
        probe_hypervisor(),
    )
}

/// Readiness of the microsandbox backend for `data_dir`, without
/// constructing the full provider stack — used by the settings status
/// endpoint and by the standalone sandbox API to explain a rejected request.
pub fn microsandbox_capability(data_dir: &Path) -> MicrosandboxCapability {
    let config = MicrosandboxSandboxConfig::from_data_dir(data_dir.to_path_buf());
    let setup_command = setup_command_for(data_dir);
    let terminal_setup_command = format!("{setup_command} --pty-agent-bin <path>");
    let terminal =
        TerminalCapability::from_staged_binary(&config.pty_agent_bin(), &terminal_setup_command);
    MicrosandboxCapability::from_probe(
        host_virtualization().and_then(|()| runtime_probe(&config)),
        &setup_command,
        terminal,
    )
}

/// The setup command an operator should run to install the runtime for
/// `data_dir`. A bare `temps microsandbox setup` resolves its data directory
/// from the *invoking shell* (`TEMPS_DATA_DIR`, else `~/.temps`), which is
/// not necessarily what the server was started with — a server launched
/// with `TEMPS_DATA_DIR=~/.temps/data` reads its runtime from there, and a
/// setup run from a shell without that variable would install a second,
/// unused runtime next to it. So when the server's directory differs from
/// the shell default, the command names it explicitly.
pub fn setup_command_for(data_dir: &Path) -> String {
    command_with_data_dir(SETUP_COMMAND, data_dir)
}

/// The setup command for `data_dir`, run by `binary` rather than whichever
/// `temps` is first on `PATH`: a different binary would install the runtime that
/// it pins. Always names the directory, so `TEMPS_DATA_DIR` in the shell that runs
/// it cannot send the runtime somewhere else.
pub fn setup_command_with_binary(binary: &Path, data_dir: &Path) -> String {
    let arguments = SETUP_COMMAND.strip_prefix("temps").unwrap_or(SETUP_COMMAND);
    format!(
        "{}{arguments} --data-dir {}",
        shell_quote(&binary.to_string_lossy()),
        shell_quote(&data_dir.to_string_lossy())
    )
}

/// `command`, with `--data-dir <data_dir>` appended when `data_dir` is not
/// the directory a shell without `TEMPS_DATA_DIR` would pick (`~/.temps`).
/// Shared by every microVM backend's setup hint.
pub fn command_with_data_dir(command: &str, data_dir: &Path) -> String {
    if data_dir == default_data_dir().as_path() {
        return command.to_string();
    }
    format!(
        "{command} --data-dir {}",
        shell_quote(&data_dir.to_string_lossy())
    )
}

/// `~/.temps`: where a shell with no `TEMPS_DATA_DIR` puts Temps state.
#[allow(
    clippy::disallowed_methods,
    reason = "host lookup: HOME resolves the operator's home directory, not Temps configuration"
)]
fn default_data_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".temps")
}

/// Quote `value` for a POSIX shell only when it needs it, so the common
/// case stays copy-paste readable.
pub fn shell_quote(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-:@+=,".contains(&b));
    if plain {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
}

/// Whether the pinned runtime pair is installed under the config's home.
#[cfg(not(any(target_env = "musl", all(target_os = "macos", target_arch = "x86_64"))))]
fn runtime_probe(config: &MicrosandboxSandboxConfig) -> Result<(), MicrosandboxUnavailable> {
    sdk::runtime_probe(config)
}

/// musl builds (the Alpine container image) don't link the SDK: its VMM
/// crate does not compile against musl's `pthread_t`.
#[cfg(target_env = "musl")]
fn runtime_probe(_config: &MicrosandboxSandboxConfig) -> Result<(), MicrosandboxUnavailable> {
    Err(MicrosandboxUnavailable::UnsupportedBuild {
        target: "musl".to_string(),
    })
}

/// Intel macOS builds don't link the SDK either: its VMM crate needs KVM
/// bindings there, and the runtime only supports macOS on Apple Silicon.
/// `host_virtualization` already rejects this host before the probe runs.
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
fn runtime_probe(_config: &MicrosandboxSandboxConfig) -> Result<(), MicrosandboxUnavailable> {
    Err(MicrosandboxUnavailable::UnsupportedPlatform {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
    })
}

/// Temps data directory: `TEMPS_DATA_DIR` (a bootstrap value, read before
/// any database exists), else `~/.temps`. Same resolution the agents plugin
/// uses when it registers sandbox backends.
#[allow(
    clippy::disallowed_methods,
    reason = "bootstrap: TEMPS_DATA_DIR (with host lookup of HOME as fallback) locates the data directory and is fixed before the database exists"
)]
pub fn host_data_dir() -> PathBuf {
    std::env::var("TEMPS_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".temps")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_runtime_that_was_installed_counts_as_set_up() {
        let mismatch = MicrosandboxUnavailable::RuntimeVersionMismatch {
            msb_path: "/data/microsandbox/bin/msb".into(),
            installed: "v0.7.7".into(),
            expected: MICROSANDBOX_VERSION.into(),
        };
        assert!(mismatch.was_set_up());
        assert!(MicrosandboxUnavailable::InvalidConfiguration {
            home: "/data/microsandbox".into(),
            detail: "bad json".into(),
        }
        .was_set_up());
        for never in [
            MicrosandboxUnavailable::RuntimeNotInstalled {
                home: "/data/microsandbox".into(),
                version: MICROSANDBOX_VERSION.into(),
                detail: "msb not found".into(),
            },
            MicrosandboxUnavailable::HypervisorUnavailable {
                detail: "no /dev/kvm".into(),
            },
            MicrosandboxUnavailable::UnsupportedPlatform {
                os: "windows".into(),
                arch: "x86_64".into(),
            },
            MicrosandboxUnavailable::UnsupportedBuild {
                target: "musl".into(),
            },
        ] {
            assert!(!never.was_set_up(), "{never}");
        }
    }

    #[test]
    fn host_classification_covers_every_platform_branch() {
        assert!(classify_host("linux", "x86_64", Hypervisor::Available).is_ok());
        assert!(classify_host("linux", "aarch64", Hypervisor::Available).is_ok());
        assert!(classify_host("macos", "aarch64", Hypervisor::Available).is_ok());

        assert_eq!(
            classify_host("macos", "x86_64", Hypervisor::Available),
            Err(MicrosandboxUnavailable::UnsupportedPlatform {
                os: "macos".into(),
                arch: "x86_64".into()
            })
        );
        assert!(matches!(
            classify_host("freebsd", "x86_64", Hypervisor::Available),
            Err(MicrosandboxUnavailable::UnsupportedPlatform { .. })
        ));
        assert_eq!(
            classify_host("linux", "x86_64", Hypervisor::Unavailable("no kvm".into())),
            Err(MicrosandboxUnavailable::HypervisorUnavailable {
                detail: "no kvm".into()
            })
        );
    }

    #[test]
    fn unavailable_reasons_name_what_was_checked() {
        let e = MicrosandboxUnavailable::RuntimeNotInstalled {
            home: "/data/microsandbox".into(),
            version: MICROSANDBOX_VERSION.into(),
            detail: "msb not found".into(),
        };
        let text = e.to_string();
        assert!(text.contains("/data/microsandbox"), "{text}");
        assert!(text.contains(MICROSANDBOX_VERSION), "{text}");
        assert!(text.contains(SETUP_COMMAND), "{text}");

        match AgentError::from(e) {
            AgentError::SandboxProviderUnavailable { provider, reason } => {
                assert_eq!(provider, "microsandbox");
                assert!(reason.contains("msb not found"), "{reason}");
            }
            other => panic!("expected SandboxProviderUnavailable, got {other:?}"),
        }
    }

    #[test]
    fn capability_onboards_instead_of_hiding() {
        let ready = MicrosandboxCapability::from_probe(
            Ok(()),
            SETUP_COMMAND,
            TerminalCapability::supported(),
        );
        assert!(ready.configured);
        assert!(ready.reason.is_none());
        assert!(ready.terminal.supported);

        let missing = MicrosandboxCapability::from_probe(
            Err(MicrosandboxUnavailable::RuntimeNotInstalled {
                home: "/d".into(),
                version: MICROSANDBOX_VERSION.into(),
                detail: "absent".into(),
            }),
            SETUP_COMMAND,
            TerminalCapability::supported(),
        );
        assert!(!missing.configured);
        assert_eq!(missing.setup_path.as_deref(), Some(SETUP_PATH));
        assert_eq!(missing.setup_command.as_deref(), Some(SETUP_COMMAND));

        // Installing the runtime can't fix a host without a hypervisor; the
        // reason explains it and no misleading command is offered.
        let no_hv = MicrosandboxCapability::from_probe(
            Err(MicrosandboxUnavailable::HypervisorUnavailable {
                detail: "no kvm".into(),
            }),
            SETUP_COMMAND,
            TerminalCapability::supported(),
        );
        assert!(!no_hv.configured);
        assert!(no_hv.reason.unwrap().contains("no kvm"));
        assert_eq!(no_hv.setup_path.as_deref(), Some(SETUP_PATH));
        assert!(no_hv.setup_command.is_none());
    }

    #[test]
    fn terminal_capability_follows_the_staged_guest_agent() {
        // Terminals are reported independently of the runtime: an operator
        // who installed the runtime but never staged the guest agent must
        // see exactly that, with the command that fixes it.
        let dir = tempfile::tempdir().unwrap();
        let cap = microsandbox_capability(dir.path());
        assert!(!cap.terminal.supported);
        assert!(cap
            .terminal
            .reason
            .as_deref()
            .unwrap_or_default()
            .contains("not staged"));
        let terminal_command = cap.terminal.setup_command.as_deref().unwrap_or_default();
        assert!(
            terminal_command.contains("--pty-agent-bin"),
            "the terminal fix must name the flag that stages the agent: {terminal_command}"
        );
        assert!(
            terminal_command.contains(&dir.path().to_string_lossy().to_string()),
            "the terminal fix must target the server's data dir: {terminal_command}"
        );

        let config = MicrosandboxSandboxConfig::from_data_dir(dir.path().to_path_buf());
        let staged = config.pty_agent_bin();
        std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
        std::fs::write(&staged, crate::test_elf::static_for_host(b"")).unwrap();
        assert!(microsandbox_capability(dir.path()).terminal.supported);
    }

    #[test]
    fn staged_guest_agent_lives_outside_the_runtime_pair_directories() {
        // `bin/` and `lib/` belong to the SDK's pinned runtime installer.
        let config = MicrosandboxSandboxConfig::from_data_dir(PathBuf::from("/d"));
        assert_eq!(
            config.pty_agent_bin(),
            PathBuf::from("/d/microsandbox/guest/temps-pty-agent")
        );
    }

    #[test]
    fn capability_reports_missing_runtime_for_an_empty_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        let cap = microsandbox_capability(dir.path());
        assert!(!cap.configured);
        let reason = cap.reason.unwrap();
        // Either the host can't virtualize, or (more commonly) the runtime
        // isn't installed under this fresh data dir — never "configured".
        assert!(
            reason.contains("not installed")
                || reason.contains("virtualization")
                || reason.contains("not supported"),
            "{reason}"
        );
    }

    /// An outdated runtime selected through an override is not fixed by the
    /// setup command, which installs only into the Temps runtime home and
    /// leaves an override untouched: the capability offers no command and
    /// says to change the override instead.
    #[test]
    fn an_outdated_overridden_runtime_is_not_offered_the_setup_command() {
        let cap = MicrosandboxCapability::from_probe(
            Err(MicrosandboxUnavailable::OverriddenRuntimeVersionMismatch {
                msb_path: "/opt/msb/bin/msb".into(),
                installed: "v0.8.4".into(),
                expected: MICROSANDBOX_VERSION.into(),
                origin: "Environment".into(),
            }),
            "temps microsandbox setup --data-dir /d",
            TerminalCapability::supported(),
        );
        assert!(!cap.configured);
        assert_eq!(cap.setup_command, None);
        assert_eq!(cap.setup_path.as_deref(), Some(SETUP_PATH));
        let reason = cap.reason.unwrap();
        assert!(reason.contains("/opt/msb/bin/msb"), "{reason}");
        assert!(reason.contains("selected through Environment"), "{reason}");
        assert!(reason.contains("remove it"), "{reason}");
    }

    #[test]
    fn outdated_runtime_is_fixed_by_the_setup_command() {
        let cap = MicrosandboxCapability::from_probe(
            Err(MicrosandboxUnavailable::RuntimeVersionMismatch {
                msb_path: "/d/microsandbox/bin/msb".into(),
                installed: "v0.7.7".into(),
                expected: MICROSANDBOX_VERSION.into(),
            }),
            "temps microsandbox setup --data-dir /d",
            TerminalCapability::supported(),
        );
        assert!(!cap.configured);
        let reason = cap.reason.unwrap();
        assert!(reason.contains("v0.7.7"), "{reason}");
        assert!(reason.contains(MICROSANDBOX_VERSION), "{reason}");
        assert!(reason.contains("/d/microsandbox/bin/msb"), "{reason}");
        assert_eq!(
            cap.setup_command.as_deref(),
            Some("temps microsandbox setup --data-dir /d")
        );
    }

    #[test]
    fn setup_command_names_a_data_dir_that_differs_from_the_shell_default() {
        assert_eq!(setup_command_for(&default_data_dir()), SETUP_COMMAND);

        let nested = default_data_dir().join("data");
        let command = setup_command_for(&nested);
        assert!(command.starts_with("temps microsandbox setup --data-dir "));
        assert!(command.ends_with(&*nested.to_string_lossy()), "{command}");
    }

    #[test]
    fn the_setup_command_names_the_binary_that_runs_it_and_its_directory() {
        assert_eq!(
            setup_command_with_binary(Path::new("/opt/my temps/temps"), &default_data_dir()),
            format!(
                "'/opt/my temps/temps' microsandbox setup --data-dir {}",
                shell_quote(&default_data_dir().to_string_lossy())
            )
        );
        assert_eq!(
            setup_command_with_binary(Path::new("/usr/bin/temps"), Path::new("/srv/temps")),
            "/usr/bin/temps microsandbox setup --data-dir /srv/temps"
        );
    }

    #[test]
    fn shell_quote_only_quotes_when_needed() {
        assert_eq!(shell_quote("/home/u/.temps/data"), "/home/u/.temps/data");
        assert_eq!(shell_quote("/srv/my data"), "'/srv/my data'");
        assert_eq!(shell_quote("/srv/it's"), r"'/srv/it'\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn unsupported_build_offers_no_setup_command() {
        let cap = MicrosandboxCapability::from_probe(
            Err(MicrosandboxUnavailable::UnsupportedBuild {
                target: "musl".into(),
            }),
            SETUP_COMMAND,
            TerminalCapability::supported(),
        );
        assert!(!cap.configured);
        let reason = cap.reason.unwrap();
        assert!(reason.contains("musl"), "{reason}");
        assert!(reason.contains("glibc"), "{reason}");
        assert_eq!(cap.setup_path.as_deref(), Some(SETUP_PATH));
        assert!(cap.setup_command.is_none());
    }
}
