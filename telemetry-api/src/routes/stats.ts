// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Pool } from "pg";

// Properties the usage breakdown groups each event by. Every one is a closed
// label in the Rust binary (`temps_core::telemetry::usage` and
// `telemetry::contract`), so grouping by value stays low-cardinality. Only
// these pairs are read: an unknown or free-form property never reaches a
// dashboard through this endpoint.
export const USAGE_BREAKDOWNS: Readonly<Record<string, readonly string[]>> = {
  sandbox_created: ["backend", "lifecycle", "origin", "seed", "placement", "egress", "timeout_bucket", "attached_to_project"],
  sandbox_create_failed: ["origin", "seed", "failure_code"],
  sandbox_destroyed: ["reason", "lifecycle", "placement", "age_bucket"],
  dns_provider_added: ["provider", "record_scope"],
  dns_provider_validation_failed: ["provider", "failure_code"],
  dns_managed_domain_added: ["provider", "hostname_mode", "auto_manage", "sync_generated_records"],
  deploy_attempted: ["trigger", "source_type"],
  deploy_succeeded: ["trigger", "duration_bucket"],
  deploy_failed: ["trigger", "failure_stage", "failure_code", "duration_bucket"],
  backup_succeeded: ["engine", "duration_bucket", "size_bucket"],
  backup_failed: ["engine", "failure_code"],
  restore_succeeded: ["mode", "duration_bucket"],
  restore_failed: ["mode", "failure_code"],
  ssl_certificate_issued: ["verification_method", "renewal", "automatic"],
  ssl_certificate_failed: ["stage", "verification_method", "failure_code"],
  worker_node_joined: ["role"],
  worker_node_join_failed: ["failure_code"],
};

// Suffix of the feature inventory keys on instance_started and
// instance_heartbeat (`FEATURE_INVENTORY_KEYS` in the Rust binary).
export const INVENTORY_SUFFIX = "_bucket";

interface BreakdownRow {
  event_type: string;
  property: string;
  value: string;
  events: string;
  instances: string;
}

interface InventoryRow {
  property: string;
  value: string;
  instances: string;
}

