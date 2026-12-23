// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::entity::prelude::*;
use sea_orm::FromJsonQueryResult;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;
use temps_workload::{SandboxEgressPolicy, SandboxPublicAccess};

/// JSON column wrapper for a sandbox's egress policy. The default is
/// `internet`, the column default too.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, FromJsonQueryResult)]
pub struct StoredEgressPolicy(pub SandboxEgressPolicy);

/// JSON column wrapper for which parts of a sandbox's preview need no
/// credential. The default is no rule at all — the column default too — so
/// `preview_access` decides every request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, FromJsonQueryResult)]
pub struct StoredPublicAccess(pub SandboxPublicAccess);

/// Standalone sandboxes created via the `/v1/sandbox` API — the temps
/// counterpart to `@vercel/sandbox`. Separate from workspace sessions
/// (which add chat + AI provider on top of a sandbox) and agent runs
/// (which add multi-phase workflow + PR creation).
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "sandboxes")]
pub struct Model {
    /// Monotonic internal ID. Used to key into the underlying
    /// `SandboxProvider`'s handle map (it expects `i32` for historical
    /// reasons — the agent-runs code paths use `run_id` there).
    #[sea_orm(primary_key)]
    pub id: i32,

    /// Opaque public identifier surfaced to API callers (e.g.
    /// `sbx_a1b2c3d4e5f6`). Never expose `id` in responses.
    #[sea_orm(unique)]
    pub public_id: String,

    /// Owner of the sandbox. All sandbox operations require the
    /// authenticated user to match this column (or have admin override).
    /// `None` for agent-run sandboxes with no attributable user (e.g. a
    /// workflow run triggered by a git webhook).
    pub user_id: Option<i32>,

    /// When set, this sandbox executes the linked `agent_runs` row
    /// (autofixer / workflow agent). Its lifecycle is owned by the agent
    /// run — the expiration sweeper skips these rows. NULL for standalone
    /// API sandboxes.
    pub agent_run_id: Option<i32>,

    /// Container name used by the sandbox provider.
    pub name: String,

    /// Lifecycle state: "running" | "stopped" | "destroyed".
    /// A "destroyed" row is kept for audit/listing purposes but the
    /// underlying container is gone.
    pub status: String,

    /// Lifecycle class (ADR-036): `"ephemeral"` (default) or
    /// `"workspace"`. Both are suspended on idle by the expiration
    /// sweeper; the difference is what happens on the next access —
    /// an ephemeral sandbox returns `InvalidState`, a workspace is
    /// transparently woken. Never `NULL`: the migration defaults
    /// pre-existing rows to `"ephemeral"`.
    pub lifecycle: String,

    /// Project this sandbox was created from, when the caller asked for
    /// a workspace on a project's repo. Used to list workspaces per
    /// project and to derive the clone URL at create time. Deliberately
    /// not a foreign key — deleting a project must not cascade into
    /// deleting a user's working tree.
    pub project_id: Option<i32>,

    /// Repo URL the work dir was seeded from, recorded for display.
    /// Never contains credentials — the create path rejects URLs with
    /// embedded userinfo.
    pub source_repo_url: Option<String>,

    /// Optional Docker image override. When null, the platform default
    /// is used (the same image agent-runs use).
    pub image: Option<String>,

    /// Absolute path inside the container where the caller's working
    /// directory is rooted. Defaults to `/workspace`.
    pub work_dir: String,

    /// Timeout in seconds before the sandbox is considered idle and
    /// eligible for teardown by the periodic sweeper. `extend_timeout`
    /// pushes `expires_at` forward by this many seconds.
    pub timeout_secs: i32,

    /// Resource + network config as JSON. Optional, falls back to
    /// provider defaults.
    #[sea_orm(column_type = "JsonBinary")]
    pub metadata: Option<serde_json::Value>,

