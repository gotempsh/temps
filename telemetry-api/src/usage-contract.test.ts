// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, it } from "bun:test";
import {
  breakdownTriples,
  INVENTORY_BANDS,
  INVENTORY_SUFFIX,
  isAllowedBreakdown,
  isAllowedInventory,
  USAGE_EVENTS,
} from "./usage-contract.js";

describe("usage contract", () => {
  it("covers every closed property of the new events", () => {
    expect(Object.keys(USAGE_EVENTS.sandbox_create_failed).sort()).toEqual([
      "failure_code",
      "lifecycle",
      "origin",
      "seed",
    ]);
    expect(Object.keys(USAGE_EVENTS.dns_managed_domain_added).sort()).toEqual([
      "auto_manage",
      "hostname_mode",
      "provider",
      "proxied_by_default",
      "sync_generated_records",
    ]);
    expect(USAGE_EVENTS.deploy_failed.trigger).toContain("git_push");
  });

  it("accepts only listed values", () => {
    expect(isAllowedBreakdown("dns_provider_added", "provider", "cloudflare")).toBe(true);
    expect(isAllowedBreakdown("dns_provider_added", "provider", "dns.example.test")).toBe(false);
    expect(isAllowedBreakdown("dns_provider_added", "hostname", "cloudflare")).toBe(false);
    expect(isAllowedBreakdown("deploy_failed", "reason", "build")).toBe(false);
    expect(isAllowedInventory("sandboxes_bucket", "2-5")).toBe(true);
    expect(isAllowedInventory("sandboxes_bucket", "3")).toBe(false);
  });

  it("lists only band-valued inventory keys and nothing that can carry text", () => {
    for (const [key, bands] of Object.entries(INVENTORY_BANDS)) {
      expect(key.endsWith(INVENTORY_SUFFIX)).toBe(true);
      expect(bands).toEqual(["0", "1", "2-5", "6-20", "21-100", ">100"]);
    }
    const { events, properties, values } = breakdownTriples();
    expect(events.length).toBe(properties.length);
    expect(values.length).toBe(events.length);
    for (const value of values) {
      expect(value).toMatch(/^[a-z0-9_<>=.-]+$/);
    }
  });
});
