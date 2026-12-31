// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { sendAnalytics, sendAnalyticsReliable } from "./utils";
import { DEFAULT_BASE_PATH } from "./constants";
import type { JsonValue } from "./types";

export interface EngagementTrackerOptions {
  basePath?: string;
  /** Analytics ingest key (`pa_…`). See `AnalyticsClientOptions.ingestKey`. */
  ingestKey?: string;
  domain?: string;
  heartbeatInterval?: number;
  inactivityTimeout?: number;
  engagementThreshold?: number;
  onHeartbeat?: (data: EngagementData) => void;
  onPageLeave?: (data: EngagementData) => void;
}

export interface EngagementData {
  engagement_time_seconds: number;
  total_time_seconds: number;
  heartbeat_count: number;
  is_engaged: boolean;
  is_visible: boolean;
  time_since_last_activity: number;
}

export class EngagementTracker {
  private startTime: number;
  private engagementTime: number = 0;
  private lastActivityTime: number;
  private lastEngagementStart: number | null = null;
  private heartbeatCount: number = 0;
  private heartbeatInterval: number;
  private inactivityTimeout: number;
  private engagementThreshold: number;
  private isVisible: boolean;
  private isFocused: boolean;
  private isActive: boolean = true;
  private heartbeatTimer: ReturnType<typeof setInterval> | null = null;
  private inactivityTimer: ReturnType<typeof setTimeout> | null = null;
  private hasTrackedLeave: boolean = false;
  private readonly basePath: string;
  private readonly ingestKey?: string;
  private readonly domain: string;
  private readonly onHeartbeat?: (data: EngagementData) => void;
  private readonly onPageLeave?: (data: EngagementData) => void;
  private readonly originalPushState: History["pushState"];

  constructor(options: EngagementTrackerOptions = {}) {
    this.basePath = options.basePath || DEFAULT_BASE_PATH;
    this.ingestKey = options.ingestKey;
    this.domain = options.domain || window.location.hostname;
    this.heartbeatInterval = options.heartbeatInterval || 30000;
    this.inactivityTimeout = options.inactivityTimeout || 30000;
    this.engagementThreshold = options.engagementThreshold || 10000;
    this.onHeartbeat = options.onHeartbeat;
    this.onPageLeave = options.onPageLeave;

    this.startTime = Date.now();
    this.lastActivityTime = Date.now();
    this.isVisible = document.visibilityState === "visible";
    this.isFocused = document.hasFocus();

    this.lastEngagementStart = null;
    this.isActive = false;

    this.originalPushState = window.history.pushState.bind(window.history);
    this.setupEventListeners();
    this.startHeartbeat();
  }

  private setupEventListeners(): void {
    document.addEventListener("visibilitychange", this.handleVisibilityChange);
    window.addEventListener("focus", this.handleFocus);
    window.addEventListener("blur", this.handleBlur);

    const activityEvents = ["mousedown", "keypress", "scroll", "touchstart", "click"];
    activityEvents.forEach((event) => {
      document.addEventListener(event, this.handleUserActivity, { passive: true });
    });

    window.addEventListener("pagehide", this.handlePageLeave);
    window.addEventListener("beforeunload", this.handlePageLeave);

    const original = this.originalPushState;
    window.history.pushState = ((...args: Parameters<History["pushState"]>) => {
      this.handlePageLeave();
      original(...args);
      this.reset();
    }) as History["pushState"];

    window.addEventListener("popstate", this.handleNavigation);
  }

  private handleVisibilityChange = (): void => {
    const wasVisible = this.isVisible;
    this.isVisible = document.visibilityState === "visible";

    if (!wasVisible && this.isVisible) {
      this.startHeartbeat();
    } else if (wasVisible && !this.isVisible) {
      this.pauseEngagement();
    }
  };

  private handleFocus = (): void => {
    this.isFocused = true;
  };

  private handleBlur = (): void => {
    this.isFocused = false;
    this.pauseEngagement();
  };

  private pauseEngagement(): void {
    this.updateEngagementTime();
    this.lastEngagementStart = null;
    if (!this.isVisible) {
      this.stopHeartbeat();
    }
  }

  private handleUserActivity = (): void => {
    if (!this.isVisible || !this.isFocused) return;

    const now = Date.now();

    // Engagement is paused before the first activity, after the inactivity
    // timeout and after a switch to another window or tab.
    if (this.lastEngagementStart === null) {
      this.isActive = true;
      this.lastEngagementStart = now;
      this.startHeartbeat();
    }

    this.lastActivityTime = now;
    this.resetInactivityTimer();
  };

