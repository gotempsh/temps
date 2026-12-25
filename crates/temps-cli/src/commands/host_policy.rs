// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `temps host-policy`: check a host policy file before restarting on it.
//!
//! The host policy file (ADR-135) lists what this machine refuses whatever
//! the API is asked. `temps serve` and `temps agent` read it once at startup
//! and refuse to start on a file they cannot understand in full, so an
//! operator needs a way to test an edit first. `temps host-policy check`
//! applies exactly the rules startup does and prints the effective policy.
//! One of them depends on who asks: a file may belong to root or to the user
//! the process runs as. The report names that user.
//!
//! There is deliberately no command that edits the file, and none that talks
//! to a server: the file is changed by someone with a shell on the machine.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Args, Subcommand};
use temps_host_policy::{HostPolicy, HostPolicyError, HostPolicySource};

/// Check the host policy file, which lists what this machine refuses to do.
#[derive(Args)]
pub struct HostPolicyCommand {
    #[command(subcommand)]
    pub command: HostPolicySubcommand,
}

#[derive(Subcommand)]
pub enum HostPolicySubcommand {
    /// Validate a host policy file and print the effective policy. Exits
    /// non-zero, naming the cause, when `temps serve` or `temps agent` would
    /// refuse to start on it. Run it as the user the service runs as: the
    /// file must belong to that user or to root.
    Check(HostPolicyCheckCommand),
}

#[derive(Args)]
pub struct HostPolicyCheckCommand {
    /// The file to check. Defaults to /etc/temps/host-policy.toml, the path
    /// `temps serve` and `temps agent` read when started without the flag.
    #[arg(long, value_name = "PATH")]
    pub host_policy: Option<PathBuf>,
}

impl HostPolicyCommand {
    pub fn execute(self) -> anyhow::Result<()> {
        match self.command {
            HostPolicySubcommand::Check(check) => {
                let report = check_report(check.host_policy.as_deref())?;
                print!("{report}");
                Ok(())
            }
        }
    }
}

/// What `temps host-policy check` prints for the file at `explicit` (or the
/// default path), or the error startup would stop on.
fn check_report(explicit: Option<&Path>) -> Result<String, HostPolicyError> {
    let policy = HostPolicy::load(explicit)?;
    let mut report = policy.render();
    if let (HostPolicySource::File(_), Some(user)) =
        (policy.source(), temps_host_policy::trusted_owner())
    {
        report.push_str(&format!(
            "\nThe file's owner was checked for user id {user}. A service that runs as another \
             user accepts only its own files and root's: run this command as that user.\n"
        ));
    }
    Ok(report)
}

/// Load this process's host policy at startup and log what it will refuse.
///
/// Called once by `temps serve` and `temps agent`, before anything that the
/// policy governs is constructed. The error names the cause; the caller
/// returns it, so the process does not start.
pub(crate) fn load_for_process(
    explicit: Option<&Path>,
    process: &str,
) -> Result<Arc<HostPolicy>, HostPolicyError> {
    let policy = HostPolicy::load(explicit)?;
    policy.log_startup(process);
    Ok(Arc::new(policy))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: HostPolicySubcommand,
    }

    fn write(content: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host-policy.toml");
        std::fs::write(&path, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        (dir, path)
    }

    #[test]
    fn check_takes_the_same_flag_as_serve_and_agent() {
        let cli = TestCli::parse_from(["temps", "check", "--host-policy", "/tmp/policy.toml"]);
        let HostPolicySubcommand::Check(check) = cli.command;
        assert_eq!(check.host_policy, Some(PathBuf::from("/tmp/policy.toml")));

        let cli = TestCli::parse_from(["temps", "check"]);
        let HostPolicySubcommand::Check(check) = cli.command;
        assert_eq!(check.host_policy, None);
    }

    #[test]
    fn check_prints_the_effective_policy_of_a_valid_file() {
        let (_dir, path) = write(
            "version = 1\n[deny]\ncapabilities = []\ncompose_exceptions = [\"privileged\", \"docker_socket\"]\n",
        );
        let report = check_report(Some(&path)).unwrap();
        assert!(report.contains(&path.display().to_string()), "{report}");
        assert!(report.contains("privileged"), "{report}");
        assert!(report.contains("docker_socket"), "{report}");
        // Ownership is judged for whoever runs the check, so it says for whom.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let me = std::fs::metadata(&path).unwrap().uid();
            assert!(report.contains(&format!("user id {me}")), "{report}");
            assert!(report.contains("run this command as that user"), "{report}");
        }
    }

    #[test]
    fn check_fails_on_a_file_startup_would_refuse_and_names_the_cause() {
        let (_dir, path) = write("version = 1\n[deny]\ncapabilities = [\"sandboxs\"]\n");
        let error = check_report(Some(&path)).unwrap_err();
        assert!(error.to_string().contains("`sandboxs`"), "{error}");

        // A capability this binary has no checks for fails the same way it
        // would at startup.
        let (_dir2, unenforced) = write("version = 1\n[deny]\ncapabilities = [\"sandboxes\"]\n");
        let error = check_report(Some(&unenforced)).unwrap_err();
        assert!(error.to_string().contains("does not enforce"), "{error}");

        let missing = path.with_file_name("absent.toml");
        let error = check_report(Some(&missing)).unwrap_err();
        assert!(
            error.to_string().contains(&missing.display().to_string()),
            "{error}"
        );
    }

    #[test]
    fn startup_loads_the_policy_it_was_pointed_at() {
        let (_dir, path) = write(
            "version = 1\n[deny]\ncapabilities = []\ncompose_exceptions = [\"privileged\"]\n",
        );
        let policy = load_for_process(Some(&path), "test").unwrap();
        assert!(policy
            .compose_pins()
            .pins(temps_host_policy::ComposeSecurityCheck::Privileged));
        assert!(load_for_process(Some(&path.with_file_name("absent.toml")), "test").is_err());
    }
}
