// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use clap::{Args, ValueEnum};
use serde::Deserialize;
use std::env::consts::{ARCH, OS};
use std::fs;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::{NamedTempFile, TempPath};
use temps_core::outbound::OutboundCall;
use tracing::{debug, info};

mod offered_release;
mod release_order;
mod release_signature;
mod restart;

pub(crate) use release_order::OrderingEvidence;
use release_order::ReleaseLine;
pub(crate) use release_signature::{
    ensure_signature_published, host_unsigned_remedy, verify_release_asset, ReleaseTrustSource,
};

const GITHUB_RELEASES_API: &str = "https://api.github.com/repos/gotempsh/temps/releases";

/// Default base URL of the Temps Cloud license + EE binary proxy. The EE
/// binary lives in a private repo and is only reachable through this
/// license-gated proxy. Overridable via `--ee-api` for staging/local.
const DEFAULT_EE_API: &str = "https://temps.sh";

/// Which edition to upgrade/switch to.
#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum UpgradeTier {
    /// The open-source binary from GitHub releases (default).
    Oss,
    /// The Enterprise Edition binary from the license-gated temps.sh proxy.
    /// Requires `--license-path`.
    Ee,
}

/// Release channel the upgrader subscribes to. The picker filters all
/// available GitHub releases through this channel before selecting the
/// newest, so a host on `Stable` never auto-upgrades onto a beta tag.
/// Pre-release tags carry a `-` (`v1.2.0-beta.4`, `v1.2.0-rc.1`); stable
/// tags don't (`v1.2.0`). Nightly tags are a distinct kind of prerelease,
/// identified by a `-nightly.` segment (`v1.2.0-nightly.20260727.abc1234`),
/// minted automatically by CI — see `is_nightly_tag`.
///
/// Channel selection is **CLI-only** — there is no env-var fallback. With
/// no `--channel`, `temps upgrade` stays on the channel the running binary
/// is already on (see [`pick_upgrade_channel`]): a `-beta.N` build tracks
/// beta, a `-nightly.` build tracks nightly, a plain `vX.Y.Z` build tracks
/// stable. Switching channel takes an explicit `--channel`. No env var is
/// consulted, by design: an env var on a long-lived shell or CI runner could
/// silently switch a host onto beta/nightly without an audit trail.
/// Pinning a specific `--version` ignores the channel entirely.
#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum UpgradeChannel {
    /// Track stable releases only (default). Tag must NOT contain `-`.
    Stable,
    /// Track beta releases: any prerelease tag EXCEPT nightly builds.
    /// `Beta` selects the newest of stable + beta, so a beta host receives
    /// stable releases too — they're considered an upgrade from the latest
    /// beta on the same line. Nightly builds are excluded so an operator who
    /// opts into a deliberate `-beta.N` cut never silently lands on an
    /// automated nightly instead.
    Beta,
    /// Track nightly builds only: tags containing `-nightly.`, cut
    /// automatically once a day from `main` when it has new commits. The
    /// least stable channel — intended for testing unreleased work, not
    /// production hosts.
    Nightly,
}

/// Is this tag a nightly build (minted by the `Nightly Release` CI workflow)?
/// Nightly tags look like `v0.1.0-nightly.20260727.abc1234` — the
/// `-nightly.` marker distinguishes them from a deliberate `-beta.N` cut.
fn is_nightly_tag(tag: &str) -> bool {
    tag.contains("-nightly.")
}

impl UpgradeChannel {
    /// Parse a channel configured in settings. Unknown values return `None` so
    /// the caller falls back to inferring from the running version rather than
    /// silently tracking the wrong channel.
    pub fn from_setting(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "stable" => Some(Self::Stable),
            "beta" => Some(Self::Beta),
            "nightly" => Some(Self::Nightly),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
            Self::Nightly => "nightly",
        }
    }

    /// Does this release belong to this channel?
    /// - Stable: only non-prerelease tags. `v1.2.0` matches; `v1.2.0-beta.4` does not.
    /// - Beta: any non-draft prerelease-or-stable tag EXCEPT nightly builds.
    /// - Nightly: only tags with a `-nightly.` marker.
    fn includes(self, release: &GitHubRelease) -> bool {
        if release.draft {
            return false;
        }
        let nightly = is_nightly_tag(&release.tag_name);
        match self {
            Self::Stable => !release.prerelease,
            Self::Beta => !nightly,
            Self::Nightly => nightly,
        }
    }

    /// Infer the channel an *installed* binary is on from its version tag.
    /// A `-nightly.` tag means the host opted into nightly; any other
    /// prerelease tag (`v1.2.0-beta.4` — anything with a `-` after the core
    /// version) means the host opted into beta at install/upgrade time; a
    /// plain tag (`v1.2.0`) means stable. Used by the startup update
    /// notifier, which has no `--channel` flag to consult.
    pub fn for_installed_version(tag: &str) -> Self {
        let core = tag.trim().trim_start_matches('v');
        if is_nightly_tag(tag) {
            Self::Nightly
        } else if core.contains('-') {
            Self::Beta
        } else {
            Self::Stable
        }
    }
}

/// Where the channel `temps upgrade` tracks came from, so the plan it prints
/// can say why it is looking at that channel.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum ChannelSource {
    /// `--channel <X>` on the command line.
    Flag,
    /// The deprecated `--stable` alias.
    LegacyStableFlag,
    /// No flag: the channel the running binary's version tag is on.
    InstalledVersion,
}

/// The channel `temps upgrade` will track and why.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct ChannelChoice {
    pub(crate) channel: UpgradeChannel,
    pub(crate) source: ChannelSource,
}

impl ChannelChoice {
    /// Human-readable channel line for the upgrade plan.
    fn describe(self) -> String {
        match self.source {
            ChannelSource::Flag | ChannelSource::LegacyStableFlag => {
                self.channel.as_str().to_string()
            }
            ChannelSource::InstalledVersion => format!(
                "{} (same as the installed version; pass --channel to switch)",
                self.channel.as_str()
            ),
        }
    }
}

/// Pick the channel `temps upgrade` tracks. CLI-only by design, no env var:
///   1. `--channel <X>` wins;
///   2. the deprecated `--stable` alias selects stable;
///   3. otherwise stay on the running binary's channel
///      ([`UpgradeChannel::for_installed_version`]), the same inference the
///      console's **Update now** and `temps doctor` use when no channel is
///      configured. A beta install upgrading with no flag therefore gets the
///      newest beta instead of an older stable release (or none at all).
pub(crate) fn pick_upgrade_channel(
    flag: Option<UpgradeChannel>,
    legacy_stable: bool,
    current_version: &str,
) -> ChannelChoice {
    if let Some(channel) = flag {
        return ChannelChoice {
            channel,
            source: ChannelSource::Flag,
        };
    }
    if legacy_stable {
        return ChannelChoice {
            channel: UpgradeChannel::Stable,
            source: ChannelSource::LegacyStableFlag,
        };
    }
    ChannelChoice {
        channel: UpgradeChannel::for_installed_version(current_version),
        source: ChannelSource::InstalledVersion,
    }
}

/// The command that installs exactly what `temps upgrade --check` just
/// reported. A pinned `--version` or an explicit channel must be repeated:
/// without it the follow-up would infer the installed version's channel and
/// could pick a different release than the one shown.
pub(crate) fn install_command(version: Option<&str>, choice: ChannelChoice) -> String {
    if let Some(version) = version {
        return format!("temps upgrade --version {version}");
    }
    match choice.source {
        ChannelSource::Flag | ChannelSource::LegacyStableFlag => {
            format!("temps upgrade --channel {}", choice.channel.as_str())
        }
        ChannelSource::InstalledVersion => "temps upgrade".to_string(),
    }
}

/// Self-upgrade temps to the latest version
#[derive(Args)]
pub struct UpgradeCommand {
    /// Release channel to track. Default: the channel of the running
    /// binary (a `-beta.N` build tracks beta, a `-nightly.` build tracks
    /// nightly, a plain `vX.Y.Z` build tracks stable). Pass `--channel` to
    /// switch. Pinning a `--version` ignores the channel.
    #[arg(long, value_enum)]
    pub channel: Option<UpgradeChannel>,

    /// Target version to upgrade to (e.g. "v1.2.0"). Defaults to latest.
    #[arg(long)]
    pub version: Option<String>,

    /// Path to the temps binary to replace. Defaults to the currently running binary.
    #[arg(long)]
    pub path: Option<PathBuf>,

    /// Skip confirmation prompt
    #[arg(long, short = 'y')]
    pub yes: bool,

    /// Install a release that publishes no Sigstore signature
    /// (`<tarball>.sigstore.json`), trusting its SHA-256 checksum alone.
    /// Only releases published before signing was introduced lack one. A
    /// signature that is present but does not verify is refused regardless.
    #[arg(long)]
    pub allow_unsigned: bool,

    /// Only check for updates, don't install
    #[arg(long)]
    pub check: bool,

    /// Print split-topology (ADR-017) console-restart guidance after the
    /// upgrade. In split mode the proxy (`temps proxy`, a systemd-managed,
    /// always-on service binding :80/:443) is untouched by an upgrade — only
    /// the CONSOLE process you run (`temps serve --role=console`) needs a
    /// manual restart to pick up the new binary. This flag ONLY prints the
    /// steps; temps does NOT restart, manage, or health-check anything for
    /// you. Default output (without `--split`) is unchanged.
    #[arg(long)]
    pub split: bool,

    /// Restart the systemd units that run this binary (`temps.service`,
    /// `temps-agent.service`) once it is replaced, without asking. Without
    /// it, a terminal is asked; otherwise the restart command is printed.
    #[arg(long, conflicts_with = "no_restart")]
    pub restart: bool,

    /// Never restart anything after the upgrade; only say what still runs
    /// the previous version.
    #[arg(long)]
    pub no_restart: bool,

    /// DEPRECATED: alias for `--channel stable`. Kept for backward compat
    /// with existing scripts; will be removed in a future release. New
    /// callers should use `--channel stable`.
    #[arg(long, hide = true)]
    pub stable: bool,

    /// Edition to upgrade to. Default: `oss` (GitHub releases). Pass
    /// `--tier ee` to switch this install to the Enterprise Edition binary,
    /// which requires `--license-path`.
    #[arg(long, value_enum)]
    pub tier: Option<UpgradeTier>,

    /// Path to the EE license JWT. Required with `--tier ee`. The license
    /// is also copied to `<data-dir>/data/license.jwt` and, if a systemd
    /// unit exists, the unit's `TEMPS_EE_LICENSE_PATH` env is updated so
    /// the binary finds its license on every restart.
    ///
    /// Also readable from `TEMPS_EE_LICENSE_PATH` -- the same env var an
    /// EE binary's own startup gate reads, so one value covers both "the
    /// license this running binary starts with" and "the license to
    /// install for this upgrade" when they're the same file, which they
    /// almost always are.
    #[arg(long, env = "TEMPS_EE_LICENSE_PATH")]
    pub license_path: Option<PathBuf>,

    /// Base URL of the Temps Cloud EE proxy (`--tier ee` only). Defaults to
    /// `https://temps.sh`. Override for staging/local testing.
    #[arg(long)]
    pub ee_api: Option<String>,

    /// Data dir whose `data/license.jwt` receives the license on `--tier ee`.
    /// Defaults to `$TEMPS_DATA_DIR` or `~/.temps`.
    #[arg(long, env = "TEMPS_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// Database URL, to warn before installing when PostgreSQL's lock table is
    /// too small for the instance's TimescaleDB chunk count (a migration that
    /// changes hypertable constraints would fail with "out of shared
    /// memory"). Optional: without it the check is skipped. Prefer
    /// TEMPS_DATABASE_URL: the flag form puts the password in the process
    /// command line
    #[arg(long, env = "TEMPS_DATABASE_URL", hide_env_values = true)]
    pub database_url: Option<String>,

    /// Version of the running build among the releases of its download service.
    /// Not a flag: a build that comes from there sets it, so that a release
    /// older than itself is not installed as the newest.
    #[arg(skip)]
    pub installed_version: Option<String>,
}

#[derive(Clone, Deserialize, Debug)]
pub struct GitHubRelease {
    /// Release-note metadata: <!-- temps-security-release --> marks a release
    /// whose security fixes apply to earlier versions on this channel.
    #[serde(
        default,
        rename = "body",
        deserialize_with = "deserialize_security_release"
    )]
    security: ReleaseSecurityMetadata,
    pub tag_name: String,
    pub prerelease: bool,
    pub draft: bool,
    pub assets: Vec<GitHubAsset>,
    pub html_url: String,
    /// When GitHub published the release. Orders a nightly against a beta or
    /// stable cut when commit ancestry is unavailable ([`release_order`]).
    #[serde(default)]
    pub published_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Metadata belongs to this artifact. Version ordering alone cannot establish
/// that it contains a fix published on another maintenance line.
#[derive(Clone, Debug, Default)]
struct ReleaseSecurityMetadata {
    release: bool,
    ranges_present: bool,
    affected_ranges: Vec<(String, String)>,
}

/// Retain bounded metadata rather than historical release-note bodies.
fn deserialize_security_release<'de, D>(
    deserializer: D,
) -> Result<ReleaseSecurityMetadata, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let body = Option::<String>::deserialize(deserializer)?;
    let mut metadata = ReleaseSecurityMetadata::default();
    for line in body.as_deref().unwrap_or_default().lines().map(str::trim) {
        if line == "<!-- temps-security-release -->" {
            metadata.release = true;
        }
        if let Some(ranges) = line
            .strip_prefix("<!-- temps-security-affects: ")
            .and_then(|line| line.strip_suffix(" -->"))
        {
            metadata.ranges_present = true;
            for range in ranges.split(',').take(32) {
                if metadata.affected_ranges.len() >= 32 {
                    break;
                }
                if let Some((lower, upper)) = range.trim().split_once("..") {
                    let (lower, upper) = (lower.trim(), upper.trim());
                    // Across release lines the tags alone may not order the
                    // bounds; only a range known to be empty is dropped.
                    let empty = matches!(
                        order_tags(lower, upper, &OrderingEvidence::default()),
                        Some(order) if order.is_le()
                    );
                    if version_sort_key(lower).is_some()
                        && version_sort_key(upper).is_some()
                        && !empty
                    {
                        metadata
                            .affected_ranges
                            .push((lower.to_string(), upper.to_string()));
                    }
                }
            }
        }
    }
    Ok(metadata)
}

/// When each published release was published, to order a security range's
/// bounds against a build on the other release line.
#[derive(Debug, Default)]
struct ReleaseDates(Vec<(VersionSortKey, chrono::DateTime<chrono::Utc>)>);

impl ReleaseDates {
    fn of(releases: &[GitHubRelease]) -> Self {
        Self(
            releases
                .iter()
                .filter(|release| !release.draft)
                .filter_map(|release| version_sort_key(&release.tag_name).zip(release.published_at))
                .collect(),
        )
    }

    fn published_at(&self, key: &VersionSortKey) -> Option<chrono::DateTime<chrono::Utc>> {
        self.0
            .iter()
            .find(|(release, _)| release == key)
            .map(|(_, published_at)| *published_at)
    }

    /// Order `candidate` against `reference`; `None` when nothing known can.
    fn order(&self, candidate: &str, reference: &str) -> Option<std::cmp::Ordering> {
        let evidence = OrderingEvidence {
            ancestry: None,
            current_published_at: self.published_at(&version_sort_key(reference)?),
            latest_published_at: self.published_at(&version_sort_key(candidate)?),
        };
        order_tags(reference, candidate, &evidence)
    }
}

impl GitHubRelease {
    /// Does this release, which the caller established is newer than
    /// `current`, fix a vulnerability `current` has? A range bound on the
    /// other release line is ordered by `dates`. One that cannot be ordered
    /// does not exclude `current`: a needless security notice is better than
    /// a missing one. That this release contains the fix is claimed only when
    /// it is known to be at or past the range's end (a bound with no date is
    /// not published yet, or cannot be placed).
    fn is_security_update_when_newer(&self, current: &str, dates: &ReleaseDates) -> bool {
        use std::cmp::Ordering;

        if !self.security.ranges_present {
            return self.is_security_release();
        }
        let own_key = version_sort_key(&self.tag_name);
        self.security.affected_ranges.iter().any(|(lower, upper)| {
            let fixed_here = version_sort_key(upper) == own_key;
            let started = dates.order(lower, current) != Some(Ordering::Greater);
            let not_fixed_yet =
                fixed_here || !matches!(dates.order(upper, current), Some(o) if o.is_le());
            let contains_fix =
                fixed_here || matches!(dates.order(upper, &self.tag_name), Some(o) if o.is_le());
            started && not_fixed_yet && contains_fix
        })
    }

    pub fn is_security_release(&self) -> bool {
        self.security.release || !self.security.affected_ranges.is_empty()
    }
}

#[derive(Clone, Deserialize, Debug)]
pub struct GitHubAsset {
    pub(crate) name: String,
    pub(crate) browser_download_url: String,
    pub(crate) size: u64,
}

impl UpgradeCommand {
    /// Where a running `temps serve` says its data is. A shell inherits none of
    /// the server's environment, so this finds a server's directory that it
    /// could not otherwise know. It is read from another process's arguments, so
    /// it decides what this upgrade tells the operator, never where it writes.
    fn discover_data_dir(&self) -> super::data_dir_discovery::ResolvedDataDir {
        let home = dirs::home_dir();
        let discovered =
            super::data_dir_discovery::resolve(self.data_dir.as_deref(), home.as_deref());
        for warning in data_dir_warnings(&discovered) {
            println!("  Note: {warning}");
        }
        discovered
    }

    pub fn execute(self) -> anyhow::Result<()> {
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(self.run())
    }

    /// Resolve the effective channel for the running `current_version`.
    /// CLI-only by design; see [`pick_upgrade_channel`].
    fn resolved_channel(&self, current_version: &str) -> ChannelChoice {
        pick_upgrade_channel(self.channel, self.stable, current_version)
    }

    /// Effective tier. CLI-only, defaults to OSS.
    fn resolved_tier(&self) -> UpgradeTier {
        self.tier.unwrap_or(UpgradeTier::Oss)
    }

    async fn run(self) -> anyhow::Result<()> {
        // EE is a different distribution path (private repo, license-gated
        // proxy, license install, systemd env), so it gets its own method.
        if self.resolved_tier() == UpgradeTier::Ee {
            return self.run_ee().await;
        }
        self.run_oss().await
    }

    async fn run_oss(self) -> anyhow::Result<()> {
        // Determine the binary path to upgrade
        let binary_path = match &self.path {
            Some(p) => p.clone(),
            None => std::env::current_exe()
                .map_err(|e| anyhow::anyhow!("Failed to determine current binary path: {}", e))?,
        };

        // Resolve symlinks to get the actual binary path
        let binary_path = fs::canonicalize(&binary_path).unwrap_or(binary_path);

        info!("Binary path: {}", binary_path.display());

        // Get current version (the git tag portion only)
        let current_version = current_version_tag();
        info!("Current version: {}", current_version);

        // Determine platform target
        let target = platform_target()?;
        debug!("Detected platform target: {}", target);

        // Resolve channel before any network call so log output reflects
        // the actual subscription. Pinning a `--version` ignores channel.
        let channel_choice = self.resolved_channel(&current_version);
        let channel = channel_choice.channel;

        // Fetch release info. A pinned version has no verdict: pinning is the
        // deliberate way to install any release, older ones included.
        let (release, verdict) = if let Some(ref version) = self.version {
            info!("Fetching release {}...", version);
            (fetch_specific_release(version).await?, None)
        } else {
            info!(
                "Checking for latest release on '{}' channel...",
                channel.as_str()
            );
            let check = check_release_channel(channel, &current_version).await?;
            (check.release, Some(check.verdict))
        };

        let latest_version = &release.tag_name;
        info!("Latest version: {}", latest_version);

        // Compare versions
        if latest_version == &current_version && self.version.is_none() {
            println!("Already up to date ({})", current_version);
            return Ok(());
        }

        if latest_version == &current_version {
            println!("Already on version {}", current_version);
            return Ok(());
        }

        if verdict == Some(UpdateVerdict::UpToDate) {
            println!(
                "Already up to date ({current_version} is the same build as {latest_version})"
            );
            return Ok(());
        }

        // Channel selection is not permission to go backwards. This matters
        // when a beta installation runs plain `temps upgrade`: the newest
        // stable release can be older than the installed beta. An explicit
        // --version remains the deliberate escape hatch for rollback.
        ensure_implicit_upgrade_is_not_downgrade(
            verdict,
            channel,
            &current_version,
            latest_version,
        )?;

        // Find the matching asset
        let tarball_name = format!("temps-{}.tar.gz", target);
        let asset = release
            .assets
            .iter()
            .find(|a| a.name == tarball_name)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "No release asset found for platform '{}'. Available assets: {}",
                    target,
                    release
                        .assets
                        .iter()
                        .map(|a| a.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;

        let size_mb = asset.size as f64 / 1_048_576.0;

        // Display upgrade plan. Echo the channel so the operator can
        // confirm at a glance whether this run is subscribed to stable or
        // beta — easier than scraping logs after the fact.
        let prerelease_label = if release.prerelease {
            " (prerelease)"
        } else {
            ""
        };
        println!();
        println!("  Upgrade available:");
        println!(
            "    {} -> {}{}",
            current_version, latest_version, prerelease_label
        );
        println!("    Channel:  {}", channel_choice.describe());
        println!("    Platform: {}", target);
        println!("    Binary:   {}", binary_path.display());
        println!("    Size:     {:.1} MB", size_mb);
        println!("    Release:  {}", release.html_url);
        println!(
            "    Signature: {}",
            release_signature::describe_release_signature(&release, &tarball_name)
        );
        println!();
        print_lock_capacity_warning(self.database_url.as_deref()).await;

        if self.check {
            println!(
                "Run `{}` to install this update.",
                install_command(self.version.as_deref(), channel_choice)
            );
            return Ok(());
        }

        // Confirm unless --yes
        if !self.yes {
            print!("  Proceed with upgrade? [y/N] ");
            std::io::stdout().flush()?;

            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            let input = input.trim().to_lowercase();

            if input != "y" && input != "yes" {
                println!("  Upgrade cancelled.");
                return Ok(());
            }
        }

        // Check write permissions, and that the release is signed, before
        // downloading
        check_write_permission(&binary_path)?;
        release_signature::ensure_signature_published(&release, &tarball_name, self.allow_unsigned)
            .map_err(|e| {
                e.with_unsigned_remedy(&release_signature::host_unsigned_remedy(&release.tag_name))
            })?;

        let parent = binary_path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("Cannot determine parent directory of binary"))?
            .to_path_buf();

        // The whole upgrade streams through disk. The tarball is ~110 MB and
        // the binary inside it ~270 MB; buffering either one meant a peak well
        // past half a gigabyte, which on a 1 GB host with the server running
        // pushes the box into swap thrashing.
        //
        // The tarball is staged to disk rather than piped straight into the
        // untar because the checksum has to be verified BEFORE any of those
        // bytes are unpacked. A direct download -> gunzip -> tar -> binary
        // pipeline would save the 110 MB of scratch disk but would write
        // unverified content over the live executable.
        let mut download_file = create_upgrade_temp_file(&parent, ".temps-upgrade-dl.")?;
        let download_path = download_file.path().to_path_buf();

        // Download the tarball
        println!("  Downloading {}...", tarball_name);
        let computed = download_asset_to_file(
            &asset.browser_download_url,
            download_file.as_file_mut(),
            &download_path,
        )
        .await?;

        // Fail closed, like install.sh: nothing is unpacked, let alone
        // installed, unless the release publishes a checksum that matches.
        debug!("Verifying checksum...");
        let checksum_text = fetch_expected_checksum(&release, &tarball_name).await?;
        verify_computed_checksum(&computed, &checksum_text)?;
        println!("  Checksum verified.");

        // The checksum ships in the same release as the tarball, so it proves
        // integrity, not origin. The Sigstore signature binds the bytes to the
        // release workflow at this exact tag.
        println!("  Verifying signature...");
        let signature = verify_release_asset(
            &ReleaseTrustSource::PublicGood,
            &release,
            &tarball_name,
            &computed,
            self.allow_unsigned,
        )
        .await
        .map_err(|e| {
            e.with_unsigned_remedy(&release_signature::host_unsigned_remedy(&release.tag_name))
        })?;
        println!("  {}", signature.summary());

        // Extract the binary from the tarball, straight into the staging file
        // that the atomic rename below consumes.
        println!("  Extracting binary...");
        let mut staged_file = create_upgrade_temp_file(&parent, ".temps-upgrade-bin.")?;
        let staged_path = staged_file.path().to_path_buf();
        extract_binary_from_tarball_file(
            download_file.as_file_mut(),
            &download_path,
            staged_file.as_file_mut(),
            &staged_path,
        )?;

        // Close the writable staging handle before the file can ever be
        // executed. This is also required by the in-process updater's
        // preflight: Unix rejects an executable that is still open for write.
        let staged_path = seal_staged_binary(staged_file)?;

        // The Linux tarball also carries the Firecracker guest agent, which
        // must stay in step with the host's wire protocol. Stage it now, while
        // a failure can still be reported before anything on disk changes, and
        // swap it in right after the host binary. A miss is only a warning.
        let staged_agent =
            stage_vm_agent_reporting(download_file.as_file_mut(), &download_path, &binary_path);
        let staged_pty_agent =
            stage_pty_agent_reporting(download_file.as_file_mut(), &download_path, &binary_path);

        // Replace the binary atomically, but only once it has run here. The
        // signature proves the bytes come from this release, not that they
        // are this platform's build.
        println!("  Replacing binary at {}...", binary_path.display());
        install_staged_binary(&binary_path, staged_path)?;
        install_vm_agent_reporting(staged_agent);
        install_pty_agent_reporting(staged_pty_agent);
        print_launcher_refresh_reminder();
        print_microsandbox_refresh_reminder(&binary_path, &self.discover_data_dir().dir);

        println!();
        println!(
            "  Successfully upgraded temps {} -> {}",
            current_version, latest_version
        );
        println!("  Run `temps --version` to verify.");

        // Split topology (ADR-017): the upgrade swapped the on-disk binary but
        // did NOT restart anything. The proxy is systemd-managed and keeps
        // serving :80/:443 on the OLD binary until its own process recycles;
        // the operator-run console must be restarted by hand to load the new
        // binary. We only PRINT the steps — see `restart_guidance`. With
        // `--split` absent this returns an empty string and nothing extra
        // prints, so the default output is unchanged.
        let guidance = restart_guidance(self.split);
        if !guidance.is_empty() {
            print!("{guidance}");
        } else {
            // The units that run this binary keep the old one until they
            // restart: restart them, offer to, or say how.
            use std::io::IsTerminal as _;
            let action = restart::restart_action(
                restart::units_running(&binary_path),
                self.restart,
                self.no_restart,
                std::io::stdin().is_terminal(),
            );
            restart::apply(
                action,
                || {
                    let mut input = String::new();
                    std::io::stdin().read_line(&mut input)?;
                    Ok(input)
                },
                restart::systemctl_restart,
            )?;
        }

        Ok(())
    }

