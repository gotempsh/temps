// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { AnalyticsOptions, SessionRecordingConfig } from "@temps-sdk/analytics-core";
import { init } from "./index";

/**
 * Auto-init entrypoint. Reads configuration from its own <script> tag's
 * `data-*` attributes, with or without `defer` or `async`, and boots Temps
 * analytics on DOMContentLoaded. A `type="module"` tag needs `data-temps` to
 * be found.
 *
 * Usage:
 *   <script
 *     defer
 *     src="https://cdn.jsdelivr.net/npm/@temps-sdk/analytics-browser@0.0.8/dist/temps.min.js">
 *   </script>
 */

/**
 * The tag this script runs from. Browsers only expose it while the script is
 * being evaluated, and `boot()` may run later, so it is kept here. Null in a
 * module script, which is never told its tag.
 */
const ownTag =
  typeof document === "undefined" ? null : (document.currentScript as HTMLScriptElement | null);

/** Looks for the configuration on the page when our own tag does not have it. */
function findConfigTag(): HTMLScriptElement | null {
  return document.querySelector<HTMLScriptElement>("script[data-temps]")
    // A module that asks to store nothing must not be missed because the
    // guess below only knows other attributes.
    ?? (ownTag ? null : document.querySelector<HTMLScriptElement>('script[type="module"][data-cookieless]'))
    ?? Array.from(document.scripts)
      .reverse()
      .find((s) => !!s.dataset?.domain || !!s.dataset?.basePath || !!s.dataset?.ingestKey)
    ?? null;
}

function readOptions(): AnalyticsOptions {
  if (typeof document === "undefined") return {};
  if (ownTag) {
    const own = parseTag(ownTag);
    // A tag without options that waited for DOMContentLoaded may be a bundle
    // that is configured on another tag, which has always been looked up.
    if (document.currentScript === ownTag || Object.keys(own).length > 0) return own;
  }
  const tag = findConfigTag();
  return tag ? parseTag(tag) : {};
}

function parseTag(script: HTMLScriptElement): AnalyticsOptions {
  const ds = script.dataset;
  const opts: AnalyticsOptions = {};
  const recording: SessionRecordingConfig = {};

  if (ds.basePath) opts.basePath = ds.basePath;
  // `data-ingest-key="pa_…"`. Needed when the page is not served by Temps, so
  // there is no Host-based route-table entry to attribute the events with.
  if (ds.ingestKey) opts.ingestKey = ds.ingestKey;
  if (ds.domain) opts.domain = ds.domain;
  // `data-cookieless="true"`: store nothing on the device (ADR 109 D3).
  if (ds.cookieless) opts.cookieless = ds.cookieless === "true";
  if (ds.disabled) opts.disabled = ds.disabled === "true";
  if (ds.ignoreLocalhost) opts.ignoreLocalhost = ds.ignoreLocalhost === "true";
  if (ds.autoTrackPageviews) opts.autoTrackPageviews = ds.autoTrackPageviews === "true";
  if (ds.autoTrackPageLeave) opts.autoTrackPageLeave = ds.autoTrackPageLeave === "true";
  if (ds.pageLeaveEventName) opts.pageLeaveEventName = ds.pageLeaveEventName;
  if (ds.autoTrackSpeedAnalytics) opts.autoTrackSpeedAnalytics = ds.autoTrackSpeedAnalytics === "true";
  if (ds.autoTrackEngagement) opts.autoTrackEngagement = ds.autoTrackEngagement === "true";
  if (ds.heartbeatInterval) opts.heartbeatInterval = Number(ds.heartbeatInterval);
  if (ds.inactivityTimeout) opts.inactivityTimeout = Number(ds.inactivityTimeout);
  if (ds.engagementThreshold) opts.engagementThreshold = Number(ds.engagementThreshold);
  // Outbound links, file downloads and 404 markers (ADR 109 D1), on by default.
  if (ds.autoTrackOutboundLinks) opts.autoTrackOutboundLinks = ds.autoTrackOutboundLinks === "true";
  if (ds.autoTrackFileDownloads) opts.autoTrackFileDownloads = ds.autoTrackFileDownloads === "true";
  if (ds.fileDownloadExtensions) {
    opts.fileDownloadExtensions = ds.fileDownloadExtensions
      .split(",")
      .map((s) => s.trim().replace(/^\./, ""))
      .filter((s) => s.length > 0);
  }
  if (ds.autoTrackNotFound) opts.autoTrackNotFound = ds.autoTrackNotFound === "true";
  if (ds.sessionRecording) opts.enableSessionRecording = ds.sessionRecording === "true";
  if (ds.sessionSampleRate) recording.sessionSampleRate = Number(ds.sessionSampleRate);
  if (ds.maskAllInputs) recording.maskAllInputs = ds.maskAllInputs === "true";
  if (ds.excludedPaths) recording.excludedPaths = ds.excludedPaths.split(",").map((s) => s.trim());
  if (Object.keys(recording).length > 0) opts.sessionRecordingConfig = recording;

  return opts;
}

function boot(): void {
  if (typeof window === "undefined") return;
  init(readOptions());
}

if (typeof document !== "undefined" && document.readyState === "loading") {
  document.addEventListener("DOMContentLoaded", boot, { once: true });
} else {
  boot();
}
