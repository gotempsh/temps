// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { eventWithTime } from "rrweb";
import { loadReplayLibrary, type ReplayLibrary } from "./loadReplayLibrary";
import { SESSION_RECORDER_ENDPOINT, DEFAULT_BASE_PATH, DEFAULT_EXCLUDED_PATHS } from "./constants";
import { getOrCreateVisitorId, isIdentityResetPending } from "./identity";
import { beaconBlob, ingestKeyHeaders, withIngestKey } from "./utils";
import type { SessionRecordingConfig } from "./types";

/** A session-replay request that can fail. */
type FailureKind = "init" | "upload" | "library load";

export interface SessionRecorderOptions extends SessionRecordingConfig {
  basePath?: string;
  /** Analytics ingest key (`pa_…`). See `AnalyticsClientOptions.ingestKey`. */
  ingestKey?: string;
  domain?: string;
  enabled?: boolean;
  ignoreSelector?: string;
  blockSelector?: string;
  sampling?: Record<string, unknown>;
  slimDOMOptions?: Record<string, boolean>;
  maskInputOptions?: { password?: boolean; email?: boolean };
}

/**
 * A batch that has been handed to the sender. Once created it is immutable:
 * retries resend exactly these events under exactly this `batchId`, which is
 * what lets the server discard a duplicate delivery. Rebuilding the batch per
 * attempt (the previous behaviour) meant every retry carried a different set
 * of events, so no server-side dedup could ever match.
 */
interface InflightBatch {
  batchId: string;
  events: eventWithTime[];
}

/** Interaction that counts as the visitor still being present. */
const ACTIVITY_EVENTS = [
  "pointerdown",
  "keydown",
  "scroll",
  "touchstart",
  "wheel",
  "mousemove",
] as const;

/** Upper bound on how often the idle check runs, regardless of `idleTimeout`. */
const IDLE_CHECK_CEILING_MS = 15000;

/**
 * How often a full snapshot (a copy of the whole page) is taken. Everything
 * that changes in between is recorded as events, so playback is exact without
 * one; what it costs follows the size of the page, not what the visitor does.
 * These limits keep the work of jumping to any moment of a replay bounded.
 */
const SNAPSHOT_EVERY_MS = 300000;
const SNAPSHOT_EVERY_EVENTS = 1000;

/**
 * The shorter interval that applies while only a new snapshot can make the
 * replay right again (see `resyncDue`).
 */
const RESYNC_EVERY_MS = 30000;

/** With `recordCanvas`: the console shows a canvas as it was in the last snapshot. */
const CANVAS_SNAPSHOT_EVERY_MS = 30000;
const CANVAS_SNAPSHOT_EVERY_EVENTS = 200;

/** An upload without an answer for this long may end up lost. */
const SLOW_UPLOAD_MS = 10000;

/** rrweb's event types (its enums are in the library, which loads on demand). */
const INCREMENTAL_EVENT = 3;
const FULL_SNAPSHOT_EVENT = 2;
const META_EVENT = 4;

const INPUT_SOURCE = 5;

function randomId(prefix: string): string {
  if (typeof crypto !== "undefined" && crypto.randomUUID) {
    return crypto.randomUUID();
  }
  return `${prefix}_${Date.now()}_${Math.random().toString(36).substring(2, 11)}`;
}

function generateSessionId(): string {
  return randomId("session");
}

function generateBatchId(): string {
  return randomId("batch");
}

function matchesAnyPath(currentPath: string, paths: string[]): boolean {
  return paths.some((path) => {
    const regex = new RegExp(`^${path.replace(/\*/g, ".*")}$`);
    return regex.test(currentPath);
  });
}

/**
 * Mirror the active session id into `localStorage` for the React
 * `SessionRecordingProvider`. Best effort: storage may be blocked or full, and
 * a failed write must not look like a failed session init (the server session
 * already exists by then).
 */
function rememberRecordingSessionId(sessionId: string | null): void {
  try {
    if (typeof localStorage === "undefined") return;
    if (sessionId === null) localStorage.removeItem("currentRecordingSessionId");
    else localStorage.setItem("currentRecordingSessionId", sessionId);
  } catch {
    // Nothing reads it for correctness; see above.
  }
}

