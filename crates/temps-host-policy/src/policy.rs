// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The loaded policy: the capability catalog, the Compose pins, and the
//! checks made against them.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use temps_entities::compose_security::{ComposeSecurityCheck, ComposeSecurityPolicy};

use crate::error::{HostPolicyDenied, PinnedComposeException};

/// What an operator does to change a host's policy. Shown wherever a feature
/// is refused, because the person reading it cannot change it from the console.
pub const HOST_POLICY_CHANGE_INSTRUCTIONS: &str =
    "Edit the host policy file on the machine and restart Temps to change it.";

/// The entry in `deny.compose_exceptions` that pins every Compose check,
/// including checks a later release adds.
pub const ALL_COMPOSE_CHECKS: &str = "all";

/// A capability a host can refuse outright (ADR-135, version 1 catalog).
///
/// Each has one execution site. Adding one is a new variant here, its two
/// checks (handler and execution site) and nothing else: the file format does
/// not change. A capability whose checks are not in this binary yet is in the
/// catalog and not [enforced](Self::is_enforced): a file that denies it
/// refuses to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HostCapability {
    /// Creating or running sandboxes on this host.
    Sandboxes,
    /// Opening an exec session or terminal in a workload.
    ContainerExec,
    /// Discovering, spawning, installing or upgrading external plugins.
    ExternalPlugins,
    /// Adding a server by logging in to it over SSH.
    NodeSshEnrollment,
    /// Replacing the binary from the console.
    SelfUpdate,
    /// Publishing a claimed TCP or UDP port of a container on this host's
    /// own address, outside the proxy (ADR-143).
    PublicPorts,
}

impl HostCapability {
    /// Every capability, in the order the catalog lists them.
    pub const ALL: [Self; 6] = [
        Self::Sandboxes,
        Self::ContainerExec,
        Self::ExternalPlugins,
        Self::NodeSshEnrollment,
        Self::SelfUpdate,
        Self::PublicPorts,
    ];

