// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from "bun:test";
import {
  describeCopy,
  describeExperiment,
  describeMetric,
  describeSafety,
  parseIdList,
  parseList,
  parseRate,
  parseStatus,
} from "./experiments";

describe("experiment options", () => {
  test("parse lists, ids, rates and states", () => {
    expect(parseList(" control, test ,,")).toEqual(["control", "test"]);
    expect(parseIdList("3,4", "--secondary-goals")).toEqual([3, 4]);
    expect(parseRate("0.25", "--sample-rate")).toBe(0.25);
    expect(() => parseRate("-1", "--sample-rate")).toThrow("--sample-rate");
    expect(parseStatus("running")).toBe("running");
    expect(() => parseStatus("paused")).toThrow("--status must be one of");
  });
});

describe("describe", () => {
  test("an experiment reads as one line", () => {
    expect(
      describeExperiment({
        id: 5,
        project_id: 1,
        flag_id: 2,
        flag_key: "checkout-button",
        name: "Checkout button",
        hypothesis: null,
        status: "running",
        control_variant: "control",
        variants: ["control", "test"],
        primary_goal_id: 3,
        primary_funnel_id: null,
        secondary_goal_ids: [],
        exposure_sample_rate: 1,
        previous_exposure_sample_rate: 0,
        planned_days: 14,
        started_at: "2026-12-01T00:00:00Z",
        ends_at: "2026-12-15T00:00:00Z",
        stopped_at: null,
        stop_reason: null,
        stop_serve_control: false,
        replaced_rules: [],
        created_at: "2026-12-01T00:00:00Z",
        updated_at: "2026-12-01T00:00:00Z",
        results_path: "/projects/1/experiments/5/results",
      }),
    ).toBe(
      "#5 Checkout button [running] flag checkout-button: control vs test (control control) on goal 3",
    );
  });

  test("a metric lists each variant with its interval and lift", () => {
    expect(
      describeMetric({
        kind: "goal",
        goal_id: 3,
        funnel_id: null,
        name: "Signup",
        primary: true,
        enough_data: true,
        leader: "test",
        variants: [
          {
            variant: "control",
            is_control: true,
            exposed: 1000,
            converted: 100,
            conversion_rate: 0.1,
            rate_lower: 0.083,
            rate_upper: 0.12,
            lift_vs_control: null,
            probability_best: 0.001,
          },
          {
            variant: "test",
            is_control: false,
            exposed: 1000,
            converted: 150,
            conversion_rate: 0.15,
            rate_lower: 0.129,
            rate_upper: 0.174,
            lift_vs_control: 0.5,
            probability_best: 0.999,
          },
        ],
      }),
    ).toEqual([
      "Primary: Signup (leader: test)",
      "  control (control): 100/1000 = 10.0% [8.3%, 12.0%], 0.1% best",
      "  test: 150/1000 = 15.0% [12.9%, 17.4%], lift +50.0%, 99.9% best",
    ]);
  });

  test("safety settings say what each threshold means", () => {
    expect(
      describeSafety({
        project_id: 1,
        auto_stop: false,
        max_error_rate_increase: 0.02,
        max_p95_latency_increase: 0.25,
        min_exposed_per_variant: 100,
        is_default: true,
        updated_at: null,
      })[0],
    ).toBe("Automatic stop: off (defaults)");
  });
});

describe("run again", () => {
  const copy = (needs_fixing: string[]) =>
    ({
      experiment: { id: 9, name: "Checkout button (2)" },
      needs_fixing,
    }) as unknown as Parameters<typeof describeCopy>[0];

  test("a ready copy says how to start it", () => {
    expect(describeCopy(copy([]), 5)).toEqual([
      'Draft 9 "Checkout button (2)" copied from experiment 5',
      "Review it, then: temps analytics experiments start 9",
    ]);
  });

  test("a copy with gaps lists what to fix", () => {
    expect(
      describeCopy(copy(["Secondary goal 4 was deleted and was left out"]), 5),
    ).toEqual([
      'Draft 9 "Checkout button (2)" copied from experiment 5',
      "Fix before starting:",
      "  - Secondary goal 4 was deleted and was left out",
    ]);
  });
});
