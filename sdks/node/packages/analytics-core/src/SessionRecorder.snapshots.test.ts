// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

/**
 * When a full snapshot is taken. rrweb is mocked: a test emits events with the
 * timestamps it wants, and `takeFullSnapshot` emits a page URL and a snapshot
 * like the real one.
 */
type Emit = (event: unknown) => void;
const rrweb = vi.hoisted(() => ({
  options: [] as Array<Record<string, unknown>>,
  takeFullSnapshot: vi.fn(),
  nodes: [] as Element[],
}));

vi.mock("rrweb", () => ({
  record: Object.assign(
    (options: Record<string, unknown>) => {
      rrweb.options.push(options);
      return vi.fn();
    },
    {
      takeFullSnapshot: rrweb.takeFullSnapshot,
      mirror: { getNode: (id: number) => rrweb.nodes[id] ?? null },
    },
  ),
}));
vi.mock("@rrweb/packer", () => ({ pack: (events: unknown) => JSON.stringify(events) }));

import { SessionRecorder } from "./SessionRecorder";

const SECOND = 1000;
const live: SessionRecorder[] = [];
let fetchMock: ReturnType<typeof vi.fn>;
let emit: Emit;

function snapshot(): void {
  emit({ type: 4, timestamp: Date.now(), data: { href: window.location.href } });
  emit({ type: 2, timestamp: Date.now(), data: {} });
}

function change(data: Record<string, unknown> = { source: 0 }): void {
  emit({ type: 3, timestamp: Date.now(), data });
}

/** A recorder whose first snapshot has just been taken and delivered. */
async function start(options: Record<string, unknown> = {}): Promise<SessionRecorder> {
  const recorder = new SessionRecorder({ enabled: true, idleTimeout: 0, ...options });
  live.push(recorder);
  await vi.waitFor(() => expect(rrweb.options).toHaveLength(1));
  emit = rrweb.options[0].emit as Emit;
  snapshot();
  await vi.advanceTimersByTimeAsync(10 * SECOND);
  return recorder;
}

/** Change the page once a second for `seconds`. */
async function runFor(seconds: number): Promise<void> {
  for (let i = 0; i < seconds; i++) {
    await vi.advanceTimersByTimeAsync(SECOND);
    change();
  }
}

beforeEach(() => {
  rrweb.options.length = 0;
  rrweb.nodes.length = 0;
  rrweb.takeFullSnapshot.mockReset().mockImplementation(snapshot);
  vi.useFakeTimers();
  fetchMock = vi.fn().mockResolvedValue({ status: 201, ok: true });
  vi.stubGlobal("fetch", fetchMock);
  vi.stubGlobal("navigator", { userAgent: "test", language: "en", sendBeacon: undefined });
  vi.spyOn(console, "warn").mockImplementation(() => {});
});

afterEach(() => {
  for (const recorder of live) recorder.destroy();
  live.length = 0;
  vi.restoreAllMocks();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  localStorage.clear();
  document.body.innerHTML = "";
  window.history.replaceState({}, "", "/");
});

describe("how often rrweb takes a full snapshot", () => {
  it("is every 5 minutes or 1,000 events by default", async () => {
    await start();
    expect(rrweb.options[0]).toMatchObject({ checkoutEveryNms: 300000, checkoutEveryNth: 1000 });
  });

  it("is what the app asked for when it did", async () => {
    await start({ checkoutEveryNms: 30000, checkoutEveryNth: 200 });
    expect(rrweb.options[0]).toMatchObject({ checkoutEveryNms: 30000, checkoutEveryNth: 200 });
  });

  it("stays at 30 seconds with recordCanvas, whose content only snapshots show", async () => {
    await start({ recordCanvas: true });
    expect(rrweb.options[0]).toMatchObject({ checkoutEveryNms: 30000, checkoutEveryNth: 200 });
  });
});

