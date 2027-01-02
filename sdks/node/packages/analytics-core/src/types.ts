// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { AutoTrackOptions } from "./AutoTracking";
import type { FeatureFlags, FeatureFlagsOptions } from "./FeatureFlags";
import type { Surveys, SurveysOptions } from "./Surveys";

export type JsonPrimitive = string | number | boolean | null;
export type JsonValue = JsonPrimitive | JsonValue[] | { [key: string]: JsonValue };

export interface AnalyticsEventBase {
  event_name: string;
  request_query?: string;
  request_path?: string;
  event_data?: Record<string, JsonValue>;
}

export interface SessionRecordingConfig {
  /**
   * Paths to exclude from recording. Supports `*` wildcards. Merged with the
   * built-in `DEFAULT_EXCLUDED_PATHS` (login, checkout, payment, etc.) unless
   * `useDefaultExcludedPaths` is set to `false`.
   */
  excludedPaths?: string[];
  /**
   * Whether to merge the built-in default excluded paths (see
   * `DEFAULT_EXCLUDED_PATHS`) with `excludedPaths`. Defaults to `true`. Set to
   * `false` to record every path except the ones you explicitly list in
   * `excludedPaths`.
   */
  useDefaultExcludedPaths?: boolean;
  /** Sample rate for recording sessions (0.0 to 1.0). Defaults to 1.0. */
  sessionSampleRate?: number;
  /** Mask all inputs. Defaults to true. */
  maskAllInputs?: boolean;
  /** CSS selector for masking text. Defaults to "[data-mask]". */
  maskTextSelector?: string;
  /** CSS class to block from recording. Defaults to "rr-block". */
  blockClass?: string;
  /** CSS class to ignore from recording. Defaults to "rr-ignore". */
  ignoreClass?: string;
  /** CSS class to mask text. Defaults to "rr-mask". */
  maskTextClass?: string;
  /** Record canvas elements. Defaults to false. */
  recordCanvas?: boolean;
  /**
   * Capture fonts loaded through the FontFace API so replays render with the
   * page's own fonts. Defaults to true.
   */
  collectFonts?: boolean;
  /** Number of events to batch before sending. Defaults to 100. */
  batchSize?: number;
  /** Interval in ms to flush events. Defaults to 10000. */
  flushInterval?: number;
  /**
   * Milliseconds of no user interaction after which recording pauses. A paused
   * recorder detaches rrweb entirely, so a passive tab stops producing events
   * instead of recording page-driven DOM churn forever. Interaction resumes it
   * with a fresh full snapshot, on the same session. Set to `0` to never pause.
   * Defaults to 60000 (1 minute).
   */
  idleTimeout?: number;
  /**
   * Pause recording while the document is hidden (background tab). Defaults to
   * true. Independent of `idleTimeout` — a hidden tab pauses immediately.
   */
  pauseOnHidden?: boolean;
  /**
   * Force a full DOM snapshot every N milliseconds. Snapshots make replay
   * seeking cheap but are by far the largest events, so raising this trades
   * seek time for ingest volume. Defaults to 300000 (5 minutes), or 30000 with
   * `recordCanvas`.
   *
   * By default one is also taken early when the replay needs it to be right:
   * after a failed upload (one per batch), and at most every 30 seconds while
   * uploads keep failing, when the page URL changed or when text stays in a
   * field. With a value set here, early snapshots keep to it as well.
   */
  checkoutEveryNms?: number;
  /**
   * Force a full DOM snapshot every N events. Defaults to 1000, or 200 with
   * `recordCanvas`.
   */
  checkoutEveryNth?: number;
  /**
   * Upper bound on events buffered while the server is unreachable. Past this
   * the oldest events are dropped, so a persistent ingest outage costs bounded
   * memory rather than growing until the tab dies. Defaults to 5000.
   */
  maxBufferedEvents?: number;
  /**
   * Log every failed session-replay request, plus diagnostics: session start,
   * why a page is not recorded (excluded path, sampled out), pauses and
   * resumes. Without it, each kind of failure (init, upload) is reported once
   * per page as a console warning. Defaults to false.
   */
  debug?: boolean;
}