    /// The name used in the policy file, the API and the heartbeat.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sandboxes => "sandboxes",
            Self::ContainerExec => "container_exec",
            Self::ExternalPlugins => "external_plugins",
            Self::NodeSshEnrollment => "node_ssh_enrollment",
            Self::SelfUpdate => "self_update",
            Self::PublicPorts => "public_ports",
        }
    }

    /// The capability a file entry names, or `None` for a name this binary
    /// does not know.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|capability| capability.as_str() == name)
    }

    /// A short label for a list of capabilities.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Sandboxes => "Sandboxes",
            Self::ContainerExec => "Container exec and terminal",
            Self::ExternalPlugins => "External plugins",
            Self::NodeSshEnrollment => "Adding a server over SSH",
            Self::SelfUpdate => "Updating Temps from the console",
            Self::PublicPorts => "Public TCP and UDP ports",
        }
    }

    /// What a host that denies this capability refuses to do.
    pub const fn refuses(self) -> &'static str {
        match self {
            Self::Sandboxes => "creating or running sandboxes on this host",
            Self::ContainerExec => "opening an exec session or terminal in a workload",
            Self::ExternalPlugins => {
                "discovering, starting, installing or upgrading external plugins"
            }
            Self::NodeSshEnrollment => "adding a server by logging in to it over SSH",
            Self::SelfUpdate => "replacing the Temps binary from the console",
            Self::PublicPorts => "publishing a container's TCP or UDP port on this host",
        }
    }

    /// Whether this binary checks the capability at its handler and at its
    /// execution site.
    ///
    /// The loader refuses a file that denies a capability for which this is
    /// `false`: accepting the line and then not enforcing it would tell the
    /// operator a door is shut while it stays open. The change that adds a
    /// capability's two checks, with their tests, is the one that returns
    /// `true` for it here.
    pub const fn is_enforced(self) -> bool {
        match self {
            Self::SelfUpdate
            | Self::NodeSshEnrollment
            | Self::ContainerExec
            | Self::PublicPorts => true,
            Self::Sandboxes | Self::ExternalPlugins => false,
        }
    }

    fn known_names() -> String {
        Self::ALL
            .iter()
            .map(|capability| capability.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub(crate) fn known_names_for_error() -> String {
        Self::known_names()
    }

    pub(crate) fn enforced_names_for_error() -> String {
        Self::ALL
            .iter()
            .filter(|capability| capability.is_enforced())
            .map(|capability| capability.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl std::fmt::Display for HostCapability {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The Compose security checks a host never lets a project disable.
///
/// The catalog has a check per Compose field, and several fields can say the
/// same thing: a bind mount can also be written as a named volume with
/// `type: none`. A pin therefore holds every check that would let a project
/// write what it refuses another way ([`also_pinned`]). It does not hold
/// checks that merely grant as much power: a host that pins `privileged`
/// alone still lets a project have the Docker socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposePins {
    /// Every check, including ones a later release adds (`"all"`).
    All,
    /// The checks the file lists. Empty pins nothing.
    Checks(BTreeSet<ComposeSecurityCheck>),
}

/// The checks that must hold for a pin on `check` to mean what it says: each
/// guards another way to write the same thing.
const fn also_pinned(check: ComposeSecurityCheck) -> &'static [ComposeSecurityCheck] {
    use ComposeSecurityCheck as Check;
    match check {
        // A privileged build step, and a provider, which is a program Compose
        // runs on the machine itself.
        Check::Privileged => &[
            Check::BuildPrivileged,
            Check::BuildEntitlements,
            Check::Provider,
        ],
        // The `security.insecure` entitlement is what a privileged build uses.
        Check::BuildPrivileged => &[Check::BuildEntitlements],
        Check::BuildEntitlements => &[Check::BuildPrivileged],
        // A privileged container has every capability and every device, and
        // no seccomp or AppArmor profile.
        Check::Capabilities | Check::SecurityOptions => &[Check::Privileged],
        Check::DropCapabilities => &[Check::Capabilities],
        // `type: ext4` with a `device` mounts a disk of the machine.
        Check::Devices => &[
            Check::Privileged,
            Check::DeviceRules,
            Check::Gpu,
            Check::VolumeOptions,
        ],
        // A GPU is a device, and a vendor's runtime adds it without either.
        Check::Gpu => &[Check::Devices, Check::Runtime],
        Check::DeviceRules => &[Check::Devices],
        // The socket behind a volume the check cannot see into, or inherited
        // from a container that has it.
        Check::DockerSocket => &[
            Check::VolumesFrom,
            Check::VolumeDrivers,
            Check::VolumeOptions,
        ],
        // Every field that takes a path of the machine. A config or a secret
        // with a `file` is a bind mount too.
        Check::BindMounts | Check::VolumeHostPaths | Check::ConfigPaths | Check::SecretPaths => &[
            Check::BindMounts,
            Check::VolumeHostPaths,
            Check::VolumeDrivers,
            Check::VolumeOptions,
            Check::VolumesFrom,
            Check::ConfigPaths,
            Check::SecretPaths,
            Check::EnvFiles,
            Check::LabelFiles,
            Check::BuildContext,
            Check::Dockerfile,
            Check::BuildAdditionalContexts,
            Check::BuildCacheFrom,
            Check::BuildCacheTo,
        ],
        // An additional context is a context, local or remote.
        Check::BuildContext | Check::RemoteBuild => &[Check::BuildAdditionalContexts],
        // The namespace of a container that is itself in the host's.
        Check::HostNetwork => &[
            Check::ContainerNamespace,
            Check::BuildNetwork,
            Check::BuildEntitlements,
        ],
        Check::HostPid | Check::HostIpc | Check::HostUts | Check::HostCgroup => {
            &[Check::ContainerNamespace]
        }
        // Every port of a container on the host's network is published.
        Check::PublishedPorts => &[Check::HostNetwork],
        // `security_opt: [no-new-privileges:false]`.
        Check::NoNewPrivileges => &[Check::SecurityOptions],
        // A network that exists already: declared as external, by its
        // daemon-wide `name`, as a `network_mode`, for a build, or through a
        // container that is on it.
        Check::ExternalNetworks | Check::NetworkNames | Check::NetworkMode => &[
            Check::ExternalNetworks,
            Check::NetworkNames,
            Check::NetworkMode,
            Check::ContainerNamespace,
            Check::BuildNetwork,
        ],
        // A container outside the project is reached over its network.
        Check::ExternalLinks => &[Check::ExternalNetworks],
        // A volume that exists already: declared as external, by its
        // daemon-wide `name`, or through a container that mounts it.
        Check::ExternalVolumes | Check::VolumeNames => &[
            Check::ExternalVolumes,
            Check::VolumeNames,
            Check::VolumesFrom,
        ],
        // A filesystem type the check does not know, or a driver for one.
        Check::VolumeNetworkFilesystems => &[Check::VolumeDrivers, Check::VolumeOptions],
        // `type: tmpfs` among a volume's options.
        Check::Tmpfs => &[Check::VolumeOptions],
        // Both give the built image a name of the whole machine.
        Check::BuildTags => &[Check::BuildImage],
        Check::BuildImage => &[Check::BuildTags],
        // Only one field writes what these refuse. Listed one by one, so a
        // check added to the catalog has to be placed here.
        Check::Extends
        | Check::Include
        | Check::Interpolation
        | Check::InlineServices
        | Check::InlineSections
        | Check::InlineFields
        | Check::Sysctls
        | Check::Groups
        | Check::CgroupParent
        | Check::Runtime
        | Check::LifecycleHooks
        | Check::Provider
        | Check::ContainerName
        | Check::Init
        | Check::HostUser
        | Check::ContainerNamespace
        | Check::NetworkDrivers
        | Check::NetworkOptions
        | Check::NetworkIpam
        | Check::VolumeDrivers
        | Check::VolumeOptions
        | Check::VolumesFrom
        | Check::ExternalConfigs
        | Check::ExternalSecrets
        | Check::EnvFiles
        | Check::LabelFiles
        | Check::StorageOptions
        | Check::OomKiller
        | Check::ServiceShm
        | Check::AggregateShm
        | Check::Ulimits
        | Check::Pids
        | Check::Memory
        | Check::Logging
        | Check::Blkio
        | Check::Swap
        | Check::Replicas
        | Check::Dockerfile
        | Check::BuildNetwork
        | Check::BuildSsh
        | Check::BuildShm
        | Check::BuildUlimits
        | Check::BuildAdditionalContexts
        | Check::BuildCacheFrom
        | Check::BuildCacheTo
        | Check::ImageReferences
        | Check::PullPolicy => &[],
    }
}

/// What a pin refuses by looking at a value, where holding the whole check
/// would refuse far more: the pin, and the exceptions through which such a
/// value reaches the machine. Only a process that reads the value can apply
/// these ([`HostPolicy::exceptions_to_withhold_unread`]).
const REFUSED_BY_VALUE: [(ComposeSecurityCheck, &[ComposeSecurityCheck]); 2] = [
    // A lifecycle hook with `privileged: true`.
    (
        ComposeSecurityCheck::Privileged,
        &[ComposeSecurityCheck::LifecycleHooks],
    ),
    // The daemon's own network called `host`, by key or by `name`.
    (
        ComposeSecurityCheck::HostNetwork,
        &[
            ComposeSecurityCheck::ExternalNetworks,
            ComposeSecurityCheck::NetworkNames,
        ],
    ),
];

impl Default for ComposePins {
    fn default() -> Self {
        Self::Checks(BTreeSet::new())
    }
}

impl ComposePins {
    /// Whether an exception for `check` is refused on this host.
    pub fn pins(&self, check: ComposeSecurityCheck) -> bool {
        match self {
            Self::All => true,
            Self::Checks(_) => self.held().contains(&check),
        }
    }

    /// The listed checks and all they hold with them. Empty for
    /// [`Self::All`], which needs no list.
    fn held(&self) -> BTreeSet<ComposeSecurityCheck> {
        let Self::Checks(listed) = self else {
            return BTreeSet::new();
        };
        let mut held = BTreeSet::new();
        let mut pending: Vec<_> = listed.iter().copied().collect();
        while let Some(check) = pending.pop() {
            if held.insert(check) {
                pending.extend(also_pinned(check));
            }
        }
        held
    }

    /// Whether nothing is pinned.
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Checks(checks) if checks.is_empty())
    }

    /// The checks in effect, by the names the file uses: `["all"]`, or the
    /// listed checks and those they hold with them, sorted.
    pub fn names(&self) -> Vec<String> {
        match self {
            Self::All => vec![ALL_COMPOSE_CHECKS.to_string()],
            Self::Checks(_) => self
                .held()
                .iter()
                .map(|check| check.as_str().to_string())
                .collect(),
        }
    }

    /// Both hosts' pins together: what a workload that crosses both is held to.
    pub fn union(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::All, _) | (_, Self::All) => Self::All,
            (Self::Checks(left), Self::Checks(right)) => {
                Self::Checks(left.union(right).copied().collect())
            }
        }
    }
}

