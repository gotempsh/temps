// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { EngagementTracker, type EngagementData } from "./EngagementTracker";

/**
 * Engagement time is the time the visitor spent active on the page: each
 * second counts once, also after a switch to another window and while a
 * heartbeat request is on its way.
 */

let tracker: EngagementTracker;
let fetchMock: ReturnType<typeof vi.fn>;
let leave: ReturnType<typeof vi.fn<(data: EngagementData) => void>>;

const seconds = (count: number) => vi.advanceTimersByTimeAsync(count * 1000);
const act = () => document.dispatchEvent(new Event("scroll"));
const blur = () => window.dispatchEvent(new Event("blur"));
const focus = () => window.dispatchEvent(new Event("focus"));

function leavePage(): EngagementData {
  window.dispatchEvent(new Event("pagehide"));
  expect(leave).toHaveBeenCalledTimes(1);
  return leave.mock.calls[0][0];
}

beforeEach(() => {
  vi.useFakeTimers();
  fetchMock = vi.fn(async () => ({ ok: true }));
  vi.stubGlobal("fetch", fetchMock);
  vi.spyOn(document, "hasFocus").mockReturnValue(true);
  leave = vi.fn();
  tracker = new EngagementTracker({ basePath: "/api/_temps", onPageLeave: leave });
});

afterEach(() => {
  tracker.destroy();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("EngagementTracker engagement time", () => {
  it("keeps counting after the visitor comes back from another window", async () => {
    act();
    await seconds(5);
    blur();
    await seconds(3);
    focus();
    act();
    await seconds(20);

    expect(leavePage()).toMatchObject({
      engagement_time_seconds: 25,
      total_time_seconds: 28,
      is_engaged: true,
    });
  });

  it("counts the time before a heartbeat once when the page closes during the request", async () => {
    fetchMock.mockReturnValue(new Promise(() => {}));
    act();
    await seconds(25);
    act();
    await seconds(10);

    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(leavePage()).toMatchObject({ engagement_time_seconds: 35, total_time_seconds: 35 });
  });

  it("counts the time a slow heartbeat request takes", async () => {
    fetchMock.mockImplementation(() => new Promise((resolve) => setTimeout(resolve, 4000)));
    act();
    await seconds(25);
    act();
    await seconds(15);

    expect(leavePage()).toMatchObject({ engagement_time_seconds: 40, total_time_seconds: 40 });
  });

  it("does not count time in another window after a heartbeat", async () => {
    act();
    await seconds(25);
    act();
    await seconds(3);
    blur();
    await seconds(12);

    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(leavePage()).toMatchObject({ engagement_time_seconds: 28, total_time_seconds: 40 });
  });

  it("stops at the inactivity timeout and resumes with the next activity", async () => {
    act();
    await seconds(50);
    act();
    await seconds(10);

    expect(leavePage()).toMatchObject({ engagement_time_seconds: 40, total_time_seconds: 60 });
  });
});
