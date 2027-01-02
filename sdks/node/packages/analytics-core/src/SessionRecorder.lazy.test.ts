// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";

/**
 * The replay library is downloaded only when a recording starts, and that
 * download can be slow, blocked or fail. These tests hold it open to check
 * everything that can happen meanwhile.
 */

const recordCalls: Array<{ emit: (event: unknown) => void; stop: ReturnType<typeof vi.fn> }> = [];

const library = {
  record: (options: { emit: (event: unknown) => void }) => {
    const stop = vi.fn();
    recordCalls.push({ emit: options.emit, stop });
    return stop;
  },
  pack: (events: unknown) => JSON.stringify(events),
};

const { loadReplayLibrary } = vi.hoisted(() => ({ loadReplayLibrary: vi.fn() }));
vi.mock("./loadReplayLibrary", () => ({ loadReplayLibrary }));

import { createAnalytics } from "./Analytics";
import { SessionRecorder } from "./SessionRecorder";
import type { AnalyticsApi } from "./types";

const recorders: SessionRecorder[] = [];
const analytics: AnalyticsApi[] = [];
let fetchMock: ReturnType<typeof vi.fn>;
let warn: ReturnType<typeof vi.spyOn>;

function newRecorder(options: Record<string, unknown> = {}): SessionRecorder {
  const recorder = new SessionRecorder({ enabled: true, ...options });
  recorders.push(recorder);
  return recorder;
}

function newAnalytics(options: Record<string, unknown> = {}): AnalyticsApi {
  const api = createAnalytics({ ignoreLocalhost: false, ...options });
  analytics.push(api);
  return api;
}

/** Leave the next download pending; the returned functions settle it. */
function holdLibrary(): { resolve: () => void; reject: (error: Error) => void } {
  const held = { resolve: (): void => {}, reject: (_: Error): void => {} };
  loadReplayLibrary.mockImplementationOnce(
    () =>
      new Promise((resolve, reject) => {
        held.resolve = () => resolve(library);
        held.reject = reject;
      }),
  );
  return held;
}

function posts(suffix: string): Array<Record<string, unknown>> {
  return fetchMock.mock.calls
    .filter(([url]) => String(url).includes(suffix))
    .map(([, init]) => JSON.parse((init as { body: string }).body) as Record<string, unknown>);
}
const inits = () => posts("/session-replay/init");
const uploads = () => posts("/session-replay/events");
const settle = () => vi.advanceTimersByTimeAsync(200);

beforeEach(() => {
  recordCalls.length = 0;
  recorders.length = 0;
  analytics.length = 0;
  vi.useFakeTimers({ shouldAdvanceTime: true });
  loadReplayLibrary.mockReset();
  loadReplayLibrary.mockResolvedValue(library);
  fetchMock = vi.fn().mockResolvedValue({ status: 201, ok: true });
  vi.stubGlobal("fetch", fetchMock);
  vi.stubGlobal("navigator", { userAgent: "test", language: "en", sendBeacon: undefined });
  warn = vi.spyOn(console, "warn").mockImplementation(() => {});
});

afterEach(() => {
  // Newest first: each one restores the history methods it found.
  for (const api of analytics.reverse()) api.destroy();
  for (const recorder of recorders.reverse()) recorder.destroy();
  vi.restoreAllMocks();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  localStorage.clear();
  window.history.replaceState({}, "", "/");
});