/// Where a policy came from, for the startup log and `temps host-policy check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPolicySource {
    /// Loaded from this file.
    File(PathBuf),
    /// No `--host-policy` was given and the default path does not exist: no
    /// restrictions, the behaviour of every install without the file.
    DefaultAbsent(PathBuf),
    /// Built in code, for a process that reads no file (tests, embedders).
    Unrestricted,
}

/// One machine's policy: the capabilities it denies and the Compose checks it
/// pins. Immutable for the life of the process, so it needs no lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPolicy {
    source: HostPolicySource,
    denied: BTreeSet<HostCapability>,
    compose_pins: ComposePins,
}

impl Default for HostPolicy {
    fn default() -> Self {
        Self::unrestricted()
    }
}

impl HostPolicy {
    /// A policy that denies nothing: what a host without the file runs with.
    pub fn unrestricted() -> Self {
        Self {
            source: HostPolicySource::Unrestricted,
            denied: BTreeSet::new(),
            compose_pins: ComposePins::default(),
        }
    }

    /// A policy with the given denials, not read from a file.
    pub fn from_denials(
        capabilities: impl IntoIterator<Item = HostCapability>,
        compose_pins: ComposePins,
    ) -> Self {
        Self {
            source: HostPolicySource::Unrestricted,
            denied: capabilities.into_iter().collect(),
            compose_pins,
        }
    }