export function createStatsRoutes(pool: Pool) {
  return {
    // GET /v1/stats/usage — how installs use each feature (30 days).
    // `breakdowns`: per event and allowlisted property, events and distinct
    // instances per label. `inventory`: from each instance's latest
    // heartbeat, how many instances sit in each count band of each feature.
    // Counts only; never an anonymous_id.
    async getUsage(_req: Request): Promise<Response> {
      const events = Object.keys(USAGE_BREAKDOWNS);
      const properties = [...new Set(Object.values(USAGE_BREAKDOWNS).flat())];
      const [breakdown, inventory] = await Promise.all([
        pool.query<BreakdownRow>(
          `SELECT e.event_type, p.key AS property, p.value,
                  COUNT(*)::text AS events,
                  COUNT(DISTINCT e.anonymous_id)::text AS instances
           FROM telemetry_events e,
                LATERAL jsonb_each_text(e.properties) AS p(key, value)
           WHERE e.event_type = ANY($1)
             AND p.key = ANY($2)
             AND e.occurred_at >= NOW() - INTERVAL '30 days'
           GROUP BY 1, 2, 3`,
          [events, properties],
        ),
        pool.query<InventoryRow>(
          `SELECT p.key AS property, p.value,
                  COUNT(*)::text AS instances
           FROM (
             SELECT DISTINCT ON (anonymous_id) properties
             FROM telemetry_events
             WHERE event_type IN ('instance_heartbeat', 'instance_started')
               AND occurred_at >= NOW() - INTERVAL '30 days'
             ORDER BY anonymous_id, occurred_at DESC
           ) latest,
           LATERAL jsonb_each_text(latest.properties) AS p(key, value)
           WHERE p.key LIKE '%' || $1
           GROUP BY 1, 2`,
          [INVENTORY_SUFFIX],
        ),
      ]);

      // The query cannot pair keys with events; keep only declared pairs.
      const breakdowns = breakdown.rows
        .filter((r) => USAGE_BREAKDOWNS[r.event_type]?.includes(r.property))
        .map((r) => ({
          event: r.event_type,
          property: r.property,
          value: r.value,
          events: parseInt(r.events, 10),
          instances: parseInt(r.instances, 10),
        }))
        .sort((a, b) =>
          a.event.localeCompare(b.event) || a.property.localeCompare(b.property) || b.events - a.events,
        );

      return Response.json({
        window: "last_30_days",
        breakdowns,
        inventory: inventory.rows
          .map((r) => ({
            feature: r.property.slice(0, -INVENTORY_SUFFIX.length),
            bucket: r.value,
            instances: parseInt(r.instances, 10),
          }))
          .sort((a, b) => a.feature.localeCompare(b.feature) || b.instances - a.instances),
      });
    },

    // GET /v1/stats/overview — aggregate product health numbers
    async getOverview(_req: Request): Promise<Response> {
      const { rows } = await pool.query<{
        event_type: string;
        count: string;
      }>(`
        SELECT event_type, COUNT(*)::text AS count
        FROM telemetry_events
        WHERE occurred_at >= NOW() - INTERVAL '30 days'
        GROUP BY event_type
        ORDER BY count DESC
      `);

      const counts: Record<string, number> = {};
      for (const row of rows) {
        counts[row.event_type] = parseInt(row.count, 10);
      }

      // Derived product health metrics
      const attempted = counts["deploy_attempted"] ?? 0;
      const succeeded = counts["deploy_succeeded"] ?? 0;
      const failed = counts["deploy_failed"] ?? 0;
      const deploySuccessRate =
        attempted > 0 ? Math.round((succeeded / attempted) * 100) : null;

      return Response.json({
        window: "last_30_days",
        event_counts: counts,
        derived: {
          deploy_success_rate_pct: deploySuccessRate,
          deploy_attempted: attempted,
          deploy_succeeded: succeeded,
          deploy_failed: failed,
        },
      });
    },

    // GET /v1/stats/active-instances — daily/weekly/monthly active instances
    async getActiveInstances(_req: Request): Promise<Response> {
      const [dai, wai, mai] = await Promise.all([
        pool.query<{ count: string }>(
          `SELECT COUNT(DISTINCT anonymous_id)::text AS count
           FROM telemetry_instance_days
           WHERE day = CURRENT_DATE`
        ),
        pool.query<{ count: string }>(
          `SELECT COUNT(DISTINCT anonymous_id)::text AS count
           FROM telemetry_instance_days
           WHERE day >= CURRENT_DATE - INTERVAL '7 days'`
        ),
        pool.query<{ count: string }>(
          `SELECT COUNT(DISTINCT anonymous_id)::text AS count
           FROM telemetry_instance_days
           WHERE day >= CURRENT_DATE - INTERVAL '30 days'`
        ),
      ]);

      return Response.json({
        daily_active_instances: parseInt(dai.rows[0]?.count ?? "0", 10),
        weekly_active_instances: parseInt(wai.rows[0]?.count ?? "0", 10),
        monthly_active_instances: parseInt(mai.rows[0]?.count ?? "0", 10),
      });
    },

    // GET /v1/stats/funnel — deployment success funnel, one cohort per instance.
    // Public and unauthenticated, so cohorts carry counts only: never the
    // instance's anonymous_id, which ingest accepts as an identity and would
    // let anyone write events (and countries) on an instance's behalf.
    async getFunnel(_req: Request): Promise<Response> {
      const { rows } = await pool.query<{
        anonymous_id: string;
        attempted: string;
        succeeded: string;
        failed: string;
      }>(`
        SELECT
          anonymous_id,
          COUNT(*) FILTER (WHERE event_type = 'deploy_attempted')::text AS attempted,
          COUNT(*) FILTER (WHERE event_type = 'deploy_succeeded')::text AS succeeded,
          COUNT(*) FILTER (WHERE event_type = 'deploy_failed')::text    AS failed
        FROM telemetry_events
        WHERE event_type IN ('deploy_attempted','deploy_succeeded','deploy_failed')
          AND occurred_at >= NOW() - INTERVAL '30 days'
        GROUP BY anonymous_id
        ORDER BY attempted DESC
        LIMIT 1000
      `);

      const cohorts = rows.map((r) => ({
        attempted: parseInt(r.attempted, 10),
        succeeded: parseInt(r.succeeded, 10),
        failed: parseInt(r.failed, 10),
      }));

      const neverSucceeded = cohorts.filter(
        (c) => c.attempted > 0 && c.succeeded === 0
      ).length;
      const atLeastOneSuccess = cohorts.filter((c) => c.succeeded > 0).length;

      return Response.json({
        window: "last_30_days",
        total_instances_with_deploys: cohorts.length,
        instances_with_at_least_one_success: atLeastOneSuccess,
        instances_that_never_succeeded: neverSucceeded,
        cohorts,
      });
    },

    // GET /v1/stats/countries — distinct active instances per country (30d).
    // Uses the denormalized instance-day table; "unknown" buckets instances
    // with no resolvable country (private IP, missing geo DB, etc.).
    async getCountries(_req: Request): Promise<Response> {
      const { rows } = await pool.query<{ country: string | null; instances: string }>(`
        SELECT country, COUNT(DISTINCT anonymous_id)::text AS instances
        FROM telemetry_instance_days
        WHERE day >= CURRENT_DATE - INTERVAL '30 days'
        GROUP BY country
        ORDER BY instances DESC
      `);

      return Response.json({
        window: "last_30_days",
        countries: rows.map((r) => ({
          country: r.country ?? "unknown",
          instances: parseInt(r.instances, 10),
        })),
      });
    },
  };
}