describe("when the library is downloaded", () => {
  it("never, while recording is off", async () => {
    newAnalytics();
    newRecorder({ enabled: false });
    await settle();
    expect(loadReplayLibrary).not.toHaveBeenCalled();
  });

  it("never for a visitor who is sampled out or on an excluded path", async () => {
    newRecorder({ sessionSampleRate: 0 });
    window.history.replaceState({}, "", "/login");
    newRecorder();
    await settle();
    expect(loadReplayLibrary).not.toHaveBeenCalled();
    expect(inits()).toHaveLength(0);
  });

  it("when recording is switched on after init, and the recording is uploaded", async () => {
    const api = newAnalytics({ sessionRecordingConfig: { batchSize: 1 } });
    await settle();
    expect(loadReplayLibrary).not.toHaveBeenCalled();

    api.enableSessionRecording();
    await vi.waitFor(() => expect(recordCalls).toHaveLength(1));
    recordCalls[0].emit({ type: 2, timestamp: 1 });
    await vi.waitFor(() => expect(uploads()).toHaveLength(1));
  });

  it("before the session is created, so none is left without events", async () => {
    const held = holdLibrary();
    newRecorder();
    await settle();
    expect(loadReplayLibrary).toHaveBeenCalledTimes(1);
    expect(inits()).toHaveLength(0);
    held.resolve();
    await vi.waitFor(() => expect(recordCalls).toHaveLength(1));
    expect(inits()).toHaveLength(1);
  });

  it("once, when a paused recording resumes", async () => {
    newRecorder({ idleTimeout: 1000 });
    await vi.waitFor(() => expect(recordCalls).toHaveLength(1));
    await vi.advanceTimersByTimeAsync(2000);
    window.dispatchEvent(new Event("pointerdown"));
    await vi.waitFor(() => expect(recordCalls).toHaveLength(2));
    expect(loadReplayLibrary).toHaveBeenCalledTimes(1);
  });
});

describe("while the library is downloading", () => {
  it("an opt-out wins: nothing is recorded and no session is created", async () => {
    const held = holdLibrary();
    const api = newAnalytics({ enableSessionRecording: true });
    await settle();
    api.disableSessionRecording();
    held.resolve();
    await settle();
    expect(recordCalls).toHaveLength(0);
    expect(inits()).toHaveLength(0);
    expect(localStorage.getItem("currentRecordingSessionId")).toBeNull();
  });

  it("a recorder replaced meanwhile leaves the new one's session alone", async () => {
    const held = holdLibrary();
    const replaced = newRecorder();
    await settle();
    replaced.destroy();
    const current = newRecorder();
    await vi.waitFor(() => expect(recordCalls).toHaveLength(1));
    held.resolve();
    await settle();
    expect(recordCalls).toHaveLength(1);
    expect(localStorage.getItem("currentRecordingSessionId")).toBe(current.getSessionId());
  });

  it.each(["destroy", "discard"] as const)("%s() wins", async (method) => {
    const held = holdLibrary();
    const recorder = newRecorder();
    await settle();
    recorder[method]();
    held.resolve();
    await settle();
    expect(recordCalls).toHaveLength(0);
    expect(recorder.getSessionId()).toBeNull();
  });

  it("moving to an excluded path wins, and leaving it records again", async () => {
    const held = holdLibrary();
    const recorder = newRecorder();
    await settle();
    window.history.pushState({}, "", "/checkout/card");
    held.resolve();
    await settle();
    expect(recordCalls).toHaveLength(0);
    expect(recorder.getSessionId()).toBeNull();

    window.history.pushState({}, "", "/thanks");
    await vi.waitFor(() => expect(recordCalls).toHaveLength(1));
  });

  it("hiding the tab wins, and coming back records", async () => {
    const held = holdLibrary();
    const recorder = newRecorder();
    await settle();
    const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    document.dispatchEvent(new Event("visibilitychange"));
    held.resolve();
    await settle();
    expect(recordCalls).toHaveLength(0);
    expect(recorder.isPaused()).toBe(true);
    expect(inits()).toHaveLength(0);

    visibility.mockReturnValue("visible");
    document.dispatchEvent(new Event("visibilitychange"));
    await vi.waitFor(() => expect(recordCalls).toHaveLength(1));
    expect(inits()).toHaveLength(1);
  });

  it("hiding a tab that was opened in the background and then shown wins too", async () => {
    const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    const held = holdLibrary();
    const recorder = newRecorder();
    for (const state of ["visible", "hidden"] as const) {
      visibility.mockReturnValue(state);
      document.dispatchEvent(new Event("visibilitychange"));
    }
    held.resolve();
    await settle();
    expect(recordCalls).toHaveLength(0);
    expect(recorder.isPaused()).toBe(true);
  });

  it("a tab opened in the background still records, as it always did", async () => {
    vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    newRecorder();
    await vi.waitFor(() => expect(recordCalls).toHaveLength(1));
  });

  it("stopping and starting again still records, in one session", async () => {
    const held = holdLibrary();
    const recorder = newRecorder();
    await settle();
    recorder.stop();
    recorder.start();
    held.resolve();
    await vi.waitFor(() => expect(recordCalls).toHaveLength(1));
    await settle();
    expect(recordCalls).toHaveLength(1);
    expect(inits()).toHaveLength(1);
  });

  it("an identity reset records only once the server confirmed it", async () => {
    const held = holdLibrary();
    const recorder = newRecorder();
    await settle();
    recorder.endForReset();
    held.resolve();
    await settle();
    expect(recordCalls).toHaveLength(0);
    expect(inits()).toHaveLength(0);

    recorder.resumeAfterReset();
    await vi.waitFor(() => expect(recordCalls).toHaveLength(1));
  });

  it("an identity reset confirmed before the download ends still records", async () => {
    const held = holdLibrary();
    const recorder = newRecorder();
    await settle();
    recorder.endForReset();
    recorder.resumeAfterReset();
    held.resolve();
    await vi.waitFor(() => expect(recordCalls).toHaveLength(1));
  });
});

