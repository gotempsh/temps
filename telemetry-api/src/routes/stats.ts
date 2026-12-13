// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Pool } from "pg";
import { countLatestInventory, countUsageBreakdowns } from "../db/usage.js";
import {
  breakdownTriples,
  INVENTORY_SUFFIX,
  inventoryPairs,
  isAllowedBreakdown,
  isAllowedInventory,
} from "../usage-contract.js";

const WEEKLY_DEFAULT = 4;
const WEEKLY_MAX = 26;

// `?weeks=` as a whole number in 1..=WEEKLY_MAX; anything else is the default.
export function parseWeeks(raw: string | null): number {
  if (raw === null || !/^\d{1,3}$/.test(raw)) return WEEKLY_DEFAULT;
  const n = parseInt(raw, 10);
  return n >= 1 && n <= WEEKLY_MAX ? n : WEEKLY_DEFAULT;
}

export function createStatsRoutes(pool: Pool) {
  return {
    // GET /v1/stats/weekly?weeks=4 — per ISO week (Monday start, UTC), counts
    // only, never an anonymous_id:
    //  - new_instances: instances whose first-ever active day (any event but
    //    the installer's cli_setup_step) falls in the week. A reinstall without
    //    the data directory is a new random id and counts again, which is why
    //    new_instances_returned (seen on 2+ distinct days) is reported too.
    //  - first_deploy_instances: instances whose first-ever successful deploy
    //    (first_deploy_succeeded, or deploy_succeeded from older versions)
    //    falls in the week.
    //  - deploy_*: raw event totals in the week.
    // The current week is partial (`partial: true`).
    async getWeekly(req: Request): Promise<Response> {
      const weeks = parseWeeks(new URL(req.url).searchParams.get("weeks"));
      const [fresh, firstDeploy, deploys] = await Promise.all([
        pool.query<{ week: string; new_instances: string; returned: string }>(
          `SELECT to_char(date_trunc('week', f.first_day), 'YYYY-MM-DD') AS week,
                  COUNT(*)::text AS new_instances,
                  COUNT(*) FILTER (WHERE f.days > 1)::text AS returned
           FROM (SELECT anonymous_id, MIN(day) AS first_day, COUNT(*) AS days
                 FROM telemetry_instance_days GROUP BY anonymous_id) f
           WHERE f.first_day >= date_trunc('week', CURRENT_DATE) - ($1::int * 7) * INTERVAL '1 day'
           GROUP BY 1`,
          [weeks - 1],
        ),
        pool.query<{ week: string; instances: string }>(
          `SELECT to_char(date_trunc('week', t.first_at), 'YYYY-MM-DD') AS week,
                  COUNT(*)::text AS instances
           FROM (SELECT anonymous_id, MIN(occurred_at) AS first_at
                 FROM telemetry_events
                 WHERE event_type IN ('first_deploy_succeeded', 'deploy_succeeded')
                 GROUP BY anonymous_id) t
           WHERE t.first_at >= date_trunc('week', CURRENT_DATE) - ($1::int * 7) * INTERVAL '1 day'
           GROUP BY 1`,
          [weeks - 1],
        ),
        pool.query<{ week: string; event_type: string; events: string }>(
          `SELECT to_char(date_trunc('week', occurred_at), 'YYYY-MM-DD') AS week,
                  event_type, COUNT(*)::text AS events
           FROM telemetry_events
           WHERE event_type IN ('deploy_attempted', 'deploy_succeeded', 'deploy_failed')
             AND occurred_at >= date_trunc('week', CURRENT_DATE) - ($1::int * 7) * INTERVAL '1 day'
           GROUP BY 1, 2`,
          [weeks - 1],
        ),
      ]);

      const byWeek = new Map<string, {
        week: string;
        partial: boolean;
        new_instances: number;
        new_instances_returned: number;
        first_deploy_instances: number;
        deploy_attempted: number;
        deploy_succeeded: number;
        deploy_failed: number;
      }>();
      const now = new Date();
      const monday = new Date(Date.UTC(now.getUTCFullYear(), now.getUTCMonth(), now.getUTCDate()));
      monday.setUTCDate(monday.getUTCDate() - ((monday.getUTCDay() + 6) % 7));
      for (let i = weeks - 1; i >= 0; i--) {
        const d = new Date(monday);
        d.setUTCDate(d.getUTCDate() - i * 7);
        const week = d.toISOString().slice(0, 10);
        byWeek.set(week, {
          week, partial: i === 0, new_instances: 0, new_instances_returned: 0,
          first_deploy_instances: 0, deploy_attempted: 0, deploy_succeeded: 0, deploy_failed: 0,
        });
      }
      for (const r of fresh.rows) {
        const w = byWeek.get(r.week);
        if (w) {
          w.new_instances = parseInt(r.new_instances, 10);
          w.new_instances_returned = parseInt(r.returned, 10);
        }
      }
      for (const r of firstDeploy.rows) {
        const w = byWeek.get(r.week);
        if (w) w.first_deploy_instances = parseInt(r.instances, 10);
      }
      for (const r of deploys.rows) {
        const w = byWeek.get(r.week);
        if (!w) continue;
        if (r.event_type === "deploy_attempted") w.deploy_attempted = parseInt(r.events, 10);
        else if (r.event_type === "deploy_succeeded") w.deploy_succeeded = parseInt(r.events, 10);
        else if (r.event_type === "deploy_failed") w.deploy_failed = parseInt(r.events, 10);
      }

      return Response.json({ weeks: [...byWeek.values()] });
    },

    // GET /v1/stats/usage — how installs use each feature (30 days).
    // `breakdowns`: per event and allowlisted property, events and distinct
    // instances per label. `inventory`: from each instance's latest
    // heartbeat, how many instances sit in each count band of each feature.
    // Counts only; never an anonymous_id.
    async getUsage(_req: Request): Promise<Response> {
      const [breakdown, inventory] = await Promise.all([
        countUsageBreakdowns(pool, breakdownTriples()),
        countLatestInventory(pool, inventoryPairs()),
      ]);

      // The queries already match only listed values; check again here so
      // the response never depends on the SQL alone.
      const breakdowns = breakdown
        .filter((r) => isAllowedBreakdown(r.event_type, r.property, r.value))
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
        inventory: inventory
          .filter((r) => isAllowedInventory(r.property, r.value))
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