    pub(crate) fn from_file(
        path: &Path,
        denied: BTreeSet<HostCapability>,
        compose_pins: ComposePins,
    ) -> Self {
        Self {
            source: HostPolicySource::File(path.to_path_buf()),
            denied,
            compose_pins,
        }
    }

    pub(crate) fn default_absent(path: &Path) -> Self {
        Self {
            source: HostPolicySource::DefaultAbsent(path.to_path_buf()),
            ..Self::unrestricted()
        }
    }

    /// Where the policy came from.
    pub fn source(&self) -> &HostPolicySource {
        &self.source
    }

    /// Whether this host denies `capability`.
    ///
    /// A host that pins the `published_ports` Compose check denies
    /// [`HostCapability::PublicPorts`] too: its file already says that no
    /// project opens a port on it, and was written before claims existed.
    pub fn denies(&self, capability: HostCapability) -> bool {
        self.denied.contains(&capability)
            || (capability == HostCapability::PublicPorts
                && self.compose_pins.pins(ComposeSecurityCheck::PublishedPorts))
    }

    /// The denied capabilities, in catalog order.
    pub fn denied_capabilities(&self) -> impl Iterator<Item = HostCapability> + '_ {
        HostCapability::ALL
            .into_iter()
            .filter(|capability| self.denies(*capability))
    }

    /// The Compose checks this host pins.
    pub fn compose_pins(&self) -> &ComposePins {
        &self.compose_pins
    }

    /// Whether this host denies nothing and pins nothing.
    pub fn is_unrestricted(&self) -> bool {
        self.denied.is_empty() && self.compose_pins.is_empty()
    }

    /// The check a handler and an execution site both make before acting.
    ///
    /// `node` names this machine in the refusal: [`temps_core::docker_socket_grant::CONTROL_PLANE_NODE_NAME`]
    /// on the control plane, the node's name on a worker.
    pub fn ensure_allowed(
        &self,
        capability: HostCapability,
        node: &str,
    ) -> Result<(), HostPolicyDenied> {
        if self.denies(capability) {
            return Err(HostPolicyDenied {
                capability,
                node: node.to_string(),
            });
        }
        Ok(())
    }

    /// A project's Compose security policy as this host applies it: its
    /// exceptions minus every check this host pins.
    ///
    /// Computed by the process that runs the stack, so a caller that hands
    /// over a longer exception list (a control plane to a worker, a stored row
    /// to the control plane) cannot make this host honour it.
    pub fn effective_compose_policy(
        &self,
        project: &ComposeSecurityPolicy,
    ) -> ComposeSecurityPolicy {
        ComposeSecurityPolicy {
            disabled_checks: project
                .disabled_checks
                .iter()
                .copied()
                .filter(|check| !self.compose_pins.pins(*check))
                .collect(),
        }
    }

    /// The exceptions in `project` that this host refuses to apply, sorted.
    pub fn pinned_exceptions(&self, project: &ComposeSecurityPolicy) -> Vec<ComposeSecurityCheck> {
        project
            .disabled_checks
            .iter()
            .copied()
            .filter(|check| self.compose_pins.pins(*check))
            .collect()
    }

    /// The exceptions in `project` that this host must not pass on for a stack
    /// whose files it has not read in full, sorted.
    ///
    /// A few things a pin refuses are values, not whole checks. This host
    /// refuses them where it reads them, but the policy it hands to another
    /// machine lists checks only, so that machine cannot tell the pin was
    /// there. Without these exceptions it refuses the value on its own.
    ///
    /// An exception this host pins outright is not named: it is already gone
    /// from [`Self::effective_compose_policy`], read or not.
    pub fn exceptions_to_withhold_unread(
        &self,
        project: &ComposeSecurityPolicy,
    ) -> Vec<ComposeSecurityCheck> {
        let withheld: BTreeSet<_> = REFUSED_BY_VALUE
            .iter()
            .filter(|(pin, _)| self.compose_pins.pins(*pin))
            .flat_map(|(_, exceptions)| exceptions.iter().copied())
            .filter(|check| {
                project.disabled_checks.contains(check) && !self.compose_pins.pins(*check)
            })
            .collect();
        withheld.into_iter().collect()
    }

    /// Refuse to store a policy that adds an exception this host pins.
    ///
    /// One already in `stored` may stay: it applies nowhere while the pin
    /// lasts ([`Self::effective_compose_policy`]), and refusing it would make
    /// every unrelated save delete a project's setting because of a file on
    /// one machine.
    pub fn ensure_exceptions_storable(
        &self,
        requested: &ComposeSecurityPolicy,
        stored: &ComposeSecurityPolicy,
        node: &str,
    ) -> Result<(), PinnedComposeException> {
        let mut checks = self.pinned_exceptions(requested);
        checks.retain(|check| !stored.disabled_checks.contains(check));
        if checks.is_empty() {
            return Ok(());
        }
        Err(PinnedComposeException {
            checks,
            node: node.to_string(),
        })
    }

    /// The one startup line that says what this process will refuse. Logged
    /// on every start, with or without a file: "denies nothing" is the answer
    /// an operator debugging an unexpected permission needs just as much.
    pub fn log_startup(&self, process: &str) {
        let source = self.describe_source();
        if self.is_unrestricted() {
            tracing::info!(
                process,
                source = %source,
                "Host policy: this host denies nothing"
            );
            return;
        }
        tracing::info!(
            process,
            source = %source,
            denied_capabilities = %self
                .denied_capabilities()
                .map(|capability| capability.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            pinned_compose_checks = %self.compose_pins.names().join(", "),
            "Host policy: this host refuses the listed capabilities and Compose exceptions; \
             nothing reachable over the API can change that"
        );
    }

    fn describe_source(&self) -> String {
        match &self.source {
            HostPolicySource::File(path) => path.display().to_string(),
            HostPolicySource::DefaultAbsent(path) => {
                format!("no file at {}", path.display())
            }
            HostPolicySource::Unrestricted => "none".to_string(),
        }
    }

    /// The effective policy as text, for `temps host-policy check`.
    pub fn render(&self) -> String {
        let mut out = String::new();
        match &self.source {
            HostPolicySource::File(path) => {
                out.push_str(&format!("Host policy file: {}\n", path.display()));
            }
            HostPolicySource::DefaultAbsent(path) => {
                out.push_str(&format!(
                    "No host policy file at {}: this host denies nothing.\n",
                    path.display()
                ));
                return out;
            }
            HostPolicySource::Unrestricted => out.push_str("Host policy: none\n"),
        }
        out.push_str("\nDenied capabilities:\n");
        if self.denied_capabilities().next().is_none() {
            out.push_str("  (none)\n");
        }
        for capability in self.denied_capabilities() {
            out.push_str(&format!(
                "  {:<20} refuses {}\n",
                capability.as_str(),
                capability.refuses()
            ));
        }
        out.push_str("\nCompose checks that can never be disabled for a project here:\n");
        match &self.compose_pins {
            ComposePins::All => out.push_str("  all checks\n"),
            ComposePins::Checks(checks) if checks.is_empty() => out.push_str("  (none)\n"),
            ComposePins::Checks(listed) => {
                for check in self.compose_pins.held() {
                    let why = if listed.contains(&check) {
                        ""
                    } else {
                        "  (another way to write a check the file lists)"
                    };
                    out.push_str(&format!("  {}{why}\n", check.as_str()));
                }
            }
        }
        out
    }
}