    /// Isolation backend the sandbox actually runs on: "docker" or
    /// "firecracker". Recorded at create time from the effective backend
    /// the provider chose (which may be the host default when the request
    /// omitted one). `None` on rows created before this column existed.
    pub backend: Option<String>,

    /// Worker node hosting the sandbox (ADR-048). `None` = the control
    /// plane. Set at create time and never changed — a sandbox is pinned to
    /// its node for its whole lifetime.
    pub node_id: Option<i32>,

    /// Which outside destinations the sandbox may reach, set by its owner
    /// (`internet`, the default, or `restricted` to an allow-list of hosts
    /// and CIDR blocks). Written only after the sandbox's backend applied
    /// it, so the row is what the sandbox enforces.
    #[serde(default)]
    #[sea_orm(column_type = "JsonBinary")]
    pub egress_policy: StoredEgressPolicy,

    /// Record every outbound connection the sandbox makes through the
    /// per-node egress proxy, as OpenTelemetry log records owned by the
    /// sandbox, and by its project when it has one.
    /// Off by default (the column default); set by the sandbox's owner and
    /// re-checked by the control plane on every record it ingests.
    #[serde(default)]
    pub egress_recording: bool,

    pub created_at: DBDateTime,
    pub last_activity_at: DBDateTime,
    pub expires_at: DBDateTime,

    /// Optional argon2 PHC hash of a user-supplied password that protects
    /// the sandbox's preview URLs while `preview_access` is `password`:
    /// Pingora then presents a login form and expects a cookie minted
    /// against this hash. Ignored in the other modes.
    #[serde(skip_serializing)]
    pub preview_password_hash: Option<String>,

    /// Last 4 characters of the plaintext password. Safe to surface in
    /// the UI so users can tell two passwords apart without storing the
    /// full plaintext anywhere.
    pub preview_password_hint: Option<String>,

    /// Who may open the preview URLs (ADR-055 §11): `temps_login` (the
    /// default), `password` (only while a password is set) or `public`. A
    /// serialized row without the field reads as `temps_login`, the mode
    /// that never admits an anonymous visitor.
    #[serde(default)]
    pub preview_access: super::ingress_mode::SandboxPreviewAccess,

    /// Client networks allowed to open the preview URLs, as normalised
    /// CIDRs (`203.0.113.0/24`, `2001:db8::/32`; a single address is a
    /// `/32` or `/128`). Checked before `preview_access`, whatever the
    /// mode, and before `public_access`. Empty = any client address.
    #[serde(default)]
    pub preview_allowed_cidrs: Vec<String>,

    /// Which parts of the preview need no credential at all, as one rule
    /// per port: a rule with `paths` opens only those paths on that port,
    /// a rule without opens the whole port. Everything else stays behind
    /// `preview_access`. The default — no rules — is what every sandbox
    /// did before this column existed. Set only by the sandbox's owner,
    /// validated and enforced by `temps_workload::SandboxPublicAccess`.
    #[serde(default)]
    #[sea_orm(column_type = "JsonBinary")]
    pub public_access: StoredPublicAccess,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::users::Entity",
        from = "Column::UserId",
        to = "super::users::Column::Id",
        on_delete = "Cascade"
    )]
    User,
}

impl Related<super::users::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::User.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}

/// Name prefix of the sandbox behind an AI application's workspace
/// (`ai-application:<application public id>`). Those sandboxes are managed
/// by the application, which authorizes access to them itself.
pub const APPLICATION_WORKSPACE_NAME_PREFIX: &str = "ai-application:";

