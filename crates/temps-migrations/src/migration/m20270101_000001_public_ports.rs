// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Public TCP and UDP ports for workloads (ADR-142).
//!
//! Three tables, all empty after the upgrade: nothing is opened and no
//! existing row changes.
//!
//! - `public_port_pools`: the ports an administrator opened on a server and
//!   the address they are published on. A table rather than columns on
//!   `nodes`, because the control plane has no `nodes` row; `node_id` is NULL
//!   for it, as in `compose_placements` and `deployment_containers`.
//! - `workload_public_ports`: one row per claimed port. The unique index is
//!   what settles two workloads claiming one port at the same time. A claim
//!   goes with its environment, and with the server it is on.
//! - `public_port_handovers`: the containers a deployment stopped to take a
//!   claimed port over, from before they stop until the deployment settles.
//!   A control plane killed in between starts them again from this row.
//!
//! `down` drops all three. Containers already running keep the ports they
//! were created with.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
CREATE TABLE IF NOT EXISTS public_port_pools (
 id serial PRIMARY KEY,
 -- NULL is the control plane.
 node_id integer REFERENCES nodes(id) ON DELETE CASCADE,
 ranges jsonb NOT NULL DEFAULT '[]'::jsonb,
 -- NULL publishes on the server's own default-route address.
 publish_address text,
 -- What clients are told to dial; NULL shows the publish address.
 public_address text,
 created_at timestamptz NOT NULL DEFAULT now(),
 updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS public_port_pools_server
 ON public_port_pools (COALESCE(node_id, 0));

CREATE TABLE IF NOT EXISTS workload_public_ports (
 id bigserial PRIMARY KEY,
 workload_kind text NOT NULL,
 workload_id bigint NOT NULL,
 project_id integer NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
 environment_id integer REFERENCES environments(id) ON DELETE CASCADE,
 node_id integer REFERENCES nodes(id) ON DELETE CASCADE,
 transport text NOT NULL CHECK (transport IN ('tcp', 'udp')),
 public_port integer NOT NULL CHECK (public_port BETWEEN 1 AND 65535),
 container_port integer NOT NULL CHECK (container_port BETWEEN 1 AND 65535),
 -- The Compose service; NULL for an image deployment.
 service_name text,
 name text NOT NULL,
 state text NOT NULL DEFAULT 'pending'
  CHECK (state IN ('pending', 'active', 'failed', 'releasing')),
 state_reason text,
 -- The deployment that last took the port up. NULL means no container was
 -- ever asked to publish it, so the row can go without a redeploy. No
 -- foreign key: a deployment row that is gone must not read as "never
 -- published".
 deployment_id integer,
 created_at timestamptz NOT NULL DEFAULT now(),
 updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS workload_public_ports_port
 ON workload_public_ports (COALESCE(node_id, 0), transport, public_port);
CREATE INDEX IF NOT EXISTS workload_public_ports_workload
 ON workload_public_ports (workload_kind, workload_id);
CREATE INDEX IF NOT EXISTS workload_public_ports_environment
 ON workload_public_ports (environment_id) WHERE environment_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS workload_public_ports_project
 ON workload_public_ports (project_id);

CREATE TABLE IF NOT EXISTS public_port_handovers (
 environment_id integer PRIMARY KEY REFERENCES environments(id) ON DELETE CASCADE,
 deployment_id integer NOT NULL,
 node_id integer REFERENCES nodes(id) ON DELETE CASCADE,
 container_ids jsonb NOT NULL,
 started_at timestamptz NOT NULL DEFAULT now()
);
"#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
DROP TABLE IF EXISTS public_port_handovers;
DROP TABLE IF EXISTS workload_public_ports;
DROP TABLE IF EXISTS public_port_pools;
"#,
            )
            .await?;
        Ok(())
    }
}