function getSessionMetadata(): Record<string, unknown> {
  if (typeof window === "undefined") return {};
  const screen = window.screen || ({} as Screen);
  const nav = window.navigator || ({} as Navigator);
  return {
    // `getOrCreateVisitorId()` returns `undefined` when `localStorage` is
    // unavailable (private-browsing modes, storage-partitioned iframes). Fall
    // back to an ephemeral id rather than sending no visitor identity at all
    // — it won't survive a reload, but that's strictly better than a session
    // recording with zero visitor attribution.
    visitorId: getOrCreateVisitorId() ?? randomId("visitor"),
    userAgent: nav.userAgent,
    language: nav.language,
    timezone: Intl.DateTimeFormat().resolvedOptions().timeZone,
    screenWidth: screen.width,
    screenHeight: screen.height,
    colorDepth: screen.colorDepth || 24,
    viewportWidth: window.innerWidth,
    viewportHeight: window.innerHeight,
    url: window.location.href,
    timestamp: new Date().toISOString(),
  };
}

/**
 * Framework-agnostic rrweb wrapper. Call `start()` to begin recording and
 * `stop()` to end. `destroy()` removes all listeners and flushes pending events.
 *
 * Recording pauses while the visitor is idle or the tab is hidden, and resumes
 * on the next interaction with a fresh full snapshot. rrweb records DOM
 * mutations rather than user actions, so without that gate a page that animates
 * or mutates on a timer produces events indefinitely from a visitor who is
 * doing nothing at all.
 */
export class SessionRecorder {
  private readonly basePath: string;
  private readonly ingestKey?: string;
  private readonly excludedPaths: string[];
  private readonly sessionSampleRate: number;
  private readonly maskAllInputs: boolean;
  private readonly maskTextSelector: string;
  private readonly blockClass: string;
  private readonly ignoreClass: string;
  private readonly maskTextClass: string;
  private readonly ignoreSelector: string;
  private readonly blockSelector: string;
  private readonly recordCanvas: boolean;
  private readonly collectFonts: boolean;
  private readonly batchSize: number;
  private readonly flushInterval: number;
  private readonly idleTimeout: number;
  private readonly pauseOnHidden: boolean;
  private readonly checkoutEveryNms: number;
  private readonly checkoutEveryNth: number;
  private readonly resyncEveryNms: number;
  private readonly resyncOnFailure: boolean;
  private readonly maxBufferedEvents: number;
  private readonly slimDOMOptions: Record<string, boolean>;
  private readonly maskInputOptions: { password?: boolean; email?: boolean };
  private readonly samplingConfig: Record<string, unknown>;
  private readonly debug: boolean;
  /** Failure kinds already reported, so a failing endpoint warns once. */
  private readonly reportedFailures = new Set<FailureKind>();

  /** Set once loaded, so sending on unload never has to wait for it. */
  private library: ReplayLibrary | null = null;
  private libraryLoadFailures: number = 0;
  private readonly maxLibraryLoads: number = 3;
  private stopFn: (() => void) | null = null;
  /**
   * Something happened that the recorded events do not carry (an upload that
   * is, or may be, lost; text left in a field; a new page URL), so the next snapshot is due
   * after the resync interval instead of the normal one.
   */
  private resyncDue: boolean = false;
  /** The next event takes the snapshot, without waiting for that interval. */
  private resyncNow: boolean = false;
  private lastSnapshotAt: number = 0;
  /** The page URL in the last snapshot; no other event carries it. */
  private snapshotHref: string | null = null;
  /** The field with text that no event or snapshot carries, and since when. */
  private unrecordedInput: { field: Element; since: number } | null = null;
  private pending: eventWithTime[] = [];
  private inflight: InflightBatch | null = null;
  private sessionId: string = "";
  private sessionInitialized: boolean = false;
  private flushTimer: ReturnType<typeof setInterval> | null = null;
  private idleTimer: ReturnType<typeof setInterval> | null = null;
  private initRetryCount: number = 0;
  private initFailed: boolean = false;
  private readonly maxInitRetries: number = 3;
  private sendRetryCount: number = 0;
  private readonly maxSendRetries: number = 5;
  private lastSendAttempt: number = 0;
  private isSending: boolean = false;
  private starting: boolean = false;
  /** The tab was hidden, and not shown again, since the pending start began. */
  private hiddenWhileStarting: boolean = false;
  /**
   * Bumped by every `stopRecording`. `startRecording` captures it before
   * awaiting the replay library and session init, and re-checks after each: a
   * stop that lands meanwhile cannot clean up state that does not exist yet,
   * so the starter has to notice it was superseded and release the session
   * itself.
   */
  private stopGeneration: number = 0;
  private paused: boolean = false;
  private lastActivityAt: number = Date.now();
  private droppedEvents: number = 0;
  /** Set by `endForReset()` when it stopped a recording. */
  private resumeAfterResetPending = false;
  /**
   * Sampling verdict for this recorder, decided once. Re-rolling per call (the
   * previous behaviour) let a recorded session flip itself off on any later
   * path check or resume.
   */
  private sampleDecision: boolean | null = null;