/// This machine's policy together with the name it refuses under.
///
/// What a handler or a service holds: one clone per component, built once at
/// startup from the loaded [`HostPolicy`]. On the control plane the name is
/// `control-plane`; on a worker it is the node's name.
#[derive(Debug, Clone)]
pub struct LocalHostPolicy {
    policy: std::sync::Arc<HostPolicy>,
    node: String,
}

impl LocalHostPolicy {
    /// The policy of the worker node called `node`.
    pub fn new(policy: std::sync::Arc<HostPolicy>, node: impl Into<String>) -> Self {
        Self {
            policy,
            node: node.into(),
        }
    }

    /// The control plane's own policy.
    pub fn control_plane(policy: std::sync::Arc<HostPolicy>) -> Self {
        Self::new(
            policy,
            temps_core::docker_socket_grant::CONTROL_PLANE_NODE_NAME,
        )
    }

    /// A machine that denies nothing, for a process that loads no file.
    pub fn unrestricted() -> Self {
        Self::control_plane(std::sync::Arc::new(HostPolicy::unrestricted()))
    }

    /// The loaded policy.
    pub fn policy(&self) -> &std::sync::Arc<HostPolicy> {
        &self.policy
    }

    /// This machine's name in a refusal.
    pub fn node(&self) -> &str {
        &self.node
    }

    /// Whether this machine denies `capability`.
    pub fn denies(&self, capability: HostCapability) -> bool {
        self.policy.denies(capability)
    }

    /// Refuse `capability` when this machine's file denies it.
    pub fn ensure_allowed(&self, capability: HostCapability) -> Result<(), HostPolicyDenied> {
        self.policy.ensure_allowed(capability, &self.node)
    }