export interface AnalyticsClientOptions {
  /** Base endpoint path. Defaults to `/api/_temps`. */
  basePath?: string;
  /** Set to true to disable analytics (e.g., for tests). */
  disabled?: boolean;
  /** Ignore localhost/test env automatically. Defaults to true. */
  ignoreLocalhost?: boolean;
  /** Custom domain to use for analytics. Defaults to window.location.hostname. */
  domain?: string;
  /**
   * Analytics ingest key (`pa_…`), minted per project in the Temps Console
   * (Project → Analytics → Setup) or with
   * `bunx @temps-sdk/cli analytics keys create`.
   *
   * Only needed when Temps neither serves nor proxies the app. Without a
   * Temps-managed deployment there is no `Host` entry in the proxy route
   * table, so the server cannot tell which project an event belongs to and
   * rejects ingest outright. Presenting the key resolves project and
   * environment scope directly and the `Host` header stops being consulted
   * for attribution. Leave it unset for apps deployed by Temps — that path is
   * unchanged and remains the default.
   *
   * The key is **public by design**: it ships in your browser bundle and
   * appears in request URLs on the `sendBeacon` path. It grants analytics
   * ingest and nothing else. Never put a `tk_` API key, a `dt_` deployment
   * token or an `si_` service ingest token here — those are secrets and do
   * not work on this endpoint.
   */
  ingestKey?: string;
  /**
   * Store nothing on the visitor's device (ADR 109 D3). No visitor or session
   * id is written to `localStorage`, ids an earlier visit stored are deleted,
   * and session recording does not start. Turn it on together with the
   * project's "Cookieless" identity mode in the Temps Console, which makes
   * the server count visitors by a hash that changes every day: a returning
   * visitor counts as new the next day. Defaults to false.
   */
  cookieless?: boolean;
}

export interface AnalyticsOptions extends AnalyticsClientOptions, AutoTrackOptions {
  /**
   * Feature-flag context and server-rendered bootstrap values. Flags are read
   * lazily from `{basePath}/flags`; see `AnalyticsApi.flags`.
   */
  flags?: Pick<FeatureFlagsOptions, "key" | "attributes" | "bootstrap" | "onError">;
  /**
   * In-app surveys defined in the Temps console (ADR 110 D1). Off unless
   * `enabled` is true, so sites without surveys make no extra request. Needs
   * analytics to be on: answers are recorded as analytics events.
   */
  surveys?: Pick<SurveysOptions, "key" | "attributes" | "onError"> & {
    enabled?: boolean;
    /**
     * Render the built-in widget when a survey's conditions are met: on load,
     * on client-side navigation and on a triggering `trackEvent`. Defaults to
     * true. Set false to draw your own UI with `analytics.surveys`.
     */
    autoShow?: boolean;
  };
  /** Auto track pageviews on route changes. Defaults to true. */
  autoTrackPageviews?: boolean;
  /** Auto track page leave events. Defaults to true. */
  autoTrackPageLeave?: boolean;
  /** Custom event name for page leave events. Defaults to "page_leave". */
  pageLeaveEventName?: string;
  /** Auto track speed analytics (Web Vitals). Defaults to true. */
  autoTrackSpeedAnalytics?: boolean;
  /** Auto track engagement with heartbeats. Defaults to true. */
  autoTrackEngagement?: boolean;
  /** Heartbeat interval in milliseconds. Defaults to 30000 (30 seconds). */
  heartbeatInterval?: number;
  /** Inactivity timeout in milliseconds. Defaults to 30000 (30 seconds). */
  inactivityTimeout?: number;
  /** Engagement threshold in milliseconds to consider session engaged. Defaults to 10000 (10 seconds). */
  engagementThreshold?: number;
  /** Enable session recording. Defaults to false. */
  enableSessionRecording?: boolean;
  /** Session recording configuration. */
  sessionRecordingConfig?: SessionRecordingConfig;
}