  private originalPushState: History["pushState"] | null = null;
  private originalReplaceState: History["replaceState"] | null = null;
  private globalListenersAttached: boolean = false;

  private enabled: boolean;

  constructor(options: SessionRecorderOptions = {}) {
    this.basePath = options.basePath || DEFAULT_BASE_PATH;
    this.ingestKey = options.ingestKey;
    this.excludedPaths =
      options.useDefaultExcludedPaths === false
        ? options.excludedPaths || []
        : [...DEFAULT_EXCLUDED_PATHS, ...(options.excludedPaths || [])];
    this.sessionSampleRate = options.sessionSampleRate ?? 1.0;
    this.maskAllInputs = options.maskAllInputs ?? true;
    this.maskTextSelector = options.maskTextSelector || "[data-mask]";
    this.blockClass = options.blockClass || "rr-block";
    this.ignoreClass = options.ignoreClass || "rr-ignore";
    this.maskTextClass = options.maskTextClass || "rr-mask";
    this.ignoreSelector = options.ignoreSelector || "[data-ignore]";
    this.blockSelector = options.blockSelector || "[data-private]";
    this.recordCanvas = options.recordCanvas ?? false;
    this.collectFonts = options.collectFonts ?? true;
    this.batchSize = options.batchSize ?? 100;
    this.flushInterval = options.flushInterval ?? 10000;
    this.idleTimeout = options.idleTimeout ?? 60000;
    this.pauseOnHidden = options.pauseOnHidden ?? true;
    this.checkoutEveryNms =
      options.checkoutEveryNms ??
      (this.recordCanvas ? CANVAS_SNAPSHOT_EVERY_MS : SNAPSHOT_EVERY_MS);
    this.checkoutEveryNth =
      options.checkoutEveryNth ??
      (this.recordCanvas ? CANVAS_SNAPSHOT_EVERY_EVENTS : SNAPSHOT_EVERY_EVENTS);
    // Never more often than an interval the app chose.
    this.resyncEveryNms = options.checkoutEveryNms ?? RESYNC_EVERY_MS;
    this.resyncOnFailure = options.checkoutEveryNms === undefined;
    this.maxBufferedEvents = options.maxBufferedEvents ?? 5000;
    this.slimDOMOptions = options.slimDOMOptions || {
      script: false,
      comment: true,
      headFavicon: true,
      headWhitespace: true,
      headMetaDescKeywords: true,
      headMetaSocial: true,
      headMetaRobots: true,
      headMetaHttpEquiv: true,
      headMetaAuthorship: true,
      headMetaVerification: true,
    };
    this.maskInputOptions = options.maskInputOptions || { password: true, email: true };
    this.samplingConfig = {
      scroll: 500,
      media: 800,
      mouseInteraction: {
        MouseUp: false,
        MouseDown: false,
        Click: true,
        ContextMenu: false,
        DblClick: true,
        Focus: true,
        Blur: true,
        TouchStart: false,
        TouchEnd: false,
      },
      mousemove: false,
      input: "last",
      ...(options.sampling || {}),
    };

    this.debug = options.debug ?? false;

    this.enabled = options.enabled ?? false;
    if (this.enabled && typeof window !== "undefined") {
      this.start();
    }
  }

  /** Sampling verdict, decided once per recorder and then cached. */
  private passesSampling(): boolean {
    if (this.sampleDecision === null) {
      this.sampleDecision = this.sessionSampleRate >= 1.0 || Math.random() <= this.sessionSampleRate;
    }
    return this.sampleDecision;
  }

  private shouldRecord(): boolean {
    if (!this.enabled || typeof window === "undefined") return false;
    if (matchesAnyPath(window.location.pathname, this.excludedPaths)) {
      this.debugLog(`not recording ${window.location.pathname}: excluded path`);
      return false;
    }
    if (!this.passesSampling()) {
      this.debugLog(`not recording: sampled out (sessionSampleRate ${this.sessionSampleRate})`);
      return false;
    }
    return true;
  }

