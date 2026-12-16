// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// Data access for the usage statistics. The route decides which values may be
// returned; these queries only count rows that match one of them, so an
// unlisted value is never read back out of the database.

import type { Pool } from "pg";

export interface BreakdownRow {
  event_type: string;
  property: string;
  value: string;
  events: string;
  instances: string;
}

export interface InventoryRow {
  property: string;
  value: string;
  instances: string;
}

/** Events and distinct instances per allowed (event, property, value), 30 days. */
export async function countUsageBreakdowns(
  pool: Pool,
  allowed: { events: string[]; properties: string[]; values: string[] },
): Promise<BreakdownRow[]> {
  const { rows } = await pool.query<BreakdownRow>(
    `WITH allowed(event_type, property, value) AS (
       SELECT * FROM unnest($1::text[], $2::text[], $3::text[])
     )
     SELECT e.event_type, p.key AS property, p.value,
            COUNT(*)::text AS events,
            COUNT(DISTINCT e.anonymous_id)::text AS instances
     FROM telemetry_events e
     CROSS JOIN LATERAL jsonb_each_text(e.properties) AS p(key, value)
     JOIN allowed a
       ON a.event_type = e.event_type AND a.property = p.key AND a.value = p.value
     WHERE e.event_type = ANY($1)
       AND e.occurred_at >= NOW() - INTERVAL '30 days'
     GROUP BY 1, 2, 3`,
    [allowed.events, allowed.properties, allowed.values],
  );
  return rows;
}

/** Instances per allowed (inventory key, band), from each instance's latest snapshot. */
export async function countLatestInventory(
  pool: Pool,
  allowed: { properties: string[]; values: string[] },
): Promise<InventoryRow[]> {
  const { rows } = await pool.query<InventoryRow>(
    `WITH allowed(property, value) AS (
       SELECT * FROM unnest($1::text[], $2::text[])
     )
     SELECT p.key AS property, p.value, COUNT(*)::text AS instances
     FROM (
       SELECT DISTINCT ON (anonymous_id) properties
       FROM telemetry_events
       WHERE event_type IN ('instance_heartbeat', 'instance_started')
         AND occurred_at >= NOW() - INTERVAL '30 days'
       ORDER BY anonymous_id, occurred_at DESC
     ) latest
     CROSS JOIN LATERAL jsonb_each_text(latest.properties) AS p(key, value)
     JOIN allowed a ON a.property = p.key AND a.value = p.value
     GROUP BY 1, 2`,
    [allowed.properties, allowed.values],
  );
  return rows;
}