export interface AnalyticsApi {
  /**
   * Feature flags marked client-visible, evaluated by Temps for this visitor.
   * `flags.get("checkout.v2", false)` is synchronous and returns the fallback
   * until the flags arrive; nothing is fetched until the first read.
   */
  readonly flags: FeatureFlags;
  /**
   * Surveys this visitor may see. Disabled (empty) unless
   * `surveys.enabled` was set; with `autoShow` off, render them yourself
   * from `eligible()` and record answers with `submit()`.
   */
  readonly surveys: Surveys;
  /** Whether analytics are currently enabled. */
  readonly enabled: boolean;
  /**
   * The ingest key this instance was configured with, if any. Framework
   * hooks that send their own beacons outside the plugin instance (e.g.
   * `usePageLeave`'s unload handler) read this as their default so a
   * cross-origin setup only has to configure the key once, on the plugin —
   * not again on every hook that bypasses it.
   */
  readonly ingestKey?: string;
  /** Send a custom event. */
  trackEvent(eventName: string, data?: Record<string, JsonValue>): Promise<void>;
  /** Manually trigger a pageview. */
  trackPageview(): void;
  /**
   * Report the current page as missing: emits a `not_found` event whose
   * `path` property is the current path. For apps that answer `200` for an
   * unknown route, call it from the "not found" view, or put the
   * `data-temps-404` attribute on that view and let the tracker do it.
   */
  trackNotFound(data?: Record<string, JsonValue>): Promise<void>;
  /**
   * Attach your app's user id (and optional traits) to this visitor, e.g.
   * right after signup or sign-in. The server labels the visitor this
   * browser already is; it cannot name another one. Repeating the same call
   * sends nothing. In cookieless mode it sends nothing and resolves to
   * `cookieless_project`.
   */
  identify(userId: string, traits?: Record<string, JsonValue>): Promise<IdentifyResult>;
  /**
   * Forget the identity on sign-out: the next event belongs to a new,
   * anonymous visitor. Rejects with `ResetFailedError` when the server did
   * not confirm it (its tracking cookie still names the old visitor), so
   * retry; the ids stored in the browser are cleared either way.
   */
  reset(): Promise<void>;
  /**
   * The visitor id this tracker stored. `undefined` in cookieless mode,
   * before the first event, or when storage is blocked. A backend on Temps
   * does not need it: the Node SDK's `analytics.identify(request, …)` reads
   * the proxy's `_temps_visitor_id` cookie from the request. It is for a
   * backend calling with a personal API key (`visitorId` option), since
   * deployment tokens only accept that sealed cookie value.
   */
  getVisitorId(): string | undefined;
  /** Enable session recording at runtime. */
  enableSessionRecording(): void;
  /** Disable session recording at runtime. */
  disableSessionRecording(): void;
  /** Tear down all listeners, timers, and recorders. */
  destroy(): void;
}

export interface WebVitalMetric {
  value: number;
  rating: "good" | "needs-improvement" | "poor";
}

export interface SpeedMetric {
  ttfb?: number | null;
  lcp?: number | null;
  fid?: number | null;
  fcp?: number | null;
  cls?: number | null;
  inp?: number | null;
  path?: string | null;
  query?: string | null;
}

/** What `identify()` did. */
export interface IdentifyResult {
  /** Whether the visitor now carries this identity. */
  applied: boolean;
  /**
   * The server's outcome (`updated`, `unchanged`, `visitor_not_found`,
   * `cookieless_project`, `browser_identify_refused`,
   * `server_identity_kept`), or a local one when nothing was sent:
   * `already_sent`, `invalid_user_id`, `network_error`, `http_<status>`,
   * or `reset` when `reset()` ran while it waited for the page view.
   */
  outcome: string;
  message: string;
}
