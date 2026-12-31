// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "status_monitors")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub name: String,
    pub monitor_type: String, // web, api, desktop
    pub check_path: Option<String>,
    pub check_path_revision: i64,
    pub check_interval_seconds: i32,
    pub is_active: bool,
    pub is_managed: bool,
    /// When this monitor is next due for a health check.
    ///
    /// `None` means "never scheduled" and is treated as due immediately, so
    /// rows created before the due-based scheduler (or by any code path that
    /// does not set it) are still picked up on the next sweep. The scheduler
    /// stamps `now() + check_interval_seconds` after every probe.
    pub next_check_at: Option<DBDateTime>,
    /// `environment`, or the check run against `target`: `http`, `tcp`,
    /// `tls` or `dns` (ADR 108 D3, D4).
    pub check_kind: String,
    /// URL, `host:port` or hostname of a monitor outside Temps.
    pub target: Option<String>,
    /// Typed settings of a target monitor's check; no secret values.
    pub check_spec: Option<Json>,
    /// HTTP request headers and body, encrypted with `EncryptionService`.
    pub request_encrypted: Option<String>,
    /// Also check from the cluster's worker nodes; down only when most
    /// locations agree (ADR 108 D5). Target monitors only.
    pub probe_from_nodes: bool,
    /// What each location reported on the latest check of a monitor checked
    /// from worker nodes. Written by the scheduler only.
    pub location_results: Option<Json>,
    /// Which HTTP statuses count as up for an environment monitor: a JSON
    /// list of codes, classes and ranges. `None` is the default, any
    /// response below 500. Target monitors use `check_spec` instead.
    pub accepted_statuses: Option<Json>,
    /// Failed checks in a row that open an outage, 2 to 10; `None` is the default of 1 and is never stored as a number.
    pub failure_threshold: Option<i32>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

impl Model {
    /// A fingerprint of what this monitor's checks are evidence about: where
    /// and how they probe, and what counts as up. Saved with each check
    /// (`status_checks.checked_subject`), so failures of another target, path
    /// or request do not count towards an outage of this one.
    ///
    /// Stable across processes and releases (FNV-1a over a length-prefixed
    /// encoding), since it is stored. The name, the interval, the failure
    /// threshold and `check_path_revision` are left out: a write that stores
    /// the same path again changes nothing that is checked.
    pub fn checked_subject(&self) -> i64 {
        let mut subject = Fingerprint::default();
        subject.optional(
            self.environment_id
                .map(|id| id.to_le_bytes())
                .as_ref()
                .map(|b| &b[..]),
        );
        subject.field(self.check_kind.as_bytes());
        subject.optional(self.target.as_deref().map(str::as_bytes));
        subject.optional(self.request_encrypted.as_deref().map(str::as_bytes));
        subject.optional(
            self.check_spec
                .as_ref()
                .map(ToString::to_string)
                .as_deref()
                .map(str::as_bytes),
        );
        subject.optional(self.check_path.as_deref().map(str::as_bytes));
        subject.optional(
            self.accepted_statuses
                .as_ref()
                .map(ToString::to_string)
                .as_deref()
                .map(str::as_bytes),
        );
        subject.field(&[u8::from(self.probe_from_nodes)]);
        i64::from_le_bytes(subject.0.to_le_bytes())
    }
}

/// 64-bit FNV-1a over length-prefixed fields.
struct Fingerprint(u64);

impl Default for Fingerprint {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Fingerprint {
    fn bytes(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn field(&mut self, value: &[u8]) {
        self.bytes(&(value.len() as u64).to_le_bytes());
        self.bytes(value);
    }

    fn optional(&mut self, value: Option<&[u8]>) {
        match value {
            None => self.bytes(&[0]),
            Some(value) => {
                self.bytes(&[1]);
                self.field(value);
            }
        }
    }
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::projects::Entity",
        from = "Column::ProjectId",
        to = "super::projects::Column::Id"
    )]
    Project,
    #[sea_orm(
        belongs_to = "super::environments::Entity",
        from = "Column::EnvironmentId",
        to = "super::environments::Column::Id"
    )]
    Environment,
    #[sea_orm(has_many = "super::status_checks::Entity")]
    StatusChecks,
}

impl Related<super::projects::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Project.def()
    }
}

impl Related<super::environments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Environment.def()
    }
}

impl Related<super::status_checks::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::StatusChecks.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now = chrono::Utc::now();

        if insert {
            if self.created_at.is_not_set() {
                self.created_at = Set(now);
            }
            if self.updated_at.is_not_set() {
                self.updated_at = Set(now);
            }
        } else {
            self.updated_at = Set(now);
        }

        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor() -> Model {
        let at = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap_or_default();
        Model {
            id: 1,
            project_id: 1,
            environment_id: Some(2),
            name: "app".into(),
            monitor_type: "web".into(),
            check_path: Some("/health".into()),
            check_path_revision: 1,
            check_interval_seconds: 60,
            is_active: true,
            is_managed: true,
            next_check_at: None,
            check_kind: "environment".into(),
            target: None,
            check_spec: None,
            request_encrypted: None,
            probe_from_nodes: false,
            location_results: None,
            accepted_statuses: None,
            failure_threshold: None,
            created_at: at,
            updated_at: at,
        }
    }

    #[test]
    fn rewriting_the_same_path_or_editing_the_threshold_keeps_the_subject() {
        let before = monitor();
        let mut after = before.clone();
        after.check_path_revision += 1;
        after.failure_threshold = Some(3);
        after.name = "renamed".into();
        after.check_interval_seconds = 30;
        after.updated_at = before.updated_at + chrono::Duration::minutes(1);
        assert_eq!(before.checked_subject(), after.checked_subject());
    }

    #[test]
    fn what_is_checked_changes_the_subject() {
        let before = monitor();
        let changes: Vec<fn(&mut Model)> = vec![
            |m| m.check_path = Some("/healthz".into()),
            |m| m.check_path = None,
            |m| m.environment_id = Some(3),
            |m| m.check_kind = "http".into(),
            |m| m.target = Some("https://example.com/".into()),
            |m| m.request_encrypted = Some("sealed".into()),
            |m| m.check_spec = Some(serde_json::json!({ "kind": "tcp" })),
            |m| m.accepted_statuses = Some(serde_json::json!(["2xx"])),
            |m| m.probe_from_nodes = true,
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let mut after = before.clone();
            change(&mut after);
            assert_ne!(
                before.checked_subject(),
                after.checked_subject(),
                "change {index}"
            );
        }
    }

    /// The subject is stored, so it must not change between releases.
    #[test]
    fn the_subject_is_stable() {
        assert_eq!(monitor().checked_subject(), monitor().checked_subject());
        assert_eq!(monitor().checked_subject(), PINNED);
    }

    const PINNED: i64 = -4_967_503_705_778_046_710;
}