  /**
   * Report a failed session-replay request. Without `debug`, each kind is
   * reported once per recorder, as a warning: an unreachable endpoint must not
   * print an error into every visitor's console on every retry, but a
   * rejected request (a wrong ingest key, say) must not be silent either.
   */
  private reportFailure(kind: FailureKind, detail: unknown): void {
    if (!this.debug) {
      if (this.reportedFailures.has(kind)) return;
      this.reportedFailures.add(kind);
    }
    // eslint-disable-next-line no-console
    console.warn(
      `[SessionRecorder] session replay ${kind} failed:`,
      detail,
      ...(this.debug
        ? []
        : ["(reported once; set sessionRecordingConfig.debug to log every failure)"]),
    );
  }

  private debugLog(message: string, ...details: unknown[]): void {
    if (!this.debug) return;
    // eslint-disable-next-line no-console
    console.debug(`[SessionRecorder] ${message}`, ...details);
  }

  private async initializeSession(): Promise<boolean> {
    if (this.sessionInitialized) return true;
    if (this.initFailed) return false;
    if (this.initRetryCount >= this.maxInitRetries) {
      this.initFailed = true;
      return false;
    }

    this.initRetryCount++;
    const sessionId = generateSessionId();
    this.sessionId = sessionId;

    try {
      const metadata = { sessionId, ...getSessionMetadata() };
      const initUrl = `${this.basePath}/${SESSION_RECORDER_ENDPOINT}/init`;
      const response = await fetch(initUrl, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          ...ingestKeyHeaders(this.ingestKey),
        },
        body: JSON.stringify(metadata),
      });

      // Any 2xx, like the events endpoint: the server answers 201, but a
      // same-origin proxy may relay it as 200. Accepting only 201 made every
      // retry create another server-side session while recording nothing.
      if (response.ok) {
        this.sessionInitialized = true;
        this.initRetryCount = 0;
        this.initFailed = false;
        rememberRecordingSessionId(sessionId);
        this.debugLog("session started", sessionId);
        return true;
      }