impl Model {
    /// The project whose explicit team grants may open this sandbox to users
    /// other than its creator, or `None` when only its creator may reach it.
    ///
    /// Only a durable workspace (`lifecycle = "workspace"`) attached to a
    /// project qualifies. An ephemeral sandbox, an agent run's sandbox and an
    /// AI application's workspace stay with their creator whatever the
    /// project's grants say: their lifetime and access belong to whatever
    /// created them. Whether a given user is granted access is the project's
    /// team grants' answer, asked by the caller; a project with no grants
    /// shares nothing.
    pub fn project_shared_workspace(&self) -> Option<i32> {
        if self.lifecycle != "workspace"
            || self.agent_run_id.is_some()
            || self.name.starts_with(APPLICATION_WORKSPACE_NAME_PREFIX)
        {
            return None;
        }
        self.project_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_project_workspace_can_be_shared_through_its_project() {
        let now = chrono::Utc::now();
        let workspace = Model {
            id: 1,
            node_id: None,
            public_id: "sbx_0123456789abcdef".into(),
            user_id: Some(1),
            agent_run_id: None,
            name: "my-app".into(),
            status: "running".into(),
            image: None,
            work_dir: "/workspace".into(),
            timeout_secs: 3600,
            metadata: None,
            backend: None,
            created_at: now,
            last_activity_at: now,
            expires_at: now,
            preview_password_hash: None,
            preview_password_hint: None,
            preview_access: Default::default(),
            preview_allowed_cidrs: Vec::new(),
            public_access: Default::default(),
            egress_policy: Default::default(),
            egress_recording: false,
            lifecycle: "workspace".into(),
            project_id: Some(5),
            source_repo_url: None,
        };
        assert_eq!(workspace.project_shared_workspace(), Some(5));
        for not_shared in [
            Model {
                lifecycle: "ephemeral".into(),
                ..workspace.clone()
            },
            Model {
                project_id: None,
                ..workspace.clone()
            },
            Model {
                agent_run_id: Some(9),
                ..workspace.clone()
            },
            Model {
                name: format!("{APPLICATION_WORKSPACE_NAME_PREFIX}app_1"),
                ..workspace.clone()
            },
        ] {
            assert_eq!(
                not_shared.project_shared_workspace(),
                None,
                "{not_shared:?}"
            );
        }
    }

    #[test]
    fn serializing_a_sandbox_leaves_out_its_preview_password_hash() {
        let now = chrono::Utc::now();
        let sandbox = Model {
            id: 1,
            public_id: "sbx_1".to_string(),
            user_id: None,
            agent_run_id: None,
            name: "sandbox".to_string(),
            status: "running".to_string(),
            lifecycle: "ephemeral".to_string(),
            project_id: None,
            source_repo_url: None,
            image: None,
            work_dir: "/workspace".to_string(),
            timeout_secs: 60,
            metadata: None,
            backend: None,
            node_id: None,
            egress_policy: StoredEgressPolicy::default(),
            egress_recording: false,
            created_at: now,
            last_activity_at: now,
            expires_at: now,
            preview_password_hash: Some("stored-password-hash".to_string()),
            preview_password_hint: None,
            preview_access: Default::default(),
            preview_allowed_cidrs: Vec::new(),
            public_access: Default::default(),
        };

        let json = serde_json::to_string(&sandbox).expect("serializes");

        assert!(!json.contains("stored-password-hash"), "{json}");
        assert!(json.contains("sbx_1"), "{json}");
    }

    #[test]
    fn the_default_policy_is_the_column_default() {
        // Must equal the DEFAULT of `sandboxes.egress_policy` in
        // m20261024_000011_sandbox_egress_policy.
        assert_eq!(
            serde_json::to_string(&StoredEgressPolicy::default()).expect("serializes"),
            r#"{"mode":"internet","rules":[]}"#
        );
    }

    #[test]
    fn a_row_serialized_before_the_column_reads_as_internet() {
        let stored: StoredEgressPolicy = serde_json::from_str(
            r#"{"mode":"restricted","rules":[{"host":"api.example.com","ports":[443]}]}"#,
        )
        .expect("parses");
        assert!(stored.0.is_restricted());
        #[derive(Deserialize)]
        struct Partial {
            #[serde(default)]
            egress_policy: StoredEgressPolicy,
        }
        let old: Partial = serde_json::from_str("{}").expect("parses");
        assert_eq!(old.egress_policy, StoredEgressPolicy::default());
    }
}