    /// Switch this install to the Enterprise Edition binary.
    ///
    /// Differs from the OSS path: the EE binary lives in a private repo and
    /// is fetched through the license-gated proxy on temps.sh (no GitHub
    /// token on the host). After the swap we install the license to the
    /// data dir and, if a systemd unit exists, point its
    /// `TEMPS_EE_LICENSE_PATH` env at it so restarts keep working.
    async fn run_ee(self) -> anyhow::Result<()> {
        // EE only ships linux-amd64 today. Fail early with a clear message
        // rather than after resolving a version that has no usable asset.
        let target = platform_target()?;
        if target != "linux-amd64" {
            return Err(anyhow::anyhow!(
                "Temps EE currently ships linux-amd64 only (detected '{}'). \
                 macOS / arm64 EE builds are on the roadmap.",
                target
            ));
        }

        // License is mandatory for EE.
        let license_path = self.license_path.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "--tier ee requires --license-path <path-to-license.jwt>. \
                 Download yours from {}/dashboard/license",
                self.ee_api_base()
            )
        })?;
        let license_jwt = fs::read_to_string(&license_path)
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to read license at {}: {}",
                    license_path.display(),
                    e
                )
            })?
            .trim()
            .to_string();
        if license_jwt.is_empty() {
            return Err(anyhow::anyhow!(
                "License file at {} is empty",
                license_path.display()
            ));
        }
        // Shape pre-check (signature is verified by the EE binary at boot).
        let summary = parse_license_summary(&license_jwt)?;

        // Determine the binary path to replace.
        let binary_path = match &self.path {
            Some(p) => p.clone(),
            None => std::env::current_exe()
                .map_err(|e| anyhow::anyhow!("Failed to determine current binary path: {}", e))?,
        };
        let binary_path = fs::canonicalize(&binary_path).unwrap_or(binary_path);

        let api = self.ee_api_base();
        let current_version = current_version_tag();

        // Resolve version (pinned or latest published) from the proxy.
        let version = self.version_to_download(&api).await?;

        // EE asset name: temps-ee-<version-without-v>-linux-amd64.tar.gz
        let asset = format!(
            "temps-ee-{}-{}.tar.gz",
            version.trim_start_matches('v'),
            target
        );

        println!();
        println!("  Switch to Enterprise Edition:");
        println!("    {} -> {} (ee)", current_version, version);
        println!("    Tier:     {}", summary.tier);
        println!("    Expires:  {}", summary.expires_display());
        println!("    Platform: {}", target);
        println!("    Binary:   {}", binary_path.display());
        println!(
            "    Source:   {}/api/ee/download/{}/{}",
            api, version, asset
        );
        println!();
        print_lock_capacity_warning(self.database_url.as_deref()).await;

        if self.check {
            println!("  Run without --check to install.");
            return Ok(());
        }

        if !self.yes {
            print!("  Proceed with EE switch? [y/N] ");
            std::io::stdout().flush()?;
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            let input = input.trim().to_lowercase();
            if input != "y" && input != "yes" {
                println!("  Cancelled.");
                return Ok(());
            }
        }

        check_write_permission(&binary_path)?;

        // Verify checksum first (cheap; fails fast on a bad license/network).
        println!("  Verifying checksum...");
        let expected = fetch_ee_checksum(&api, &version, &asset, &license_jwt).await?;

        let parent = binary_path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("Cannot determine parent directory of binary"))?
            .to_path_buf();

        // Same streaming shape as the OSS path, and for the same reason: see
        // the comment in `run_oss`.
        let mut download_file = create_upgrade_temp_file(&parent, ".temps-upgrade-dl.")?;
        let download_path = download_file.path().to_path_buf();

        println!("  Downloading {}...", asset);
        let computed = download_ee_asset_to_file(
            &api,
            &version,
            &asset,
            &license_jwt,
            download_file.as_file_mut(),
            &download_path,
        )
        .await?;
        verify_computed_checksum(&computed, &expected)?;
        println!("  Checksum verified.");

        println!("  Extracting binary...");
        let mut staged_file = create_upgrade_temp_file(&parent, ".temps-upgrade-bin.")?;
        let staged_path = staged_file.path().to_path_buf();
        extract_binary_from_tarball_file(
            download_file.as_file_mut(),
            &download_path,
            staged_file.as_file_mut(),
            &staged_path,
        )?;

        let staged_path = seal_staged_binary(staged_file)?;

        // Same guest-agent handling as the OSS path: see `run_oss`.
        let staged_agent =
            stage_vm_agent_reporting(download_file.as_file_mut(), &download_path, &binary_path);
        let staged_pty_agent =
            stage_pty_agent_reporting(download_file.as_file_mut(), &download_path, &binary_path);

        println!("  Replacing binary at {}...", binary_path.display());
        finalize_staged_binary(&binary_path, staged_path)?;
        install_vm_agent_reporting(staged_agent);
        install_pty_agent_reporting(staged_pty_agent);
        print_launcher_refresh_reminder();

        let discovered = self.discover_data_dir();
        print_microsandbox_refresh_reminder(&binary_path, &discovered.dir);

        // Install the license into the data dir so the binary finds it.
        let data_dir = resolve_data_dir(&self.data_dir)?;
        let installed_license = install_license(&data_dir, &license_jwt)?;
        println!("  License installed at {}", installed_license.display());
        if let Some(note) = license_location_note(&data_dir, &discovered) {
            println!("  Note: {note}");
        }

        // Best-effort: point the systemd unit at the license so restarts
        // keep working without re-passing --license-path.
        match update_systemd_license_env(&installed_license) {
            Ok(true) => println!("  Updated systemd unit env (TEMPS_EE_LICENSE_PATH)."),
            Ok(false) => {} // no unit / not linux — silent
            Err(e) => println!("  Note: could not update systemd unit env: {e}"),
        }

        println!();
        println!("  Successfully switched to Temps EE {}", version);
        println!("  Restart the service to activate:");
        println!("    sudo systemctl restart temps   # or your service manager");
        println!("  The binary will refuse to start without a valid license.");

        Ok(())
    }

    /// The release to download from `api`: the one the operator named, or the
    /// newest it offers.
    async fn version_to_download(&self, api: &str) -> anyhow::Result<String> {
        match &self.version {
            Some(pinned) => normalize_release_tag(pinned),
            None => offered_release::checked(
                &fetch_latest_ee_version(api).await?,
                self.installed_version.as_deref(),
            ),
        }
    }

    /// Resolve the EE proxy base URL (flag > default), trailing slash trimmed.
    fn ee_api_base(&self) -> String {
        self.ee_api
            .clone()
            .unwrap_or_else(|| DEFAULT_EE_API.to_string())
            .trim_end_matches('/')
            .to_string()
    }
}

/// Build the post-upgrade console-restart guidance for split topology
/// (ADR-017 Phase 3). PURE: returns the exact text to print, performs no
/// I/O, and starts/stops/health-checks NOTHING.
///
/// - `split == false` → returns an empty string (default `temps upgrade`
///   output is unchanged; the caller prints nothing extra).
/// - `split == true`  → returns multi-line guidance explaining that the
///   systemd-managed PROXY keeps serving :80/:443 untouched, and that the
///   operator must MANUALLY restart the console process they run
///   (`temps serve --role=console`), then confirm readiness via
///   `curl -fsS http://<console-address>/readyz`.
fn restart_guidance(split: bool) -> String {
    if !split {
        return String::new();
    }

    let mut out = String::new();
    out.push('\n');
    out.push_str("  Split topology (ADR-017) — finish the upgrade manually:\n");
    out.push('\n');
    out.push_str("  The new binary is in place, but temps did NOT restart anything.\n");
    out.push_str("  • The PROXY (`temps proxy`) is your systemd-managed, always-on\n");
    out.push_str("    service that serves :80/:443. It keeps running and serving\n");
    out.push_str("    traffic untouched — you do not restart it for a console upgrade.\n");
    out.push_str("  • The CONSOLE (`temps serve --role=console`) is NOT managed by\n");
    out.push_str("    temps. It is whatever YOU run it as — a manual process, a custom\n");
    out.push_str("    systemd unit, a supervised job, etc. You must restart it yourself\n");
    out.push_str("    so it loads the new binary.\n");
    out.push('\n');
    out.push_str("  1. Restart however you run the console, for example:\n");
    out.push_str("       # if you run it as a manual/foreground process: stop it, then\n");
    out.push_str("       temps serve --role=console --console-address <host:port> \\\n");
    out.push_str(
        "         --proxy-address <proxy-host:port> [--proxy-tls-address <proxy-host:port>]\n",
    );
    out.push_str("       # if you wrapped it in your own unit, restart that unit instead\n");
    out.push('\n');
    out.push_str("  2. Confirm the console is ready (expects 'ready' / HTTP 200):\n");
    out.push_str("       curl -fsS http://<console-address>/readyz\n");
    out.push('\n');
    out.push_str("  temps does NOT restart, manage, or health-check the console for you.\n");
    out
}

/// Extract the clean version tag from the compiled TEMPS_VERSION string.
/// TEMPS_VERSION format: "v1.0.0 (abc1234) built 2025-01-25 12:34:56 UTC"
/// or: "v1.0.0-abc1234 built 2025-01-25 12:34:56 UTC"
///
/// The parsing lives in `temps_core::worker_install::version_tag`, so the
/// server's worker commands pin the same version this reports.
pub fn current_version_tag() -> String {
    temps_core::worker_install::version_tag(env!("TEMPS_VERSION"))
}

/// How long the pre-update lock capacity check may take. It is advisory and
/// must never hold up an upgrade.
const LOCK_CAPACITY_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The pre-update warning for an instance whose PostgreSQL lock table is too
/// small for its TimescaleDB chunk count, `Ok(None)` when it fits. `Err` is
/// why the check could not run.
pub(crate) async fn lock_capacity_warning(database_url: &str) -> Result<Option<String>, String> {
    let mut options = temps_database::connect_options(database_url);
    options
        .max_connections(1)
        .min_connections(0)
        .connect_timeout(LOCK_CAPACITY_CHECK_TIMEOUT);
    let check = async {
        let db = sea_orm::Database::connect(options)
            .await
            .map_err(|error| format!("could not connect to the database: {error}"))?;
        let capacity = temps_schema::read_lock_capacity(db.get_postgres_connection_pool()).await;
        let _ = db.close().await;
        capacity.map_err(|error| format!("could not read the lock settings: {error}"))
    };
    let capacity = tokio::time::timeout(LOCK_CAPACITY_CHECK_TIMEOUT, check)
        .await
        .map_err(|_| format!("timed out after {}s", LOCK_CAPACITY_CHECK_TIMEOUT.as_secs()))??;
    Ok(lock_capacity_warning_for(&capacity))
}

/// [`lock_capacity_warning`] for capacity already read.
pub(crate) fn lock_capacity_warning_for(capacity: &temps_schema::LockCapacity) -> Option<String> {
    capacity.at_risk().then(|| {
        format!(
            "PostgreSQL may run out of lock slots while the new release migrates: {}. {} Do it \
             before upgrading: a migration that runs out is rolled back and the upgrade stops \
             there until the setting is raised.",
            capacity.describe(),
            capacity.remedy()
        )
    })
}

/// Print the lock capacity warning under the upgrade plan, before anything
/// is downloaded or replaced. Without a database URL there is nothing to
/// check; a failed check is noted and does not stop the upgrade.
async fn print_lock_capacity_warning(database_url: Option<&str>) {
    let database = match crate::database_url_source::resolve_database_url(
        database_url,
        crate::database_url_source::UrlDiscovery::InstalledService,
    ) {
        Ok(database) => database,
        Err(not_found) => {
            debug!("Skipping the pre-update lock capacity check: {not_found}");
            return;
        }
    };
    database.announce_discovery();
    match lock_capacity_warning(database.url()).await {
        Ok(None) => debug!("PostgreSQL lock table fits this instance's chunk count"),
        Ok(Some(warning)) => {
            println!("  Warning: {warning}");
            println!();
        }
        Err(reason) => {
            println!("  Note: could not check PostgreSQL lock capacity ({reason}).");
            println!();
        }
    }
}

/// How long a single background update check may take before it's abandoned.
const UPDATE_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Delay before the first startup check so it never competes with startup
/// work (DB migrations, plugin init, proxy bind) for I/O or log attention.
const UPDATE_CHECK_STARTUP_DELAY: std::time::Duration = std::time::Duration::from_secs(30);

/// Default re-check interval. Two hours stays comfortably below GitHub's
/// unauthenticated API limit while surfacing releases promptly.
const DEFAULT_UPDATE_CHECK_INTERVAL_HOURS: u64 = 2;
const DEFAULT_UPDATE_CHECK_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(DEFAULT_UPDATE_CHECK_INTERVAL_HOURS * 60 * 60);
const UPDATE_CHECK_INTERVAL_ENV: &str = "TEMPS_UPDATE_CHECK_INTERVAL_HOURS";
const MIN_UPDATE_CHECK_INTERVAL_HOURS: u64 = 1;
const MAX_UPDATE_CHECK_INTERVAL_HOURS: u64 = 168;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
enum UpdateCheckIntervalError {
    #[error("value '{value}' is not a whole number of hours")]
    InvalidNumber { value: String },
    #[error("{hours} hours is outside the supported range 1..=168")]
    OutOfRange { hours: u64 },
    #[error("value is not valid UTF-8")]
    NotUnicode,
}

fn parse_update_check_interval_hours(value: &str) -> Result<u64, UpdateCheckIntervalError> {
    let hours =
        value
            .trim()
            .parse::<u64>()
            .map_err(|_| UpdateCheckIntervalError::InvalidNumber {
                value: value.to_string(),
            })?;
    if !(MIN_UPDATE_CHECK_INTERVAL_HOURS..=MAX_UPDATE_CHECK_INTERVAL_HOURS).contains(&hours) {
        return Err(UpdateCheckIntervalError::OutOfRange { hours });
    }
    Ok(hours)
}

pub fn configured_update_check_interval() -> std::time::Duration {
    let configured_hours = match std::env::var(UPDATE_CHECK_INTERVAL_ENV) {
        Ok(value) => match parse_update_check_interval_hours(&value) {
            Ok(hours) => hours,
            Err(error) => {
                tracing::warn!(
                    variable = UPDATE_CHECK_INTERVAL_ENV,
                    value = %value,
                    error = %error,
                    default_hours = DEFAULT_UPDATE_CHECK_INTERVAL_HOURS,
                    "Invalid update-check interval; using the default"
                );
                return DEFAULT_UPDATE_CHECK_INTERVAL;
            }
        },
        Err(std::env::VarError::NotPresent) => DEFAULT_UPDATE_CHECK_INTERVAL_HOURS,
        Err(std::env::VarError::NotUnicode(_)) => {
            let error = UpdateCheckIntervalError::NotUnicode;
            tracing::warn!(
                variable = UPDATE_CHECK_INTERVAL_ENV,
                error = %error,
                default_hours = DEFAULT_UPDATE_CHECK_INTERVAL_HOURS,
                "Invalid update-check interval; using the default"
            );
            return DEFAULT_UPDATE_CHECK_INTERVAL;
        }
    };
    let interval = std::time::Duration::from_secs(configured_hours * 60 * 60);
    tracing::info!(
        interval_hours = configured_hours,
        variable = UPDATE_CHECK_INTERVAL_ENV,
        "Release update-check cadence configured"
    );
    interval
}

/// A newer release the background notifier found for this install's channel.
pub struct UpdateNotice {
    pub security_update: bool,
    pub current_version: String,
    pub latest_version: String,
    pub channel: UpgradeChannel,
    /// GitHub release page (release notes) for the newer version.
    pub release_url: String,
}

/// Prerelease identifier with semver §11 ordering: numeric identifiers
/// compare numerically and rank below alphanumeric ones (`Num` before
/// `Alpha` in the enum gives that via derived `Ord`).
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PreIdent {
    Num(u64),
    Alpha(String),
}

/// Sort key for a `vMAJOR.MINOR.PATCH[-pre]` tag, ordered per semver:
/// core version first, then "release beats prerelease" (the `bool`), then
/// prerelease identifiers element-wise (a longer identifier list wins a
/// shared prefix, which is exactly `Vec`'s derived ordering).
type VersionSortKey = ((u64, u64, u64), bool, Vec<PreIdent>);

/// Parse a tag into its ordering key. `None` when the tag isn't
/// version-shaped — callers must treat that as "not comparable", never as
/// older or newer.
fn version_sort_key(tag: &str) -> Option<VersionSortKey> {
    let v = tag.trim().trim_start_matches('v');
    let (core, pre) = match v.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (v, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let (is_release, idents) = match pre {
        None => (true, Vec::new()),
        Some(p) => (
            false,
            p.split('.')
                .map(|ident| {
                    ident
                        .parse::<u64>()
                        .map(PreIdent::Num)
                        .unwrap_or_else(|_| PreIdent::Alpha(ident.to_string()))
                })
                .collect(),
        ),
    };
    Some(((major, minor, patch), is_release, idents))
}

/// Is `candidate` strictly newer than `current`? Conservative by design:
/// if either tag doesn't parse as a version, the answer is `false` — the
/// notifier would rather stay silent than nag a dev build or a fork with
/// exotic tags. `temps upgrade` still installs any release, downgrades
/// included, that the operator explicitly pins with `--version`.
#[cfg(test)]
fn is_newer_version(candidate: &str, current: &str) -> bool {
    update_verdict(current, candidate) == UpdateVerdict::Available
}

/// How the newest release on a channel relates to the running build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpdateVerdict {
    /// The channel's newest release is the running version, or the same
    /// commit under another name.
    UpToDate,
    /// The channel's newest release is strictly newer: suggest it.
    Available,
    /// The running build is newer than anything on the channel (e.g. a
    /// nightly host whose channel is set to stable). Never a suggestion:
    /// installing the channel's release would be a downgrade.
    AheadOfChannel,
    /// Both are release tags, on different lines, and nothing known orders
    /// them. Never a suggestion: it could be a downgrade.
    Undetermined,
    /// One of the tags is not version-shaped (a dev build or a fork tag).
    Incomparable,
}

/// Compare the newest release on a channel against the running version from
/// the two tags alone. Within one release line (betas and stable, or
/// nightlies) that is plain semver. A nightly against a beta or stable cut
/// needs [`update_verdict_with`] and the evidence [`check_release_channel`]
/// gathers; from tags alone such a pair is ordered only by core version.
#[cfg(test)]
pub(crate) fn update_verdict(current: &str, latest: &str) -> UpdateVerdict {
    update_verdict_with(current, latest, &OrderingEvidence::default())
}

/// The single rule every "is there an update?" surface (`temps doctor`, the
/// background notifier, the console's check and update, `temps upgrade`) must
/// agree on: only a strictly newer release is an update, never merely a
/// different one. Semver orders tags within a release line; across lines
/// (a nightly against a beta or stable cut) semver is meaningless, because
/// `nightly.*` sorts above `beta.*` alphabetically and below the stable
/// release of the same core version whatever their age, so the order comes
/// from `evidence` ([`release_order::cross_line_order`]).
pub(crate) fn update_verdict_with(
    current: &str,
    latest: &str,
    evidence: &OrderingEvidence,
) -> UpdateVerdict {
    if current.trim() == latest.trim() {
        return UpdateVerdict::UpToDate;
    }
    if version_sort_key(latest).is_none() || version_sort_key(current).is_none() {
        return UpdateVerdict::Incomparable;
    }
    match order_tags(current, latest, evidence) {
        Some(std::cmp::Ordering::Greater) => UpdateVerdict::Available,
        Some(std::cmp::Ordering::Less) => UpdateVerdict::AheadOfChannel,
        Some(std::cmp::Ordering::Equal) => UpdateVerdict::UpToDate,
        None => UpdateVerdict::Undetermined,
    }
}

/// Order `latest` against `current`: semver within a release line, `evidence`
/// across lines. `None` when a tag is not a version or nothing orders them.
fn order_tags(
    current: &str,
    latest: &str,
    evidence: &OrderingEvidence,
) -> Option<std::cmp::Ordering> {
    let latest_key = version_sort_key(latest)?;
    let current_key = version_sort_key(current)?;
    if ReleaseLine::of(current) == ReleaseLine::of(latest) {
        return Some(latest_key.cmp(&current_key));
    }
    release_order::cross_line_order(current, latest, current_key.0, latest_key.0, evidence)
}

impl UpdateVerdict {
    /// The same relation as the console API reports it.
    pub(crate) fn comparison(self) -> temps_core::ReleaseComparison {
        match self {
            Self::UpToDate => temps_core::ReleaseComparison::UpToDate,
            Self::Available => temps_core::ReleaseComparison::UpdateAvailable,
            Self::AheadOfChannel => temps_core::ReleaseComparison::AheadOfChannel,
            Self::Undetermined | Self::Incomparable => temps_core::ReleaseComparison::Undetermined,
        }
    }
}

/// Refuse a channel-selected release that is older than the running build, or
/// that may be: the two could not be ordered, or the running build's tag is
/// not a version (a development or fork build). `verdict` is
/// [`check_release_channel`]'s, or `None` when the operator pinned the version
/// with `--version`, the deliberate way to install any release.
fn ensure_implicit_upgrade_is_not_downgrade(
    verdict: Option<UpdateVerdict>,
    channel: UpgradeChannel,
    current: &str,
    candidate: &str,
) -> anyhow::Result<()> {
    if verdict == Some(UpdateVerdict::AheadOfChannel) {
        anyhow::bail!(
            "Refusing to downgrade temps from {} to {} selected by the '{}' channel. \
             Choose a channel that contains a newer release (for example `--channel beta`) \
             or explicitly authorize the rollback with `--version {}`.",
            current,
            candidate,
            channel.as_str(),
            candidate
        );
    }
    if matches!(
        verdict,
        Some(UpdateVerdict::Undetermined | UpdateVerdict::Incomparable)
    ) {
        anyhow::bail!(
            "Could not establish that {}, the newest release on the '{}' channel, is newer than \
             the running {}, so installing it could be a downgrade. To install it anyway, pin it \
             with `--version {}`.",
            candidate,
            channel.as_str(),
            current,
            candidate
        );
    }
    Ok(())
}

/// One background update check: fetch the newest release on this install's
/// channel and return a notice if it is strictly newer than the running
/// binary. Every failure path (network, GitHub quota, unparsable tags)
/// collapses to `None` with a debug log — the notifier is advisory and must
/// never surface errors to an operator who didn't ask for a check.
pub async fn check_for_newer_release(configured_channel: Option<&str>) -> Option<UpdateNotice> {
    let current_version = current_version_tag();
    // An explicit channel from settings wins; otherwise fall back to the tag
    // the running binary carries, which is what the CLI has always done.
    let channel = configured_channel
        .and_then(UpgradeChannel::from_setting)
        .unwrap_or_else(|| UpgradeChannel::for_installed_version(&current_version));

    let ChannelCheck {
        release,
        verdict,
        security_update,
    } = match tokio::time::timeout(
        UPDATE_CHECK_TIMEOUT,
        check_release_channel(channel, &current_version),
    )
    .await
    {
        Ok(Ok(check)) => check,
        Ok(Err(e)) => {
            debug!(
                "Update check on '{}' channel failed: {}",
                channel.as_str(),
                e
            );
            return None;
        }
        Err(_) => {
            debug!(
                "Update check on '{}' channel timed out after {:?}",
                channel.as_str(),
                UPDATE_CHECK_TIMEOUT
            );
            return None;
        }
    };

    if verdict == UpdateVerdict::Available {
        Some(UpdateNotice {
            security_update,
            current_version,
            latest_version: release.tag_name,
            channel,
            release_url: release.html_url,
        })
    } else {
        debug!(
            "temps {} has no update on '{}' channel (latest published: {}, verdict: {:?})",
            current_version,
            channel.as_str(),
            release.tag_name,
            verdict
        );
        None
    }
}

/// Background task for `temps serve`: check for a newer release shortly
/// after startup, then re-check at the configured interval. Each hit is published into the
/// shared `UpdateStatusSlot`, which `GET /settings/update-status` serves so
/// the web console can render an upgrade banner; a single WARN line covers
/// headless/log-only operators. Never returns; the caller detaches it on a
/// long-lived runtime.
pub async fn update_notifier_loop(
    slot: Arc<temps_core::UpdateStatusSlot>,
    interval: std::time::Duration,
    config_service: Arc<temps_config::ConfigService>,
) {
    tokio::time::sleep(UPDATE_CHECK_STARTUP_DELAY).await;
    loop {
        // Re-read every pass so switching channel in the console takes effect
        // on the next check instead of requiring a restart. Reading the
        // settings also publishes the private server setting asked below.
        let configured_channel = config_service
            .get_settings()
            .await
            .ok()
            .and_then(|s| s.self_update().channel);
        let check = check_for_newer_release(configured_channel.as_deref());
        if let Some(notice) = unless_private(check).await {
            tracing::warn!(
                current_version = %notice.current_version,
                latest_version = %notice.latest_version,
                channel = notice.channel.as_str(),
                "A new temps release is available: {} -> {} ({} channel). \
                 See {} or run `temps upgrade`.",
                notice.current_version,
                notice.latest_version,
                notice.channel.as_str(),
                temps_core::UPGRADE_DOCS_URL
            );
            slot.set(temps_core::AvailableUpdate {
                security_update: notice.security_update,
                current_version: notice.current_version,
                latest_version: notice.latest_version,
                channel: notice.channel.as_str().to_string(),
                release_url: notice.release_url,
                checked_at: chrono::Utc::now(),
            });
        }
        tokio::time::sleep(interval).await;
    }
}

/// What an automatic update `check` finds; on a private server it is not run.
async fn unless_private<T>(check: impl std::future::Future<Output = Option<T>>) -> Option<T> {
    if let Err(blocked) = temps_core::outbound::permit(OutboundCall::UpdateCheck) {
        debug!("{blocked}");
        return None;
    }
    check.await
}

/// Determine the platform target string matching release asset names.
pub(crate) fn platform_target() -> anyhow::Result<String> {
    let target = match (OS, ARCH) {
        ("macos", "x86_64") => "darwin-amd64",
        ("macos", "aarch64") => "darwin-arm64",
        ("linux", "x86_64") => "linux-amd64",
        ("linux", "aarch64") => "linux-arm64",
        _ => {
            return Err(anyhow::anyhow!(
                "Unsupported platform: {} {}. Self-upgrade is available for: \
                 macOS (x86_64, aarch64), Linux (x86_64, aarch64)",
                OS,
                ARCH
            ));
        }
    };
    Ok(target.to_string())
}