      this.reportFailure("init", `HTTP ${response.status} from ${initUrl}`);
      this.sessionId = "";
      if (this.initRetryCount >= this.maxInitRetries) this.initFailed = true;
      return false;
    } catch (error) {
      this.reportFailure("init", error);
      this.sessionId = "";
      if (this.initRetryCount >= this.maxInitRetries) this.initFailed = true;
      return false;
    }
  }

  /**
   * Load the replay library, or return null. Never rejects: analytics carries
   * on without a replay when the library is blocked (a content security
   * policy) or unreachable, and that is reported once.
   */
  private async ensureLibrary(): Promise<ReplayLibrary | null> {
    try {
      this.library = await loadReplayLibrary();
      this.libraryLoadFailures = 0;
    } catch (error) {
      this.libraryLoadFailures++;
      this.reportFailure("library load", error);
    }
    return this.library;
  }

  /**
   * Claim the batch to transmit. A batch still in flight is returned unchanged
   * so a retry is byte-identical to the attempt that failed; otherwise the
   * pending buffer is drained into a new, immutable batch.
   */
  private claimBatch(): InflightBatch | null {
    if (this.inflight) return this.inflight;
    if (this.pending.length === 0) return null;
    this.inflight = {
      batchId: generateBatchId(),
      events: this.pending.splice(0, this.pending.length),
    };
    return this.inflight;
  }

  private async sendEvents(isReliable = false): Promise<void> {
    // Events only exist once the library recorded them, so it is loaded.
    if (!this.sessionInitialized || !this.library) return;
    if (this.isSending && !isReliable) return;

    const now = Date.now();
    if (this.sendRetryCount > 0 && !isReliable) {
      const backoff = Math.min(1000 * Math.pow(2, this.sendRetryCount), 30000);
      if (now - this.lastSendAttempt < backoff) return;
    }

    const batch = this.claimBatch();
    if (!batch) return;

    this.isSending = true;
    this.lastSendAttempt = now;

    try {
      const packed = this.library.pack(
        batch.events as unknown as Parameters<ReplayLibrary["pack"]>[0],
      );
      const encodedEvents = btoa(packed);
      const payload = {
        sessionId: this.sessionId,
        batchId: batch.batchId,
        events: encodedEvents,
      };
      const url = `${this.basePath}/${SESSION_RECORDER_ENDPOINT}/events`;
      // The unload path cannot set headers (sendBeacon) and must not trigger a
      // CORS preflight (keepalive fetch), so it carries the ingest key in the
      // query string instead. Identical to `url` when no key is configured.
      const unloadUrl = withIngestKey(url, this.ingestKey);

      if (isReliable) {
        // sendBeacon reports queueing, not delivery, so there is no ack to wait
        // for: release the batch and accept the small risk of loss on unload.
        if (navigator.sendBeacon) {
          const blob = beaconBlob(JSON.stringify(payload), this.ingestKey);
          if (!navigator.sendBeacon(unloadUrl, blob)) {
            await fetch(unloadUrl, {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify(payload),
              keepalive: true,
            });
          }
        } else {
          await fetch(unloadUrl, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(payload),
            keepalive: true,
          });
        }
        this.inflight = null;
        this.sendRetryCount = 0;
        // Only matters if the page lives on, e.g. the visitor chose to stay.
        this.resyncDue = true;
      } else {
        const response = await fetch(url, {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            ...ingestKeyHeaders(this.ingestKey),
          },
          body: JSON.stringify(payload),
        });

        if (response.status === 404) {
          this.debugLog("the server no longer knows this session; recording stopped");
          this.clearSession();
          this.stopRecording();
          this.inflight = null;
          this.pending = [];
          this.sendRetryCount = 0;
        } else if (!response.ok) {
          this.reportFailure("upload", `HTTP ${response.status} from ${url}`);
          this.noteFailedAttempt();
          // The batch stays in flight so the next attempt resends it verbatim.
          if (this.sendRetryCount >= this.maxSendRetries) {
            this.inflight = null;
            this.sendRetryCount = 0;
          }
        } else {
          this.inflight = null;
          this.sendRetryCount = 0;
        }
      }
    } catch (error) {
      this.reportFailure("upload", error);
      this.noteFailedAttempt();
      if (this.sendRetryCount >= this.maxSendRetries) {
        this.inflight = null;
        this.sendRetryCount = 0;
      }
    } finally {
      this.isSending = false;
    }
  }

  /**
   * The batch may end up dropped. Start what is recorded after it with a
   * snapshot, so that the next batch to arrive plays right from its first
   * event: one per batch, and none if the page was copied since the batch left.
   */
  private noteFailedAttempt(): void {
    this.sendRetryCount++;
    this.resyncDue = true;
    if (this.sendRetryCount === 1 && this.resyncOnFailure) {
      // Equal when the snapshot filled the batch: it is in there, not after it.
      this.resyncNow = this.lastSnapshotAt <= this.lastSendAttempt;
    }
  }

  /**
   * Take a full snapshot when the replay needs one sooner than rrweb's own
   * `checkoutEvery…` would. Like rrweb's, it only happens on an event.
   */
  private resyncIfDue(event: eventWithTime, library: ReplayLibrary): void {
    if (event.type === META_EVENT) {
      this.snapshotHref = event.data.href;
      return;
    }
    if (event.type === FULL_SNAPSHOT_EVENT) {
      this.lastSnapshotAt = event.timestamp;
      this.unrecordedInput = null;
      this.resyncNow = false;
      // While uploads fail this snapshot can be lost too.
      this.resyncDue = this.sendRetryCount > 0;
      return;
    }
    // rrweb can still emit a throttled event after it was stopped, and a
    // snapshot then throws.
    if (event.type !== INCREMENTAL_EVENT || !this.stopFn) return;
    const data = event.data as
      | { source?: number; id?: number; isAttachIframe?: boolean }
      | undefined;
    // Emitted in the middle of a snapshot; rrweb does not count it either.
    if (data?.isAttachIframe) return;
    // Only of that field: a script may set another one while the visitor types.
    if (
      data?.source === INPUT_SOURCE &&
      data.id !== undefined &&
      library.record.mirror.getNode(data.id) === this.unrecordedInput?.field
    ) {
      this.unrecordedInput = null;
    }

    this.resyncDue ||=
      window.location.href !== this.snapshotHref ||
      (this.unrecordedInput !== null &&
        Date.now() - this.unrecordedInput.since > RESYNC_EVERY_MS) ||
      (this.isSending && Date.now() - this.lastSendAttempt > SLOW_UPLOAD_MS);
    if (!this.resyncDue) return;
    const exceedsTime =
      this.resyncEveryNms > 0 && event.timestamp - this.lastSnapshotAt > this.resyncEveryNms;
    if (!this.resyncNow && !exceedsTime) return;
    // The page just moved to a path that must not be recorded, and `checkPath`
    // is about to stop: do not copy all of it first.
    if (matchesAnyPath(window.location.pathname, this.excludedPaths)) return;

    // Before the call: an event emitted by the snapshot must not start another.
    this.lastSnapshotAt = event.timestamp;
    this.resyncNow = false;
    library.record.takeFullSnapshot(true);
  }

  /**
   * rrweb records what was typed when the visitor leaves the field
   * (`sampling.input: "last"`); text that stays there needs a snapshot. Text
   * in an editable element is a page change like any other.
   */
  private handleInput = (event: Event): void => {
    const field = event.composedPath()[0];
    if (field instanceof HTMLInputElement || field instanceof HTMLTextAreaElement) {
      this.unrecordedInput ??= { field, since: Date.now() };
    }
  };

  /** rrweb records nothing when a form is reset. */
  private handleFormReset = (): void => {
    this.resyncDue = true;
  };

  /** True while there is anything left to transmit. */
  private hasBufferedEvents(): boolean {
    return this.pending.length > 0 || this.inflight !== null;
  }

  private startFlushTimer(): void {
    if (this.flushTimer) return;
    this.flushTimer = setInterval(() => {
      if (this.hasBufferedEvents()) void this.sendEvents(false);
    }, this.flushInterval);
  }

  private stopFlushTimer(): void {
    if (!this.flushTimer) return;
    clearInterval(this.flushTimer);
    this.flushTimer = null;
  }

  private startIdleTimer(): void {
    if (this.idleTimer || this.idleTimeout <= 0) return;
    const tick = Math.min(this.idleTimeout, IDLE_CHECK_CEILING_MS);
    this.idleTimer = setInterval(() => {
      if (this.paused || !this.stopFn) return;
      if (Date.now() - this.lastActivityAt >= this.idleTimeout) this.pauseRecording();
    }, tick);
  }

  private stopIdleTimer(): void {
    if (!this.idleTimer) return;
    clearInterval(this.idleTimer);
    this.idleTimer = null;
  }

  private async startRecording(): Promise<void> {
    // `stopFn` is only assigned after the await below, so it cannot on its own
    // keep a second caller out of this function. Without `starting`, anything
    // that calls in during session init — a framework router touching
    // `replaceState`, say — attaches a second rrweb recorder to the same page
    // and every event is captured twice.
    if (this.stopFn || this.initFailed || this.starting) return;
    if (this.libraryLoadFailures >= this.maxLibraryLoads) return;
    if (!this.shouldRecord()) return;

    this.starting = true;
    const generation = this.stopGeneration;
    this.hiddenWhileStarting = false;
    const superseded = (): boolean =>
      this.stopGeneration !== generation || this.stopFn !== null || !this.enabled;
    try {
      // Before the session, not alongside it: a library that is blocked, or
      // that a visitor did not wait for, would otherwise leave an empty replay
      // on the server.
      const library = this.library ?? (await this.ensureLibrary());
      // The download can take many seconds on a bad network: the visitor may
      // have opted out or moved to an excluded path since it started.
      if (!library || superseded() || !this.shouldRecord()) return;
      // Hidden while it waited: there was no recorder to pause yet, so start
      // paused. Coming back to the tab resumes it.
      if (this.hiddenWhileStarting) {
        this.paused = true;
        return;
      }

      const ok = await this.initializeSession();
      if (!ok) return;

      // A stop()/destroy() during init — a StrictMode double-mount, or the
      // React binding's effect cleanup — returned before this session existed,
      // so it could not tear it down. Release it here instead of leaving a
      // server-side session that never receives an event. The same goes for a
      // visitor who has reached an excluded path by now.
      if (superseded() || !this.shouldRecord()) {
        this.clearSession();
        return;
      }

      const stopFn = library.record({
        emit: (event: eventWithTime) => {
          this.pending.push(event);
          if (this.pending.length > this.maxBufferedEvents) {
            const overflow = this.pending.length - this.maxBufferedEvents;
            this.pending.splice(0, overflow);
            this.droppedEvents += overflow;
            this.resyncDue = true;
          }
          if (this.pending.length >= this.batchSize) void this.sendEvents(false);
          this.resyncIfDue(event, library);
        },
        sampling: this.samplingConfig,
        blockSelector: this.blockSelector,
        ignoreSelector: this.ignoreSelector,
        recordCanvas: this.recordCanvas,
        collectFonts: this.collectFonts,
        maskAllInputs: this.maskAllInputs,
        maskInputOptions: this.maskInputOptions,
        maskTextSelector: this.maskTextSelector,
        blockClass: this.blockClass,
        ignoreClass: this.ignoreClass,
        maskTextClass: this.maskTextClass,
        slimDOMOptions: this.slimDOMOptions,
        checkoutEveryNms: this.checkoutEveryNms,
        checkoutEveryNth: this.checkoutEveryNth,
      });

      if (stopFn) {
        this.stopFn = stopFn;
      }

      this.paused = false;
      this.lastActivityAt = Date.now();
      this.startFlushTimer();
      this.startIdleTimer();
    } finally {
      this.starting = false;
      // Recording was stopped and switched on again while this start was
      // waiting. That second start found `starting` set and did nothing, so
      // run it now.
      if (this.stopGeneration !== generation && this.enabled) void this.startRecording();
    }
  }

  /**
   * Forget the server session and any client state pointing at it, including
   * events not delivered yet: they belong to that session, and a later one
   * must never send them under its own id (another visitor's replay after a
   * `reset()`). The final upload `stopRecording` starts has already built its
   * payload with the old id, so it still reaches the old replay.
   */
  private clearSession(): void {
    this.sessionInitialized = false;
    this.sessionId = "";
    this.pending = [];
    this.inflight = null;
    this.sendRetryCount = 0;
    rememberRecordingSessionId(null);
  }

  private detachRecorder(): void {
    if (!this.stopFn) return;
    this.stopFn();
    this.stopFn = null;
  }

  /**
   * Suspend recording without ending the session. rrweb is detached so a
   * passive page emits nothing at all; `resumeRecording` reattaches and rrweb
   * emits a fresh full snapshot, which is what replay needs to resync after
   * the gap.
   */
  private pauseRecording(): void {
    if (this.paused || !this.stopFn) return;
    this.debugLog("paused (idle or hidden tab)");
    this.detachRecorder();
    this.paused = true;
    this.stopFlushTimer();
    if (this.hasBufferedEvents()) void this.sendEvents(false);
  }

  private resumeRecording(): void {
    if (!this.paused || !this.enabled || this.initFailed) return;
    this.debugLog("resumed");
    this.paused = false;
    void this.startRecording();
  }

  private stopRecording(): void {
    // `starting` and `sessionInitialized` are part of the condition: guarding
    // on `stopFn` alone skipped cleanup entirely while init was in flight,
    // stranding the session it was about to create.
    if (!this.stopFn && !this.paused && !this.starting && !this.sessionInitialized) return;
    this.stopGeneration++;
    this.detachRecorder();
    this.stopFlushTimer();
    this.stopIdleTimer();
    this.paused = false;
    void this.sendEvents(true);
    this.clearSession();
    this.initRetryCount = 0;
    this.initFailed = false;
  }

  private handleActivity = (): void => {
    this.lastActivityAt = Date.now();
    if (this.paused) this.resumeRecording();
  };

  private handleVisibilityChange = (): void => {
    if (!this.pauseOnHidden) return;
    this.hiddenWhileStarting = this.starting && document.visibilityState === "hidden";
    if (document.visibilityState === "hidden") {
      this.pauseRecording();
    } else {
      this.handleActivity();
    }
  };

  private handleUnload = (): void => {
    if (this.sessionInitialized && this.hasBufferedEvents()) {
      void this.sendEvents(true);
    }
  };

  private attachGlobalListeners(): void {
    if (this.globalListenersAttached) return;
    this.globalListenersAttached = true;

    this.originalPushState = window.history.pushState;
    this.originalReplaceState = window.history.replaceState;

    const flushAndCheck = (): void => {
      if (this.stopFn && this.hasBufferedEvents()) void this.sendEvents(false);
      setTimeout(() => this.checkPath(), 100);
    };

    window.history.pushState = ((...args: Parameters<History["pushState"]>) => {
      this.originalPushState?.apply(window.history, args);
      flushAndCheck();
    }) as History["pushState"];

    window.history.replaceState = ((...args: Parameters<History["replaceState"]>) => {
      this.originalReplaceState?.apply(window.history, args);
      flushAndCheck();
    }) as History["replaceState"];

    window.addEventListener("popstate", this.handlePopState);
    window.addEventListener("beforeunload", this.handleUnload);
    window.addEventListener("pagehide", this.handleUnload);
    document.addEventListener("visibilitychange", this.handleVisibilityChange);
    // These stay attached while paused — they are how a paused recorder learns
    // the visitor came back.
    for (const name of ACTIVITY_EVENTS) {
      window.addEventListener(name, this.handleActivity, { passive: true, capture: true });
    }
    window.addEventListener("input", this.handleInput, { passive: true, capture: true });
    window.addEventListener("reset", this.handleFormReset, { passive: true, capture: true });
  }

  private detachGlobalListeners(): void {
    if (!this.globalListenersAttached) return;
    this.globalListenersAttached = false;

    if (this.originalPushState) {
      window.history.pushState = this.originalPushState;
      this.originalPushState = null;
    }
    if (this.originalReplaceState) {
      window.history.replaceState = this.originalReplaceState;
      this.originalReplaceState = null;
    }
    window.removeEventListener("popstate", this.handlePopState);
    window.removeEventListener("beforeunload", this.handleUnload);
    window.removeEventListener("pagehide", this.handleUnload);
    document.removeEventListener("visibilitychange", this.handleVisibilityChange);
    for (const name of ACTIVITY_EVENTS) {
      window.removeEventListener(name, this.handleActivity, { capture: true });
    }
    window.removeEventListener("input", this.handleInput, { capture: true });
    window.removeEventListener("reset", this.handleFormReset, { capture: true });
  }

  private handlePopState = (): void => {
    if (this.stopFn && this.hasBufferedEvents()) void this.sendEvents(false);
    setTimeout(() => this.checkPath(), 100);
  };

  private checkPath(): void {
    if (!this.enabled || this.initFailed) {
      if (!this.enabled) this.stopRecording();
      return;
    }
    const isExcluded = matchesAnyPath(window.location.pathname, this.excludedPaths);
    const isRecording = this.stopFn !== null;
    if (isExcluded) this.debugLog(`not recording ${window.location.pathname}: excluded path`);
    if (isExcluded && isRecording) {
      this.stopRecording();
    } else if (!isExcluded && !isRecording && !this.paused) {
      void this.startRecording();
    }
  }

  public start(): void {
    if (this.enabled && this.stopFn) return;
    if (isIdentityResetPending()) {
      // A reset is waiting for the server, so the device may still name the
      // previous visitor: wait for it to confirm, then `resumeAfterReset()`
      // starts this recording under the new one. An explicit `stop()` in the
      // meantime cancels it.
      this.enabled = false;
      this.resumeAfterResetPending = true;
      return;
    }
    this.enabled = true;
    this.libraryLoadFailures = 0;
    if (typeof window === "undefined") return;
    this.attachGlobalListeners();
    void this.startRecording();
  }

  /**
   * Stop recording at the app's request (an opt-out, an unmount, a destroy).
   * This also cancels the new replay a pending `reset()` would start, so a
   * visitor who withdraws consent while the reset waits for the server is
   * not recorded again once it succeeds.
   */
  public stop(): void {
    this.resumeAfterResetPending = false;
    this.halt();
  }

  private halt(): void {
    this.enabled = false;
    this.stopRecording();
  }

  public destroy(): void {
    this.stop();
    this.stopIdleTimer();
    this.detachGlobalListeners();
  }

  /**
   * Stop for good and drop every event not uploaded yet, without sending a
   * final batch: the page switched to cookieless mode, which keeps no replay.
   */
  public discard(): void {
    this.pending = [];
    this.inflight = null;
    this.destroy();
  }

  /**
   * `reset()` started (a sign-out): end the current replay, sending what it
   * has to that replay, and remember whether recording was on so
   * `resumeAfterReset()` can start a new one.
   */
  public endForReset(): void {
    if (this.enabled) this.resumeAfterResetPending = true;
    this.halt();
  }

  /**
   * The server confirmed the reset: start a new session if `endForReset()`
   * stopped a recording. Until then nothing is recorded, so activity after a
   * sign-out never joins the previous visitor's replay.
   */
  public resumeAfterReset(): void {
    if (!this.resumeAfterResetPending) return;
    this.resumeAfterResetPending = false;
    this.start();
  }

  public getSessionId(): string | null {
    return this.sessionId || null;
  }

  /** Events discarded because the buffer hit `maxBufferedEvents`. */
  public getDroppedEventCount(): number {
    return this.droppedEvents;
  }

  /** Whether recording is currently suspended for idleness or a hidden tab. */
  public isPaused(): boolean {
    return this.paused;
  }
}