describe("while the session is being created", () => {
  it("moving to an excluded path wins, and leaving it records again", async () => {
    let answer: (value: { status: number; ok: boolean }) => void = () => {};
    newRecorder();
    fetchMock.mockImplementationOnce(() => new Promise((resolve) => { answer = resolve; }));
    await vi.waitFor(() => expect(inits()).toHaveLength(1));
    window.history.pushState({}, "", "/checkout/card");
    await settle();
    answer({ status: 201, ok: true });
    await settle();
    expect(recordCalls).toHaveLength(0);

    window.history.pushState({}, "", "/thanks");
    await vi.waitFor(() => expect(recordCalls).toHaveLength(1));
  });
});

describe("when the library cannot be downloaded", () => {
  beforeEach(() => {
    loadReplayLibrary.mockImplementation(() => Promise.reject(new Error("blocked by policy")));
  });

  it("keeps analytics working, creates no session and reports it once", async () => {
    const api = newAnalytics({ enableSessionRecording: true });
    await settle();
    await api.trackEvent("signup");
    window.history.pushState({}, "", "/second");
    await settle();

    expect(loadReplayLibrary).toHaveBeenCalledTimes(2);
    expect(warn).toHaveBeenCalledTimes(1);
    expect(String(warn.mock.calls[0][0])).toContain("session replay library load failed");
    expect(String(warn.mock.calls[0][1])).toContain("blocked by policy");
    const names = posts("/event").map((body) => body.event_name);
    expect(names).toEqual(expect.arrayContaining(["page_view", "signup"]));
    expect(inits()).toHaveLength(0);
  });

  it("gives up after three attempts on a page", async () => {
    newRecorder();
    for (let i = 0; i < 6; i++) {
      await settle();
      window.history.pushState({}, "", `/page-${i}`);
    }
    await settle();
    expect(loadReplayLibrary).toHaveBeenCalledTimes(3);
  });

  it("records after a failed attempt once the library is reachable", async () => {
    const recorder = newRecorder();
    await settle();
    expect(recorder.getSessionId()).toBeNull();
    loadReplayLibrary.mockResolvedValue(library);
    window.history.pushState({}, "", "/second");
    await vi.waitFor(() => expect(recordCalls).toHaveLength(1));
    expect(recorder.getSessionId()).not.toBeNull();
  });
});