  private resetInactivityTimer(): void {
    if (this.inactivityTimer) {
      clearTimeout(this.inactivityTimer);
    }

    this.inactivityTimer = setTimeout(() => {
      if (this.isVisible) {
        this.updateEngagementTime();
        this.isActive = false;
        this.lastEngagementStart = null;
      }
    }, this.inactivityTimeout);
  }

  /** Add the time since the last call, so that no moment is counted twice. */
  private updateEngagementTime(): void {
    if (this.lastEngagementStart !== null) {
      const now = Date.now();
      this.engagementTime += now - this.lastEngagementStart;
      this.lastEngagementStart = now;
    }
  }

  private startHeartbeat(): void {
    if (this.heartbeatTimer) return;

    this.heartbeatTimer = setInterval(() => {
      if (this.isVisible && this.isActive) {
        this.sendHeartbeat();
      }
    }, this.heartbeatInterval);
  }

  private stopHeartbeat(): void {
    if (this.heartbeatTimer) {
      clearInterval(this.heartbeatTimer);
      this.heartbeatTimer = null;
    }
  }

  private async sendHeartbeat(): Promise<void> {
    this.updateEngagementTime();
    this.heartbeatCount++;

    const data = this.getEngagementData();

    if (this.onHeartbeat) {
      this.onHeartbeat(data);
    }

    await sendAnalytics(
      "event",
      {
        event_name: "heartbeat",
        request_path: window.location.pathname,
        request_query: window.location.search,
        domain: this.domain,
        language: navigator.language,
        event_data: {
          engagement_time: Math.round(this.engagementTime),
          total_time: Math.round(Date.now() - this.startTime),
          is_engaged: data.is_engaged,
          is_visible: this.isVisible,
          time_since_last_activity: data.time_since_last_activity,
          heartbeat_count: this.heartbeatCount,
        } as Record<string, JsonValue>,
      },
      "POST",
      this.basePath,
      this.ingestKey
    );
  }

  private handlePageLeave = (): void => {
    if (this.hasTrackedLeave) return;
    this.hasTrackedLeave = true;

    this.updateEngagementTime();
    const data = this.getEngagementData();

    if (this.onPageLeave) {
      this.onPageLeave(data);
    }

    sendAnalyticsReliable(
      "event",
      {
        event_name: "page_leave",
        request_path: window.location.pathname,
        request_query: window.location.search,
        domain: this.domain,
        language: navigator.language,
        event_data: {
          engagement_time_seconds: data.engagement_time_seconds,
          total_time_seconds: data.total_time_seconds,
          heartbeat_count: this.heartbeatCount,
          was_engaged: data.is_engaged,
          url: window.location.href,
          referrer: document.referrer,
        } as Record<string, JsonValue>,
      },
      this.basePath,
      this.ingestKey
    );
  };

  private handleNavigation = (): void => {
    this.handlePageLeave();
    this.reset();
  };

  private getEngagementData(): EngagementData {
    const totalTime = Date.now() - this.startTime;
    const timeSinceLastActivity = Date.now() - this.lastActivityTime;

    return {
      engagement_time_seconds: Math.round(this.engagementTime / 1000),
      total_time_seconds: Math.round(totalTime / 1000),
      heartbeat_count: this.heartbeatCount,
      is_engaged: this.engagementTime >= this.engagementThreshold,
      is_visible: this.isVisible,
      time_since_last_activity: Math.round(timeSinceLastActivity / 1000),
    };
  }

  private reset(): void {
    this.startTime = Date.now();
    this.engagementTime = 0;
    this.lastActivityTime = Date.now();
    this.heartbeatCount = 0;
    this.hasTrackedLeave = false;
    this.isActive = false;
    this.lastEngagementStart = null;

    if (this.isVisible) {
      this.startHeartbeat();
    }
  }

  public destroy(): void {
    this.handlePageLeave();
    this.stopHeartbeat();

    if (this.inactivityTimer) {
      clearTimeout(this.inactivityTimer);
    }

    document.removeEventListener("visibilitychange", this.handleVisibilityChange);
    window.removeEventListener("focus", this.handleFocus);
    window.removeEventListener("blur", this.handleBlur);
    window.removeEventListener("pagehide", this.handlePageLeave);
    window.removeEventListener("beforeunload", this.handlePageLeave);
    window.removeEventListener("popstate", this.handleNavigation);

    window.history.pushState = this.originalPushState;

    const activityEvents = ["mousedown", "keypress", "scroll", "touchstart", "click"];
    activityEvents.forEach((event) => {
      document.removeEventListener(event, this.handleUserActivity);
    });
  }
}