    /// Refuse to store a Compose policy that adds to `stored` an exception
    /// this machine pins.
    pub fn ensure_exceptions_storable(
        &self,
        requested: &ComposeSecurityPolicy,
        stored: &ComposeSecurityPolicy,
    ) -> Result<(), PinnedComposeException> {
        self.policy
            .ensure_exceptions_storable(requested, stored, &self.node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(checks: &[ComposeSecurityCheck]) -> ComposeSecurityPolicy {
        ComposeSecurityPolicy {
            disabled_checks: checks.iter().copied().collect(),
        }
    }

    #[test]
    fn every_capability_round_trips_through_its_name() {
        for capability in HostCapability::ALL {
            assert_eq!(
                HostCapability::from_name(capability.as_str()),
                Some(capability)
            );
        }
        assert_eq!(HostCapability::from_name("sandbox"), None);
        assert_eq!(HostCapability::from_name("Sandboxes"), None);
    }

    #[test]
    fn pinning_published_ports_also_denies_public_ports() {
        for pins in [
            ComposePins::All,
            ComposePins::Checks([ComposeSecurityCheck::PublishedPorts].into()),
        ] {
            let host = HostPolicy::from_denials([], pins);
            assert!(host
                .ensure_allowed(HostCapability::PublicPorts, "worker-1")
                .is_err());
            assert!(host
                .denied_capabilities()
                .any(|capability| capability == HostCapability::PublicPorts));
            assert!(host.render().contains("public_ports"), "{}", host.render());
            assert!(!host.denies(HostCapability::ContainerExec));
        }
        let other = HostPolicy::from_denials(
            [],
            ComposePins::Checks([ComposeSecurityCheck::Privileged].into()),
        );
        assert!(!other.denies(HostCapability::PublicPorts));
    }

    #[test]
    fn an_unrestricted_policy_allows_everything_and_changes_no_compose_policy() {
        let host = HostPolicy::unrestricted();
        assert!(host.is_unrestricted());
        for capability in HostCapability::ALL {
            assert!(host.ensure_allowed(capability, "control-plane").is_ok());
        }
        let project = policy(&[
            ComposeSecurityCheck::Privileged,
            ComposeSecurityCheck::Extends,
        ]);
        assert_eq!(host.effective_compose_policy(&project), project);
        assert!(host.pinned_exceptions(&project).is_empty());
        assert!(host
            .ensure_exceptions_storable(&project, &policy(&[]), "control-plane")
            .is_ok());
    }

    #[test]
    fn a_denied_capability_is_refused_with_the_capability_and_the_node() {
        let host = HostPolicy::from_denials([HostCapability::Sandboxes], ComposePins::default());
        let error = host
            .ensure_allowed(HostCapability::Sandboxes, "worker-2")
            .unwrap_err();
        assert_eq!(error.capability, HostCapability::Sandboxes);
        assert_eq!(error.node, "worker-2");
        // A capability the file does not name is untouched.
        assert!(host
            .ensure_allowed(HostCapability::ContainerExec, "worker-2")
            .is_ok());
    }

    #[test]
    fn pinned_checks_are_removed_from_a_projects_exceptions_and_the_rest_kept() {
        let host = HostPolicy::from_denials(
            [],
            ComposePins::Checks(BTreeSet::from([
                ComposeSecurityCheck::Privileged,
                ComposeSecurityCheck::DockerSocket,
            ])),
        );
        let project = policy(&[
            ComposeSecurityCheck::Privileged,
            ComposeSecurityCheck::Extends,
        ]);
        let effective = host.effective_compose_policy(&project);
        assert!(effective.enforced(ComposeSecurityCheck::Privileged));
        assert!(!effective.enforced(ComposeSecurityCheck::Extends));
        assert_eq!(
            host.pinned_exceptions(&project),
            vec![ComposeSecurityCheck::Privileged]
        );
    }

    /// Each pair is another way to write what the pinned check refuses.
    #[test]
    fn a_pin_holds_every_other_way_to_write_the_same_thing() {
        use ComposeSecurityCheck as Check;
        for (pinned, held) in [
            (Check::BindMounts, Check::VolumeHostPaths),
            (Check::BindMounts, Check::VolumeOptions),
            (Check::BindMounts, Check::ConfigPaths),
            (Check::BindMounts, Check::SecretPaths),
            (Check::BindMounts, Check::BuildContext),
            (Check::VolumeHostPaths, Check::BindMounts),
            (Check::Devices, Check::VolumeOptions),
            (Check::Devices, Check::DeviceRules),
            (Check::Devices, Check::Gpu),
            (Check::Devices, Check::Privileged),
            (Check::Capabilities, Check::Privileged),
            // Through `privileged`, not listed for `devices` itself.
            (Check::Devices, Check::BuildPrivileged),
            (Check::Privileged, Check::BuildEntitlements),
            (Check::Privileged, Check::Provider),
            (Check::DockerSocket, Check::VolumesFrom),
            (Check::HostNetwork, Check::ContainerNamespace),
            (Check::HostNetwork, Check::BuildNetwork),
            (Check::HostPid, Check::ContainerNamespace),
            (Check::ExternalNetworks, Check::NetworkMode),
            (Check::ExternalNetworks, Check::ContainerNamespace),
            (Check::NetworkNames, Check::NetworkMode),
            (Check::NetworkMode, Check::ExternalNetworks),
            (Check::ExternalLinks, Check::NetworkMode),
            (Check::ExternalVolumes, Check::VolumesFrom),
            (Check::VolumeNames, Check::VolumesFrom),
            (Check::Gpu, Check::Devices),
            (Check::Gpu, Check::Runtime),
            (Check::DeviceRules, Check::Devices),
            (Check::BuildPrivileged, Check::BuildEntitlements),
            (Check::BuildEntitlements, Check::BuildPrivileged),
            (Check::BuildContext, Check::BuildAdditionalContexts),
            (Check::RemoteBuild, Check::BuildAdditionalContexts),
            (Check::ConfigPaths, Check::BindMounts),
            (Check::SecretPaths, Check::ConfigPaths),
            (Check::SecurityOptions, Check::Privileged),
            (Check::PublishedPorts, Check::HostNetwork),
            (Check::VolumeNetworkFilesystems, Check::VolumeOptions),
            (Check::Tmpfs, Check::VolumeOptions),
            (Check::BuildImage, Check::BuildTags),
        ] {
            let host = HostPolicy::from_denials([], ComposePins::Checks(BTreeSet::from([pinned])));
            let project = policy(&[held, Check::Extends]);
            let pair = format!("{} -> {}", pinned.as_str(), held.as_str());
            assert!(host.compose_pins().pins(held), "{pair}");
            assert_eq!(host.pinned_exceptions(&project), vec![held], "{pair}");
            assert!(
                host.effective_compose_policy(&project).enforced(held),
                "{pair}"
            );
            // What is in effect is what the machine reports.
            let names = host.compose_pins().names();
            assert!(names.contains(&held.as_str().to_string()), "{names:?}");
        }
    }

    #[test]
    fn exceptions_that_could_hide_a_pinned_value_are_withheld_from_unread_files() {
        use ComposeSecurityCheck as Check;
        let project = policy(&[
            Check::LifecycleHooks,
            Check::ExternalNetworks,
            Check::NetworkNames,
            Check::Extends,
        ]);
        let withheld = |pins| {
            let mut checks =
                HostPolicy::from_denials([], pins).exceptions_to_withhold_unread(&project);
            checks.sort();
            checks
        };
        let sorted = |mut checks: Vec<Check>| {
            checks.sort();
            checks
        };
        let pin = |check| ComposePins::Checks(BTreeSet::from([check]));

        assert_eq!(
            withheld(pin(Check::Privileged)),
            vec![Check::LifecycleHooks]
        );
        assert_eq!(
            withheld(pin(Check::HostNetwork)),
            sorted(vec![Check::ExternalNetworks, Check::NetworkNames])
        );
        // `devices` holds `privileged` with it, so it withholds the same.
        assert_eq!(withheld(pin(Check::Devices)), vec![Check::LifecycleHooks]);
        // Neither an unrelated pin nor no pin at all takes anything away, and
        // an exception the project does not have is not named.
        assert!(withheld(pin(Check::HostPid)).is_empty());
        assert!(withheld(ComposePins::default()).is_empty());
        // Nor is one the host pins outright, which applies nowhere anyway.
        assert!(withheld(ComposePins::All).is_empty());
        assert!(withheld(ComposePins::Checks(BTreeSet::from([
            Check::Privileged,
            Check::LifecycleHooks,
        ])))
        .is_empty());
    }

    /// Something that grants as much power is a different entry.
    #[test]
    fn a_pin_leaves_checks_that_say_something_else_to_the_project() {
        use ComposeSecurityCheck as Check;
        let pinned = |check| ComposePins::Checks(BTreeSet::from([check]));
        assert!(!pinned(Check::Privileged).pins(Check::DockerSocket));
        assert!(!pinned(Check::Privileged).pins(Check::Capabilities));
        assert!(!pinned(Check::DockerSocket).pins(Check::BindMounts));
        assert!(!pinned(Check::BindMounts).pins(Check::Privileged));
        assert_eq!(pinned(Check::Extends).names(), vec!["extends"]);
        assert!(ComposePins::default().names().is_empty());
    }

    #[test]
    fn pinning_all_leaves_a_project_no_exception() {
        let host = HostPolicy::from_denials([], ComposePins::All);
        let project = policy(&[
            ComposeSecurityCheck::Privileged,
            ComposeSecurityCheck::Extends,
            ComposeSecurityCheck::PullPolicy,
        ]);
        assert_eq!(
            host.effective_compose_policy(&project),
            ComposeSecurityPolicy::default()
        );
        assert_eq!(host.pinned_exceptions(&project).len(), 3);
    }

    #[test]
    fn storing_a_pinned_exception_is_refused_naming_only_the_pinned_checks() {
        let host = HostPolicy::from_denials(
            [],
            ComposePins::Checks(BTreeSet::from([ComposeSecurityCheck::Privileged])),
        );
        let error = host
            .ensure_exceptions_storable(
                &policy(&[
                    ComposeSecurityCheck::Privileged,
                    ComposeSecurityCheck::Extends,
                ]),
                &policy(&[]),
                "control-plane",
            )
            .unwrap_err();
        assert_eq!(error.checks, vec![ComposeSecurityCheck::Privileged]);
        assert_eq!(error.node, "control-plane");
        // An exception for a check the host does not pin is still storable.
        assert!(host
            .ensure_exceptions_storable(
                &policy(&[ComposeSecurityCheck::Extends]),
                &policy(&[]),
                "control-plane"
            )
            .is_ok());
    }

    #[test]
    fn an_exception_stored_before_the_pin_may_stay_but_no_pinned_one_is_added() {
        let host = HostPolicy::from_denials([], ComposePins::All);
        let stored = policy(&[ComposeSecurityCheck::Privileged]);
        assert!(host
            .ensure_exceptions_storable(&stored, &stored, "control-plane")
            .is_ok());
        // Kept, not applied.
        assert!(host
            .effective_compose_policy(&stored)
            .enforced(ComposeSecurityCheck::Privileged));
        let error = host
            .ensure_exceptions_storable(
                &policy(&[
                    ComposeSecurityCheck::Privileged,
                    ComposeSecurityCheck::Extends,
                ]),
                &stored,
                "control-plane",
            )
            .unwrap_err();
        assert_eq!(error.checks, vec![ComposeSecurityCheck::Extends]);
    }

    #[test]
    fn the_union_of_two_pin_sets_pins_what_either_does() {
        let left = ComposePins::Checks(BTreeSet::from([ComposeSecurityCheck::Privileged]));
        let right = ComposePins::Checks(BTreeSet::from([ComposeSecurityCheck::Devices]));
        let both = left.union(&right);
        assert!(both.pins(ComposeSecurityCheck::Privileged));
        assert!(both.pins(ComposeSecurityCheck::Devices));
        assert!(!both.pins(ComposeSecurityCheck::Extends));
        assert_eq!(left.union(&ComposePins::All), ComposePins::All);
    }

    #[test]
    fn the_rendered_policy_names_every_denial() {
        let host = HostPolicy::from_file(
            Path::new("/etc/temps/host-policy.toml"),
            BTreeSet::from([HostCapability::ExternalPlugins]),
            ComposePins::Checks(BTreeSet::from([ComposeSecurityCheck::HostNetwork])),
        );
        let text = host.render();
        assert!(text.contains("/etc/temps/host-policy.toml"), "{text}");
        assert!(text.contains("external_plugins"), "{text}");
        assert!(text.contains("host_network"), "{text}");

        let absent = HostPolicy::default_absent(Path::new("/etc/temps/host-policy.toml")).render();
        assert!(absent.contains("denies nothing"), "{absent}");
    }

    #[test]
    fn a_local_policy_refuses_under_its_own_name() {
        let host = std::sync::Arc::new(HostPolicy::from_denials(
            [HostCapability::ContainerExec],
            ComposePins::Checks(BTreeSet::from([ComposeSecurityCheck::Privileged])),
        ));
        let worker = LocalHostPolicy::new(host.clone(), "worker-7");
        assert_eq!(
            worker
                .ensure_allowed(HostCapability::ContainerExec)
                .unwrap_err()
                .node,
            "worker-7"
        );
        assert!(worker.ensure_allowed(HostCapability::Sandboxes).is_ok());

        let control_plane = LocalHostPolicy::control_plane(host);
        assert_eq!(control_plane.node(), "control-plane");
        assert_eq!(
            control_plane
                .ensure_exceptions_storable(
                    &policy(&[ComposeSecurityCheck::Privileged]),
                    &policy(&[])
                )
                .unwrap_err()
                .node,
            "control-plane"
        );
        assert!(LocalHostPolicy::unrestricted()
            .ensure_allowed(HostCapability::ContainerExec)
            .is_ok());
    }
}
