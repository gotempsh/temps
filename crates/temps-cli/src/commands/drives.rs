// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `temps drives setup`: prepare this machine to mount drives.
//!
//! A drive is a directory backed by S3 that several sandboxes, on several
//! machines, mount at once. Each machine that runs such sandboxes mounts
//! the drive itself, with a pinned `rclone` kept under the Temps data
//! directory, and binds that mount into its containers.
//!
//! The command installs that mounter and reports what else the machine
//! needs. It changes nothing outside the data directory: anything that
//! needs root is shown as the command to run.

use std::io::Read;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use colored::Colorize;
use temps_workload_drives::host::SETUP_COMMAND;
use temps_workload_drives::{DriveHost, DriveOwner};

use super::upgrade::download_asset;

/// The mounter release every node runs. Bump the version and both digests
/// together; the digests are of the release's `.zip` archives.
const MOUNTER_VERSION: &str = "v1.76.1";
const MOUNTER_RELEASES: &str = "https://github.com/rclone/rclone/releases/download";
const MOUNTER_SHA256_AMD64: &str =
    "76e009a1d5d9325eeec3f9e0f6140c48f7b06a8cc66cec4d8ce8f1024ffa6c31";
const MOUNTER_SHA256_ARM64: &str =
    "3eef4b7ed3f71f9d8c37ab63939caafb35f61441819bb91c53b4ce5c1181c698";
/// The mounter binary is ~70 MiB; an archive claiming more is not it.
const MOUNTER_MAX_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Args)]
pub struct DrivesCommand {
    #[command(subcommand)]
    pub command: DrivesSubcommand,
}

#[derive(Subcommand)]
pub enum DrivesSubcommand {
    /// Install the drive mounter on this machine and report what else it needs
    Setup(DrivesSetupCommand),
}

#[derive(Args)]
pub struct DrivesSetupCommand {
    /// The Temps data directory of the server or agent on this machine
    #[arg(long, env = "TEMPS_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// Only report whether this machine can mount drives; install nothing
    #[arg(long)]
    pub check: bool,
}

impl DrivesCommand {
    pub fn execute(self) -> anyhow::Result<()> {
        match self.command {
            DrivesSubcommand::Setup(command) => command.execute(),
        }
    }
}

fn pass(label: &str, msg: impl AsRef<str>) {
    println!(
        "  {} {} {}",
        "PASS".bright_green().bold(),
        format!("{label}:").bright_white(),
        msg.as_ref()
    );
}

fn fail(label: &str, msg: impl AsRef<str>) {
    println!(
        "  {} {} {}",
        "FAIL".bright_red().bold(),
        format!("{label}:").bright_white(),
        msg.as_ref().bright_red()
    );
}

/// The release archive for this machine and its pinned digest.
fn mounter_asset(arch: &str) -> anyhow::Result<(String, &'static str)> {
    let (name, digest) = match arch {
        "x86_64" => ("amd64", MOUNTER_SHA256_AMD64),
        "aarch64" => ("arm64", MOUNTER_SHA256_ARM64),
        other => anyhow::bail!("drives have no mounter for the {other} architecture"),
    };
    Ok((format!("rclone-{MOUNTER_VERSION}-linux-{name}"), digest))
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(data))
}

/// The `rclone` binary inside a release archive whose top directory is `stem`.
fn mounter_from_archive(archive: &[u8], stem: &str) -> anyhow::Result<Vec<u8>> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive))
        .map_err(|e| anyhow::anyhow!("the mounter archive is not a zip file: {e}"))?;
    let wanted = format!("{stem}/rclone");
    let entry = zip
        .by_name(&wanted)
        .map_err(|e| anyhow::anyhow!("the mounter archive has no {wanted}: {e}"))?;
    if entry.size() > MOUNTER_MAX_BYTES {
        anyhow::bail!(
            "{wanted} in the mounter archive claims {} bytes, more than a mounter is",
            entry.size()
        );
    }
    let mut binary = Vec::new();
    entry
        .take(MOUNTER_MAX_BYTES)
        .read_to_end(&mut binary)
        .map_err(|e| anyhow::anyhow!("reading {wanted} from the mounter archive: {e}"))?;
    Ok(binary)
}

