// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, it, expect, mock } from "bun:test";
import type { Pool } from "pg";
import { createStatsRoutes, parseWeeks } from "./stats.js";

describe("GET /v1/stats/funnel", () => {
  it("returns per-instance counts without instance identifiers", async () => {
    const pool = {
      query: mock(() => ({
        rows: [
          { anonymous_id: "inst_secret_1", attempted: "3", succeeded: "2", failed: "1" },
          { anonymous_id: "inst_secret_2", attempted: "1", succeeded: "0", failed: "1" },
        ],
      })),
    } as unknown as Pool;

    const res = await createStatsRoutes(pool).getFunnel(new Request("http://localhost/v1/stats/funnel"));
    const body = await res.json();

    expect(JSON.stringify(body)).not.toContain("inst_secret");
    expect(body.cohorts).toEqual([
      { attempted: 3, succeeded: 2, failed: 1 },
      { attempted: 1, succeeded: 0, failed: 1 },
    ]);
    expect(body.total_instances_with_deploys).toBe(2);
    expect(body.instances_with_at_least_one_success).toBe(1);
    expect(body.instances_that_never_succeeded).toBe(1);
  });
});

describe("GET /v1/stats/usage", () => {
  it("returns only listed values and never instance ids", async () => {
    const query = mock((sql: string) => {
      if (sql.includes("DISTINCT ON")) {
        return {
          rows: [
            { property: "sandboxes_bucket", value: "0", instances: "4" },
            { property: "sandboxes_bucket", value: "2-5", instances: "1" },
            // Posted by a client, not a band: dropped.
            { property: "sandboxes_bucket", value: "tenant.example.test", instances: "1" },
            // Not an inventory key: dropped.
            { property: "hostname_bucket", value: "0", instances: "1" },
          ],
        };
      }
      return {
        rows: [
          { event_type: "sandbox_created", property: "backend", value: "docker", events: "9", instances: "3" },
          { event_type: "sandbox_created", property: "backend", value: "firecracker", events: "2", instances: "1" },
          // Free text under a known event and property: dropped.
          { event_type: "sandbox_created", property: "backend", value: "private.example.test", events: "1", instances: "1" },
          // Declared for another event only: dropped.
          { event_type: "sandbox_created", property: "failure_code", value: "timeout", events: "1", instances: "1" },
        ],
      };
    });
    const pool = { query } as unknown as Pool;

    const res = await createStatsRoutes(pool).getUsage(new Request("http://localhost/v1/stats/usage"));
    const body = await res.json();

    expect(body.breakdowns).toEqual([
      { event: "sandbox_created", property: "backend", value: "docker", events: 9, instances: 3 },
      { event: "sandbox_created", property: "backend", value: "firecracker", events: 2, instances: 1 },
    ]);
    expect(body.inventory).toEqual([
      { feature: "sandboxes", bucket: "0", instances: 4 },
      { feature: "sandboxes", bucket: "2-5", instances: 1 },
    ]);
    const serialized = JSON.stringify(body);
    expect(serialized).not.toContain("inst_");
    expect(serialized).not.toContain("example.test");

    // The allowed values are bound as parameters, never interpolated, and
    // the query only counts rows that match one of them.
    const [sql, params] = query.mock.calls.find(([sql]) => !String(sql).includes("DISTINCT ON")) as unknown as [
      string,
      string[][],
    ];
    expect(sql).toContain("JOIN allowed");
    const [events, properties, values] = params;
    const index = events.findIndex((event, i) => event === "sandbox_created" && properties[i] === "backend" && values[i] === "docker");
    expect(index).toBeGreaterThan(-1);
    expect(values).not.toContain("private.example.test");
  });
});

describe("GET /v1/stats/weekly", () => {
  it("returns zero-filled weekly counts and never instance ids", async () => {
    const monday = new Date();
    monday.setUTCDate(monday.getUTCDate() - ((monday.getUTCDay() + 6) % 7));
    const thisWeek = monday.toISOString().slice(0, 10);
    const query = mock((sql: string) => {
      if (sql.includes("telemetry_instance_days")) {
        return { rows: [{ week: thisWeek, new_instances: "5", returned: "3" }] };
      }
      if (sql.includes("MIN(occurred_at)")) {
        return { rows: [{ week: thisWeek, instances: "2" }] };
      }
      return {
        rows: [
          { week: thisWeek, event_type: "deploy_attempted", events: "9" },
          { week: thisWeek, event_type: "deploy_succeeded", events: "6" },
          { week: "1999-01-04", event_type: "deploy_failed", events: "99" },
        ],
      };
    });
    const pool = { query } as unknown as Pool;

    const res = await createStatsRoutes(pool).getWeekly(
      new Request("http://localhost/v1/stats/weekly?weeks=3"),
    );
    const body = await res.json();

    expect(body.weeks).toHaveLength(3);
    expect(body.weeks[0]).toMatchObject({ new_instances: 0, first_deploy_instances: 0, partial: false });
    expect(body.weeks[2]).toEqual({
      week: thisWeek, partial: true, new_instances: 5, new_instances_returned: 3,
      first_deploy_instances: 2, deploy_attempted: 9, deploy_succeeded: 6, deploy_failed: 0,
    });
    expect(JSON.stringify(body)).not.toContain("anonymous_id");
  });

  it("bounds the weeks parameter", () => {
    expect(parseWeeks(null)).toBe(4);
    expect(parseWeeks("8")).toBe(8);
    expect(parseWeeks("0")).toBe(4);
    expect(parseWeeks("27")).toBe(4);
    expect(parseWeeks("abc")).toBe(4);
    expect(parseWeeks("-1")).toBe(4);
  });
});
