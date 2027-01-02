// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Leaf types of the workload plane (ADR-052 §1, ADR-055 §2-§6, §18).
//!
//! A *workload* is anything Temps runs on a user's behalf. This crate holds
//! what every part of the plane agrees on and nothing that does I/O:
//!
//! - [`WorkloadRef`]: the identity rules, names and labels attach to;
//! - [`WorkloadSpec`]: the desired state a product submits;
//! - [`SecurityProfile`] and [`Resources`]: the admission inputs;
//! - [`Condition`] and [`WorkloadEvent`]: how the plane explains state;
//! - [`RuntimeDriver`]: the one trait a runtime implements;
//! - [`AttachmentGuard`]: what a worker refuses to attach a container to.
//!
//! It depends on nothing in Temps, so drivers, concern crates
//! (`temps-workload-env`, `-netpol`, `-ingress`, `-volumes`) and products
//! can all use it without depending on each other.

pub mod attachment_guard;
pub mod capability;
pub mod condition;
pub mod drive;
pub mod driver;
pub mod egress;
pub mod labels;
pub mod public_access;
pub mod read_only_root;
pub mod reference;
pub mod resources;
pub mod sandbox;
pub mod spec;
pub mod stream;

pub use attachment_guard::{
    AttachmentGuard, AttachmentRefused, ManagedNetworks, APP_NETWORK_NAMES,
};
pub use capability::{
    decode_file_capabilities, CapabilityError, ContainerCapability, FileCapabilities,
    LINUX_CAPABILITIES,
};
pub use condition::{
    Condition, ConditionKind, ConditionStatus, WorkloadEvent, WorkloadPhase, WorkloadStatus,
};
pub use drive::DriveMount;
pub use driver::{
    takes_host_entries, ArtifactKinds, AttachmentKind, Attachments, DriverCapabilities,
    DriverError, ExecSpec, ExecStream, HostsSource, InstanceHandle, InstanceLimits, InstanceSpec,
    InstanceState, InstanceStats, InstanceStatus, LimitSupport, ListedInstance, LogLine, LogQuery,
    LogRotation, LogStream, NetworkAttachment, PortBinding, PreparedArtifact, ResolverSource,
    RuntimeDriver, SecretFile, SnapshotRef, VolumeKinds,
};
pub use egress::{
    never_reachable, EgressDenial, EgressMode, EgressPolicyError, EgressRule, SandboxEgressPolicy,
    DEFAULT_EGRESS_PORTS, MAX_EGRESS_PORTS_PER_RULE, MAX_EGRESS_RULES,
};
pub use public_access::{
    normalize_request_path, CompiledPublicAccess, PathPattern, PathRejection, PublicAccessError,
    PublicPortRule, SandboxPublicAccess, MAX_PUBLIC_PATHS_PER_RULE, MAX_PUBLIC_PATH_LEN,
    MAX_PUBLIC_RULES, RESERVED_PREVIEW_PATH_PREFIX,
};
pub use read_only_root::{ReadOnlyRoot, WritablePathError};
pub use reference::{InvalidWorkloadRef, UnknownWorkloadKind, WorkloadKind, WorkloadRef};
pub use resources::{ResourceAmounts, Resources};
pub use sandbox::{
    choose_driver, limit_condition, supports, unenforced_limits, AgentRuntimeCompatibility,
    ByteChannel, DriverCandidate, DriverChoice, DriverRejection, EgressSupport, ExecLine,
    ExecLineSink, ExecOutput, ExecUser, LimitKind, NoEligibleDriver, ProcessSignal,
    RequestedLimits, SandboxCapabilities, SandboxCreate, SandboxExec, SandboxExt, SandboxFeature,
    SandboxInstance, SandboxLimits, SandboxRequirements, SandboxSnapshot, SnapshotFile,
};
pub use spec::{
    AppProtocol, Artifact, Delivery, EgressProfile, EnvSpec, Isolation, LabelSelector, LabelValues,
    Lifetime, NetworkSpec, PlacementSpec, PortProtocol, PortSpec, Probe, ProbeKind, Probes,
    Process, RestartPolicy, SecretRef, SecurityProfile, VolumeMount, WorkloadSpec,
};