/// What this command creates belongs to whoever owns the data directory: run
/// with `sudo` it would otherwise leave directories the server or agent,
/// running as its own user, cannot mount drives in.
#[cfg(unix)]
fn give_to_data_dir_owner(data_dir: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let owner = std::fs::metadata(data_dir)
        .map_err(|e| anyhow::anyhow!("read the owner of {}: {e}", data_dir.display()))?;
    let drives = data_dir.join("drives");
    let bin = drives.join("bin");
    for path in [drives, bin.clone(), bin.join("rclone"), bin.join("VERSION")] {
        let Ok(current) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if (current.uid(), current.gid()) == (owner.uid(), owner.gid()) {
            continue;
        }
        std::os::unix::fs::lchown(&path, Some(owner.uid()), Some(owner.gid())).map_err(|e| {
            anyhow::anyhow!(
                "give {} to the owner of {} (uid {}): {e}",
                path.display(),
                data_dir.display(),
                owner.uid()
            )
        })?;
    }
    Ok(())
}

fn installed_version(bin: &Path) -> Option<String> {
    std::fs::read_to_string(bin.join("VERSION"))
        .ok()
        .map(|version| version.trim().to_string())
}

impl DrivesSetupCommand {
    pub fn execute(self) -> anyhow::Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        runtime.block_on(self.run())
    }

    async fn run(self) -> anyhow::Result<()> {
        let resolved = super::data_dir_discovery::resolve(
            self.data_dir.as_deref(),
            dirs::home_dir().as_deref(),
        );
        let data_dir = resolved.dir;
        println!();
        println!("{}", "  Drives".bright_yellow().bold());
        // A worker's data directory holds its agent's files, not a server's:
        // the "no server data here" warning would be wrong for it.
        if !data_dir.join("agent.json").is_file() {
            for warning in &resolved.warnings {
                println!(
                    "  {} {}",
                    "WARN".bright_yellow().bold(),
                    warning.bright_yellow()
                );
            }
        }
        if !cfg!(target_os = "linux") {
            fail(
                "Platform",
                "drives need a Linux machine: they are FUSE mounts bound into containers",
            );
            anyhow::bail!("this machine cannot mount drives");
        }
        if !data_dir.is_dir() {
            fail(
                "Data directory",
                format!(
                    "{} does not exist; pass --data-dir with the data directory of the Temps server or agent on this machine",
                    data_dir.display()
                ),
            );
            anyhow::bail!("no data directory to install the drive mounter in");
        }

        let bin = data_dir.join("drives").join("bin");
        if !self.check {
            self.install_mounter(&bin).await?;
            #[cfg(unix)]
            give_to_data_dir_owner(&data_dir)?;
        }

        // The same check the server and the agent make before they mount.
        let owner = DriveOwner {
            uid: temps_agent_core::sandbox_user::SANDBOX_UID,
            gid: temps_agent_core::sandbox_user::SANDBOX_GID,
        };
        let capability = DriveHost::new(&data_dir, owner).capability();
        if capability.available {
            pass(
                "Drives",
                format!(
                    "this machine can mount drives (mounter {}, under {})",
                    capability.mounter_version.as_deref().unwrap_or("unknown"),
                    data_dir.join("drives").display()
                ),
            );
            return Ok(());
        }
        let reason = capability
            .reason
            .unwrap_or_else(|| "the reason is unknown".to_string());
        fail("Drives", &reason);
        // Shown, never run: what is left needs root or changes the host.
        if let Some(command) = capability
            .setup_command
            .filter(|c| c != SETUP_COMMAND || self.check)
        {
            println!("         To fix it, run:");
            println!("           {command}");
        }
        anyhow::bail!("this machine cannot mount drives yet: {reason}")
    }

    async fn install_mounter(&self, bin: &Path) -> anyhow::Result<()> {
        let target = bin.join("rclone");
        if target.is_file() && installed_version(bin).as_deref() == Some(MOUNTER_VERSION) {
            pass("Mounter", format!("{MOUNTER_VERSION} already installed"));
            return Ok(());
        }
        let (stem, digest) = mounter_asset(std::env::consts::ARCH)?;
        let url = format!("{MOUNTER_RELEASES}/{MOUNTER_VERSION}/{stem}.zip");
        let archive = download_asset(&url).await?;
        let got = sha256_hex(&archive);
        if got != digest {
            fail(
                "Mounter",
                "the downloaded archive does not match its pinned digest",
            );
            anyhow::bail!("{url}: sha256 {got}, expected {digest}; nothing was installed");
        }
        let binary = mounter_from_archive(&archive, &stem)?;
        std::fs::create_dir_all(bin)
            .map_err(|e| anyhow::anyhow!("create {}: {e}", bin.display()))?;
        // Written beside the target and renamed over it: a running mounter
        // keeps the file it started from.
        let staged = bin.join(".rclone.new");
        std::fs::write(&staged, &binary)
            .map_err(|e| anyhow::anyhow!("write {}: {e}", staged.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| anyhow::anyhow!("make {} executable: {e}", staged.display()))?;
        }
        std::fs::rename(&staged, &target)
            .map_err(|e| anyhow::anyhow!("install {}: {e}", target.display()))?;
        std::fs::write(bin.join("VERSION"), format!("{MOUNTER_VERSION}\n"))
            .map_err(|e| anyhow::anyhow!("record the mounter version in {}: {e}", bin.display()))?;
        pass(
            "Mounter",
            format!(
                "{MOUNTER_VERSION} installed, sha256 verified ({})",
                target.display()
            ),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, contents) in entries {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(contents).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn each_supported_architecture_has_its_own_pinned_archive() {
        let (amd, amd_digest) = mounter_asset("x86_64").unwrap();
        let (arm, arm_digest) = mounter_asset("aarch64").unwrap();
        assert_eq!(amd, format!("rclone-{MOUNTER_VERSION}-linux-amd64"));
        assert_eq!(arm, format!("rclone-{MOUNTER_VERSION}-linux-arm64"));
        assert_ne!(amd_digest, arm_digest);
        for digest in [amd_digest, arm_digest] {
            assert_eq!(digest.len(), 64);
            assert!(digest.chars().all(|c| c.is_ascii_hexdigit()));
        }
        let error = mounter_asset("riscv64").unwrap_err().to_string();
        assert!(error.contains("riscv64"), "{error}");
    }

    #[test]
    fn only_the_mounter_binary_is_taken_from_the_archive() {
        let zipped = archive(&[
            ("rclone-v1-linux-amd64/README.txt", b"readme"),
            ("rclone-v1-linux-amd64/rclone", b"the-binary"),
            ("rclone", b"decoy at the root"),
        ]);
        assert_eq!(
            mounter_from_archive(&zipped, "rclone-v1-linux-amd64").unwrap(),
            b"the-binary"
        );
    }

    #[test]
    fn an_archive_without_the_mounter_is_refused_with_what_was_looked_for() {
        let zipped = archive(&[("other/rclone", b"x")]);
        let error = mounter_from_archive(&zipped, "rclone-v1-linux-amd64")
            .unwrap_err()
            .to_string();
        assert!(error.contains("rclone-v1-linux-amd64/rclone"), "{error}");
        let error = mounter_from_archive(b"not a zip", "stem")
            .unwrap_err()
            .to_string();
        assert!(error.contains("not a zip file"), "{error}");
    }

    /// Only root can give files away, so the change of owner is checked when
    /// the tests run as root; anyone can check that nothing is refused.
    #[cfg(unix)]
    #[test]
    fn what_setup_creates_belongs_to_the_data_directorys_owner() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("drives/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("rclone"), "x").unwrap();
        let wanted = match std::os::unix::fs::chown(dir.path(), Some(12_345), Some(12_346)) {
            Ok(()) => (12_345, 12_346),
            Err(_) => {
                let meta = std::fs::metadata(dir.path()).unwrap();
                (meta.uid(), meta.gid())
            }
        };
        give_to_data_dir_owner(dir.path()).unwrap();
        for path in [dir.path().join("drives"), bin.clone(), bin.join("rclone")] {
            let meta = std::fs::metadata(&path).unwrap();
            assert_eq!((meta.uid(), meta.gid()), wanted, "{}", path.display());
        }
    }

    #[test]
    fn the_digest_is_lowercase_hex_sha256() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