describe("a snapshot taken early", () => {
  it("never happens while uploads arrive and the events tell the whole story", async () => {
    await start();
    await runFor(290);
    expect(rrweb.takeFullSnapshot).not.toHaveBeenCalled();
  });

  it("follows the first failed attempt of every batch", async () => {
    await start();
    await runFor(60);
    fetchMock.mockResolvedValue({ status: 500, ok: false });
    // If that batch is dropped later, what was recorded since still plays on a
    // page that is right.
    await runFor(11);
    expect(rrweb.takeFullSnapshot).toHaveBeenCalledTimes(1);

    // While the server stays down any snapshot can be lost too: one for each
    // batch, and one every 30 seconds.
    await runFor(120);
    const whileDown = rrweb.takeFullSnapshot.mock.calls.length;
    expect(whileDown).toBeGreaterThanOrEqual(4);
    expect(whileDown).toBeLessThanOrEqual(8);

    // One more once it is back, then the normal interval again.
    fetchMock.mockResolvedValue({ status: 201, ok: true });
    await runFor(60);
    const afterRecovery = rrweb.takeFullSnapshot.mock.calls.length;
    expect(afterRecovery - whileDown).toBeLessThanOrEqual(2);
    await runFor(200);
    expect(rrweb.takeFullSnapshot).toHaveBeenCalledTimes(afterRecovery);
  });

  it("starts what is delivered after a dropped batch, without waiting 30 seconds", async () => {
    await start();
    await runFor(60);
    const postedEvents = (): Array<Array<{ type: number }>> =>
      fetchMock.mock.calls
        .filter(([url]) => String(url).endsWith("/events"))
        .map(([, init]) =>
          JSON.parse(atob((JSON.parse((init as { body: string }).body) as { events: string }).events)),
        );
    fetchMock.mockResolvedValue({ status: 500, ok: false });
    // Long enough for two batches to be dropped after five attempts each.
    await runFor(150);
    fetchMock.mockClear();
    fetchMock.mockResolvedValue({ status: 201, ok: true });
    await runFor(60);
    const firstDelivered = postedEvents()[0];
    const snapshotAt = firstDelivered.findIndex((event) => event.type === 2);
    expect(snapshotAt).toBeGreaterThanOrEqual(0);
    expect(snapshotAt).toBeLessThanOrEqual(3);
  });

  it("replaces a snapshot that was itself in the failed batch", async () => {
    // The page URL and the snapshot fill the batch, in one millisecond.
    fetchMock.mockImplementation(async (url: string) =>
      String(url).endsWith("/events") ? { status: 500, ok: false } : { status: 201, ok: true },
    );
    live.push(new SessionRecorder({ enabled: true, idleTimeout: 0, batchSize: 2 }));
    await vi.waitFor(() => expect(rrweb.options).toHaveLength(1));
    emit = rrweb.options[0].emit as Emit;
    await vi.advanceTimersByTimeAsync(1);
    snapshot();
    await vi.advanceTimersByTimeAsync(100);
    change();
    expect(rrweb.takeFullSnapshot).toHaveBeenCalledTimes(1);
  });

  it("follows a request that failed offline", async () => {
    await start();
    await runFor(60);
    fetchMock.mockRejectedValueOnce(new TypeError("Failed to fetch"));
    await runFor(11);
    expect(rrweb.takeFullSnapshot).toHaveBeenCalledTimes(1);
  });

  it("does not wait for the answer of a server that hangs", async () => {
    await start();
    await runFor(60);
    fetchMock.mockImplementation(() => new Promise(() => {}));
    await runFor(25);
    expect(rrweb.takeFullSnapshot).toHaveBeenCalledTimes(1);
  });

  it("follows events dropped from a full buffer", async () => {
    await start({ batchSize: 100000, flushInterval: 10 * 60 * SECOND, maxBufferedEvents: 50 });
    await runFor(45);
    expect(rrweb.takeFullSnapshot).not.toHaveBeenCalled();
    await runFor(10);
    expect(rrweb.takeFullSnapshot).toHaveBeenCalled();
  });

  it("follows an unload that did not happen, whose last batch has no confirmation", async () => {
    await start();
    await runFor(60);
    window.dispatchEvent(new Event("beforeunload"));
    await runFor(1);
    expect(rrweb.takeFullSnapshot).toHaveBeenCalledTimes(1);
  });

  it("records the address of a page reached without a page load", async () => {
    await start();
    await runFor(60);
    window.history.pushState({}, "", "/second");
    await runFor(1);
    expect(rrweb.takeFullSnapshot).toHaveBeenCalledTimes(1);
    await runFor(100);
    expect(rrweb.takeFullSnapshot).toHaveBeenCalledTimes(1);
  });

  it("never copies a page that is excluded, before recording stops there", async () => {
    const recorder = await start();
    await runFor(60);
    window.history.pushState({}, "", "/checkout");
    change();
    await vi.advanceTimersByTimeAsync(50);
    change();
    expect(rrweb.takeFullSnapshot).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(100);
    expect(recorder.getSessionId()).toBeNull();
  });

  it("is at most one every 30 seconds on a page that rewrites its address all the time", async () => {
    await start();
    for (let i = 0; i < 120; i++) {
      window.history.replaceState({}, "", `/?at=${i}`);
      await runFor(1);
    }
    expect(rrweb.takeFullSnapshot.mock.calls.length).toBeLessThanOrEqual(4);
    expect(rrweb.takeFullSnapshot.mock.calls.length).toBeGreaterThanOrEqual(3);
  });

  it("shows text that stays in a field", async () => {
    const field = document.body.appendChild(document.createElement("input"));
    await start();
    await runFor(60);
    field.dispatchEvent(new Event("input", { bubbles: true }));
    await runFor(30);
    expect(rrweb.takeFullSnapshot).not.toHaveBeenCalled();
    await runFor(1);
    expect(rrweb.takeFullSnapshot).toHaveBeenCalledTimes(1);
  });

  it("is not needed for text that was recorded when the visitor left the field", async () => {
    const field = document.body.appendChild(document.createElement("input"));
    await start();
    await runFor(60);
    field.dispatchEvent(new Event("input", { bubbles: true }));
    await runFor(5);
    rrweb.nodes[1] = field;
    change({ source: 5, id: 1 });
    await runFor(100);
    expect(rrweb.takeFullSnapshot).not.toHaveBeenCalled();
  });

  it("is still needed for that text when a script sets another field", async () => {
    const field = document.body.appendChild(document.createElement("input"));
    const other = document.body.appendChild(document.createElement("input"));
    await start();
    await runFor(60);
    field.dispatchEvent(new Event("input", { bubbles: true }));
    await runFor(5);
    rrweb.nodes[1] = other;
    change({ source: 5, id: 1 });
    await runFor(30);
    expect(rrweb.takeFullSnapshot).toHaveBeenCalledTimes(1);
  });

  it("shows a form that was reset", async () => {
    const form = document.body.appendChild(document.createElement("form"));
    await start();
    await runFor(60);
    form.dispatchEvent(new Event("reset", { bubbles: true }));
    await runFor(1);
    expect(rrweb.takeFullSnapshot).toHaveBeenCalledTimes(1);
  });

  it("is at most one every 30 seconds on a busy page too", async () => {
    await start();
    await runFor(60);
    window.history.pushState({}, "", "/second");
    for (let i = 0; i < 900; i++) change();
    expect(rrweb.takeFullSnapshot).toHaveBeenCalledTimes(1);
    window.history.pushState({}, "", "/third");
    for (let i = 0; i < 900; i++) change();
    expect(rrweb.takeFullSnapshot).toHaveBeenCalledTimes(1);
  });

  it("does not start again from the events of the snapshot itself", async () => {
    await start();
    await runFor(60);
    rrweb.takeFullSnapshot.mockImplementation(() => {
      change({ source: 0, isAttachIframe: true });
      change();
      snapshot();
    });
    fetchMock.mockResolvedValue({ status: 500, ok: false });
    await runFor(11);
    expect(rrweb.takeFullSnapshot).toHaveBeenCalledTimes(1);
  });

  it("never comes more often than the interval the app chose", async () => {
    await start({ checkoutEveryNms: 10 * 60 * SECOND });
    fetchMock.mockResolvedValue({ status: 500, ok: false });
    window.history.pushState({}, "", "/second");
    await runFor(300);
    expect(rrweb.takeFullSnapshot).not.toHaveBeenCalled();
  });

  it("is not taken for text typed in an editable element, which is recorded", async () => {
    const editor = document.body.appendChild(document.createElement("div"));
    editor.contentEditable = "true";
    await start();
    await runFor(60);
    for (let i = 0; i < 90; i++) {
      editor.dispatchEvent(new Event("input", { bubbles: true }));
      await runFor(1);
    }
    expect(rrweb.takeFullSnapshot).not.toHaveBeenCalled();
  });

  it("is not taken for an event that arrives after recording stopped", async () => {
    const recorder = await start();
    await runFor(60);
    rrweb.takeFullSnapshot.mockImplementation(() => {
      throw new Error("please take full snapshot after start recording");
    });
    window.history.pushState({}, "", "/second");
    recorder.stop();
    // rrweb's scroll throttle emits once more, up to 500 ms later.
    expect(() => change({ source: 3 })).not.toThrow();
    expect(rrweb.takeFullSnapshot).not.toHaveBeenCalled();
  });
});
