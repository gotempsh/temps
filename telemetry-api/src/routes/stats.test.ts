// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, it, expect, mock } from "bun:test";
import type { Pool } from "pg";
import { createStatsRoutes } from "./stats.js";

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
  it("keeps only declared event/property pairs and never returns instance ids", async () => {
    const query = mock((sql: string) => {
      if (sql.includes("DISTINCT ON")) {
        return {
          rows: [
            { property: "sandboxes_bucket", value: "0", instances: "4" },
            { property: "sandboxes_bucket", value: "2-5", instances: "1" },
          ],
        };
      }
      return {
        rows: [
          { event_type: "sandbox_created", property: "backend", value: "docker", events: "9", instances: "3" },
          { event_type: "sandbox_created", property: "backend", value: "firecracker", events: "2", instances: "1" },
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
    expect(JSON.stringify(body)).not.toContain("inst_");
    // The event and property allowlists are bound as parameters, never
    // interpolated into the SQL.
    const [, params] = query.mock.calls[0] as unknown as [string, unknown[]];
    expect(params[0]).toContain("sandbox_created");
  });
});
