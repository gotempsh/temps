// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::entity::prelude::*;
use sea_orm::DeriveValueType;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

// Custom type for pgvector to handle vector columns
// Uses DeriveValueType which handles the conversion automatically
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, DeriveValueType)]
pub struct PgVector(pub Vec<f32>);

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "error_groups")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,

    // Group identification
    pub title: String,
    pub error_type: String,
    pub message_template: Option<String>,

    // Vector embedding for similarity search using pgvector extension
    // Stored as vector(384) in PostgreSQL using custom PgVector type
    // select_as tells SeaORM to read it as FLOAT4[] array from PostgreSQL
    #[sea_orm(nullable, select_as = "FLOAT4[]")]
    pub embedding: Option<PgVector>,

    // Timestamps and metrics
    pub first_seen: DBDateTime,
    pub last_seen: DBDateTime,
    pub total_count: i32,

    // Status management
    pub status: String, // 'unresolved', 'resolved', 'ignored'
    /// Legacy free-text assignee, read-only since ADR 111 D1.6: a value the
    /// migration could not match to a user. New assignments use
    /// `assignee_user_id` or `assignee_team_id`.
    pub assigned_to: Option<String>,
    /// The user the group is assigned to (ADR 111, D1.6). At most one of
    /// this and `assignee_team_id` is set.
    pub assignee_user_id: Option<i32>,
    /// The team the group is assigned to.
    pub assignee_team_id: Option<i32>,

    /// Set when this group was merged into another one (ADR 111, D1.2): its
    /// fingerprints now route to that group and new events land there. The
    /// row keeps its own events and `total_count` so unmerging restores both
    /// exactly, and lists and status counts skip it while this is set.
    pub merged_into_group_id: Option<i32>,

    // Ignore conditions (ADR 111, D1.3), read only while `status` is
    // 'ignored'. With none set, the next event reopens the group; otherwise
    // it stays ignored until any condition is met.
    /// Stay ignored until this time.
    pub ignore_until: Option<DBDateTime>,
    /// Stay ignored until `total_count` reaches this value.
    pub ignore_until_event_count: Option<i32>,
    /// Stay ignored until this many new distinct users are affected.
    pub ignore_until_user_count: Option<i32>,
    /// New distinct users seen since the group was ignored.
    pub ignore_user_count: i32,
    /// Stay ignored whatever happens.
    pub ignore_forever: bool,

    /// Resolved "in the next release" (ADR 111, D1.5), read only while
    /// `status` is 'resolved': events from `resolved_in_release_after_id` or
    /// an older release, and events with no release, keep it resolved; an
    /// event from a newer release reopens it.
    pub resolved_in_next_release: bool,
    /// The newest release of the project when the group was resolved.
    pub resolved_in_release_after_id: Option<i32>,
    /// Resolved in this release (a commit SHA for a git deployment), read
    /// only while `status` is 'resolved': only an event from this release or
    /// a newer one reopens the group.
    pub resolved_in_release: Option<String>,

    /// `error` for a group filed from an exception, `performance` for one a
    /// trace detector filed (ADR 111, D2).
    pub issue_type: String,

    /// Per-project sequential number, shown with the project slug as
    /// `SLUG-12`. Allocated by a database trigger on insert, so it is set on
    /// every row; `Option` only because an older binary's insert leaves the
    /// field out.
    pub short_id_number: Option<i32>,

    /// When the status was last changed: by a person, a commit that fixes
    /// the group, or auto-resolve. Auto-resolve leaves an unresolved group
    /// alone for its window after this. A new event that reopens a group
    /// does not set it (its `last_seen` guards the window instead); `None`
    /// means no such change since the column was added.
    pub status_changed_at: Option<DBDateTime>,

    // Relations
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub visitor_id: Option<i32>,

    // Metadata
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::projects::Entity",
        from = "Column::ProjectId",
        to = "super::projects::Column::Id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    Projects,
    #[sea_orm(
        belongs_to = "super::environments::Entity",
        from = "Column::EnvironmentId",
        to = "super::environments::Column::Id",
        on_update = "NoAction",
        on_delete = "SetNull"
    )]
    Environments,
    #[sea_orm(
        belongs_to = "super::deployments::Entity",
        from = "Column::DeploymentId",
        to = "super::deployments::Column::Id",
        on_update = "NoAction",
        on_delete = "SetNull"
    )]
    Deployments,
    #[sea_orm(
        belongs_to = "super::visitor::Entity",
        from = "Column::VisitorId",
        to = "super::visitor::Column::Id",
        on_update = "NoAction",
        on_delete = "SetNull"
    )]
    Visitor,
    #[sea_orm(has_many = "super::error_events::Entity")]
    ErrorEvents,
}

impl Related<super::projects::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Projects.def()
    }
}

impl Related<super::environments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Environments.def()
    }
}

impl Related<super::deployments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Deployments.def()
    }
}

impl Related<super::visitor::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Visitor.def()
    }
}

impl Related<super::error_events::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::ErrorEvents.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