/// Fetch the latest release on a given channel from GitHub.
///
/// Pulls every release page and returns the greatest semantic version for the
/// requested channel. GitHub orders by creation time, so nightly releases can
/// push the latest stable beyond the first page and backfilled releases can
/// violate semantic-version order.
///
/// Note: this returns the channel's *newest* release, which may be older
/// than the absolute newest tag — that's the point. A `Stable` host on a
/// project actively shipping `vX.Y.Z-beta.N` should ignore those betas.
pub async fn fetch_latest_release_in_channel(
    channel: UpgradeChannel,
) -> anyhow::Result<GitHubRelease> {
    let target = platform_target()?;
    fetch_latest_release_in_channel_from(channel, GITHUB_RELEASES_API, &target).await
}

async fn fetch_latest_release_in_channel_from(
    channel: UpgradeChannel,
    releases_api: &str,
    target: &str,
) -> anyhow::Result<GitHubRelease> {
    let releases = fetch_all_releases(releases_api).await?;
    pick_latest_installable(releases, channel, target)
}

/// The newest release on a channel and how it relates to the running build.
pub(crate) struct ChannelCheck {
    pub(crate) release: GitHubRelease,
    pub(crate) verdict: UpdateVerdict,
    /// The release is an update and fixes a vulnerability the running build has.
    pub(crate) security_update: bool,
}

/// Fetch the newest installable release on `channel` and decide whether it is
/// an update for `current_version`. When the two are on different release
/// lines (a nightly against a beta or stable cut) this makes one more bounded
/// call, GitHub's compare API, for their commit ancestry, and falls back to
/// the publish times in the release list it already fetched.
pub(crate) async fn check_release_channel(
    channel: UpgradeChannel,
    current_version: &str,
) -> anyhow::Result<ChannelCheck> {
    let target = platform_target()?;
    check_release_channel_from(
        channel,
        current_version,
        GITHUB_RELEASES_API,
        &target,
        &release_order::GITHUB_ANCESTRY,
        is_tagged_build(env!("TEMPS_VERSION")),
    )
    .await
}

/// Was this binary built from the release tag it reports? A build between
/// tags (`v0.1.0-abc1234 built ...`) reports the older tag.
fn is_tagged_build(full_version: &str) -> bool {
    full_version.split_whitespace().next()
        == Some(temps_core::worker_install::version_tag(full_version).as_str())
}

async fn check_release_channel_from(
    channel: UpgradeChannel,
    current_version: &str,
    releases_api: &str,
    target: &str,
    ancestry_client: &release_order::AncestryClient,
    tagged_build: bool,
) -> anyhow::Result<ChannelCheck> {
    let releases = fetch_all_releases(releases_api).await?;
    let current_published_at = releases
        .iter()
        .find(|release| release.tag_name == current_version.trim())
        .and_then(|release| release.published_at);
    let dates = ReleaseDates::of(&releases);
    let release = pick_latest_installable(releases, channel, target)?;

    let cross_line = version_sort_key(current_version).is_some()
        && version_sort_key(&release.tag_name).is_some()
        && release_order::needs_ancestry(current_version, &release.tag_name);
    // A build between tags has commits its tag lacks, so what holds for the
    // tag does not hold for the build.
    if cross_line && !tagged_build {
        return Ok(ChannelCheck {
            release,
            verdict: UpdateVerdict::Undetermined,
            security_update: false,
        });
    }

    let mut evidence = OrderingEvidence {
        ancestry: None,
        current_published_at,
        latest_published_at: release.published_at,
    };
    if cross_line {
        evidence.ancestry = match ancestry_client
            .fetch(releases_api, current_version, &release.tag_name)
            .await
        {
            Ok(ancestry) => Some(ancestry),
            Err(error) => {
                debug!(
                    current = current_version,
                    latest = %release.tag_name,
                    "Commit ancestry unavailable, ordering by publish time: {error}"
                );
                None
            }
        };
    }
    let verdict = update_verdict_with(current_version, &release.tag_name, &evidence);
    let security_update = verdict == UpdateVerdict::Available
        && release.is_security_update_when_newer(current_version, &dates);
    Ok(ChannelCheck {
        release,
        verdict,
        security_update,
    })
}

fn pick_latest_installable(
    releases: Vec<GitHubRelease>,
    channel: UpgradeChannel,
    target: &str,
) -> anyhow::Result<GitHubRelease> {
    // Decided before the picker consumes the list: an empty channel and a
    // channel without this platform's archive need different advice.
    let channel_has_releases = releases
        .iter()
        .any(|release| channel.includes(release) && version_sort_key(&release.tag_name).is_some());
    pick_installable_release_for_channel(releases, channel, target)
        .ok_or_else(|| no_installable_release_error(channel, channel_has_releases, target))
}

/// Every release in the repository, all pages.
async fn fetch_all_releases(releases_api: &str) -> anyhow::Result<Vec<GitHubRelease>> {
    let client = temps_core::http_client::client();
    let mut releases = Vec::new();
    let mut page = 1_u32;
    loop {
        let url = format!("{}?per_page=100&page={}", releases_api, page);
        let response = client
            .get(&url)
            .header("User-Agent", "temps-self-upgrade")
            .header("Accept", "application/vnd.github.v3+json")
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to fetch release page {}: {}", page, e))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(anyhow::anyhow!(
                "GitHub API returned {} when fetching release page {}: {}",
                status,
                page,
                body
            ));
        }

        let page_releases: Vec<GitHubRelease> = response.json().await.map_err(|e| {
            anyhow::anyhow!("Failed to parse releases response page {}: {}", page, e)
        })?;
        let fetch_next_page = release_page_requires_next(&page_releases);
        releases.extend(page_releases);

        if !fetch_next_page {
            break;
        }
        page += 1;
    }
    Ok(releases)
}

/// Explain why a channel offers nothing to install. The stable channel with
/// no release at all is the common case while Temps ships only betas: say so
/// plainly and name `--channel beta`, rather than an obscure lookup failure.
fn no_installable_release_error(
    channel: UpgradeChannel,
    channel_has_releases: bool,
    target: &str,
) -> anyhow::Error {
    match (channel, channel_has_releases) {
        (UpgradeChannel::Stable, false) => anyhow::anyhow!(
            "The stable channel has no releases yet: every Temps release so far is a \
             prerelease. Run `temps upgrade --channel beta` to install the newest beta."
        ),
        (UpgradeChannel::Stable, true) => anyhow::anyhow!(
            "No stable release ships a temps-{}.tar.gz archive for this platform. \
             Run `temps upgrade --channel beta` to include prereleases.",
            target
        ),
        (UpgradeChannel::Beta, _) => anyhow::anyhow!(
            "No stable or beta releases with a temps-{}.tar.gz asset found.",
            target
        ),
        (UpgradeChannel::Nightly, _) => anyhow::anyhow!(
            "No nightly releases with a temps-{}.tar.gz asset found. The nightly build only cuts a new tag when \
             `main` has commits since the last one — check the 'Nightly Release' \
             workflow run history, or try `--channel beta`.",
            target
        ),
    }
}

fn release_page_requires_next(releases: &[GitHubRelease]) -> bool {
    releases.len() == 100
}

/// Pure picker — split out so tests can drive it without an HTTP mock.
fn pick_release_for_channel(
    releases: Vec<GitHubRelease>,
    channel: UpgradeChannel,
) -> Option<GitHubRelease> {
    releases
        .into_iter()
        .filter(|release| channel.includes(release))
        .filter_map(|release| {
            version_sort_key(&release.tag_name).map(|sort_key| (sort_key, release))
        })
        .max_by(|left, right| left.0.cmp(&right.0))
        .map(|(_, release)| release)
}

/// Select the newest release that this host can actually install. GitHub can
/// contain semver-valid test releases without binary assets; selecting one of
/// those makes `temps upgrade --check` fail even when an older, real release
/// exists in the same channel.
fn pick_installable_release_for_channel(
    releases: Vec<GitHubRelease>,
    channel: UpgradeChannel,
    target: &str,
) -> Option<GitHubRelease> {
    let tarball_name = format!("temps-{}.tar.gz", target);
    pick_release_for_channel(
        releases
            .into_iter()
            .filter(|release| {
                release
                    .assets
                    .iter()
                    .any(|asset| asset.name == tarball_name)
            })
            .collect(),
        channel,
    )
}

/// Normalize a caller-supplied version into a release tag, rejecting anything
/// that is not a plain semver-shaped tag.
///
/// **This is a security boundary, not cosmetics.** The tag is interpolated into
/// a GitHub API path, and the `url` crate resolves `..` segments when parsing —
/// so an unvalidated tag like `v/../../../../../owner/repo/releases/latest`
/// walks out of `gotempsh/temps` and resolves to *another repository's* release.
/// Everything downstream then behaves normally: it downloads that release's
/// `temps-<target>.tar.gz`, checks it against that release's own `.sha256`
/// (which of course matches), executes it for the version preflight, and
/// installs it over the running binary. In other words, a caller who can reach
/// `temps upgrade --version` or `POST /settings/update` could install an
/// arbitrary binary. Keep this strict.
pub(crate) fn normalize_release_tag(version: &str) -> anyhow::Result<String> {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        return Err(anyhow::anyhow!("Version must not be empty"));
    }

    let core = trimmed.strip_prefix('v').unwrap_or(trimmed);
    // Split off the prerelease/build suffix; the numeric core is validated
    // separately so `1.2.3` and `1.2.3-beta.4` are both accepted but
    // `1.2.3/../x` is not.
    let (numeric, suffix) = match core.split_once(['-', '+']) {
        Some((numeric, suffix)) => (numeric, Some(suffix)),
        None => (core, None),
    };

    let mut parts = numeric.split('.');
    let mut components = 0;
    for _ in 0..3 {
        let component = parts.next().ok_or_else(|| {
            anyhow::anyhow!("Version '{version}' must look like 'v1.2.3' or 'v1.2.3-beta.4'")
        })?;
        if component.is_empty() || !component.bytes().all(|b| b.is_ascii_digit()) {
            return Err(anyhow::anyhow!(
                "Version '{version}' has a non-numeric component '{component}'"
            ));
        }
        components += 1;
    }
    if components != 3 || parts.next().is_some() {
        return Err(anyhow::anyhow!(
            "Version '{version}' must have exactly three numeric components"
        ));
    }

    if let Some(suffix) = suffix {
        // Deliberately narrow: alphanumerics, dot and dash only. No slashes, no
        // percent-encoding, nothing that can add or escape a path segment.
        if suffix.is_empty()
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        {
            return Err(anyhow::anyhow!(
                "Version '{version}' has an unsupported prerelease suffix"
            ));
        }
        if suffix.split('.').any(|segment| segment.is_empty()) {
            return Err(anyhow::anyhow!(
                "Version '{version}' has an empty prerelease segment"
            ));
        }
    }

    Ok(format!("v{core}"))
}

/// Fetch a specific release by tag from GitHub.
pub(crate) async fn fetch_specific_release(version: &str) -> anyhow::Result<GitHubRelease> {
    fetch_specific_release_from(version, GITHUB_RELEASES_API).await
}

async fn fetch_specific_release_from(
    version: &str,
    releases_api: &str,
) -> anyhow::Result<GitHubRelease> {
    let tag = normalize_release_tag(version)?;

    // Built by pushing a validated segment rather than string interpolation, so
    // even a future validation slip cannot alter the path structure.
    let mut url = reqwest::Url::parse(&format!("{}/tags/", releases_api.trim_end_matches('/')))
        .map_err(|e| anyhow::anyhow!("Failed to build the release URL: {e}"))?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("Failed to build the release URL"))?
        .pop_if_empty()
        .push(&tag);
    let url = url.to_string();

    let client = temps_core::http_client::client();
    let response = client
        .get(&url)
        .header("User-Agent", "temps-self-upgrade")
        .header("Accept", "application/vnd.github.v3+json")
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to fetch release {}: {}", tag, e))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(anyhow::anyhow!("Release '{}' not found", tag));
        }
        return Err(anyhow::anyhow!(
            "GitHub API returned {} when fetching release {}: {}",
            status,
            tag,
            body
        ));
    }

    response
        .json::<GitHubRelease>()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to parse release response: {}", e))
}

/// Download a release asset as bytes.
pub(crate) async fn download_asset(url: &str) -> anyhow::Result<Vec<u8>> {
    let client = temps_core::http_client::client();
    let response = client
        .get(url)
        .header("User-Agent", "temps-self-upgrade")
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to download asset: {}", e))?;

    if !response.status().is_success() {
        return Err(anyhow::anyhow!(
            "Failed to download asset: HTTP {}",
            response.status()
        ));
    }

    response
        .bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| anyhow::anyhow!("Failed to read download response: {}", e))
}

/// [`download_asset`] for an asset that is never larger than `max_bytes`:
/// reading stops there, whatever the server sends.
pub(crate) async fn download_asset_up_to(url: &str, max_bytes: u64) -> anyhow::Result<Vec<u8>> {
    let mut response = temps_core::http_client::client()
        .get(url)
        .header("User-Agent", "temps-self-upgrade")
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to download {url}: {e}"))?;
    if !response.status().is_success() {
        anyhow::bail!("Failed to download {url}: HTTP {}", response.status());
    }
    let mut data = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to read {url}: {e}"))?
    {
        if data.len() as u64 + chunk.len() as u64 > max_bytes {
            anyhow::bail!("{url} is larger than the {max_bytes} bytes expected at most");
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

/// Download a release asset as text (for checksums).
pub(crate) async fn download_asset_text(url: &str) -> anyhow::Result<String> {
    let client = temps_core::http_client::client();
    let response = client
        .get(url)
        .header("User-Agent", "temps-self-upgrade")
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to download checksum: {}", e))?;

    if !response.status().is_success() {
        return Err(anyhow::anyhow!(
            "Failed to download checksum: HTTP {}",
            response.status()
        ));
    }

    response
        .text()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to read checksum response: {}", e))
}

/// Stream a release asset to an already-open file, hashing it in the same pass.
///
/// Returns the lowercase hex SHA256 of everything written, so the caller can
/// verify the download without reading the file back. The whole point is that
/// the artifact never exists in memory: the release tarball is ~110 MB and the
/// binary inside it ~270 MB, which does not fit alongside a running server on
/// a 1 GB host.
pub(crate) async fn download_asset_to_file(
    url: &str,
    dest: &mut fs::File,
    dest_path: &Path,
) -> anyhow::Result<String> {
    let client = temps_core::http_client::client();
    let response = client
        .get(url)
        .header("User-Agent", "temps-self-upgrade")
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to download asset: {}", e))?;

    if !response.status().is_success() {
        return Err(anyhow::anyhow!(
            "Failed to download asset: HTTP {}",
            response.status()
        ));
    }

    stream_response_to_file(response, dest, dest_path).await
}

/// Shared body of the streaming downloads (OSS release and EE proxy).
///
/// Peak memory here is one HTTP chunk (tens of KB), not the asset size.
async fn stream_response_to_file(
    mut response: reqwest::Response,
    file: &mut fs::File,
    dest_path: &Path,
) -> anyhow::Result<String> {
    use sha2::{Digest, Sha256};

    file.seek(std::io::SeekFrom::Start(0)).map_err(|e| {
        anyhow::anyhow!(
            "Failed to seek download file {}: {}",
            dest_path.display(),
            e
        )
    })?;
    file.set_len(0).map_err(|e| {
        anyhow::anyhow!(
            "Failed to truncate download file {}: {}",
            dest_path.display(),
            e
        )
    })?;
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to read download response: {}", e))?
    {
        hasher.update(&chunk);
        file.write_all(&chunk).map_err(|e| {
            anyhow::anyhow!(
                "Failed to write download to {} (after {} bytes): {}",
                dest_path.display(),
                written,
                e
            )
        })?;
        written += chunk.len() as u64;
    }

    file.flush().map_err(|e| {
        anyhow::anyhow!("Failed to flush download to {}: {}", dest_path.display(), e)
    })?;

    debug!("Downloaded {} bytes to {}", written, dest_path.display());
    Ok(hex::encode(hasher.finalize()))
}

/// Parse the expected hash out of a `.sha256` file body.
///
/// Format: `"<hash>  <filename>"` or `"<hash> <filename>"`.
fn parse_expected_checksum(checksum_text: &str) -> anyhow::Result<String> {
    let hash = checksum_text
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow::anyhow!("Invalid checksum file format: the file is empty"))?
        .to_lowercase();
    // A truncated download or an HTML error page must read as "unverifiable",
    // not as a mismatch against garbage.
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(anyhow::anyhow!(
            "Invalid checksum file format: '{}' is not a SHA-256 digest",
            hash.chars().take(80).collect::<String>()
        ));
    }
    Ok(hash)
}

/// Compare an already-computed SHA256 against a `.sha256` file body.
///
/// Split out from [`verify_checksum`] so the streaming download can verify the
/// digest it accumulated on the way to disk, instead of re-reading the file (or
/// keeping it in memory) just to hash it a second time.
pub(crate) fn verify_computed_checksum(computed: &str, checksum_text: &str) -> anyhow::Result<()> {
    let expected = parse_expected_checksum(checksum_text)?;
    let computed = computed.to_lowercase();

    if computed != expected {
        return Err(anyhow::anyhow!(
            "Checksum mismatch!\n  Expected: {}\n  Got:      {}",
            expected,
            computed
        ));
    }

    Ok(())
}

/// Name of the combined checksum manifest every release publishes next to
/// the per-tarball `.sha256` files (`sha256sum` output for all tarballs).
const COMBINED_CHECKSUMS_ASSET: &str = "checksums.txt";

/// The published asset that carries the expected SHA-256 for a tarball.
#[derive(Debug)]
pub(crate) enum ChecksumSource<'a> {
    /// `<tarball>.sha256`, the tarball's own checksum file.
    Sibling(&'a GitHubAsset),
    /// `checksums.txt`, used only when the sibling file is missing.
    Combined(&'a GitHubAsset),
}

/// Find where a release publishes the checksum for `tarball_name`.
///
/// Fails closed: a release that publishes neither `<tarball>.sha256` nor a
/// `checksums.txt` cannot be verified, and neither `temps upgrade` nor the
/// console's self-update will install it. Same contract as `install.sh`.
pub(crate) fn find_checksum_source<'a>(
    release: &'a GitHubRelease,
    tarball_name: &str,
) -> anyhow::Result<ChecksumSource<'a>> {
    let sibling_name = format!("{tarball_name}.sha256");
    if let Some(asset) = release.assets.iter().find(|a| a.name == sibling_name) {
        return Ok(ChecksumSource::Sibling(asset));
    }
    if let Some(asset) = release
        .assets
        .iter()
        .find(|a| a.name == COMBINED_CHECKSUMS_ASSET)
    {
        return Ok(ChecksumSource::Combined(asset));
    }
    Err(anyhow::anyhow!(
        "Release {} publishes no SHA-256 checksum for {} (looked for '{}' and '{}'), so the \
         download cannot be verified. Refusing to install an unverified binary. Pick a release \
         that publishes checksums with `temps upgrade --version <tag>`, or report the broken \
         release at {}",
        release.tag_name,
        tarball_name,
        sibling_name,
        COMBINED_CHECKSUMS_ASSET,
        release.html_url
    ))
}

/// Extract the expected hash for `file_name` from a `sha256sum`-style
/// manifest (`<hash>  <name>` per line, `*<name>` in binary mode).
pub(crate) fn checksum_for_file(manifest: &str, file_name: &str) -> anyhow::Result<String> {
    manifest
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let hash = fields.next()?;
            let name = fields.next()?.trim_start_matches('*');
            // `sha256sum dir/file` records the path; match on the file name.
            let name = name.rsplit('/').next().unwrap_or(name);
            (name == file_name).then(|| hash.to_string())
        })
        .next()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{} has no entry for {}, so the download cannot be verified",
                COMBINED_CHECKSUMS_ASSET,
                file_name
            )
        })
}

/// Download the expected SHA-256 line for `tarball_name` from `release`.
/// Errors if the release publishes no checksum for it (see
/// [`find_checksum_source`]); the result feeds [`verify_computed_checksum`].
pub(crate) async fn fetch_expected_checksum(
    release: &GitHubRelease,
    tarball_name: &str,
) -> anyhow::Result<String> {
    match find_checksum_source(release, tarball_name)? {
        ChecksumSource::Sibling(asset) => download_asset_text(&asset.browser_download_url).await,
        ChecksumSource::Combined(asset) => {
            let manifest = download_asset_text(&asset.browser_download_url).await?;
            checksum_for_file(&manifest, tarball_name)
        }
    }
}

/// Verify SHA256 checksum of downloaded data.
pub(crate) fn verify_checksum(data: &[u8], checksum_text: &str) -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(data);
    let computed = hex::encode(hasher.finalize());

    verify_computed_checksum(&computed, checksum_text)
}

/// Extract the `temps` binary from a gzipped tarball.
///
/// No production caller remains — both `temps upgrade` and the in-process
/// self-updater stream through disk via [`extract_binary_from_tarball_file`].
/// Kept `#[cfg(test)]` as the byte-identical baseline the streaming path is
/// checked against.
#[cfg(test)]
pub(crate) fn extract_binary_from_tarball(tarball_bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    use flate2::read::GzDecoder;
    use std::io::Read;

    let decoder = GzDecoder::new(tarball_bytes);
    let mut archive = tar::Archive::new(decoder);

    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?;

        if path.file_name().map(|n| n == "temps").unwrap_or(false) {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            return Ok(buf);
        }
    }

    Err(anyhow::anyhow!(
        "Binary 'temps' not found in the downloaded tarball"
    ))
}

/// Extract the `temps` binary from an open gzipped tarball, straight into an
/// already-open staging file.
///
/// The streaming counterpart of [`extract_binary_from_tarball`]: the gunzip and
/// untar run over the file, and the entry is copied out with `std::io::copy`,
/// so memory stays at one copy buffer instead of holding the ~270 MB
/// uncompressed binary (which `read_to_end` would additionally double while
/// growing its `Vec`).
pub(crate) fn extract_binary_from_tarball_file(
    tarball: &mut fs::File,
    tarball_path: &Path,
    dest: &mut fs::File,
    dest_path: &Path,
) -> anyhow::Result<u64> {
    extract_entry_from_tarball_file(tarball, tarball_path, dest, dest_path, "temps")?
        .ok_or_else(|| anyhow::anyhow!("Binary 'temps' not found in the downloaded tarball"))
}

/// Stream one named regular-file entry out of an open gzipped tarball.
///
/// Returns `Ok(None)` when the tarball has no entry called `entry_name`, so a
/// caller can tell "this release does not ship it" (the Linux tarballs carry
/// `temps-vm-agent`, macOS and older ones do not) from a real extraction
/// failure. Every validation [`extract_binary_from_tarball_file`] documents
/// applies unchanged: regular files only, size checked against the tar header,
/// and an empty entry is an error.
fn extract_entry_from_tarball_file(
    tarball: &mut fs::File,
    tarball_path: &Path,
    dest: &mut fs::File,
    dest_path: &Path,
    entry_name: &str,
) -> anyhow::Result<Option<u64>> {
    use flate2::read::GzDecoder;

    tarball.seek(std::io::SeekFrom::Start(0)).map_err(|e| {
        anyhow::anyhow!(
            "Failed to seek downloaded tarball {}: {}",
            tarball_path.display(),
            e
        )
    })?;
    let decoder = GzDecoder::new(std::io::BufReader::new(tarball));
    let mut archive = tar::Archive::new(decoder);

    let entries = archive
        .entries()
        .map_err(|e| anyhow::anyhow!("Failed to read tarball {}: {}", tarball_path.display(), e))?;

    for entry in entries {
        let mut entry = entry.map_err(|e| {
            anyhow::anyhow!(
                "Failed to read entry in tarball {}: {}",
                tarball_path.display(),
                e
            )
        })?;
        let is_binary = entry
            .path()
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to read entry path in tarball {}: {}",
                    tarball_path.display(),
                    e
                )
            })?
            .file_name()
            .map(|n| n == entry_name)
            .unwrap_or(false);

        if !is_binary {
            continue;
        }

        // An entry can carry the right name and still not be a binary: an
        // empty file, a symlink or a hard link named `temps` would copy zero
        // bytes and pass a size check of 0 == 0, landing on the executable the
        // whole system runs.
        let entry_type = entry.header().entry_type();
        if !entry_type.is_file() {
            return Err(anyhow::anyhow!(
                "Entry '{}' in tarball {} is not a regular file ({:?})",
                entry_name,
                tarball_path.display(),
                entry_type
            ));
        }

        // `Entry::size`, not `Header::size`: the former is the number of bytes
        // the entry reader yields, honouring a PAX size override, while the
        // latter reports the logical size and disagrees for PAX and sparse
        // entries, which would read as a truncation that never happened.
        let declared = entry.size();

        dest.seek(std::io::SeekFrom::Start(0)).map_err(|e| {
            anyhow::anyhow!(
                "Failed to seek staged binary {}: {}",
                dest_path.display(),
                e
            )
        })?;
        dest.set_len(0).map_err(|e| {
            anyhow::anyhow!(
                "Failed to truncate staged binary {}: {}",
                dest_path.display(),
                e
            )
        })?;
        let written = std::io::copy(&mut entry, dest).map_err(|e| {
            anyhow::anyhow!("Failed to extract binary to {}: {}", dest_path.display(), e)
        })?;

        // Validate before the rename, not after. The verified checksum covers
        // the tarball, so a short read here (full disk, truncated gzip stream)
        // would otherwise put a valid-looking but incomplete file over the live
        // executable. Comparing against the tar header's declared size is free
        // and catches exactly that.
        if written != declared {
            return Err(anyhow::anyhow!(
                "Extracted binary is truncated: expected {} bytes, wrote {} to {}",
                declared,
                written,
                dest_path.display()
            ));
        }
        if written == 0 {
            return Err(anyhow::anyhow!(
                "Entry '{}' in tarball {} is empty",
                entry_name,
                tarball_path.display()
            ));
        }

        debug!(
            "Extracted {} ({} bytes) to {}",
            entry_name,
            written,
            dest_path.display()
        );
        return Ok(Some(written));
    }

    Ok(None)
}

/// File name of the Firecracker guest agent that the Linux release tarballs
/// carry beside `temps`. `temps firecracker setup` stages it from the
/// directory of the running executable, so an upgrade has to keep it in step
/// with the host binary or the two drift apart on the wire protocol.
pub(crate) const VM_AGENT_BINARY_NAME: &str = "temps-vm-agent";

/// How an operator recovers when the guest agent could not be refreshed.
///
/// Deliberately not "re-run `temps upgrade`": by the time this is shown the
/// host binary is already the new version, so a second run stops at "Already
/// up to date" before it downloads anything and could never repair the agent.
const VM_AGENT_MANUAL_INSTALL_HINT: &str = "To refresh it, extract temps-vm-agent from this \
     release's temps-linux-<arch>.tar.gz and pass it to \
     `temps firecracker setup --vm-agent-bin <path>`.";

