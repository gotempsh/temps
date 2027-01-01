// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One public TCP or UDP port a workload claimed on one server (ADR-142).

use sea_orm::entity::prelude::*;
use sea_orm::QuerySelect;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, Serialize, Deserialize,
)]
#[sea_orm(rs_type = "String", db_type = "Text")]
#[serde(rename_all = "lowercase")]
pub enum PublicPortTransport {
    #[sea_orm(string_value = "tcp")]
    Tcp,
    #[sea_orm(string_value = "udp")]
    Udp,
}

impl PublicPortTransport {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, EnumIter, DeriveActiveEnum, Serialize, Deserialize)]
#[sea_orm(rs_type = "String", db_type = "Text")]
#[serde(rename_all = "lowercase")]
pub enum PublicPortState {
    /// Claimed, and published by the next deployment.
    #[sea_orm(string_value = "pending")]
    Pending,
    /// The running container publishes it.
    #[sea_orm(string_value = "active")]
    Active,
    /// The last deployment could not publish it; nothing listens.
    #[sea_orm(string_value = "failed")]
    Failed,
    /// Removed by its owner; held until the container that publishes it is
    /// gone, so nobody else can claim a port that still answers.
    #[sea_orm(string_value = "releasing")]
    Releasing,
}

impl PublicPortState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Active => "active",
            Self::Failed => "failed",
            Self::Releasing => "releasing",
        }
    }
}

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "workload_public_ports")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    /// A `temps_workload::WorkloadRef`; `deployment/<environment id>` for an
    /// environment.
    pub workload_kind: String,
    pub workload_id: i64,
    pub project_id: i32,
    /// Set for an environment's claim, which is deleted with it.
    pub environment_id: Option<i32>,
    /// The server that holds the port. `None` is the control plane.
    pub node_id: Option<i32>,
    pub transport: PublicPortTransport,
    /// What clients dial.
    pub public_port: i32,
    /// Where the process listens.
    pub container_port: i32,
    /// The Compose service. `None` for an image deployment.
    pub service_name: Option<String>,
    pub name: String,
    pub state: PublicPortState,
    pub state_reason: Option<String>,
    /// The deployment that last took the port up. `None` while no container
    /// was ever asked to publish it.
    pub deployment_id: Option<i32>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::projects::Entity",
        from = "Column::ProjectId",
        to = "super::projects::Column::Id",
        on_delete = "Cascade"
    )]
    Project,
    #[sea_orm(
        belongs_to = "super::environments::Entity",
        from = "Column::EnvironmentId",
        to = "super::environments::Column::Id",
        on_delete = "Cascade"
    )]
    Environment,
    #[sea_orm(
        belongs_to = "super::nodes::Entity",
        from = "Column::NodeId",
        to = "super::nodes::Column::Id",
        on_delete = "Cascade"
    )]
    Node,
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

impl Related<super::nodes::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Node.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}

/// The server an environment's claims hold it to: `Some(None)` is the control
/// plane, and `None` means it has no claim. Every claim of an environment is
/// on one server, so any row answers. A claim being released counts: its
/// container still publishes the port there.
pub async fn environment_claim_node<C: ConnectionTrait>(
    conn: &C,
    environment_id: i32,
) -> Result<Option<Option<i32>>, DbErr> {
    Entity::find()
        .select_only()
        .column(Column::NodeId)
        .filter(Column::EnvironmentId.eq(environment_id))
        .limit(1)
        .into_tuple::<Option<i32>>()
        .one(conn)
        .await
}

/// Which of `environment_ids` have a public port.
pub async fn environments_with_claims<C: ConnectionTrait>(
    conn: &C,
    environment_ids: &[i32],
) -> Result<std::collections::HashSet<i32>, DbErr> {
    Ok(Entity::find()
        .select_only()
        .column(Column::EnvironmentId)
        .distinct()
        .filter(Column::EnvironmentId.is_in(environment_ids.iter().copied()))
        .into_tuple::<i32>()
        .all(conn)
        .await?
        .into_iter()
        .collect())
}

/// Lets go of a deleted environment's ports. One nothing ever published is
/// free at once. Any other stays held until its containers are known to be
/// gone, which the cleanup that follows the deletion reports.
pub async fn release_deleted_environment<C: ConnectionTrait>(
    conn: &C,
    environment_id: i32,
) -> Result<(), DbErr> {
    Entity::delete_many()
        .filter(Column::EnvironmentId.eq(environment_id))
        .filter(Column::DeploymentId.is_null())
        .exec(conn)
        .await?;
    Entity::update_many()
        .col_expr(
            Column::State,
            sea_orm::sea_query::Expr::value(PublicPortState::Releasing.as_str()),
        )
        .col_expr(
            Column::StateReason,
            sea_orm::sea_query::Expr::value(Some(
                "Held until the containers of the deleted environment are gone",
            )),
        )
        .col_expr(
            Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(chrono::Utc::now()),
        )
        .filter(Column::EnvironmentId.eq(environment_id))
        .exec(conn)
        .await?;
    Ok(())
}

/// Why `config` cannot be an environment's while its public ports are on
/// `node` (`None` is the control plane): one port reaches one replica, on the
/// server it was claimed on, and no connection to it wakes a sleeping one.
pub fn refuses_deployment_config(
    config: &super::deployment_config::DeploymentConfig,
    node: Option<i32>,
) -> Option<String> {
    let node_id = node.unwrap_or(temps_core::CONTROL_PLANE_NODE_ID);
    let change = if config.replicas > 1 {
        format!("run {} replicas", config.replicas)
    } else if config.on_demand {
        "scale to zero".to_string()
    } else if config.target_nodes.as_deref() != Some(&[node_id]) {
        "run on another server".to_string()
    } else {
        return None;
    };
    Some(format!(
        "This environment has a public port on server {node_id}, so it cannot {change}. Remove \
         its public ports first"
    ))
}

#[cfg(test)]
mod tests {
    use super::super::deployment_config::DeploymentConfig;
    use super::*;

    #[test]
    fn a_public_port_needs_one_awake_replica_on_its_server() {
        let pinned = |nodes: &[i32]| DeploymentConfig {
            target_nodes: Some(nodes.to_vec()),
            ..Default::default()
        };
        assert_eq!(refuses_deployment_config(&pinned(&[0]), None), None);
        assert_eq!(refuses_deployment_config(&pinned(&[3]), Some(3)), None);
        for (config, node, says) in [
            (pinned(&[0]), Some(3), "another server"),
            (pinned(&[3, 4]), Some(3), "another server"),
            (DeploymentConfig::default(), None, "another server"),
            (
                DeploymentConfig {
                    replicas: 3,
                    ..pinned(&[3])
                },
                Some(3),
                "3 replicas",
            ),
            (
                DeploymentConfig {
                    on_demand: true,
                    ..pinned(&[3])
                },
                Some(3),
                "scale to zero",
            ),
        ] {
            let refused = refuses_deployment_config(&config, node).unwrap();
            assert!(refused.contains(says), "{refused}");
        }
    }
}
