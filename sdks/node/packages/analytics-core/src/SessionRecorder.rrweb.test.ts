// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { unpack } from "@rrweb/packer";
import { afterEach, expect, it, vi } from "vitest";
import { SessionRecorder } from "./SessionRecorder";

/**
 * With the real rrweb, which the other recorder tests mock: the snapshot that
 * repairs a replay after a lost upload is a page URL and a full copy of the
 * page as it is now.
 */
interface RecordedEvent {
  type: number;
  timestamp: number;
  data: { href?: string };
}

let recorder: SessionRecorder | undefined;

afterEach(() => {
  recorder?.destroy();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  window.history.replaceState({}, "", "/");
});

it("sends the page again after an upload failed", async () => {
  const delivered: RecordedEvent[] = [];
  let status = 201;
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string, init: { body: string }) => {
      if (String(url).endsWith("/events") && status === 201) {
        const packed = atob((JSON.parse(init.body) as { events: string }).events);
        const batch = unpack(packed) as unknown as Record<string, RecordedEvent>;
        for (const [key, event] of Object.entries(batch)) if (key !== "v") delivered.push(event);
      }
      return { status, ok: status === 201 };
    }),
  );
  vi.spyOn(console, "warn").mockImplementation(() => {});
  document.body.innerHTML = "<p id='text'>first</p>";
  const text = document.getElementById("text") as HTMLElement;

  vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "Date"] });
  recorder = new SessionRecorder({ enabled: true, idleTimeout: 0 });
  const change = async (value: string): Promise<void> => {
    text.textContent = value;
    await new Promise((resolve) => setTimeout(resolve, 0));
  };
  await vi.waitFor(() => expect(recorder?.getSessionId()).toBeTruthy());
  await change("second");
  await vi.advanceTimersByTimeAsync(10_000);
  await vi.waitFor(() => expect(delivered.length).toBeGreaterThan(0));
  const snapshots = (): RecordedEvent[] => delivered.filter((event) => event.type === 2);
  expect(snapshots()).toHaveLength(1);

  // A minute of changes that arrive needs no second copy.
  await vi.advanceTimersByTimeAsync(60_000);
  await change("third");
  await vi.advanceTimersByTimeAsync(10_000);
  await vi.waitFor(() => expect(JSON.stringify(delivered)).toContain("third"));
  expect(snapshots()).toHaveLength(1);

  status = 500;
  await change("lost");
  await vi.advanceTimersByTimeAsync(10_000);
  await change("the page after the failure");
  status = 201;
  await vi.advanceTimersByTimeAsync(30_000);
  await vi.waitFor(() => expect(snapshots()).toHaveLength(2));

  const last = delivered.findLastIndex((event) => event.type === 2);
  expect(JSON.stringify(delivered[last].data)).toContain("the page after the failure");
  expect(delivered[last - 1]).toMatchObject({ type: 4, data: { href: window.location.href } });
});