/// A guest agent extracted from the release tarball and sealed, waiting to be
/// moved over the copy that sits beside the `temps` binary.
///
/// Staging and installing are separate so the agent can be pulled out of the
/// tarball (and any extraction failure known) before the host binary is
/// replaced, then swapped in right after it, both by atomic rename.
#[derive(Debug)]
pub(crate) struct StagedVmAgent {
    staged: TempPath,
    dest: PathBuf,
}

impl StagedVmAgent {
    /// Where [`StagedVmAgent::install`] will put the agent.
    pub(crate) fn dest(&self) -> &Path {
        &self.dest
    }

    /// Atomically replace (or create) the guest agent beside the binary.
    pub(crate) fn install(self) -> anyhow::Result<PathBuf> {
        let StagedVmAgent { staged, dest } = self;
        finalize_staged_binary(&dest, staged)?;
        Ok(dest)
    }
}

/// File name of the sandbox terminal agent that the Linux release tarballs
/// carry beside `temps`. `temps firecracker setup` and `temps microsandbox
/// setup` stage it from the directory of the running executable, so an
/// upgrade refreshes it with the host binary; a missing one only costs
/// `temps sandbox shell`, never the sandbox itself.
pub(crate) const PTY_AGENT_BINARY_NAME: &str = temps_sandbox_providers::PTY_AGENT_BINARY_NAME;

const PTY_AGENT_MANUAL_INSTALL_HINT: &str = "To refresh it, extract temps-pty-agent from this \
     release's temps-linux-<arch>.tar.gz and pass it to \
     `temps firecracker setup --pty-agent-bin <path>` and \
     `temps microsandbox setup --pty-agent-bin <path>`.";

/// Guest agents pulled out of the release that matches the running binary,
/// held in a scratch directory that is removed when this value is dropped.
#[derive(Debug)]
pub(crate) struct ReleaseGuestAgents {
    dir: tempfile::TempDir,
    tag: String,
}

impl ReleaseGuestAgents {
    /// The extracted agent called `name`, if the release shipped it.
    pub(crate) fn path(&self, name: &str) -> Option<PathBuf> {
        let path = self.dir.path().join(name);
        path.is_file().then_some(path)
    }

    /// Tag of the release the agents came from, for messages.
    pub(crate) fn tag(&self) -> &str {
        &self.tag
    }
}

/// Download the release tarball that matches this binary and extract the
/// named guest agents (`temps-vm-agent`, `temps-pty-agent`) from it.
///
/// This is what `temps firecracker setup` / `temps microsandbox setup` fall
/// back to when no agent sits beside the executable and none was passed, so a
/// fresh install does not depend on the operator unpacking an archive by hand.
/// It goes through the same pipeline as `temps upgrade`: the tarball streams
/// to disk, and nothing is unpacked unless the release publishes a checksum
/// that matches and a Sigstore signature from its release workflow. The version is the running binary's own, because the VM
/// agent has to agree with the host on the wire protocol.
///
/// An agent the release does not ship is simply absent from the result
/// (older releases and macOS tarballs carry none); the caller reports it.
pub(crate) async fn fetch_guest_agents_from_release(
    names: &[&str],
) -> anyhow::Result<ReleaseGuestAgents> {
    let target = platform_target()?;
    fetch_guest_agents_from_release_from(
        names,
        GITHUB_RELEASES_API,
        &current_version_tag(),
        &target,
        std::time::Duration::from_secs(300),
        &ReleaseTrustSource::PublicGood,
    )
    .await
}

/// One deadline covers release metadata, the streamed archive and checksum;
/// the signature check follows on its own bounds. The endpoint, deadline and Sigstore trust root are
/// injectable so tests never depend on public releases.
async fn fetch_guest_agents_from_release_from(
    names: &[&str],
    releases_api: &str,
    tag: &str,
    target: &str,
    deadline: std::time::Duration,
    trust: &ReleaseTrustSource,
) -> anyhow::Result<ReleaseGuestAgents> {
    if names
        .iter()
        .any(|name| ![VM_AGENT_BINARY_NAME, PTY_AGENT_BINARY_NAME].contains(name))
    {
        return Err(anyhow::anyhow!(
            "Unknown guest agent requested from release {tag}"
        ));
    }
    // The deadline covers the transfers (metadata, archive, checksum). The
    // signature check runs after it on its own bounds (bundle retries, a 30 s
    // TUF refresh that falls back to the embedded root), so a slow archive
    // cannot cancel it before that fallback gets its turn.
    let (release, tarball_name, dir, mut tarball, tarball_path, computed) =
        tokio::time::timeout(deadline, async {
            let release = fetch_specific_release_from(tag, releases_api).await?;
            let tarball_name = format!("temps-{}.tar.gz", target);
            let asset = release
                .assets
                .iter()
                .find(|a| a.name == tarball_name)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "release {} has no {} asset to take the guest agents from",
                        release.tag_name,
                        tarball_name
                    )
                })?;
            // An unsigned release is refused before the ~110 MB download.
            ensure_signature_published(&release, &tarball_name, false).map_err(|e| {
                e.with_unsigned_remedy(release_signature::GUEST_AGENT_UNSIGNED_REMEDY)
            })?;

            let dir = tempfile::tempdir()
                .map_err(|e| anyhow::anyhow!("Failed to create a scratch directory: {}", e))?;
            let tarball_path = dir.path().join(&tarball_name);
            let mut tarball = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&tarball_path)
                .map_err(|e| {
                    anyhow::anyhow!("Failed to create {}: {}", tarball_path.display(), e)
                })?;

            let computed =
                download_asset_to_file(&asset.browser_download_url, &mut tarball, &tarball_path)
                    .await?;
            let checksum_text = fetch_expected_checksum(&release, &tarball_name).await?;
            verify_computed_checksum(&computed, &checksum_text)?;
            anyhow::Ok((release, tarball_name, dir, tarball, tarball_path, computed))
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "Fetching guest agents from release {tag} timed out after {} seconds",
                deadline.as_secs_f64(),
            )
        })??;

    // The agents run as root inside every VM, so they get the same origin
    // check as the host binary, and no unsigned opt-out: an explicit
    // `--vm-agent-bin`/`--pty-agent-bin` path is the way around it.
    verify_release_asset(trust, &release, &tarball_name, &computed, false)
        .await
        .map_err(|e| e.with_unsigned_remedy(release_signature::GUEST_AGENT_UNSIGNED_REMEDY))?;

    for name in names {
        let out_path = dir.path().join(name);
        let mut out = fs::File::create(&out_path)
            .map_err(|e| anyhow::anyhow!("Failed to create {}: {}", out_path.display(), e))?;
        let extracted = extract_entry_from_tarball_file(
            &mut tarball,
            &tarball_path,
            &mut out,
            &out_path,
            name,
        )?;
        drop(out);
        if extracted.is_none() {
            let _ = fs::remove_file(&out_path);
        }
    }
    // The ~110 MB archive is not needed once the entries are out.
    drop(tarball);
    let _ = fs::remove_file(&tarball_path);

    Ok(ReleaseGuestAgents {
        dir,
        tag: release.tag_name,
    })
}

/// Explicit paths take precedence even when invalid: setup reports that error
/// rather than silently substituting a download for the operator's choice.
pub(crate) fn guest_agent_needs_fetch(
    explicit: Option<&Path>,
    beside: Option<&Path>,
    dest: &Path,
) -> bool {
    explicit.is_none() && !beside.is_some_and(Path::is_file) && !dest.is_file()
}

/// A guest-side binary shipped beside `temps` in the Linux release tarballs.
struct ShippedAgent {
    /// Entry name in the tarball and file name beside the host binary.
    binary_name: &'static str,
    /// What to call it in upgrade output.
    label: &'static str,
    /// What to tell the operator when it could not be refreshed.
    manual_hint: &'static str,
    /// What to tell the operator after it was refreshed.
    refreshed_hint: &'static str,
}

const VM_AGENT: ShippedAgent = ShippedAgent {
    binary_name: VM_AGENT_BINARY_NAME,
    label: "Firecracker guest agent",
    manual_hint: VM_AGENT_MANUAL_INSTALL_HINT,
    refreshed_hint: "Re-run `temps firecracker setup` to give new sandboxes the updated agent.",
};

const PTY_AGENT: ShippedAgent = ShippedAgent {
    binary_name: PTY_AGENT_BINARY_NAME,
    label: "sandbox terminal agent",
    manual_hint: PTY_AGENT_MANUAL_INSTALL_HINT,
    refreshed_hint: "Re-run `temps firecracker setup` / `temps microsandbox setup` to stage it; \
         sandboxes keep the terminal agent they were created with, so recreate one to pick it up.",
};

/// Pull `temps-vm-agent` out of the downloaded tarball into a sealed staging
/// file beside `binary_path`.
///
/// `Ok(None)` means the release does not ship an agent (macOS, or a Linux
/// release from before it was bundled) and is not a problem. An `Err` means
/// the tarball does carry one and it could not be staged; callers treat that
/// as a warning, never as a reason to abandon the host upgrade, because the
/// agent is secondary to the binary that carries the security and migration
/// fixes.
pub(crate) fn stage_vm_agent_from_tarball(
    tarball: &mut fs::File,
    tarball_path: &Path,
    binary_path: &Path,
) -> anyhow::Result<Option<StagedVmAgent>> {
    stage_agent_from_tarball(&VM_AGENT, tarball, tarball_path, binary_path)
}

/// [`stage_vm_agent_from_tarball`] for `temps-pty-agent`, with the same
/// contract: `Ok(None)` when the release does not ship one. The upgrade
/// flow goes through `stage_pty_agent_reporting`; this is the testable seam.
#[cfg(test)]
pub(crate) fn stage_pty_agent_from_tarball(
    tarball: &mut fs::File,
    tarball_path: &Path,
    binary_path: &Path,
) -> anyhow::Result<Option<StagedVmAgent>> {
    stage_agent_from_tarball(&PTY_AGENT, tarball, tarball_path, binary_path)
}

fn stage_agent_from_tarball(
    agent: &ShippedAgent,
    tarball: &mut fs::File,
    tarball_path: &Path,
    binary_path: &Path,
) -> anyhow::Result<Option<StagedVmAgent>> {
    let parent = binary_path.parent().ok_or_else(|| {
        anyhow::anyhow!(
            "Cannot determine the directory of {} to place {} in",
            binary_path.display(),
            agent.binary_name
        )
    })?;
    let dest = parent.join(agent.binary_name);

    let mut staged_file = create_upgrade_temp_file(parent, ".temps-upgrade-agent.")?;
    let staged_path = staged_file.path().to_path_buf();
    let extracted = extract_entry_from_tarball_file(
        tarball,
        tarball_path,
        staged_file.as_file_mut(),
        &staged_path,
        agent.binary_name,
    )?;
    if extracted.is_none() {
        // Dropping the NamedTempFile removes the scratch file.
        return Ok(None);
    }

    let staged = seal_staged_binary(staged_file)?;
    Ok(Some(StagedVmAgent { staged, dest }))
}

/// `temps upgrade` wrapper over the staging helpers: a failure is printed as
/// a warning and the upgrade carries on without refreshing the agent.
fn stage_agent_reporting(
    agent: &ShippedAgent,
    tarball: &mut fs::File,
    tarball_path: &Path,
    binary_path: &Path,
) -> Option<StagedVmAgent> {
    match stage_agent_from_tarball(agent, tarball, tarball_path, binary_path) {
        Ok(staged) => staged,
        Err(e) => {
            println!(
                "  Warning: could not stage {} from the release: {}",
                agent.binary_name, e
            );
            println!(
                "  The existing {} (if any) was left untouched. {}",
                agent.label, agent.manual_hint
            );
            None
        }
    }
}

fn stage_vm_agent_reporting(
    tarball: &mut fs::File,
    tarball_path: &Path,
    binary_path: &Path,
) -> Option<StagedVmAgent> {
    stage_agent_reporting(&VM_AGENT, tarball, tarball_path, binary_path)
}

fn stage_pty_agent_reporting(
    tarball: &mut fs::File,
    tarball_path: &Path,
    binary_path: &Path,
) -> Option<StagedVmAgent> {
    stage_agent_reporting(&PTY_AGENT, tarball, tarball_path, binary_path)
}

/// Install a staged agent after the host binary has been replaced, and say
/// what happened. Never fails the upgrade: `temps` is already on disk.
fn install_agent_reporting(agent: &ShippedAgent, staged: Option<StagedVmAgent>) {
    let Some(staged) = staged else {
        return;
    };
    let dest = staged.dest().to_path_buf();
    match staged.install() {
        Ok(path) => {
            println!("  Updated {} at {}", agent.label, path.display());
            println!("  {}", agent.refreshed_hint);
        }
        Err(e) => {
            println!(
                "  Warning: could not update the {} at {}: {}",
                agent.label,
                dest.display(),
                e
            );
            println!(
                "  The host is upgraded but the {} is the previous version. {}",
                agent.label, agent.manual_hint
            );
        }
    }
}

fn print_microsandbox_refresh_reminder(upgraded_binary: &Path, data_dir: &Path) {
    if let Some(reminder) = super::microsandbox::runtime_refresh_reminder(upgraded_binary, data_dir)
    {
        println!("  Note: {reminder}");
    }
}

fn print_launcher_refresh_reminder() {
    if let Some(reminder) = super::firecracker::launcher_refresh_reminder() {
        println!("  Note: {reminder}");
    }
}

fn install_vm_agent_reporting(staged: Option<StagedVmAgent>) {
    install_agent_reporting(&VM_AGENT, staged);
}

fn install_pty_agent_reporting(staged: Option<StagedVmAgent>) {
    install_agent_reporting(&PTY_AGENT, staged);
}

/// Securely create an upgrade scratch file beside the target binary.
///
/// This preserves constant-memory/same-filesystem staging while `tempfile`
/// supplies an unpredictable name and atomic create-new semantics.
pub(crate) fn create_upgrade_temp_file(
    parent: &Path,
    prefix: &str,
) -> anyhow::Result<NamedTempFile> {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempfile_in(parent)
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to create upgrade temporary file in {}: {}",
                parent.display(),
                e
            )
        })
}

/// Run the staged binary's `--version` before trusting it.
///
/// Catches the failures a checksum cannot: a build for the wrong libc, a
/// missing shared library, a corrupted extraction. Cheap insurance — without
/// it, a binary that cannot exec turns a one-click update into an outage that
/// only a console on the host can fix. It also catches a genuine release
/// archive for another platform: the Sigstore signature binds the bytes to the
/// release workflow and tag, not to the asset name, so a signed
/// `temps-linux-arm64.tar.gz` offered as `temps-linux-amd64.tar.gz` verifies,
/// and only running it shows it cannot work here.
///
/// Runs directly against the already-staged extraction file (the same one
/// `finalize_staged_binary` will persist) instead of writing a second full
/// copy just to exec it — that second copy is exactly the kind of extra
/// in-memory/on-disk buffering the streaming rewrite of this flow removed
/// everywhere else.
pub(crate) fn preflight_staged_binary(staged_path: &Path) -> anyhow::Result<()> {
    preflight_staged_binary_within(staged_path, PREFLIGHT_TIMEOUT)
}

/// How long the staged binary gets to print its version.
const PREFLIGHT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// At most this much of the staged binary's stderr is kept for the error.
const PREFLIGHT_STDERR_LIMIT: u64 = 64 * 1024;

/// How long to wait for the stderr of a binary that already exited.
const PREFLIGHT_STDERR_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Replace `binary_path` with the staged binary only once it has run on this
/// host (see [`preflight_staged_binary`]); a binary that cannot run leaves the
/// installed one untouched.
pub(crate) fn install_staged_binary(
    binary_path: &Path,
    staged_path: TempPath,
) -> anyhow::Result<()> {
    preflight_staged_binary(staged_path.as_ref())?;
    finalize_staged_binary(binary_path, staged_path)
}

fn preflight_staged_binary_within(
    staged_path: &Path,
    timeout: std::time::Duration,
) -> anyhow::Result<()> {
    use std::io::Read;
    use std::process::Stdio;

    let mut child = std::process::Command::new(staged_path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            anyhow::anyhow!(
                "The downloaded binary could not be executed on this host: {}. \
                 The running version was left untouched.",
                e
            )
        })?;
    // Drain stderr on a thread so a chatty binary cannot block on a full pipe
    // while this thread waits for it; only the first 64 KiB is kept. The
    // result comes back over a channel, never a join: a descendant that
    // inherited stderr can hold the pipe open long after the binary exits.
    let stderr = child.stderr.take();
    let (stderr_tx, stderr_rx) = std::sync::mpsc::sync_channel::<String>(1);
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        if let Some(mut stderr) = stderr {
            let _ = (&mut stderr)
                .take(PREFLIGHT_STDERR_LIMIT)
                .read_to_end(&mut kept);
            let _ = stderr_tx.send(String::from_utf8_lossy(&kept).trim().to_string());
            let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        }
    });

    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(anyhow::anyhow!(
                    "The downloaded binary did not answer `{} --version` within {} seconds and \
                     was stopped. The running version was left untouched.",
                    staged_path.display(),
                    timeout.as_secs_f64()
                ));
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(anyhow::anyhow!(
                    "Could not wait for the downloaded binary {}: {}. \
                     The running version was left untouched.",
                    staged_path.display(),
                    e
                ));
            }
        }
    };
    if status.success() {
        return Ok(());
    }
    // The binary has exited; give its stderr a moment, bounded by the
    // deadline, then report without it rather than wait on a descendant.
    let grace = deadline
        .saturating_duration_since(std::time::Instant::now())
        .min(PREFLIGHT_STDERR_GRACE);
    let stderr = stderr_rx
        .recv_timeout(grace)
        .unwrap_or_else(|_| "(no error output within the deadline)".to_string());
    Err(anyhow::anyhow!(
        "The downloaded binary exited with {} when asked for its version: {}. \
         The running version was left untouched.",
        status,
        stderr
    ))
}

/// Finish writing a staged executable, make it durable, and close its writable
/// handle.
///
/// Closing the handle is part of the correctness contract: the in-process
/// updater executes this path for its preflight, and Unix can reject (or kill)
/// an executable while any process still has it open for writing.
pub(crate) fn seal_staged_binary(staged_file: NamedTempFile) -> anyhow::Result<TempPath> {
    let staged_path = staged_file.path().to_path_buf();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        staged_file.as_file().set_permissions(perms).map_err(|e| {
            anyhow::anyhow!(
                "Failed to set executable permissions on staged binary {}: {}",
                staged_path.display(),
                e
            )
        })?;
    }

    staged_file.as_file().sync_all().map_err(|e| {
        anyhow::anyhow!(
            "Failed to sync staged binary {} before closing its write handle: {}",
            staged_path.display(),
            e
        )
    })?;

    Ok(staged_file.into_temp_path())
}

/// Atomically persist a sealed staged binary over the target.
pub(crate) fn finalize_staged_binary(
    binary_path: &Path,
    staged_path: TempPath,
) -> anyhow::Result<()> {
    let staged_path_for_error = staged_path.to_path_buf();

    // The destination normally exists, so overwrite-capable `persist` is the
    // correct atomic operation; `persist_noclobber` would reject an upgrade.
    staged_path.persist(binary_path).map_err(|e| {
        anyhow::anyhow!(
            "Failed to atomically replace binary {} using staged file {}: {}",
            binary_path.display(),
            staged_path_for_error.display(),
            e.error
        )
    })?;

    sync_binary_parent(binary_path)?;
    Ok(())
}

#[cfg(unix)]
fn sync_binary_parent(binary_path: &Path) -> anyhow::Result<()> {
    let parent = binary_path.parent().ok_or_else(|| {
        anyhow::anyhow!(
            "Cannot determine parent directory of replaced binary {}",
            binary_path.display()
        )
    })?;
    let directory = fs::File::open(parent).map_err(|e| {
        anyhow::anyhow!(
            "Binary {} was replaced, but failed to open parent directory {} for sync: {}",
            binary_path.display(),
            parent.display(),
            e
        )
    })?;
    directory.sync_all().map_err(|e| {
        anyhow::anyhow!(
            "Binary {} was replaced, but failed to sync parent directory {}: {}",
            binary_path.display(),
            parent.display(),
            e
        )
    })
}

#[cfg(not(unix))]
fn sync_binary_parent(_binary_path: &Path) -> anyhow::Result<()> {
    Ok(())
}

/// Check we have write permission to the binary path.
pub(crate) fn check_write_permission(binary_path: &PathBuf) -> anyhow::Result<()> {
    // Check the parent directory is writable (for atomic rename)
    let parent = binary_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Cannot determine parent directory of binary"))?;

    let md = fs::metadata(parent)
        .map_err(|e| anyhow::anyhow!("Cannot access directory {}: {}", parent.display(), e))?;

    if md.permissions().readonly() {
        return Err(anyhow::anyhow!(
            "No write permission to {}. You may need to run with sudo.",
            parent.display()
        ));
    }

    // Also check the file itself (if it exists)
    if binary_path.exists() {
        let file_md = fs::metadata(binary_path).map_err(|e| {
            anyhow::anyhow!("Cannot access binary at {}: {}", binary_path.display(), e)
        })?;

        if file_md.permissions().readonly() {
            return Err(anyhow::anyhow!(
                "Binary at {} is read-only. You may need to run with sudo.",
                binary_path.display()
            ));
        }
    }

    Ok(())
}

/// Replace the binary using an atomic persist strategy:
/// 1. Securely create and write a random temp file next to the target
/// 2. Set executable permissions
/// 3. Sync it, persist it over the target, and sync the parent directory
///
/// No production caller remains — both `temps upgrade` and the in-process
/// self-updater stage into a file via [`create_upgrade_temp_file`] and commit
/// with [`finalize_staged_binary`] directly. Kept `#[cfg(test)]` to exercise
/// the write-then-finalize sequence from an in-memory buffer.
#[cfg(test)]
pub(crate) fn replace_binary(binary_path: &Path, new_binary: &[u8]) -> anyhow::Result<()> {
    let parent = binary_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Cannot determine parent directory"))?;

    let mut staged_file = create_upgrade_temp_file(parent, ".temps-upgrade-bin.")?;
    let staged_path = staged_file.path().to_path_buf();
    staged_file
        .as_file_mut()
        .write_all(new_binary)
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to write staged binary {} for {}: {}",
                staged_path.display(),
                binary_path.display(),
                e
            )
        })?;

    let staged_path = seal_staged_binary(staged_file)?;
    finalize_staged_binary(binary_path, staged_path)
}

// ── EE proxy helpers ────────────────────────────────────────────────────────

/// Minimal decoded view of an EE license JWT for the upgrade pre-check and
/// the confirmation summary. Signature is NOT verified here — only the EE
/// binary (with its embedded pubkey) can do that. This catches typos and
/// already-expired licenses before a long download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LicenseSummary {
    pub tier: String,
    /// `exp` claim (unix seconds), if present.
    pub exp: Option<i64>,
}

impl LicenseSummary {
    fn expires_display(&self) -> String {
        match self.exp {
            Some(e) => chrono::DateTime::<chrono::Utc>::from_timestamp(e, 0)
                .map(|dt| dt.to_rfc3339())
                .unwrap_or_else(|| e.to_string()),
            None => "unknown".to_string(),
        }
    }
}

/// Decode a base64url (no-padding) string. JWT segments use this alphabet
/// (`-`/`_` instead of `+`/`/`, no `=` padding). Small self-contained
/// decoder so we don't pull in the `base64` crate just for this.
fn decode_base64url(input: &str) -> Result<Vec<u8>, String> {
    fn val(c: u8) -> Result<u8, String> {
        match c {
            b'A'..=b'Z' => Ok(c - b'A'),
            b'a'..=b'z' => Ok(c - b'a' + 26),
            b'0'..=b'9' => Ok(c - b'0' + 52),
            b'-' => Ok(62),
            b'_' => Ok(63),
            _ => Err(format!("invalid base64url character: {}", c as char)),
        }
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0u8;
    for &b in bytes {
        acc = (acc << 6) | val(b)? as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

/// Decode + shape-validate an EE license JWT. Returns its tier/exp summary.
/// Rejects malformed JWTs, non-premium/enterprise tiers, and expired
/// licenses. Pure (takes `now` for testability via the wrapper below).
fn parse_license_summary(jwt: &str) -> anyhow::Result<LicenseSummary> {
    parse_license_summary_at(jwt, chrono::Utc::now().timestamp())
}

fn parse_license_summary_at(jwt: &str, now: i64) -> anyhow::Result<LicenseSummary> {
    let parts: Vec<&str> = jwt.split('.').collect();
    if parts.len() != 3 {
        return Err(anyhow::anyhow!(
            "License is not a valid JWT (expected 3 segments, got {})",
            parts.len()
        ));
    }
    let payload = decode_base64url(parts[1])
        .map_err(|e| anyhow::anyhow!("Failed to decode license payload: {e}"))?;
    let claims: serde_json::Value = serde_json::from_slice(&payload)
        .map_err(|e| anyhow::anyhow!("License payload is not valid JSON: {e}"))?;

    let tier = claims
        .get("tier")
        .and_then(|t| t.as_str())
        .ok_or_else(|| anyhow::anyhow!("License has no 'tier' claim"))?
        .to_string();
    if tier != "premium" && tier != "enterprise" {
        return Err(anyhow::anyhow!(
            "License tier '{}' cannot run the EE binary (need premium or enterprise)",
            tier
        ));
    }

    let exp = claims.get("exp").and_then(|e| e.as_i64());
    if let Some(exp) = exp {
        if exp <= now {
            return Err(anyhow::anyhow!(
                "License expired at unix {} (now {})",
                exp,
                now
            ));
        }
    }

    Ok(LicenseSummary { tier, exp })
}

/// Resolve the latest published EE version tag from the proxy.
async fn fetch_latest_ee_version(api: &str) -> anyhow::Result<String> {
    #[derive(Deserialize)]
    struct ReleasesResponse {
        releases: Vec<ReleaseEntry>,
    }
    #[derive(Deserialize)]
    struct ReleaseEntry {
        tag: String,
    }

    let url = format!("{}/api/ee/releases", api);
    let client = temps_core::http_client::client();
    let resp = client
        .get(&url)
        .header("User-Agent", "temps-self-upgrade")
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to fetch EE releases from {}: {}", url, e))?;
    if !resp.status().is_success() {
        return Err(anyhow::anyhow!(
            "EE releases endpoint returned {} ({})",
            resp.status(),
            url
        ));
    }
    let body: ReleasesResponse = resp
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to parse EE releases response: {}", e))?;
    body.releases
        .into_iter()
        .next()
        .map(|r| r.tag)
        .ok_or_else(|| anyhow::anyhow!("No published EE releases found at {}", url))
}

/// Fetch the `.sha256` for an EE asset through the license-gated proxy.
async fn fetch_ee_checksum(
    api: &str,
    version: &str,
    asset: &str,
    license_jwt: &str,
) -> anyhow::Result<String> {
    let url = format!("{}/api/ee/download/{}/{}/sha256", api, version, asset);
    let client = temps_core::http_client::client();
    let resp = client
        .get(&url)
        .header("User-Agent", "temps-self-upgrade")
        .header("Authorization", format!("Bearer {}", license_jwt))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to fetch EE checksum: {}", e))?;
    if !resp.status().is_success() {
        return Err(anyhow::anyhow!(
            "EE checksum request returned {} (is your license valid?)",
            resp.status()
        ));
    }
    resp.text()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to read EE checksum: {}", e))
}

/// Stream an EE binary tarball through the license-gated proxy into `dest`,
/// returning its lowercase hex SHA256.
///
/// Streaming counterpart of the OSS `download_asset_to_file`; the EE tarball is
/// the same size and would blow the same memory budget.
async fn download_ee_asset_to_file(
    api: &str,
    version: &str,
    asset: &str,
    license_jwt: &str,
    dest: &mut fs::File,
    dest_path: &Path,
) -> anyhow::Result<String> {
    let url = format!("{}/api/ee/download/{}/{}", api, version, asset);
    let client = temps_core::http_client::client();
    let resp = client
        .get(&url)
        .header("User-Agent", "temps-self-upgrade")
        .header("Authorization", format!("Bearer {}", license_jwt))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to download EE binary: {}", e))?;
    if !resp.status().is_success() {
        return Err(anyhow::anyhow!(
            "EE download returned {} ({})",
            resp.status(),
            url
        ));
    }
    stream_response_to_file(resp, dest, dest_path).await
}

/// Data dir that receives the license: the one the operator named (flag or
/// `TEMPS_DATA_DIR`), or `~/.temps`. Never one discovered from a running process: any local user can start
/// a process claiming any directory, and a privileged upgrade would then write the
/// license into a directory, and possibly a file, that user owns.
fn resolve_data_dir(explicit: &Option<PathBuf>) -> anyhow::Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.clone());
    }
    let home = dirs::home_dir()
        .ok_or_else(|| anyhow::anyhow!("Cannot determine home directory for data dir"))?;
    Ok(home.join(".temps"))
}

/// The warnings worth showing during an upgrade: only when a running server
/// contradicts the chosen directory. On its own, "this directory holds no Temps
/// data" is normal on a host that only runs the CLI.
fn data_dir_warnings(discovered: &super::data_dir_discovery::ResolvedDataDir) -> &[String] {
    if discovered.server_disagrees {
        &discovered.warnings
    } else {
        &[]
    }
}

/// What to tell the operator when a running server reports a different data
/// directory from the one that received the license, or `None` when they agree.
fn license_location_note(
    license_dir: &Path,
    discovered: &super::data_dir_discovery::ResolvedDataDir,
) -> Option<String> {
    let super::data_dir_discovery::DataDirSource::RunningServer { pid } = discovered.source else {
        return None;
    };
    (!super::data_dir_discovery::same_path(license_dir, &discovered.dir)).then(|| {
        format!(
            "The running `temps serve` (pid {pid}) reports {} as its data directory, but the \
             license went to {}. If that server is yours, re-run with `--data-dir {}`.",
            discovered.dir.display(),
            license_dir.display(),
            super::data_dir_discovery::quoted_for_shell(&discovered.dir)
        )
    })
}

/// Install the license JWT at `<data_dir>/data/license.jwt` (mode 0600).
/// Returns the path written.
fn install_license(data_dir: &std::path::Path, license_jwt: &str) -> anyhow::Result<PathBuf> {
    let dir = data_dir.join("data");
    fs::create_dir_all(&dir)
        .map_err(|e| anyhow::anyhow!("Failed to create {}: {}", dir.display(), e))?;
    let path = dir.join("license.jwt");
    fs::write(&path, license_jwt)
        .map_err(|e| anyhow::anyhow!("Failed to write license to {}: {}", path.display(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(path)
}

/// If a systemd unit exists at /etc/systemd/system/temps.service, ensure it
/// has `Environment=TEMPS_EE_LICENSE_PATH=<path>` in its [Service] section.
/// Returns Ok(true) if the unit was modified, Ok(false) if there's nothing
/// to do (non-linux, no unit, or already present). Best-effort.
fn update_systemd_license_env(license_path: &std::path::Path) -> anyhow::Result<bool> {
    if OS != "linux" {
        return Ok(false);
    }
    let unit = PathBuf::from("/etc/systemd/system/temps.service");
    if !unit.exists() {
        return Ok(false);
    }
    let contents =
        fs::read_to_string(&unit).map_err(|e| anyhow::anyhow!("read {}: {}", unit.display(), e))?;

    let env_line = format!(
        "Environment=TEMPS_EE_LICENSE_PATH={}",
        license_path.display()
    );
    if contents.contains("TEMPS_EE_LICENSE_PATH=") {
        // Already wired (possibly to a different path) — leave operator's
        // value alone rather than fighting them.
        return Ok(false);
    }

    // Insert our Environment line right after the [Service] header so it
    // lands in the right section regardless of unit layout.
    let mut out = String::with_capacity(contents.len() + env_line.len() + 1);
    let mut inserted = false;
    for line in contents.lines() {
        out.push_str(line);
        out.push('\n');
        if !inserted && line.trim() == "[Service]" {
            out.push_str(&env_line);
            out.push('\n');
            inserted = true;
        }
    }
    if !inserted {
        // No [Service] section? Don't guess — report nothing changed.
        return Ok(false);
    }
    fs::write(&unit, out).map_err(|e| anyhow::anyhow!("write {}: {}", unit.display(), e))?;
    // Reload so the next restart picks up the new env. Ignore failure
    // (operator can `daemon-reload` manually).
    let _ = std::process::Command::new("systemctl")
        .arg("daemon-reload")
        .status();
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_private_server_does_not_run_the_automatic_update_check() {
        let asked = std::cell::Cell::new(false);
        let check = || async {
            asked.set(true);
            Some("a newer release")
        };
        {
            let _private = temps_core::outbound::testing::private_server(true);
            assert_eq!(unless_private(check()).await, None);
            assert!(!asked.get(), "nobody was asked");
        }
        let _open = temps_core::outbound::testing::private_server(false);
        assert_eq!(unless_private(check()).await, Some("a newer release"));
        assert!(asked.get());
    }

    #[test]
    fn a_running_server_elsewhere_gets_a_note_and_not_the_license() {
        let home = tempfile::tempdir().unwrap();
        let server_dir = tempfile::tempdir().unwrap();
        let license_dir = tempfile::tempdir().unwrap();
        let discovered = super::super::data_dir_discovery::resolve_with(
            None,
            Some(home.path()),
            Some((42, server_dir.path().to_path_buf())),
        );

        let note = license_location_note(license_dir.path(), &discovered)
            .expect("the server reports another directory");

        assert!(
            note.contains(&server_dir.path().display().to_string()),
            "{note}"
        );
        assert!(note.contains("--data-dir"), "{note}");
    }

    #[test]
    fn the_directory_in_the_note_cannot_run_a_command() {
        let home = tempfile::tempdir().unwrap();
        let license_dir = tempfile::tempdir().unwrap();
        let discovered = super::super::data_dir_discovery::resolve_with(
            None,
            Some(home.path()),
            Some((42, PathBuf::from("/tmp/$(touch pwned)"))),
        );

        let note = license_location_note(license_dir.path(), &discovered)
            .expect("the server reports another directory");

        assert!(
            note.contains("`--data-dir '/tmp/$(touch pwned)'`"),
            "{note}"
        );
    }

    #[test]
    fn no_note_when_the_license_is_where_the_server_reads() {
        let home = tempfile::tempdir().unwrap();
        let server_dir = tempfile::tempdir().unwrap();
        let discovered = super::super::data_dir_discovery::resolve_with(
            None,
            Some(home.path()),
            Some((42, server_dir.path().to_path_buf())),
        );

        assert_eq!(license_location_note(server_dir.path(), &discovered), None);
    }

    #[test]
    fn a_chosen_directory_a_running_server_does_not_use_is_reported() {
        let home = tempfile::tempdir().unwrap();
        let chosen = tempfile::tempdir().unwrap();
        let server_dir = tempfile::tempdir().unwrap();
        let discovered = super::super::data_dir_discovery::resolve_with(
            Some(chosen.path()),
            Some(home.path()),
            Some((42, server_dir.path().to_path_buf())),
        );

        let warnings = data_dir_warnings(&discovered).join("\n");

        assert!(
            warnings.contains(&server_dir.path().display().to_string()),
            "{warnings}"
        );
    }

    #[test]
    fn a_host_with_no_server_is_not_warned_about_an_empty_directory() {
        let home = tempfile::tempdir().unwrap();
        let discovered =
            super::super::data_dir_discovery::resolve_with(None, Some(home.path()), None);

        assert!(!discovered.warnings.is_empty(), "the resolver does warn");
        assert!(data_dir_warnings(&discovered).is_empty());
    }

    #[test]
    fn no_note_without_a_running_server() {
        let home = tempfile::tempdir().unwrap();
        let license_dir = tempfile::tempdir().unwrap();
        let discovered =
            super::super::data_dir_discovery::resolve_with(None, Some(home.path()), None);

        assert_eq!(license_location_note(license_dir.path(), &discovered), None);
    }

    #[test]
    fn test_current_version_tag_exact_tag() {
        // The function uses env!() so we test the parsing logic directly
        // For a tagged build "v1.0.0 (abc1234) built ...", it should return "v1.0.0"
        let version = parse_version_tag("v1.0.0 (abc1234) built 2025-01-25 12:34:56 UTC");
        assert_eq!(version, "v1.0.0");
    }

    #[test]
    fn test_current_version_tag_non_tag_build() {
        // For "v0.1.0-abc1234 built ...", it should strip the commit hash
        let version = parse_version_tag("v0.1.0-abc1234 built 2025-01-25 12:34:56 UTC");
        assert_eq!(version, "v0.1.0");
    }

    #[test]
    fn test_current_version_tag_prerelease() {
        // For "v1.0.0-beta.1 (abc1234) built ...", the suffix is NOT a commit hash
        let version = parse_version_tag("v1.0.0-beta.1 (abc1234) built 2025-01-25 12:34:56 UTC");
        assert_eq!(version, "v1.0.0-beta.1");
    }

    #[test]
    fn test_current_version_tag_simple() {
        let version = parse_version_tag("v2.3.4");
        assert_eq!(version, "v2.3.4");
    }

    #[test]
    fn test_restart_guidance_default_is_empty() {
        // Without --split, the default upgrade output must be unchanged:
        // the helper contributes nothing.
        assert_eq!(restart_guidance(false), "");
    }

    #[test]
    fn test_restart_guidance_split_mentions_console_restart_and_readyz() {
        let g = restart_guidance(true);
        assert!(!g.is_empty());
        // Targets the CONSOLE the operator runs, not the proxy.
        assert!(g.contains("temps serve --role=console"));
        assert!(g.contains("--proxy-address"));
        // Readiness confirmation via /readyz curl line.
        assert!(g.contains("/readyz"));
        assert!(g.contains("curl"));
        // Explicit that temps manages/restarts nothing.
        assert!(g.contains("does NOT restart"));
        // Reassures that the always-on proxy / :80/:443 is untouched.
        assert!(g.contains(":80/:443") || g.to_lowercase().contains("untouched"));
    }

    #[test]
    fn test_restart_guidance_split_does_not_invoke_systemctl() {
        // Guidance must not tell the operator (or imply temps will run)
        // systemctl — the console is unmanaged by design.
        let g = restart_guidance(true);
        assert!(!g.contains("systemctl"));
    }

    #[test]
    fn test_normalize_release_tag_accepts_real_tags() {
        for (input, expected) in [
            ("v1.2.3", "v1.2.3"),
            ("1.2.3", "v1.2.3"),
            ("v0.1.0-beta.55", "v0.1.0-beta.55"),
            (
                "v0.1.0-nightly.20260806.c64e8f98",
                "v0.1.0-nightly.20260806.c64e8f98",
            ),
            ("  v1.0.0  ", "v1.0.0"),
        ] {
            assert_eq!(
                normalize_release_tag(input).expect(input),
                expected,
                "should accept {input}"
            );
        }
    }

    #[test]
    fn test_normalize_release_tag_blocks_path_traversal() {
        // The exploit this validation exists for: the `url` crate resolves
        // `..` segments, so an unvalidated tag escapes gotempsh/temps and
        // reaches an arbitrary repository's release — whose asset would then
        // be downloaded, checksum-matched against ITS OWN published hash,
        // executed by the preflight and installed over the running binary.
        for input in [
            "v/../../../../../rust-lang/rust/releases/latest",
            "v1.2.3/../../../../../owner/repo/releases/latest",
            "../../owner/repo/releases/latest",
            "v1.2.3/..",
            "v1.2.3/extra",
            "v1.2.3%2f..%2fowner",
        ] {
            assert!(
                normalize_release_tag(input).is_err(),
                "must reject traversal: {input}"
            );
        }
    }

    #[test]
    fn test_normalize_release_tag_blocks_malformed_tags() {
        for input in [
            "",
            "   ",
            "v",
            "v1.2",
            "v1.2.3.4",
            "v1.2.x",
            "v1.2.3-beta 4",
            "v1.2.3-",
            "v1.2.3-beta..4",
            "v1.2.3?foo=bar",
            "v1.2.3#frag",
            "v1.2.3@evil.com",
            "http://evil.com/v1.2.3",
        ] {
            assert!(
                normalize_release_tag(input).is_err(),
                "must reject malformed tag: {input:?}"
            );
        }
    }

    #[test]
    fn test_platform_target() {
        // Just verify it doesn't panic on the current platform
        let result = platform_target();
        assert!(
            result.is_ok(),
            "platform_target() should succeed on supported platforms"
        );
        let target = result.unwrap();
        assert!(
            ["darwin-amd64", "darwin-arm64", "linux-amd64", "linux-arm64"]
                .contains(&target.as_str()),
            "Unexpected target: {}",
            target
        );
    }

    #[test]
    fn test_verify_checksum_valid() {
        use sha2::{Digest, Sha256};

        let data = b"hello world";
        let mut hasher = Sha256::new();
        hasher.update(data);
        let hash = hex::encode(hasher.finalize());

        let checksum_text = format!("{}  temps-darwin-arm64.tar.gz", hash);
        let result = verify_checksum(data, &checksum_text);
        assert!(result.is_ok());
    }

    #[test]
    fn test_verify_checksum_invalid() {
        let data = b"hello world";
        let checksum_text =
            "0000000000000000000000000000000000000000000000000000000000000000  temps.tar.gz";
        let result = verify_checksum(data, checksum_text);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Checksum mismatch"));
    }

    #[test]
    fn test_verify_checksum_bad_format() {
        let data = b"hello world";
        let checksum_text = "";
        let result = verify_checksum(data, checksum_text);
        assert!(result.is_err());
    }

    #[test]
    fn test_extract_binary_from_tarball() {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        // Create a tarball with a "temps" binary
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            let binary_content = b"fake-binary-content";
            let mut header = tar::Header::new_gnu();
            header.set_size(binary_content.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "temps", &binary_content[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let tarball = encoder.finish().unwrap();

        let result = extract_binary_from_tarball(&tarball);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), b"fake-binary-content");
    }

    /// Build a gzipped tarball containing a single `temps` entry.
    fn tarball_with_binary(content: &[u8]) -> Vec<u8> {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append_data(&mut header, "temps", content).unwrap();
            builder.finish().unwrap();
        }
        encoder.finish().unwrap()
    }

    fn upgrade_scratch_paths(parent: &Path) -> Vec<PathBuf> {
        let mut paths = std::fs::read_dir(parent)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(".temps-upgrade-"))
            })
            .collect::<Vec<_>>();
        paths.sort();
        paths
    }

    async fn spawn_raw_http_server(
        response_parts: Vec<Vec<u8>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await.unwrap();
            for part in response_parts {
                socket.write_all(&part).await.unwrap();
                socket.flush().await.unwrap();
                tokio::task::yield_now().await;
            }
        });
        (format!("http://{address}/asset"), server)
    }

    #[test]
    fn test_verify_computed_checksum_matches_case_insensitively() {
        let computed = "AABBCC".repeat(10) + "AABB";
        let checksum_text = format!("{}  temps-linux-amd64.tar.gz", computed.to_lowercase());
        assert!(verify_computed_checksum(&computed, &checksum_text).is_ok());
    }

    #[test]
    fn test_verify_computed_checksum_reports_both_hashes_on_mismatch() {
        let computed = "a".repeat(64);
        let expected = "b".repeat(64);
        let err = verify_computed_checksum(&computed, &format!("{expected}  temps.tar.gz"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("Checksum mismatch"));
        assert!(err.contains(&computed));
        assert!(err.contains(&expected));
    }

    #[test]
    fn test_verify_computed_checksum_rejects_a_body_that_is_not_a_digest() {
        // An HTML error page or a truncated file is "unverifiable", not a
        // mismatch against whatever its first word happens to be.
        for body in ["<!DOCTYPE html><html>", "abc123  temps.tar.gz", "Not Found"] {
            let err = verify_computed_checksum(&"a".repeat(64), body)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("is not a SHA-256 digest"),
                "unexpected error for {body:?}: {err}"
            );
        }
    }

    // ── Checksum source selection (fail closed) ──────────────────────────

    fn release_with_assets(tag: &str, names: &[&str]) -> GitHubRelease {
        GitHubRelease {
            security: ReleaseSecurityMetadata::default(),
            tag_name: tag.to_string(),
            prerelease: true,
            draft: false,
            assets: names
                .iter()
                .map(|name| GitHubAsset {
                    name: name.to_string(),
                    browser_download_url: format!("https://example.test/{name}"),
                    size: 1,
                })
                .collect(),
            html_url: format!("https://example.test/releases/{tag}"),
            published_at: None,
        }
    }

    #[test]
    fn test_checksum_source_prefers_the_tarball_sibling() {
        let release = release_with_assets(
            "v1.2.3",
            &[
                "temps-linux-amd64.tar.gz",
                "temps-linux-amd64.tar.gz.sha256",
                "checksums.txt",
            ],
        );
        match find_checksum_source(&release, "temps-linux-amd64.tar.gz").unwrap() {
            ChecksumSource::Sibling(asset) => {
                assert_eq!(asset.name, "temps-linux-amd64.tar.gz.sha256")
            }
            other => panic!("expected the sibling .sha256, got {other:?}"),
        }
    }

    #[test]
    fn test_checksum_source_falls_back_to_combined_manifest() {
        let release = release_with_assets("v1.2.3", &["temps-linux-amd64.tar.gz", "checksums.txt"]);
        match find_checksum_source(&release, "temps-linux-amd64.tar.gz").unwrap() {
            ChecksumSource::Combined(asset) => assert_eq!(asset.name, "checksums.txt"),
            other => panic!("expected checksums.txt, got {other:?}"),
        }
    }

    #[test]
    fn test_checksum_source_missing_refuses_with_actionable_error() {
        // A checksum for a different platform does not verify this one.
        let release = release_with_assets(
            "v1.2.3-beta.4",
            &[
                "temps-linux-amd64.tar.gz",
                "temps-darwin-arm64.tar.gz.sha256",
            ],
        );
        let err = find_checksum_source(&release, "temps-linux-amd64.tar.gz")
            .unwrap_err()
            .to_string();
        assert!(err.contains("v1.2.3-beta.4"), "{err}");
        assert!(err.contains("temps-linux-amd64.tar.gz.sha256"), "{err}");
        assert!(err.contains("checksums.txt"), "{err}");
        assert!(err.contains("Refusing to install"), "{err}");
        assert!(err.contains("--version"), "{err}");
        assert!(
            err.contains("https://example.test/releases/v1.2.3-beta.4"),
            "{err}"
        );
    }

    #[test]
    fn test_checksum_for_file_picks_the_matching_line() {
        let amd = "a".repeat(64);
        let arm = "b".repeat(64);
        let manifest = format!(
            "{arm}  temps-linux-arm64.tar.gz\n{amd}  temps-linux-amd64.tar.gz\n{}  runtime-images.json\n",
            "c".repeat(64)
        );
        assert_eq!(
            checksum_for_file(&manifest, "temps-linux-amd64.tar.gz").unwrap(),
            amd
        );
        assert_eq!(
            checksum_for_file(&manifest, "temps-linux-arm64.tar.gz").unwrap(),
            arm
        );
    }

    #[test]
    fn test_checksum_for_file_accepts_binary_mode_and_paths() {
        let hash = "d".repeat(64);
        assert_eq!(
            checksum_for_file(
                &format!("{hash} *temps-linux-amd64.tar.gz"),
                "temps-linux-amd64.tar.gz"
            )
            .unwrap(),
            hash
        );
        assert_eq!(
            checksum_for_file(
                &format!("{hash}  release/temps-linux-amd64.tar.gz"),
                "temps-linux-amd64.tar.gz"
            )
            .unwrap(),
            hash
        );
    }

    #[test]
    fn test_checksum_for_file_without_entry_is_an_error() {
        let manifest = format!("{}  temps-linux-arm64.tar.gz\n", "a".repeat(64));
        let err = checksum_for_file(&manifest, "temps-linux-amd64.tar.gz")
            .unwrap_err()
            .to_string();
        assert!(err.contains("temps-linux-amd64.tar.gz"), "{err}");
        // A prefix of the wanted name must not match.
        assert!(checksum_for_file(
            &format!("{}  temps-linux-amd64.tar.gz.sig\n", "a".repeat(64)),
            "temps-linux-amd64.tar.gz"
        )
        .is_err());
    }

    #[tokio::test]
    async fn test_download_asset_to_file_multiple_chunks_writes_all_bytes_and_sha() {
        use sha2::{Digest, Sha256};

        let header = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        let (url, server) = spawn_raw_http_server(vec![
            [header.as_slice(), b"5\r\nhello\r\n"].concat(),
            b"1\r\n \r\n".to_vec(),
            b"5\r\nworld\r\n0\r\n\r\n".to_vec(),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let mut download = create_upgrade_temp_file(dir.path(), ".temps-upgrade-dl.").unwrap();
        let download_path = download.path().to_path_buf();

        let computed = download_asset_to_file(&url, download.as_file_mut(), &download_path)
            .await
            .unwrap();

        server.await.unwrap();
        let expected_bytes = b"hello world";
        assert_eq!(std::fs::read(&download_path).unwrap(), expected_bytes);
        assert_eq!(
            computed,
            hex::encode(Sha256::digest(expected_bytes)),
            "the digest must cover every streamed response chunk"
        );
    }

    #[tokio::test]
    async fn test_download_asset_to_file_truncated_response_errors_and_temp_cleans_on_drop() {
        let header = b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\nConnection: close\r\n\r\n";
        let (url, server) =
            spawn_raw_http_server(vec![[header.as_slice(), b"short"].concat()]).await;
        let dir = tempfile::tempdir().unwrap();
        let download_path;

        {
            let mut download = create_upgrade_temp_file(dir.path(), ".temps-upgrade-dl.").unwrap();
            download_path = download.path().to_path_buf();

            let error = download_asset_to_file(&url, download.as_file_mut(), &download_path)
                .await
                .unwrap_err()
                .to_string();

            assert!(
                error.contains("Failed to read download response"),
                "error was: {error}"
            );
            assert!(download_path.exists());
        }

        server.await.unwrap();
        assert!(!download_path.exists());
        assert!(upgrade_scratch_paths(dir.path()).is_empty());
    }

    #[test]
    fn test_checksum_mismatch_preserves_target_and_cleans_download_temp() {
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("temps");
        let original = b"existing-production-binary";
        std::fs::write(&target, original).unwrap();

        let verification_error = {
            let mut download = create_upgrade_temp_file(dir.path(), ".temps-upgrade-dl.").unwrap();
            download
                .as_file_mut()
                .write_all(b"downloaded-but-untrusted")
                .unwrap();
            let computed = hex::encode(Sha256::digest(b"downloaded-but-untrusted"));

            verify_computed_checksum(
                &computed,
                "0000000000000000000000000000000000000000000000000000000000000000  temps.tar.gz",
            )
        };

        assert!(verification_error.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), original);
        assert!(upgrade_scratch_paths(dir.path()).is_empty());
    }

    #[test]
    fn test_extract_binary_from_tarball_file_streams_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut tarball = create_upgrade_temp_file(dir.path(), ".temps-upgrade-dl.").unwrap();
        let tarball_path = tarball.path().to_path_buf();
        tarball
            .as_file_mut()
            .write_all(&tarball_with_binary(b"fake-binary-content"))
            .unwrap();
        let mut dest = create_upgrade_temp_file(dir.path(), ".temps-upgrade-bin.").unwrap();
        let dest_path = dest.path().to_path_buf();

        let written = extract_binary_from_tarball_file(
            tarball.as_file_mut(),
            &tarball_path,
            dest.as_file_mut(),
            &dest_path,
        )
        .unwrap();
        assert_eq!(written, b"fake-binary-content".len() as u64);
        assert_eq!(std::fs::read(&dest_path).unwrap(), b"fake-binary-content");
    }

    /// The streaming path must produce exactly what the in-memory path does,
    /// byte for byte, for the same tarball.
    #[test]
    fn test_extract_binary_from_tarball_file_matches_in_memory_path() {
        let dir = tempfile::tempdir().unwrap();
        // Big enough that `read_to_end` would have grown its Vec more than once.
        let content: Vec<u8> = (0..600_000u32).map(|i| (i % 251) as u8).collect();
        let tarball_bytes = tarball_with_binary(&content);
        let mut tarball = create_upgrade_temp_file(dir.path(), ".temps-upgrade-dl.").unwrap();
        let tarball_path = tarball.path().to_path_buf();
        tarball.as_file_mut().write_all(&tarball_bytes).unwrap();
        let mut dest = create_upgrade_temp_file(dir.path(), ".temps-upgrade-bin.").unwrap();
        let dest_path = dest.path().to_path_buf();

        extract_binary_from_tarball_file(
            tarball.as_file_mut(),
            &tarball_path,
            dest.as_file_mut(),
            &dest_path,
        )
        .unwrap();

        let streamed = std::fs::read(&dest_path).unwrap();
        let in_memory = extract_binary_from_tarball(&tarball_bytes).unwrap();
        assert_eq!(streamed, in_memory);
        assert_eq!(streamed, content);
    }

    #[test]
    fn test_extract_binary_from_tarball_file_rejects_symlink_named_temps() {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        let dir = tempfile::tempdir().unwrap();
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o777);
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_cksum();
            builder
                .append_link(&mut header, "temps", "/etc/passwd")
                .unwrap();
            builder.finish().unwrap();
        }
        let mut tarball = create_upgrade_temp_file(dir.path(), ".temps-upgrade-dl.").unwrap();
        let tarball_path = tarball.path().to_path_buf();
        tarball
            .as_file_mut()
            .write_all(&encoder.finish().unwrap())
            .unwrap();
        let mut dest = create_upgrade_temp_file(dir.path(), ".temps-upgrade-bin.").unwrap();
        let dest_path = dest.path().to_path_buf();

        let err = extract_binary_from_tarball_file(
            tarball.as_file_mut(),
            &tarball_path,
            dest.as_file_mut(),
            &dest_path,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not a regular file"), "error was: {err}");
        drop(dest);
        assert!(!dest_path.exists());
    }

    #[test]
    fn test_extract_binary_from_tarball_file_rejects_empty_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut tarball = create_upgrade_temp_file(dir.path(), ".temps-upgrade-dl.").unwrap();
        let tarball_path = tarball.path().to_path_buf();
        tarball
            .as_file_mut()
            .write_all(&tarball_with_binary(b""))
            .unwrap();
        let mut dest = create_upgrade_temp_file(dir.path(), ".temps-upgrade-bin.").unwrap();
        let dest_path = dest.path().to_path_buf();

        let err = extract_binary_from_tarball_file(
            tarball.as_file_mut(),
            &tarball_path,
            dest.as_file_mut(),
            &dest_path,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("is empty"), "error was: {err}");
        drop(dest);
        assert!(!dest_path.exists());
    }

    #[test]
    fn test_replace_binary_removes_staged_file_when_rename_fails() {
        let dir = tempfile::tempdir().unwrap();
        // A directory cannot be replaced by a file rename, so finalize fails
        // after the staged file is written and synced.
        let target = dir.path().join("temps");
        std::fs::create_dir(&target).unwrap();

        assert!(replace_binary(&target, b"new-binary").is_err());
        assert!(upgrade_scratch_paths(dir.path()).is_empty());
    }

    #[test]
    fn test_replace_binary_valid_bytes_replaces_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("temps");
        std::fs::write(&target, b"old-binary").unwrap();

        replace_binary(&target, b"new-binary").unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"new-binary");
        assert!(upgrade_scratch_paths(dir.path()).is_empty());
    }

    #[test]
    fn test_extract_binary_from_tarball_file_not_found() {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        let dir = tempfile::tempdir().unwrap();
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            let content = b"not-temps";
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "other-file", &content[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let mut tarball = create_upgrade_temp_file(dir.path(), ".temps-upgrade-dl.").unwrap();
        let tarball_path = tarball.path().to_path_buf();
        tarball
            .as_file_mut()
            .write_all(&encoder.finish().unwrap())
            .unwrap();
        let mut dest = create_upgrade_temp_file(dir.path(), ".temps-upgrade-bin.").unwrap();
        let dest_path = dest.path().to_path_buf();

        let err = extract_binary_from_tarball_file(
            tarball.as_file_mut(),
            &tarball_path,
            dest.as_file_mut(),
            &dest_path,
        )
        .unwrap_err();
        assert!(err.to_string().contains("not found"));
        drop(dest);
        assert!(!dest_path.exists());
    }

    #[test]
    fn test_extract_binary_from_tarball_file_corrupt_gzip_cleans_staged_temp() {
        let dir = tempfile::tempdir().unwrap();
        let mut tarball = create_upgrade_temp_file(dir.path(), ".temps-upgrade-dl.").unwrap();
        let tarball_path = tarball.path().to_path_buf();
        tarball
            .as_file_mut()
            .write_all(b"not-a-complete-gzip-stream")
            .unwrap();
        let mut dest = create_upgrade_temp_file(dir.path(), ".temps-upgrade-bin.").unwrap();
        let dest_path = dest.path().to_path_buf();

        let err = extract_binary_from_tarball_file(
            tarball.as_file_mut(),
            &tarball_path,
            dest.as_file_mut(),
            &dest_path,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(&tarball_path.display().to_string()));
        drop(dest);
        drop(tarball);
        assert!(!dest_path.exists());
        assert!(upgrade_scratch_paths(dir.path()).is_empty());
    }

    /// Serve release metadata, archive, checksum and (when `signed_by` names
    /// an identity) a Sigstore bundle from localhost for fetch tests. The
    /// returned trust source accepts only the throwaway Sigstore instance that
    /// signed it.
    async fn guest_release_server(
        archive: Vec<u8>,
        bad_checksum: bool,
        stall: Option<&'static str>,
        signed_by: Option<&str>,
    ) -> (String, tokio::task::JoinHandle<()>, ReleaseTrustSource) {
        use axum::{
            body::Body,
            extract::{OriginalUri, State},
            http::Response,
            routing::get,
            Router,
        };
        use sha2::{Digest, Sha256};
        #[derive(Clone)]
        struct Fixture {
            base: String,
            archive: Vec<u8>,
            checksum: String,
            bundle: Option<String>,
            stall: Option<&'static str>,
        }
        async fn serve(State(f): State<Fixture>, OriginalUri(uri): OriginalUri) -> Response<Body> {
            let path = uri.path();
            if f.stall == Some("headers") && path.ends_with("v1.2.3") {
                std::future::pending::<()>().await;
            }
            if f.stall.is_some_and(|stage| path.ends_with(stage)) {
                return Response::new(Body::from_stream(futures::stream::pending::<
                    Result<bytes::Bytes, std::io::Error>,
                >()));
            }
            let body = if path.ends_with("archive") {
                f.archive
            } else if path.ends_with("checksum") {
                f.checksum.into_bytes()
            } else if path.ends_with("bundle") {
                f.bundle.unwrap_or_default().into_bytes()
            } else {
                let mut assets = vec![
                    serde_json::json!({"name":"temps-test.tar.gz", "browser_download_url":format!("{}/archive", f.base), "size":f.archive.len()}),
                    serde_json::json!({"name":"temps-test.tar.gz.sha256", "browser_download_url":format!("{}/checksum", f.base), "size":64}),
                ];
                if f.bundle.is_some() {
                    assets.push(serde_json::json!({"name":"temps-test.tar.gz.sigstore.json", "browser_download_url":format!("{}/bundle", f.base), "size":1}));
                }
                serde_json::to_vec(&serde_json::json!({
                    "tag_name": "v1.2.3", "prerelease": false, "draft": false,
                    "html_url": "https://example.test/releases/v1.2.3",
                    "assets": assets
                }))
                .unwrap()
            };
            Response::new(Body::from(body))
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hash = if bad_checksum {
            "0".repeat(64)
        } else {
            hex::encode(Sha256::digest(&archive))
        };
        let sigstore = release_signature::test_sigstore::TestSigstore::new();
        let bundle = signed_by.map(|identity| {
            sigstore.sign(
                &archive,
                identity,
                "https://token.actions.githubusercontent.com",
            )
        });
        let fixture = Fixture {
            base: base.clone(),
            archive,
            checksum: hash,
            bundle,
            stall,
        };
        let app = Router::new()
            .route("/tags/{tag}", get(serve))
            .route("/archive", get(serve))
            .route("/checksum", get(serve))
            .route("/bundle", get(serve))
            .with_state(fixture);
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, server, sigstore.trust())
    }

    /// The identity a genuine signature on the fixture release carries.
    const FIXTURE_SIGNER: &str =
        "https://github.com/gotempsh/temps/.github/workflows/release.yml@refs/tags/v1.2.3";

    #[tokio::test]
    async fn guest_release_fetch_extracts_both_agents_and_cleans_scratch() {
        let archive = tarball_with_entries(&[
            (VM_AGENT_BINARY_NAME, b"vm"),
            (PTY_AGENT_BINARY_NAME, b"pty"),
        ]);
        let (api, server, trust) =
            guest_release_server(archive, false, None, Some(FIXTURE_SIGNER)).await;
        let result = fetch_guest_agents_from_release_from(
            &[VM_AGENT_BINARY_NAME, PTY_AGENT_BINARY_NAME],
            &api,
            "v1.2.3",
            "test",
            std::time::Duration::from_secs(5),
            &trust,
        )
        .await;
        server.abort();
        let agents = result.unwrap();
        assert_eq!(agents.tag(), "v1.2.3");
        assert_eq!(
            fs::read(agents.path(VM_AGENT_BINARY_NAME).unwrap()).unwrap(),
            b"vm"
        );
        assert_eq!(
            fs::read(agents.path(PTY_AGENT_BINARY_NAME).unwrap()).unwrap(),
            b"pty"
        );
        let scratch = agents.dir.path().to_path_buf();
        assert!(!scratch.join("temps-test.tar.gz").exists());
        drop(agents);
        assert!(!scratch.exists());
    }

    #[tokio::test]
    async fn guest_release_fetch_rejects_checksum_and_reports_absent_agents() {
        let archive = tarball_with_entries(&[(VM_AGENT_BINARY_NAME, b"vm")]);
        let (api, server, trust) =
            guest_release_server(archive.clone(), true, None, Some(FIXTURE_SIGNER)).await;
        let result = fetch_guest_agents_from_release_from(
            &[VM_AGENT_BINARY_NAME],
            &api,
            "v1.2.3",
            "test",
            std::time::Duration::from_secs(5),
            &trust,
        )
        .await;
        server.abort();
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Checksum mismatch"));
        let (api, server, trust) =
            guest_release_server(archive, false, None, Some(FIXTURE_SIGNER)).await;
        let result = fetch_guest_agents_from_release_from(
            &[VM_AGENT_BINARY_NAME, PTY_AGENT_BINARY_NAME],
            &api,
            "v1.2.3",
            "test",
            std::time::Duration::from_secs(5),
            &trust,
        )
        .await;
        server.abort();
        let agents = result.unwrap();
        assert!(agents.path(VM_AGENT_BINARY_NAME).is_some());
        assert!(agents.path(PTY_AGENT_BINARY_NAME).is_none());
    }

    /// A staged executable script: sealed, so it can be run.
    #[cfg(unix)]
    fn staged_script(dir: &Path, body: &str) -> TempPath {
        let mut staged = create_upgrade_temp_file(dir, ".temps-upgrade-bin.").unwrap();
        staged.as_file_mut().write_all(body.as_bytes()).unwrap();
        seal_staged_binary(staged).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn preflight_stops_a_binary_that_never_answers() {
        let dir = tempfile::tempdir().unwrap();
        let staged = staged_script(dir.path(), "#!/bin/sh\nexec sleep 30\n");
        let started = std::time::Instant::now();
        let err =
            preflight_staged_binary_within(staged.as_ref(), std::time::Duration::from_millis(300))
                .unwrap_err()
                .to_string();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{err}"
        );
        assert!(err.contains("did not answer"), "{err}");
        assert!(err.contains("left untouched"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn preflight_does_not_wait_on_a_descendant_holding_stderr() {
        let dir = tempfile::tempdir().unwrap();
        // Exits at once with a failure, leaving a child that keeps stderr open.
        let staged = staged_script(dir.path(), "#!/bin/sh\nsleep 30 &\nexit 4\n");
        let started = std::time::Instant::now();
        let err =
            preflight_staged_binary_within(staged.as_ref(), std::time::Duration::from_secs(20))
                .unwrap_err()
                .to_string();
        assert!(
            started.elapsed() < PREFLIGHT_STDERR_GRACE + std::time::Duration::from_secs(5),
            "took {:?}: {err}",
            started.elapsed()
        );
        assert!(err.contains("exited with"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn a_binary_that_cannot_run_never_replaces_the_installed_one() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("temps");
        std::fs::write(&installed, b"the working binary").unwrap();
        let staged = staged_script(dir.path(), "#!/bin/sh\nexit 126\n");
        let staged_file = staged.to_path_buf();
        let err = install_staged_binary(&installed, staged)
            .unwrap_err()
            .to_string();
        assert!(err.contains("left untouched"), "{err}");
        assert_eq!(std::fs::read(&installed).unwrap(), b"the working binary");
        assert!(!staged_file.exists(), "the staged binary is discarded");
    }

    #[cfg(unix)]
    #[test]
    fn a_binary_that_runs_replaces_the_installed_one() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("temps");
        std::fs::write(&installed, b"the old binary").unwrap();
        let script = "#!/bin/sh\nexit 0\n";
        let staged = staged_script(dir.path(), script);
        install_staged_binary(&installed, staged).unwrap();
        assert_eq!(std::fs::read(&installed).unwrap(), script.as_bytes());
    }

    #[cfg(unix)]
    #[test]
    fn preflight_reports_why_the_binary_failed() {
        let dir = tempfile::tempdir().unwrap();
        let staged = staged_script(
            dir.path(),
            "#!/bin/sh\necho 'cannot run on this host' >&2\nexit 3\n",
        );
        let err =
            preflight_staged_binary_within(staged.as_ref(), std::time::Duration::from_secs(10))
                .unwrap_err()
                .to_string();
        assert!(err.contains("cannot run on this host"), "{err}");
        assert!(err.contains("left untouched"), "{err}");
    }

    #[tokio::test]
    async fn guest_release_fetch_bounds_every_response_body() {
        for stage in ["headers", "v1.2.3", "archive", "checksum"] {
            let (api, server, trust) = guest_release_server(
                tarball_with_entries(&[(VM_AGENT_BINARY_NAME, b"vm")]),
                false,
                Some(stage),
                Some(FIXTURE_SIGNER),
            )
            .await;
            let result = fetch_guest_agents_from_release_from(
                &[VM_AGENT_BINARY_NAME],
                &api,
                "v1.2.3",
                "test",
                std::time::Duration::from_millis(250),
                &trust,
            )
            .await;
            server.abort();
            assert!(
                result.unwrap_err().to_string().contains("timed out"),
                "stage {stage}"
            );
        }
    }

    /// The signature check runs after the transfer deadline, on its own
    /// bounds, so a stalled bundle fails as a bundle download, retried and
    /// timed out, never as a hang.
    #[tokio::test]
    async fn guest_release_fetch_bounds_a_stalled_bundle_on_its_own() {
        let (api, server, trust) = guest_release_server(
            tarball_with_entries(&[(VM_AGENT_BINARY_NAME, b"vm")]),
            false,
            Some("bundle"),
            Some(FIXTURE_SIGNER),
        )
        .await;
        let result = fetch_guest_agents_from_release_from(
            &[VM_AGENT_BINARY_NAME],
            &api,
            "v1.2.3",
            "test",
            std::time::Duration::from_millis(250),
            &trust,
        )
        .await;
        server.abort();
        let err = result.unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<release_signature::ReleaseSignatureError>(),
                Some(release_signature::ReleaseSignatureError::BundleDownload { .. })
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn guest_release_fetch_refuses_an_unsigned_release() {
        let archive = tarball_with_entries(&[(VM_AGENT_BINARY_NAME, b"vm")]);
        // The archive stalls: only a refusal before downloading it can
        // return the signature error rather than a timeout.
        let (api, server, trust) =
            guest_release_server(archive, false, Some("archive"), None).await;
        let result = fetch_guest_agents_from_release_from(
            &[VM_AGENT_BINARY_NAME],
            &api,
            "v1.2.3",
            "test",
            std::time::Duration::from_secs(2),
            &trust,
        )
        .await;
        server.abort();
        let err = result.unwrap_err().to_string();
        assert!(err.contains("publishes no Sigstore signature"), "{err}");
        assert!(err.contains("temps-test.tar.gz.sigstore.json"), "{err}");
        // The remedy is the agent path flag, not `temps upgrade --allow-unsigned`,
        // which cannot fetch an agent.
        assert!(err.contains("--vm-agent-bin"), "{err}");
        assert!(!err.contains("--allow-unsigned"), "{err}");
    }

    #[tokio::test]
    async fn guest_release_fetch_refuses_a_signature_from_another_identity() {
        let archive = tarball_with_entries(&[(VM_AGENT_BINARY_NAME, b"vm")]);
        let impostor =
            "https://github.com/someone-else/temps/.github/workflows/release.yml@refs/tags/v1.2.3";
        let (api, server, trust) = guest_release_server(archive, false, None, Some(impostor)).await;
        let result = fetch_guest_agents_from_release_from(
            &[VM_AGENT_BINARY_NAME],
            &api,
            "v1.2.3",
            "test",
            std::time::Duration::from_secs(5),
            &trust,
        )
        .await;
        server.abort();
        let err = result.unwrap_err().to_string();
        assert!(err.contains(impostor), "{err}");
        assert!(err.contains(FIXTURE_SIGNER), "{err}");
    }

    #[test]
    fn guest_release_fetch_is_only_needed_without_explicit_sibling_or_staged_agent() {
        let dir = tempfile::tempdir().unwrap();
        let sibling = dir.path().join("sibling");
        let dest = dir.path().join("staged");
        assert!(guest_agent_needs_fetch(None, Some(&sibling), &dest));
        assert!(!guest_agent_needs_fetch(Some(&sibling), None, &dest));
        fs::write(&sibling, b"agent").unwrap();
        assert!(!guest_agent_needs_fetch(None, Some(&sibling), &dest));
        fs::remove_file(&sibling).unwrap();
        fs::write(&dest, b"agent").unwrap();
        assert!(!guest_agent_needs_fetch(None, None, &dest));
    }

    #[test]
    fn release_guest_agents_report_only_the_entries_that_were_extracted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(VM_AGENT_BINARY_NAME), b"agent").unwrap();
        let agents = ReleaseGuestAgents {
            dir,
            tag: "v0.0.0-test".to_string(),
        };
        assert!(agents.path(VM_AGENT_BINARY_NAME).is_some());
        assert!(
            agents.path(PTY_AGENT_BINARY_NAME).is_none(),
            "an agent the release did not ship must read as absent, not as an empty path"
        );
        assert_eq!(agents.tag(), "v0.0.0-test");
    }

    fn tarball_with_entries(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            for (name, content) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                builder.append_data(&mut header, name, *content).unwrap();
            }
            builder.finish().unwrap();
        }
        encoder.finish().unwrap()
    }

    /// Write `tarball_bytes` into a scratch file inside `dir` the way the
    /// upgrade does, ready to be handed to the staging helpers.
    fn downloaded_tarball(dir: &Path, tarball_bytes: &[u8]) -> NamedTempFile {
        let mut tarball = create_upgrade_temp_file(dir, ".temps-upgrade-dl.").unwrap();
        tarball.as_file_mut().write_all(tarball_bytes).unwrap();
        tarball
    }

    #[test]
    fn test_stage_vm_agent_replaces_existing_agent_beside_binary() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("temps");
        let agent = dir.path().join(VM_AGENT_BINARY_NAME);
        std::fs::write(&binary, b"old-host").unwrap();
        std::fs::write(&agent, b"old-agent").unwrap();

        let mut tarball = downloaded_tarball(
            dir.path(),
            &tarball_with_entries(&[("temps", b"new-host"), ("temps-vm-agent", b"new-agent")]),
        );
        let tarball_path = tarball.path().to_path_buf();

        let staged = stage_vm_agent_from_tarball(tarball.as_file_mut(), &tarball_path, &binary)
            .unwrap()
            .expect("tarball carries the guest agent");
        // Staging alone must not touch the live agent.
        assert_eq!(std::fs::read(&agent).unwrap(), b"old-agent");
        assert_eq!(staged.dest(), agent.as_path());

        let installed = staged.install().unwrap();
        assert_eq!(installed, agent);
        assert_eq!(std::fs::read(&agent).unwrap(), b"new-agent");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&agent).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755, "agent must be executable");
        }
        // The host binary is none of this helper's business.
        assert_eq!(std::fs::read(&binary).unwrap(), b"old-host");
        drop(tarball);
        assert!(upgrade_scratch_paths(dir.path()).is_empty());
    }

    #[test]
    fn test_stage_pty_agent_installs_beside_binary_and_leaves_vm_agent_alone() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("temps");
        let vm_agent = dir.path().join(VM_AGENT_BINARY_NAME);
        let pty_agent = dir.path().join(PTY_AGENT_BINARY_NAME);
        std::fs::write(&binary, b"old-host").unwrap();
        std::fs::write(&pty_agent, b"old-pty").unwrap();

        let mut tarball = downloaded_tarball(
            dir.path(),
            &tarball_with_entries(&[
                ("temps", b"new-host"),
                ("temps-vm-agent", b"new-vm"),
                ("temps-pty-agent", b"new-pty"),
            ]),
        );
        let tarball_path = tarball.path().to_path_buf();

        let staged = stage_pty_agent_from_tarball(tarball.as_file_mut(), &tarball_path, &binary)
            .unwrap()
            .expect("tarball carries the terminal agent");
        // Staging alone touches nothing live.
        assert_eq!(std::fs::read(&pty_agent).unwrap(), b"old-pty");
        assert_eq!(staged.dest(), pty_agent.as_path());

        staged.install().unwrap();
        assert_eq!(std::fs::read(&pty_agent).unwrap(), b"new-pty");
        // The VM agent is a different entry: staging the terminal agent
        // must neither create nor overwrite it.
        assert!(!vm_agent.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&pty_agent).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755, "agent must be executable");
        }
        drop(tarball);
        assert!(upgrade_scratch_paths(dir.path()).is_empty());
    }

    #[test]
    fn test_stage_pty_agent_returns_none_when_release_does_not_ship_one() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("temps");
        let pty_agent = dir.path().join(PTY_AGENT_BINARY_NAME);
        std::fs::write(&pty_agent, b"existing-pty").unwrap();

        // A release that ships only the VM agent (older Linux tarballs).
        let mut tarball = downloaded_tarball(
            dir.path(),
            &tarball_with_entries(&[("temps", b"new-host"), ("temps-vm-agent", b"new-vm")]),
        );
        let tarball_path = tarball.path().to_path_buf();

        let staged =
            stage_pty_agent_from_tarball(tarball.as_file_mut(), &tarball_path, &binary).unwrap();
        assert!(staged.is_none());
        assert_eq!(std::fs::read(&pty_agent).unwrap(), b"existing-pty");
        drop(tarball);
        assert!(upgrade_scratch_paths(dir.path()).is_empty());
    }

    #[test]
    fn test_stage_pty_agent_rejects_empty_entry_and_keeps_existing_agent() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("temps");
        let pty_agent = dir.path().join(PTY_AGENT_BINARY_NAME);
        std::fs::write(&pty_agent, b"existing-pty").unwrap();

        let mut tarball = downloaded_tarball(
            dir.path(),
            &tarball_with_entries(&[("temps", b"new-host"), ("temps-pty-agent", b"")]),
        );
        let tarball_path = tarball.path().to_path_buf();

        let err = stage_pty_agent_from_tarball(tarball.as_file_mut(), &tarball_path, &binary)
            .unwrap_err()
            .to_string();
        assert!(err.contains("temps-pty-agent"), "error was: {err}");
        assert_eq!(std::fs::read(&pty_agent).unwrap(), b"existing-pty");
    }

    #[test]
    fn test_stage_vm_agent_installs_when_none_exists_yet() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("temps");
        std::fs::write(&binary, b"old-host").unwrap();

        let mut tarball = downloaded_tarball(
            dir.path(),
            &tarball_with_entries(&[("temps", b"new-host"), ("temps-vm-agent", b"new-agent")]),
        );
        let tarball_path = tarball.path().to_path_buf();

        let staged = stage_vm_agent_from_tarball(tarball.as_file_mut(), &tarball_path, &binary)
            .unwrap()
            .expect("tarball carries the guest agent");
        staged.install().unwrap();

        assert_eq!(
            std::fs::read(dir.path().join(VM_AGENT_BINARY_NAME)).unwrap(),
            b"new-agent"
        );
    }

    #[test]
    fn test_stage_vm_agent_returns_none_when_release_does_not_ship_one() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("temps");
        let agent = dir.path().join(VM_AGENT_BINARY_NAME);
        std::fs::write(&agent, b"existing-agent").unwrap();

        // A macOS / pre-bundling Linux tarball: `temps` only.
        let mut tarball = downloaded_tarball(dir.path(), &tarball_with_binary(b"new-host"));
        let tarball_path = tarball.path().to_path_buf();

        let staged =
            stage_vm_agent_from_tarball(tarball.as_file_mut(), &tarball_path, &binary).unwrap();
        assert!(staged.is_none());
        assert_eq!(std::fs::read(&agent).unwrap(), b"existing-agent");
        drop(tarball);
        assert!(
            upgrade_scratch_paths(dir.path()).is_empty(),
            "a miss must not leave a staging file behind"
        );
    }

    #[test]
    fn test_stage_vm_agent_rejects_symlink_entry_and_leaves_existing_agent() {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("temps");
        let agent = dir.path().join(VM_AGENT_BINARY_NAME);
        std::fs::write(&agent, b"existing-agent").unwrap();

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o777);
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_cksum();
            builder
                .append_link(&mut header, "temps-vm-agent", "/etc/passwd")
                .unwrap();
            builder.finish().unwrap();
        }
        let mut tarball = downloaded_tarball(dir.path(), &encoder.finish().unwrap());
        let tarball_path = tarball.path().to_path_buf();

        let err = stage_vm_agent_from_tarball(tarball.as_file_mut(), &tarball_path, &binary)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a regular file"), "error was: {err}");
        assert!(err.contains("temps-vm-agent"), "error was: {err}");
        assert_eq!(std::fs::read(&agent).unwrap(), b"existing-agent");
        drop(tarball);
        assert!(upgrade_scratch_paths(dir.path()).is_empty());
    }

    #[test]
    fn test_stage_vm_agent_rejects_empty_entry() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("temps");
        let mut tarball = downloaded_tarball(
            dir.path(),
            &tarball_with_entries(&[("temps", b"new-host"), ("temps-vm-agent", b"")]),
        );
        let tarball_path = tarball.path().to_path_buf();

        let err = stage_vm_agent_from_tarball(tarball.as_file_mut(), &tarball_path, &binary)
            .unwrap_err()
            .to_string();
        assert!(err.contains("is empty"), "error was: {err}");
        drop(tarball);
        assert!(upgrade_scratch_paths(dir.path()).is_empty());
    }

    #[test]
    fn test_stage_vm_agent_dropped_without_install_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("temps");
        let agent = dir.path().join(VM_AGENT_BINARY_NAME);
        std::fs::write(&agent, b"existing-agent").unwrap();
        let mut tarball = downloaded_tarball(
            dir.path(),
            &tarball_with_entries(&[("temps", b"new-host"), ("temps-vm-agent", b"new-agent")]),
        );
        let tarball_path = tarball.path().to_path_buf();

        let staged = stage_vm_agent_from_tarball(tarball.as_file_mut(), &tarball_path, &binary)
            .unwrap()
            .unwrap();
        // The host swap failed, so the staged agent is abandoned.
        drop(staged);
        drop(tarball);

        assert_eq!(std::fs::read(&agent).unwrap(), b"existing-agent");
        assert!(upgrade_scratch_paths(dir.path()).is_empty());
    }

    #[test]
    fn test_stage_vm_agent_install_into_a_directory_fails_with_destination_in_error() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("temps");
        // A directory cannot be replaced by a file rename.
        std::fs::create_dir(dir.path().join(VM_AGENT_BINARY_NAME)).unwrap();
        let mut tarball = downloaded_tarball(
            dir.path(),
            &tarball_with_entries(&[("temps", b"new-host"), ("temps-vm-agent", b"new-agent")]),
        );
        let tarball_path = tarball.path().to_path_buf();

        let staged = stage_vm_agent_from_tarball(tarball.as_file_mut(), &tarball_path, &binary)
            .unwrap()
            .unwrap();
        let err = staged.install().unwrap_err().to_string();
        assert!(err.contains("temps-vm-agent"), "error was: {err}");
        drop(tarball);
        assert!(upgrade_scratch_paths(dir.path()).is_empty());
    }

    /// The host binary must still be found when the guest agent precedes it
    /// in the archive: the shared extractor matches by name, not position.
    #[test]
    fn test_extract_binary_ignores_vm_agent_entry_ordered_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut tarball = downloaded_tarball(
            dir.path(),
            &tarball_with_entries(&[("temps-vm-agent", b"the-agent"), ("temps", b"the-host")]),
        );
        let tarball_path = tarball.path().to_path_buf();
        let mut dest = create_upgrade_temp_file(dir.path(), ".temps-upgrade-bin.").unwrap();
        let dest_path = dest.path().to_path_buf();

        extract_binary_from_tarball_file(
            tarball.as_file_mut(),
            &tarball_path,
            dest.as_file_mut(),
            &dest_path,
        )
        .unwrap();

        assert_eq!(std::fs::read(&dest_path).unwrap(), b"the-host");
    }

    #[test]
    fn test_create_upgrade_temp_file_uses_random_distinct_prefixed_names() {
        let dir = tempfile::tempdir().unwrap();
        let first = create_upgrade_temp_file(dir.path(), ".temps-upgrade-bin.").unwrap();
        let second = create_upgrade_temp_file(dir.path(), ".temps-upgrade-bin.").unwrap();

        assert_ne!(first.path(), second.path());
        for file in [&first, &second] {
            let name = file.path().file_name().unwrap().to_string_lossy();
            assert!(name.starts_with(".temps-upgrade-bin."), "name was: {name}");
            assert!(file.path().exists());
        }
    }

    #[test]
    fn test_create_upgrade_temp_file_returns_atomically_created_open_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = create_upgrade_temp_file(dir.path(), ".temps-upgrade-dl.").unwrap();
        let path = file.path().to_path_buf();

        file.as_file_mut().write_all(b"owned").unwrap();

        assert_eq!(std::fs::read(path).unwrap(), b"owned");
    }

    #[test]
    fn test_create_upgrade_temp_file_removes_file_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = {
            let file = create_upgrade_temp_file(dir.path(), ".temps-upgrade-dl.").unwrap();
            let path = file.path().to_path_buf();
            assert!(path.exists());
            path
        };

        assert!(!path.exists());
    }

    #[test]
    fn test_finalize_staged_binary_renames_and_marks_executable() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("temps");
        std::fs::write(&target, b"old").unwrap();
        let mut staged = create_upgrade_temp_file(dir.path(), ".temps-upgrade-bin.").unwrap();
        let staged_path = staged.path().to_path_buf();
        staged.as_file_mut().write_all(b"new").unwrap();

        let staged = seal_staged_binary(staged).unwrap();
        finalize_staged_binary(&target, staged).unwrap();

        assert!(!staged_path.exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"new");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
    }

    #[test]
    fn test_extract_binary_from_tarball_not_found() {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        // Create a tarball without a "temps" binary
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            let content = b"not-temps";
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "other-file", &content[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let tarball = encoder.finish().unwrap();

        let result = extract_binary_from_tarball(&tarball);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not found"));
    }

    /// The parser `current_version_tag()` applies to `TEMPS_VERSION`.
    fn parse_version_tag(full_version: &str) -> String {
        temps_core::worker_install::version_tag(full_version)
    }

    // ── Startup update notifier ──────────────────────────────────────────
    //
    // The notifier decides (a) which channel an installed binary tracks and
    // (b) whether a published tag is strictly newer. Both rules are pinned
    // here because a regression means either nagging stable hosts about
    // betas or silently never telling anyone about releases.

    #[test]
    fn test_installed_channel_stable_for_plain_tag() {
        assert_eq!(
            UpgradeChannel::for_installed_version("v1.2.0"),
            UpgradeChannel::Stable
        );
    }

    #[test]
    fn test_installed_channel_beta_for_prerelease_tag() {
        assert_eq!(
            UpgradeChannel::for_installed_version("v1.2.0-beta.4"),
            UpgradeChannel::Beta
        );
        assert_eq!(
            UpgradeChannel::for_installed_version("v1.2.0-rc.1"),
            UpgradeChannel::Beta
        );
    }

    #[test]
    fn test_installed_channel_nightly_for_nightly_tag() {
        assert_eq!(
            UpgradeChannel::for_installed_version("v1.2.0-nightly.20260727.abc1234"),
            UpgradeChannel::Nightly
        );
    }

    #[test]
    fn test_is_newer_version_core_ordering() {
        assert!(is_newer_version("v0.2.0", "v0.1.9"));
        assert!(is_newer_version("v1.0.0", "v0.9.9"));
        assert!(is_newer_version("v0.1.10", "v0.1.9"));
        assert!(!is_newer_version("v0.1.9", "v0.1.9"));
        // Never flag a downgrade: a host running a newer (e.g. unreleased)
        // version than the latest published tag must stay silent.
        assert!(!is_newer_version("v0.1.8", "v0.1.9"));
    }

    #[test]
    fn test_is_newer_version_prerelease_ordering() {
        // Release beats its own prereleases…
        assert!(is_newer_version("v1.0.0", "v1.0.0-beta.2"));
        assert!(!is_newer_version("v1.0.0-beta.2", "v1.0.0"));
        // …prereleases order among themselves numerically…
        assert!(is_newer_version("v1.0.0-beta.10", "v1.0.0-beta.2"));
        // …and a prerelease of the NEXT version beats the current release.
        assert!(is_newer_version("v1.1.0-beta.1", "v1.0.0"));
    }

    fn published(rfc3339: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        Some(
            chrono::DateTime::parse_from_rfc3339(rfc3339)
                .unwrap()
                .with_timezone(&chrono::Utc),
        )
    }

    fn published_pair(current: &str, latest: &str) -> OrderingEvidence {
        OrderingEvidence {
            ancestry: None,
            current_published_at: published(current),
            latest_published_at: published(latest),
        }
    }

    #[test]
    fn test_update_verdict_nightly_is_offered_a_newer_beta() {
        // The reported bug: semver sorts `nightly.*` above `beta.*`, so a
        // nightly host on the beta channel was never offered a beta cut days
        // later, and installing it was refused as a downgrade.
        let nightly = "v0.1.0-nightly.20261128.4e35ef2b2";
        let by_ancestry = OrderingEvidence {
            ancestry: Some(release_order::Ancestry::Ahead),
            ..OrderingEvidence::default()
        };
        assert_eq!(
            update_verdict_with(nightly, "v0.1.0-beta.67", &by_ancestry),
            UpdateVerdict::Available
        );
        let by_publish_time = published_pair("2026-11-28T03:40:00Z", "2026-12-01T10:00:00Z");
        assert_eq!(
            update_verdict_with(nightly, "v0.1.0-beta.67", &by_publish_time),
            UpdateVerdict::Available
        );
        // The running nightly's release is missing: its tag date stands in.
        let by_tag_date = OrderingEvidence {
            latest_published_at: published("2026-12-01T10:00:00Z"),
            ..OrderingEvidence::default()
        };
        assert_eq!(
            update_verdict_with(nightly, "v0.1.0-beta.67", &by_tag_date),
            UpdateVerdict::Available
        );
    }

    #[test]
    fn test_update_verdict_nightly_never_offered_an_older_beta() {
        // A nightly host switched to beta, where the newest beta predates
        // it: installing the beta would be a downgrade.
        let nightly = "v0.1.0-nightly.20261004.32a8e9c1";
        let evidence = published_pair("2026-10-04T03:40:00Z", "2026-09-20T12:00:00Z");
        let verdict = update_verdict_with(nightly, "v0.1.0-beta.56", &evidence);
        assert_eq!(verdict, UpdateVerdict::AheadOfChannel);
        let behind = OrderingEvidence {
            ancestry: Some(release_order::Ancestry::Behind),
            ..OrderingEvidence::default()
        };
        assert_eq!(
            update_verdict_with(nightly, "v0.1.0-beta.56", &behind),
            UpdateVerdict::AheadOfChannel
        );
        let error = ensure_implicit_upgrade_is_not_downgrade(
            Some(verdict),
            UpgradeChannel::Beta,
            nightly,
            "v0.1.0-beta.56",
        )
        .expect_err("an older beta must not replace a newer nightly");
        assert!(error.to_string().contains("Refusing to downgrade"));
    }

    #[test]
    fn test_update_verdict_beta_is_offered_a_newer_nightly() {
        // A beta host switched to the nightly channel.
        let beta = "v0.1.0-beta.67";
        let evidence = published_pair("2026-12-01T10:00:00Z", "2026-12-02T03:40:00Z");
        assert_eq!(
            update_verdict_with(beta, "v0.1.0-nightly.20261202.9b1c2d3e", &evidence),
            UpdateVerdict::Available
        );
    }

    #[test]
    fn test_update_verdict_beta_is_not_offered_an_older_nightly() {
        // Semver used to rank this nightly above the beta and offer it.
        let beta = "v0.1.0-beta.67";
        let older_nightly = "v0.1.0-nightly.20261128.4e35ef2b2";
        let evidence = published_pair("2026-12-01T10:00:00Z", "2026-11-28T03:40:00Z");
        let verdict = update_verdict_with(beta, older_nightly, &evidence);
        assert_eq!(verdict, UpdateVerdict::AheadOfChannel);
        assert!(ensure_implicit_upgrade_is_not_downgrade(
            Some(verdict),
            UpgradeChannel::Nightly,
            beta,
            older_nightly,
        )
        .is_err());
        // From the tags alone the pair cannot be ordered: never offered.
        assert_eq!(
            update_verdict(beta, older_nightly),
            UpdateVerdict::Undetermined
        );
        assert!(!is_newer_version(older_nightly, beta));
    }

    #[test]
    fn test_update_verdict_nightly_promoted_to_a_stable_release() {
        // v0.1.0 is tagged on the commit of a qualified nightly.
        let nightly = "v0.1.0-nightly.20261203.df438c157";
        let identical = OrderingEvidence {
            ancestry: Some(release_order::Ancestry::Identical),
            ..published_pair("2026-12-03T05:39:07Z", "2026-12-06T10:00:00Z")
        };
        assert_eq!(
            update_verdict_with(nightly, "v0.1.0", &identical),
            UpdateVerdict::Available
        );
        // And never back to the nightly it already is.
        assert_eq!(
            update_verdict_with("v0.1.0", nightly, &identical),
            UpdateVerdict::UpToDate
        );
    }

    #[test]
    fn test_update_verdict_cut_line_through_the_stable_release() {
        // beta -> rc -> stable -> patch is one line, ordered by semver.
        for (current, latest) in [
            ("v0.1.0-beta.67", "v0.1.0-rc.1"),
            ("v0.1.0-rc.1", "v0.1.0-rc.2"),
            ("v0.1.0-rc.2", "v0.1.0"),
            ("v0.1.0-beta.67", "v0.1.0"),
            ("v0.1.0", "v0.1.1-beta.1"),
            ("v0.1.1-beta.1", "v0.1.1"),
        ] {
            assert!(!release_order::needs_ancestry(current, latest));
            assert_eq!(
                update_verdict(current, latest),
                UpdateVerdict::Available,
                "{current} -> {latest}"
            );
            assert_eq!(
                update_verdict(latest, current),
                UpdateVerdict::AheadOfChannel,
                "{latest} -> {current}"
            );
        }
        // A release candidate is on the cut line, so it needs evidence
        // against a nightly like any beta.
        assert!(release_order::needs_ancestry(
            "v0.1.0-nightly.20261203.df438c157",
            "v0.1.0-rc.1"
        ));
    }

    #[test]
    fn test_library_tags_are_never_offered() {
        for tag in [
            "libraries/v0.2.0-beta.1",
            "sdk/cli/v0.2.0-beta.5",
            "sdk/python-plugin/v0.2.0b1",
        ] {
            assert_eq!(
                update_verdict("v0.1.0-beta.67", tag),
                UpdateVerdict::Incomparable
            );
            assert_eq!(
                update_verdict("v0.1.0-nightly.20261203.df438c157", tag),
                UpdateVerdict::Incomparable
            );
            let mut library = release_with_assets(tag, &["temps-linux-amd64.tar.gz"]);
            library.published_at = published("2026-12-03T10:00:00Z");
            let server = release_with_assets("v0.1.0-beta.67", &["temps-linux-amd64.tar.gz"]);
            let picked = pick_installable_release_for_channel(
                vec![library, server],
                UpgradeChannel::Beta,
                "linux-amd64",
            )
            .unwrap();
            assert_eq!(picked.tag_name, "v0.1.0-beta.67");
        }
    }

    #[test]
    fn test_update_verdict_nightly_built_after_a_stable_release() {
        // `0.1.0-nightly.*` is a semver prerelease of `0.1.0`, but a nightly
        // built after `v0.1.0` shipped is newer than it.
        let evidence = published_pair("2026-12-05T03:40:00Z", "2026-12-01T10:00:00Z");
        assert_eq!(
            update_verdict_with("v0.1.0-nightly.20261205.aaaa1111", "v0.1.0", &evidence),
            UpdateVerdict::AheadOfChannel
        );
        // The reverse: a v0.1.0 host switched to the nightly channel gets it.
        // Semver called this a downgrade.
        let reverse = published_pair("2026-12-01T10:00:00Z", "2026-12-05T03:40:00Z");
        assert_eq!(
            update_verdict_with("v0.1.0", "v0.1.0-nightly.20261205.aaaa1111", &reverse),
            UpdateVerdict::Available
        );
        // And the next patch is offered to that nightly.
        let patch = published_pair("2026-12-05T03:40:00Z", "2026-12-12T10:00:00Z");
        assert_eq!(
            update_verdict_with("v0.1.0-nightly.20261205.aaaa1111", "v0.1.1", &patch),
            UpdateVerdict::Available
        );
    }

    #[test]
    fn test_update_verdict_same_line_ignores_evidence() {
        // Within one line semver decides, whatever the publish times say (a
        // backfilled beta can be published after a later one).
        let misleading = published_pair("2026-12-01T10:00:00Z", "2026-11-01T10:00:00Z");
        assert_eq!(
            update_verdict_with("v0.1.0-beta.65", "v0.1.0-beta.67", &misleading),
            UpdateVerdict::Available
        );
        assert_eq!(
            update_verdict_with(
                "v0.1.0-nightly.20261127.aaaa",
                "v0.1.0-nightly.20261128.bbbb",
                &misleading
            ),
            UpdateVerdict::Available
        );
    }

    #[test]
    fn test_update_verdict_nightlies_compare_by_date() {
        assert_eq!(
            update_verdict(
                "v0.1.0-nightly.20261003.6f74680e",
                "v0.1.0-nightly.20261004.32a8e9c1"
            ),
            UpdateVerdict::Available
        );
        assert_eq!(
            update_verdict(
                "v0.1.0-nightly.20261004.32a8e9c1",
                "v0.1.0-nightly.20261003.6f74680e"
            ),
            UpdateVerdict::AheadOfChannel
        );
        assert_eq!(
            update_verdict(
                "v0.1.0-nightly.20261004.32a8e9c1",
                "v0.1.0-nightly.20261004.32a8e9c1"
            ),
            UpdateVerdict::UpToDate
        );
    }

    #[test]
    fn test_update_verdict_betas_and_stable() {
        assert_eq!(
            update_verdict("v0.1.0-beta.9", "v0.1.0-beta.10"),
            UpdateVerdict::Available
        );
        assert_eq!(
            update_verdict("v0.1.0-beta.56", "v0.1.0"),
            UpdateVerdict::Available
        );
        assert_eq!(
            update_verdict("v0.1.0", "v0.1.0-beta.56"),
            UpdateVerdict::AheadOfChannel
        );
        // Across lines, from the tags alone, only a newer core version
        // orders the pair.
        assert_eq!(
            update_verdict("v0.1.0-nightly.20261004.32a8e9c1", "v0.2.0-beta.1"),
            UpdateVerdict::Available
        );
    }

    #[test]
    fn test_update_verdict_dev_builds_are_incomparable() {
        assert_eq!(
            update_verdict("local-dev", "v0.1.0"),
            UpdateVerdict::Incomparable
        );
        assert_eq!(
            update_verdict("v0.1.0", "nightly"),
            UpdateVerdict::Incomparable
        );
        assert_ne!(
            update_verdict("v0.1.0", "nightly"),
            UpdateVerdict::AheadOfChannel
        );
    }

    #[test]
    fn test_is_newer_version_unparsable_tags_stay_silent() {
        // Fork/dev tags that aren't vX.Y.Z-shaped must never trigger the
        // banner in either position.
        assert!(!is_newer_version("nightly", "v1.0.0"));
        assert!(!is_newer_version("v2.0.0", "local-dev"));
        assert!(!is_newer_version("v1.2", "v1.1.0"));
        assert!(!is_newer_version("v1.2.3.4", "v1.1.0"));
    }

    #[test]
    fn implicit_channel_selection_detects_downgrades() {
        let ahead =
            |current, latest| update_verdict(current, latest) == UpdateVerdict::AheadOfChannel;
        assert!(ahead("v0.1.0-beta.56", "v0.0.8"));
        assert!(ahead("v1.0.0", "v1.0.0-beta.2"));
        assert!(!ahead("v1.0.0-beta.2", "v1.0.0"));
        assert!(!ahead("v1.0.0", "v1.0.0"));
        assert!(!ahead("local-dev", "stable"));
    }

    #[test]
    fn implicit_upgrade_policy_refuses_builds_that_cannot_be_ordered() {
        for (current, candidate) in [
            ("local-dev", "v0.1.0"),
            ("v2026.12-custom", "v0.1.0"),
            ("v0.1.0-beta.67", "v0.1.0-nightly.20261128.4e35ef2b2"),
        ] {
            let error = ensure_implicit_upgrade_is_not_downgrade(
                Some(update_verdict(current, candidate)),
                UpgradeChannel::Stable,
                current,
                candidate,
            )
            .expect_err("a release that may be older must not be installed implicitly")
            .to_string();
            assert!(error.contains("Could not establish"), "{error}");
            assert!(error.contains(current), "{error}");
            assert!(error.contains(&format!("--version {candidate}")), "{error}");
            // Pinned: no verdict, always the operator's choice.
            assert!(ensure_implicit_upgrade_is_not_downgrade(
                None,
                UpgradeChannel::Stable,
                current,
                candidate,
            )
            .is_ok());
        }
    }

    #[test]
    fn implicit_upgrade_policy_refuses_downgrades_but_allows_explicit_rollbacks() {
        let error = ensure_implicit_upgrade_is_not_downgrade(
            Some(update_verdict("v0.1.0-beta.56", "v0.0.8")),
            UpgradeChannel::Stable,
            "v0.1.0-beta.56",
            "v0.0.8",
        )
        .expect_err("implicit stable selection must not downgrade a beta host");
        assert!(error.to_string().contains("Refusing to downgrade"));
        assert!(error.to_string().contains("--channel beta"));

        assert!(ensure_implicit_upgrade_is_not_downgrade(
            None,
            UpgradeChannel::Stable,
            "v0.1.0-beta.56",
            "v0.0.8",
        )
        .is_ok());
        assert!(ensure_implicit_upgrade_is_not_downgrade(
            Some(update_verdict("v0.1.0-beta.56", "v0.1.0-beta.57")),
            UpgradeChannel::Beta,
            "v0.1.0-beta.56",
            "v0.1.0-beta.57",
        )
        .is_ok());
        assert!(ensure_implicit_upgrade_is_not_downgrade(
            Some(update_verdict("v1.0.0", "v1.0.0")),
            UpgradeChannel::Stable,
            "v1.0.0",
            "v1.0.0",
        )
        .is_ok());
    }

    #[test]
    fn test_update_check_interval_defaults_to_two_hours() {
        assert_eq!(
            DEFAULT_UPDATE_CHECK_INTERVAL,
            std::time::Duration::from_secs(2 * 60 * 60)
        );
    }

    #[test]
    fn test_update_check_interval_parser_accepts_bounded_whole_hours() {
        assert_eq!(parse_update_check_interval_hours("1"), Ok(1));
        assert_eq!(parse_update_check_interval_hours(" 2 "), Ok(2));
        assert_eq!(parse_update_check_interval_hours("168"), Ok(168));
    }

    #[test]
    fn test_update_check_interval_parser_rejects_invalid_values() {
        assert!(matches!(
            parse_update_check_interval_hours("0"),
            Err(UpdateCheckIntervalError::OutOfRange { hours: 0 })
        ));
        assert!(matches!(
            parse_update_check_interval_hours("169"),
            Err(UpdateCheckIntervalError::OutOfRange { hours: 169 })
        ));
        assert!(matches!(
            parse_update_check_interval_hours("1.5"),
            Err(UpdateCheckIntervalError::InvalidNumber { .. })
        ));
    }

    // ── Channel logic ─────────────────────────────────────────────────────
    //
    // The release picker is the contract that determines what `temps
    // upgrade` actually does. Each test below pins one rule of that
    // contract so a future refactor can't silently change behavior.

    fn release(tag: &str, prerelease: bool, draft: bool) -> GitHubRelease {
        GitHubRelease {
            security: ReleaseSecurityMetadata::default(),
            tag_name: tag.to_string(),
            prerelease,
            draft,
            assets: vec![],
            html_url: String::new(),
            published_at: None,
        }
    }

    fn release_with_asset(
        tag: &str,
        prerelease: bool,
        draft: bool,
        asset_name: &str,
    ) -> GitHubRelease {
        let mut release = release(tag, prerelease, draft);
        release.assets.push(GitHubAsset {
            name: asset_name.to_string(),
            browser_download_url: format!("https://example.test/{asset_name}"),
            size: 1,
        });
        release
    }

    #[test]
    fn channel_includes_only_non_prerelease_for_stable() {
        // Stable must reject any prerelease tag, even if it's newer.
        // This is the property that protects stable hosts from auto-
        // upgrading onto a beta line.
        let stable = release("v1.2.0", false, false);
        let beta = release("v1.3.0-beta.1", true, false);
        let draft = release("v1.4.0", false, true);

        assert!(UpgradeChannel::Stable.includes(&stable));
        assert!(!UpgradeChannel::Stable.includes(&beta));
        assert!(!UpgradeChannel::Stable.includes(&draft));
    }

    #[test]
    fn channel_includes_both_kinds_for_beta() {
        // Beta sees both stable and beta releases — a beta host should
        // upgrade to a fresh stable when one ships, not stay stuck on
        // the latest beta. Drafts are never visible.
        let stable = release("v1.2.0", false, false);
        let beta = release("v1.3.0-beta.1", true, false);
        let draft = release("v1.4.0-beta.2", true, true);

        assert!(UpgradeChannel::Beta.includes(&stable));
        assert!(UpgradeChannel::Beta.includes(&beta));
        assert!(!UpgradeChannel::Beta.includes(&draft));
    }

    #[test]
    fn channel_beta_excludes_nightly_builds() {
        // Beta must never silently resolve to an automated nightly — an
        // operator who deliberately opts into beta expects a `-beta.N` cut,
        // not whatever CI cut overnight. Nightly is a separate, opt-in
        // channel.
        let nightly = release("v1.3.0-nightly.20260727.abc1234", true, false);
        assert!(!UpgradeChannel::Beta.includes(&nightly));
    }

    #[test]
    fn channel_nightly_includes_only_nightly_tags() {
        let stable = release("v1.2.0", false, false);
        let beta = release("v1.3.0-beta.1", true, false);
        let nightly = release("v1.3.0-nightly.20260727.abc1234", true, false);
        let draft_nightly = release("v1.4.0-nightly.20260728.def5678", true, true);

        assert!(!UpgradeChannel::Nightly.includes(&stable));
        assert!(!UpgradeChannel::Nightly.includes(&beta));
        assert!(UpgradeChannel::Nightly.includes(&nightly));
        assert!(!UpgradeChannel::Nightly.includes(&draft_nightly));
    }

    #[test]
    fn picker_returns_highest_semver_even_when_response_order_differs() {
        // Release creation order is not semantic-version order when a release
        // is backfilled or republished. The picker must not select an older
        // candidate merely because GitHub returned it first.
        let releases = vec![
            release("v1.1.0", false, false),
            release("v1.3.0-beta.1", true, false),
            release("v1.2.0", false, false),
            release("v1.3.0-beta.2", true, false),
        ];

        let picked_stable = pick_release_for_channel(releases.clone(), UpgradeChannel::Stable);
        assert_eq!(
            picked_stable.expect("stable should match v1.2.0").tag_name,
            "v1.2.0"
        );

        let picked_beta = pick_release_for_channel(releases, UpgradeChannel::Beta);
        assert_eq!(
            picked_beta
                .expect("beta should match v1.3.0-beta.2")
                .tag_name,
            "v1.3.0-beta.2"
        );
    }

    #[test]
    fn picker_skips_drafts() {
        // A draft should never be selected even if it's the newest entry,
        // because users can't actually download a draft release's assets.
        let releases = vec![
            release("v2.0.0", false, true), // draft, ignored
            release("v1.9.0", false, false),
        ];
        let picked = pick_release_for_channel(releases, UpgradeChannel::Stable);
        assert_eq!(
            picked.expect("should fall through to v1.9.0").tag_name,
            "v1.9.0"
        );
    }

    #[test]
    fn picker_skips_malformed_release_tags() {
        let mixed = vec![
            release("latest", false, false),
            release("v1.9.0", false, false),
        ];
        assert_eq!(
            pick_release_for_channel(mixed, UpgradeChannel::Stable)
                .expect("valid semantic release should remain")
                .tag_name,
            "v1.9.0"
        );

        let malformed_only = vec![release("latest", false, false)];
        assert!(pick_release_for_channel(malformed_only, UpgradeChannel::Stable).is_none());
    }

    #[test]
    fn installable_picker_skips_newer_release_without_platform_asset() {
        let releases = vec![
            release("v1.3.0-test", true, false),
            release_with_asset("v1.2.0-beta.4", true, false, "temps-darwin-arm64.tar.gz"),
            release_with_asset("v1.1.0-beta.3", true, false, "temps-linux-amd64.tar.gz"),
        ];

        let picked =
            pick_installable_release_for_channel(releases, UpgradeChannel::Beta, "darwin-arm64");

        assert_eq!(
            picked.expect("an installable beta should remain").tag_name,
            "v1.2.0-beta.4"
        );
    }

    #[test]
    fn release_lookup_continues_until_github_returns_a_short_page() {
        let nightlies: Vec<_> = (0..100)
            .map(|index| {
                release(
                    &format!("v1.0.0-nightly.202609{:02}.abc1234", index),
                    true,
                    false,
                )
            })
            .collect();

        assert!(release_page_requires_next(&nightlies));

        let mut page_with_stable = nightlies;
        page_with_stable[99] = release("v0.0.8", false, false);
        assert!(release_page_requires_next(&page_with_stable));
        assert!(!release_page_requires_next(&page_with_stable[..99]));
    }

    #[tokio::test]
    async fn release_fetch_reads_second_page_before_selecting_stable_version() {
        use axum::{extract::Query, routing::get, Json, Router};
        use std::collections::HashMap;

        async fn releases(Query(query): Query<HashMap<String, String>>) -> Json<serde_json::Value> {
            let page = query.get("page").map(String::as_str).unwrap_or("1");
            let releases = if page == "1" {
                (0..100)
                    .map(|index| {
                        serde_json::json!({
                            "tag_name": format!("v1.0.0-nightly.202609{:02}.abc1234", index),
                            "prerelease": true,
                            "draft": false,
                            "assets": [{
                                "name": "temps-test-target.tar.gz",
                                "browser_download_url": "https://example.test/nightly.tar.gz",
                                "size": 1
                            }],
                            "html_url": "https://example.test/nightly"
                        })
                    })
                    .collect::<Vec<_>>()
            } else {
                vec![serde_json::json!({
                    "tag_name": "v0.0.8",
                    "prerelease": false,
                    "draft": false,
                    "assets": [{
                        "name": "temps-test-target.tar.gz",
                        "browser_download_url": "https://example.test/stable.tar.gz",
                        "size": 1
                    }],
                    "html_url": "https://example.test/stable"
                })]
            };
            Json(serde_json::Value::Array(releases))
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener should bind");
        let address = listener
            .local_addr()
            .expect("listener should have an address");
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/releases", get(releases)))
                .await
                .expect("test release server should run");
        });

        let selected = fetch_latest_release_in_channel_from(
            UpgradeChannel::Stable,
            &format!("http://{address}/releases"),
            "test-target",
        )
        .await
        .expect("stable release should be found on page two");

        server.abort();
        assert_eq!(selected.tag_name, "v0.0.8");
    }

    #[test]
    fn picker_returns_none_when_no_release_in_channel() {
        // If every available release is a prerelease, a Stable picker
        // returns None. The caller is responsible for surfacing a
        // helpful error pointing the user at `--channel beta`.
        let releases = vec![
            release("v1.0.0-beta.1", true, false),
            release("v1.0.0-beta.2", true, false),
        ];
        let picked = pick_release_for_channel(releases, UpgradeChannel::Stable);
        assert!(picked.is_none());
    }

    #[test]
    fn picker_beta_binary_without_flag_tracks_beta() {
        // A reported install ran beta (the server installer's default) and
        // plain `temps upgrade` looked at stable instead. With no flag the
        // upgrader now stays on the running binary's channel.
        let choice = pick_upgrade_channel(None, false, "v0.1.0-beta.12");
        assert_eq!(choice.channel, UpgradeChannel::Beta);
        assert_eq!(choice.source, ChannelSource::InstalledVersion);
        assert!(choice.describe().contains("--channel"));
    }

    #[test]
    fn picker_stable_binary_without_flag_tracks_stable() {
        let choice = pick_upgrade_channel(None, false, "v1.2.0");
        assert_eq!(choice.channel, UpgradeChannel::Stable);
        assert_eq!(choice.source, ChannelSource::InstalledVersion);
    }

    #[test]
    fn picker_nightly_binary_without_flag_tracks_nightly() {
        let choice = pick_upgrade_channel(None, false, "v1.2.0-nightly.20260727.abc1234");
        assert_eq!(choice.channel, UpgradeChannel::Nightly);
        assert_eq!(choice.source, ChannelSource::InstalledVersion);
    }

    #[test]
    fn picker_explicit_flag_overrides_installed_channel() {
        // An explicit flag is the only way to switch channel, in both
        // directions.
        let choice = pick_upgrade_channel(Some(UpgradeChannel::Stable), false, "v1.2.0-beta.4");
        assert_eq!(choice.channel, UpgradeChannel::Stable);
        assert_eq!(choice.source, ChannelSource::Flag);
        assert_eq!(choice.describe(), "stable");
        let choice = pick_upgrade_channel(Some(UpgradeChannel::Beta), false, "v1.2.0");
        assert_eq!(choice.channel, UpgradeChannel::Beta);
    }

    #[test]
    fn picker_legacy_stable_flag_overrides_beta_binary() {
        let choice = pick_upgrade_channel(None, true, "v1.2.0-beta.4");
        assert_eq!(choice.channel, UpgradeChannel::Stable);
        assert_eq!(choice.source, ChannelSource::LegacyStableFlag);
    }

    #[test]
    fn check_follow_up_repeats_the_checked_selection() {
        // `--channel stable --check` on a beta binary: the follow-up must
        // keep stable, or plain `temps upgrade` would infer beta.
        let explicit = pick_upgrade_channel(Some(UpgradeChannel::Stable), false, "v1.2.0-beta.4");
        assert_eq!(
            install_command(None, explicit),
            "temps upgrade --channel stable"
        );
        let legacy = pick_upgrade_channel(None, true, "v1.2.0-beta.4");
        assert_eq!(
            install_command(None, legacy),
            "temps upgrade --channel stable"
        );
        // Inferred channel: the plain command infers the same one again.
        let inferred = pick_upgrade_channel(None, false, "v1.2.0-beta.4");
        assert_eq!(install_command(None, inferred), "temps upgrade");
        // A pinned version is what was checked, whatever the channel.
        assert_eq!(
            install_command(Some("v1.3.0"), explicit),
            "temps upgrade --version v1.3.0"
        );
    }

    #[test]
    fn no_stable_releases_names_channel_beta() {
        // Only prereleases published: the stable channel is empty and the
        // error must say so and name the flag, not report a missing asset.
        let releases = [
            release("v1.0.0-beta.1", true, false),
            release("v1.0.0-beta.2", true, false),
        ];
        let has_stable = releases
            .iter()
            .any(|r| UpgradeChannel::Stable.includes(r) && version_sort_key(&r.tag_name).is_some());
        assert!(!has_stable);
        let message =
            no_installable_release_error(UpgradeChannel::Stable, has_stable, "linux-amd64")
                .to_string();
        assert!(
            message.contains("stable channel has no releases yet"),
            "{message}"
        );
        assert!(
            message.contains("temps upgrade --channel beta"),
            "{message}"
        );
        assert!(!message.contains("linux-amd64"), "{message}");

        // Stable releases exist but none for this platform: different advice.
        let message =
            no_installable_release_error(UpgradeChannel::Stable, true, "linux-amd64").to_string();
        assert!(message.contains("temps-linux-amd64.tar.gz"), "{message}");
        assert!(message.contains("--channel beta"), "{message}");
    }

    /// Serve a release list with a running nightly and a beta cut after it,
    /// plus, when `compare_status` is set, GitHub's compare endpoint. Returns
    /// the releases URL, the server task and the compare queries received.
    async fn serve_nightly_and_beta(
        compare_status: Option<&'static str>,
    ) -> (
        String,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::{
            extract::{Path, RawQuery},
            routing::get,
            Json, Router,
        };

        let release = |tag: &str, prerelease: bool, published_at: &str| {
            serde_json::json!({
                "tag_name": tag,
                "prerelease": prerelease,
                "draft": false,
                "assets": [{
                    "name": "temps-test-target.tar.gz",
                    "browser_download_url": format!("https://example.test/{tag}.tar.gz"),
                    "size": 1
                }],
                "html_url": format!("https://example.test/{tag}"),
                "published_at": published_at,
            })
        };
        let releases = serde_json::Value::Array(vec![
            release("v0.1.0-beta.67", true, "2026-12-01T10:00:00Z"),
            release(
                "v0.1.0-nightly.20261128.4e35ef2b2",
                true,
                "2026-11-28T03:40:00Z",
            ),
            release("v0.1.0-beta.65", true, "2026-11-20T10:00:00Z"),
        ]);
        let queries = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut router = Router::new().route(
            "/repo/releases",
            get(move || {
                let releases = releases.clone();
                async move { Json(releases) }
            }),
        );
        if let Some(status) = compare_status {
            let seen = queries.clone();
            router = router.route(
                "/repo/compare/{basehead}",
                get(move |Path(basehead): Path<String>, RawQuery(query): RawQuery| {
                    let seen = seen.clone();
                    async move {
                        seen.lock()
                            .unwrap()
                            .push(format!("{basehead}?{}", query.unwrap_or_default()));
                        Json(serde_json::json!({ "status": status, "ahead_by": 0, "behind_by": 0 }))
                    }
                }),
            );
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener should bind");
        let address = listener
            .local_addr()
            .expect("listener should have an address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test release server should run");
        });
        (format!("http://{address}/repo/releases"), server, queries)
    }

    /// A client of the test's own: tests run in parallel, and the process's
    /// client remembers only one pair.
    fn ancestry_client() -> release_order::AncestryClient {
        release_order::AncestryClient::new(release_order::COMPARE_TIMEOUT)
    }

    #[tokio::test]
    async fn channel_check_orders_a_nightly_against_a_beta_by_ancestry() {
        // GitHub says the beta is behind the running nightly although it was
        // published later: ancestry wins, nothing is offered.
        let (releases_api, server, queries) = serve_nightly_and_beta(Some("behind")).await;
        let check = check_release_channel_from(
            UpgradeChannel::Beta,
            "v0.1.0-nightly.20261128.4e35ef2b2",
            &releases_api,
            "test-target",
            &ancestry_client(),
            true,
        )
        .await
        .expect("channel check should succeed");
        server.abort();

        assert_eq!(check.release.tag_name, "v0.1.0-beta.67");
        assert_eq!(check.verdict, UpdateVerdict::AheadOfChannel);
        let queries = queries.lock().unwrap().clone();
        assert_eq!(
            queries,
            vec![format!(
                "v0.1.0-nightly.20261128.4e35ef2b2...v0.1.0-beta.67?{}",
                release_order::COMPARE_EMPTY_PAGE
            )]
        );
    }

    #[tokio::test]
    async fn channel_check_falls_back_to_publish_times_without_ancestry() {
        // No compare endpoint (a 404, as when GitHub refuses the call): the
        // publish times in the release list order the pair.
        let (releases_api, server, _) = serve_nightly_and_beta(None).await;
        let check = check_release_channel_from(
            UpgradeChannel::Beta,
            "v0.1.0-nightly.20261128.4e35ef2b2",
            &releases_api,
            "test-target",
            &ancestry_client(),
            true,
        )
        .await
        .expect("channel check should succeed");
        server.abort();

        assert_eq!(check.release.tag_name, "v0.1.0-beta.67");
        assert_eq!(check.verdict, UpdateVerdict::Available);
    }

    #[tokio::test]
    async fn channel_check_within_one_line_makes_no_compare_call() {
        let (releases_api, server, queries) = serve_nightly_and_beta(Some("behind")).await;
        let check = check_release_channel_from(
            UpgradeChannel::Beta,
            "v0.1.0-beta.65",
            &releases_api,
            "test-target",
            &ancestry_client(),
            true,
        )
        .await
        .expect("channel check should succeed");
        server.abort();

        assert_eq!(check.verdict, UpdateVerdict::Available);
        assert!(queries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn channel_check_asks_for_ancestry_once_per_pair() {
        let (releases_api, server, queries) = serve_nightly_and_beta(Some("ahead")).await;
        let client = ancestry_client();
        for _ in 0..3 {
            let check = check_release_channel_from(
                UpgradeChannel::Beta,
                "v0.1.0-nightly.20261128.4e35ef2b2",
                &releases_api,
                "test-target",
                &client,
                true,
            )
            .await
            .expect("channel check should succeed");
            assert_eq!(check.verdict, UpdateVerdict::Available);
        }
        server.abort();
        assert_eq!(queries.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn channel_check_does_not_order_a_build_between_tags_across_lines() {
        // Built from commits after the nightly it names: the beta is ahead of
        // that nightly, not necessarily of the running commit.
        let (releases_api, server, queries) = serve_nightly_and_beta(Some("ahead")).await;
        let check = check_release_channel_from(
            UpgradeChannel::Beta,
            "v0.1.0-nightly.20261128.4e35ef2b2",
            &releases_api,
            "test-target",
            &ancestry_client(),
            false,
        )
        .await
        .expect("channel check should succeed");
        assert_eq!(check.verdict, UpdateVerdict::Undetermined);
        assert!(queries.lock().unwrap().is_empty());

        // Within one line nothing changes.
        let same_line = check_release_channel_from(
            UpgradeChannel::Beta,
            "v0.1.0-beta.65",
            &releases_api,
            "test-target",
            &ancestry_client(),
            false,
        )
        .await
        .expect("channel check should succeed");
        server.abort();
        assert_eq!(same_line.verdict, UpdateVerdict::Available);
    }

    #[test]
    fn a_build_between_tags_is_not_a_tagged_build() {
        let built = "built 2026-12-03 10:00:00 UTC";
        assert!(is_tagged_build(&format!("v0.1.0 (6af2f4949) {built}")));
        assert!(is_tagged_build(&format!(
            "v0.1.0-nightly.20261203.df438c157 (df438c157) {built}"
        )));
        assert!(!is_tagged_build(&format!("v0.1.0-6af2f4949 {built}")));
        assert!(!is_tagged_build(&format!(
            "v0.1.0-nightly.20261203.df438c157-6af2f4949 {built}"
        )));
    }

    /// Answer every request with a raw HTTP response, then, when `hang` is
    /// set, keep the connection open without sending the rest of the body.
    async fn serve_raw(response: Vec<u8>, hang: bool) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener should bind");
        let address = listener
            .local_addr()
            .expect("listener should have an address");
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let response = response.clone();
                tokio::spawn(async move {
                    let mut request = [0_u8; 4096];
                    let _ = socket.read(&mut request).await;
                    let _ = socket.write_all(&response).await;
                    if hang {
                        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    }
                });
            }
        });
        (format!("http://{address}/repo/releases"), server)
    }

    #[tokio::test]
    async fn ancestry_is_refused_when_the_compare_response_is_unusable() {
        fn http(status: &str, body: &str) -> Vec<u8> {
            format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        }
        // Every body claims `behind`, so using one would be caught.
        let behind = r#"{"status":"behind"}"#;
        let oversized = format!(
            r#"{{"status":"behind","files":"{}"}}"#,
            "x".repeat(300 * 1024)
        );
        // Announces more body than it sends, then stalls.
        let stalled = format!("HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n{behind}");
        let cases = [
            (
                "rate limited (403)",
                http("403 Forbidden", behind),
                false,
                "403",
            ),
            (
                "rate limited (429)",
                http("429 Too Many Requests", behind),
                false,
                "429",
            ),
            ("not found", http("404 Not Found", behind), false, "404"),
            (
                "server error",
                http("502 Bad Gateway", behind),
                false,
                "502",
            ),
            (
                "oversized",
                http("200 OK", &oversized),
                false,
                "larger than",
            ),
            (
                "not JSON",
                http("200 OK", "<html>rate limited</html>"),
                false,
                "Failed to parse",
            ),
            (
                "JSON without a status",
                http("200 OK", r#"{"commits":[]}"#),
                false,
                "Failed to parse",
            ),
            (
                "unknown status",
                http("200 OK", r#"{"status":"sideways"}"#),
                false,
                "Unknown compare status",
            ),
            ("no response", Vec::new(), true, "timed out"),
            ("stalled body", stalled.into_bytes(), true, "timed out"),
            ("closed connection", Vec::new(), false, "Failed to compare"),
        ];
        for (case, response, hang, expected) in cases {
            // Short only where the case is the timeout itself.
            let timeout = if hang {
                std::time::Duration::from_millis(200)
            } else {
                std::time::Duration::from_secs(10)
            };
            let (compare_api, server) = serve_raw(response, hang).await;
            let error = release_order::AncestryClient::new(timeout)
                .fetch(
                    &compare_api,
                    "v0.1.0-nightly.20261128.4e35ef2b2",
                    "v0.1.0-beta.67",
                )
                .await
                .expect_err(case)
                .to_string();
            server.abort();
            assert!(error.contains(expected), "{case}: {error}");
        }
    }

    #[tokio::test]
    async fn fetch_stable_with_only_betas_published_reports_empty_channel() {
        use axum::{routing::get, Json, Router};

        /// The fields of GitHub's release JSON that [`GitHubRelease`] reads,
        /// typed so the fixture cannot drift from them silently.
        #[derive(serde::Serialize)]
        struct ReleaseFixture {
            tag_name: &'static str,
            prerelease: bool,
            draft: bool,
            assets: Vec<AssetFixture>,
            html_url: &'static str,
        }

        #[derive(serde::Serialize)]
        struct AssetFixture {
            name: &'static str,
            browser_download_url: &'static str,
            size: u64,
        }

        async fn releases() -> Json<Vec<ReleaseFixture>> {
            Json(vec![ReleaseFixture {
                tag_name: "v0.1.0-beta.3",
                prerelease: true,
                draft: false,
                assets: vec![AssetFixture {
                    name: "temps-test-target.tar.gz",
                    browser_download_url: "https://example.test/beta.tar.gz",
                    size: 1,
                }],
                html_url: "https://example.test/beta",
            }])
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener should bind");
        let address = listener
            .local_addr()
            .expect("listener should have an address");
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/releases", get(releases)))
                .await
                .expect("test release server should run");
        });

        let error = fetch_latest_release_in_channel_from(
            UpgradeChannel::Stable,
            &format!("http://{address}/releases"),
            "test-target",
        )
        .await
        .expect_err("stable has no release");
        let beta = fetch_latest_release_in_channel_from(
            UpgradeChannel::Beta,
            &format!("http://{address}/releases"),
            "test-target",
        )
        .await
        .expect("beta release should be found");

        server.abort();
        assert!(
            error.to_string().contains("temps upgrade --channel beta"),
            "{error}"
        );
        assert_eq!(beta.tag_name, "v0.1.0-beta.3");
    }

    #[test]
    fn resolved_channel_follows_installed_version_without_flags() {
        // CLI-only design: with no flags set no env var or settings row is
        // consulted; the running binary's tag decides.
        let cmd = UpgradeCommand {
            channel: None,
            version: None,
            path: None,
            yes: false,
            allow_unsigned: false,
            check: false,
            split: false,
            restart: false,
            no_restart: false,
            stable: false,
            tier: None,
            license_path: None,
            ee_api: None,
            data_dir: None,
            database_url: None,
            installed_version: None,
        };
        assert_eq!(
            cmd.resolved_channel("v1.2.0-beta.4").channel,
            UpgradeChannel::Beta
        );
        assert_eq!(
            cmd.resolved_channel("v1.2.0").channel,
            UpgradeChannel::Stable
        );
    }

    #[test]
    fn resolved_channel_legacy_stable_flag_selects_stable() {
        // The legacy `--stable` flag is accepted for backward compat with
        // existing CI scripts and still means stable, even on a beta binary.
        let cmd = UpgradeCommand {
            channel: None,
            version: None,
            path: None,
            yes: false,
            allow_unsigned: false,
            check: false,
            split: false,
            restart: false,
            no_restart: false,
            stable: true,
            tier: None,
            license_path: None,
            ee_api: None,
            data_dir: None,
            database_url: None,
            installed_version: None,
        };
        assert_eq!(
            cmd.resolved_channel("v1.2.0-beta.4").channel,
            UpgradeChannel::Stable
        );
    }

    #[test]
    fn resolved_channel_explicit_flag_wins_over_legacy() {
        // If a user passes both `--channel beta` and the legacy
        // `--stable`, the explicit channel flag wins. Documented
        // precedence: --channel > --stable > default.
        let cmd = UpgradeCommand {
            channel: Some(UpgradeChannel::Beta),
            version: None,
            path: None,
            yes: false,
            allow_unsigned: false,
            check: false,
            split: false,
            restart: false,
            no_restart: false,
            stable: true,
            tier: None,
            license_path: None,
            ee_api: None,
            data_dir: None,
            database_url: None,
            installed_version: None,
        };
        assert_eq!(cmd.resolved_channel("v1.2.0").channel, UpgradeChannel::Beta);
    }

    #[test]
    fn resolved_channel_explicit_beta_selects_beta() {
        // Sanity: --channel beta does what it says.
        let cmd = UpgradeCommand {
            channel: Some(UpgradeChannel::Beta),
            version: None,
            path: None,
            yes: false,
            allow_unsigned: false,
            check: false,
            split: false,
            restart: false,
            no_restart: false,
            stable: false,
            tier: None,
            license_path: None,
            ee_api: None,
            data_dir: None,
            database_url: None,
            installed_version: None,
        };
        assert_eq!(cmd.resolved_channel("v1.2.0").channel, UpgradeChannel::Beta);
    }

    // ── EE tier + license logic ──────────────────────────────────────────

    #[test]
    fn lock_capacity_warning_only_when_the_lock_table_is_too_small() {
        let capacity = |max_locks: i64, chunks: i64| temps_schema::LockCapacity {
            max_locks_per_transaction: max_locks,
            max_connections: 100,
            max_prepared_transactions: 0,
            timescaledb: true,
            hypertables: vec![temps_schema::lock_capacity::HypertableChunks {
                hypertable: "events".to_string(),
                chunks,
            }],
        };
        assert_eq!(lock_capacity_warning_for(&capacity(64, 200)), None);
        let warning = lock_capacity_warning_for(&capacity(64, 2_000))
            .expect("2 000 chunks need more than the default lock table");
        assert!(warning.contains("at least 256"), "{warning}");
        assert!(warning.contains("restart PostgreSQL"), "{warning}");
        assert!(warning.contains("before upgrading"), "{warning}");
    }

    fn cmd_with_tier(tier: Option<UpgradeTier>) -> UpgradeCommand {
        UpgradeCommand {
            channel: None,
            version: None,
            path: None,
            yes: false,
            allow_unsigned: false,
            check: false,
            split: false,
            restart: false,
            no_restart: false,
            stable: false,
            tier,
            license_path: None,
            ee_api: None,
            data_dir: None,
            database_url: None,
            installed_version: None,
        }
    }

    #[test]
    fn resolved_tier_defaults_to_oss() {
        // No --tier means OSS: existing scripts keep working unchanged.
        assert_eq!(cmd_with_tier(None).resolved_tier(), UpgradeTier::Oss);
    }

    #[test]
    fn resolved_tier_ee_when_flagged() {
        assert_eq!(
            cmd_with_tier(Some(UpgradeTier::Ee)).resolved_tier(),
            UpgradeTier::Ee
        );
    }

    #[tokio::test]
    async fn an_older_release_is_downloaded_only_if_it_is_named() {
        let app = axum::Router::new().fallback(|| async {
            axum::Json(serde_json::json!({"releases": [{"tag": "v0.1.0-beta.9"}]}))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });

        let mut cmd = cmd_with_tier(None);
        cmd.installed_version = Some("0.1.0-beta.10".to_string());
        let error = cmd.version_to_download(&api).await.unwrap_err();
        assert!(error.to_string().contains("Nothing was changed"), "{error}");

        cmd.version = Some("0.1.0-beta.9".to_string());
        let named = cmd.version_to_download(&api).await.unwrap();
        assert_eq!(named, "v0.1.0-beta.9");

        cmd.version = Some("v0.1.0-beta.9/../../other".to_string());
        assert!(cmd.version_to_download(&api).await.is_err());
    }

    #[test]
    fn ee_api_base_defaults_and_trims() {
        let mut cmd = cmd_with_tier(Some(UpgradeTier::Ee));
        assert_eq!(cmd.ee_api_base(), "https://temps.sh");
        cmd.ee_api = Some("http://localhost:4432/".to_string());
        assert_eq!(cmd.ee_api_base(), "http://localhost:4432");
    }

    #[test]
    fn decode_base64url_roundtrip() {
        // base64url of {"tier":"premium"} (no padding)
        let json = b"{\"tier\":\"premium\"}";
        // Build the encoding the same way a JWT would (URL_SAFE_NO_PAD).
        // Hand-encode via a known-good value instead of importing base64:
        // we just assert our decoder produces the original bytes from a
        // string we encode with the standard alphabet mapping.
        let encoded = encode_base64url_for_test(json);
        assert_eq!(decode_base64url(&encoded).unwrap(), json);
    }

    #[test]
    fn parse_license_summary_accepts_valid_premium() {
        let jwt = make_test_jwt(r#"{"tier":"premium","exp":9999999999}"#);
        let s = parse_license_summary_at(&jwt, 1_000_000_000).unwrap();
        assert_eq!(s.tier, "premium");
        assert_eq!(s.exp, Some(9999999999));
    }

    #[test]
    fn parse_license_summary_rejects_expired() {
        let jwt = make_test_jwt(r#"{"tier":"premium","exp":100}"#);
        let err = parse_license_summary_at(&jwt, 1_000_000_000).unwrap_err();
        assert!(err.to_string().contains("expired"), "got: {err}");
    }

    #[test]
    fn parse_license_summary_rejects_community_tier() {
        let jwt = make_test_jwt(r#"{"tier":"community","exp":9999999999}"#);
        let err = parse_license_summary_at(&jwt, 1_000_000_000).unwrap_err();
        assert!(
            err.to_string().contains("cannot run the EE binary"),
            "got: {err}"
        );
    }

    #[test]
    fn parse_license_summary_rejects_malformed() {
        let err = parse_license_summary_at("not.a.jwt.extra", 0).unwrap_err();
        assert!(err.to_string().contains("3 segments"), "got: {err}");
    }

    // Test-only base64url encoder (no padding) so we can build JWTs to feed
    // the decoder + parser without adding the base64 crate as a dep.
    fn encode_base64url_for_test(input: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        let mut acc: u32 = 0;
        let mut bits = 0u8;
        for &b in input {
            acc = (acc << 8) | b as u32;
            bits += 8;
            while bits >= 6 {
                bits -= 6;
                out.push(ALPHABET[((acc >> bits) & 0x3f) as usize] as char);
            }
        }
        if bits > 0 {
            out.push(ALPHABET[((acc << (6 - bits)) & 0x3f) as usize] as char);
        }
        out
    }

    fn make_test_jwt(claims_json: &str) -> String {
        let header = encode_base64url_for_test(br#"{"alg":"EdDSA","typ":"JWT"}"#);
        let payload = encode_base64url_for_test(claims_json.as_bytes());
        // Signature segment is arbitrary — parse_license_summary never
        // verifies it (the EE binary does).
        format!("{header}.{payload}.{}", encode_base64url_for_test(b"sig"))
    }
}

#[cfg(test)]
mod security_release_tests;
