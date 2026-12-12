// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Pool } from "pg";
import { countryForRequest } from "../geo.js";
import { backfillTargets, insertEvent, type IngestBody } from "../db/events.js";
import type { CountryBackfillQueue } from "../backfill.js";
import { errorFields, log } from "../log.js";
import { ingestLimitsFromEnv, type IngestLimits } from "../limits.js";
import {
  createRateLimiter,
  rateLimitAddress,
  rateLimitedResponse,
  type RateLimiter,
} from "../rate-limit.js";

// The limits the event routes enforce (see limits.ts for each variable).
// temps_version is capped as well as properties, or it could carry what the
// properties cap refuses.
export type EventLimits = Pick<
  IngestLimits,
  "eventPropertiesMaxBytes" | "eventsBatchMaxEvents" | "tempsVersionMaxChars"
>;

// Runtime event types are kept in lockstep with the Rust binary's
// `TelemetryEventKind::as_str()` (temps-core/src/telemetry.rs). The validator
// rejects anything not in this set so a typo or rogue client can't pollute the
// table. Add runtime events in BOTH places; cli_setup_step is CLI-only.
export const KNOWN_EVENT_TYPES = new Set([
  // CLI-only, per-attempt setup funnel; not emitted by the Rust runtime.
  "cli_setup_step",
  // Instance lifecycle
  "instance_started",
  "instance_heartbeat",
  "instance_setup_completed",
  "upgrade_completed",
  "upgrade_failed",
  "worker_node_joined",
  "worker_node_join_failed",

  // Deployment funnel
  "deploy_attempted",
  "deploy_succeeded",
  "deploy_failed",
  "deploy_cancelled",
  "rollback_triggered",
  "first_deploy_succeeded",
  "first_deploy_attempted",

  // Project & environment
  "project_created",
  "first_project_created",
  "project_created_from_template",
  "environment_created",
  "scale_to_zero_configured",
  "auto_deploy_enabled",
  "attack_mode_enabled",

  // Git & source
  "git_provider_connected",
  "first_git_provider_connected",
  "git_provider_connect_failed",

  // Domains & networking
  "custom_domain_added",
  "ssl_certificate_issued",
  "ssl_certificate_failed",

  // Managed services
  "service_created",
  "service_cluster_created",
  "service_create_failed",
  "pg_major_upgrade_completed",
  "pg_major_upgrade_failed",
  "pitr_restore_triggered",
  "backup_configured",
  "backup_succeeded",
  "backup_failed",
  "restore_succeeded",
  "restore_failed",

  // Observability suite activation
  "analytics_first_event_received",
  "session_replay_first_session",
  "error_tracking_first_error",
  "ai_gateway_first_request",

  // AI features
  "ai_sre_conversation_started",
  "autofixer_fix_accepted",
  "autofixer_fix_rejected",

  // Auth & security
  "oidc_provider_configured",
  "api_key_created",
  "vulnerability_scan_triggered",

  // Email
  "email_provider_configured",

  // Status page
  "status_page_published",

  // Sandboxes
  "sandbox_created",
  "sandbox_create_failed",
  "sandbox_destroyed",
  "sandbox_first_preview_url",

  // DNS
  "dns_provider_added",
  "dns_provider_validation_failed",
  "dns_managed_domain_added",

  // Instance health — periodic aggregated error counts (ERROR logs by
  // target, console-API 5xx by route template, panics by source location).
  // Counts keyed by compile-time identifiers only; never error messages.
  "error_summary",
]);

interface BatchIngestBody {
  events: IngestBody[];
}

function isValidAnonymousId(id: unknown): id is string {
  return (
    typeof id === "string" &&
    id.length >= 4 &&
    id.length <= 128 &&
    // UUID-ish or slug — no whitespace
    !/\s/.test(id)
  );
}

function isValidEventType(type: unknown): type is string {
  return typeof type === "string" && KNOWN_EVENT_TYPES.has(type);
}

function isValidProperties(p: unknown): p is Record<string, unknown> {
  return typeof p === "object" && p !== null && !Array.isArray(p);
}

function sanitizeProperties(raw: Record<string, unknown>): Record<string, unknown> {
  // Drop keys that look like PII to be safe
  const PII_KEYS = new Set(["email", "name", "ip", "user_agent", "password", "token"]);
  return Object.fromEntries(
    Object.entries(raw).filter(([k]) => !PII_KEYS.has(k.toLowerCase()))
  );
}

function jsonByteLength(value: unknown): number {
  return Buffer.byteLength(JSON.stringify(value), "utf8");
}

function parseEvent(raw: unknown, limits: EventLimits): IngestBody | { error: string } {
  if (typeof raw !== "object" || raw === null) {
    return { error: "event must be an object" };
  }
  const obj = raw as Record<string, unknown>;

  if (!isValidAnonymousId(obj.anonymous_id)) {
    return { error: "anonymous_id must be a non-empty string (8-128 chars, no whitespace)" };
  }
  if (!isValidEventType(obj.event_type)) {
    return {
      error: `unknown event_type '${obj.event_type}'. Accepted: ${[...KNOWN_EVENT_TYPES].join(", ")}`,
    };
  }

  const properties =
    obj.properties !== undefined && isValidProperties(obj.properties)
      ? sanitizeProperties(obj.properties)
      : {};

  if (jsonByteLength(properties) > limits.eventPropertiesMaxBytes) {
    return { error: `properties exceeds ${limits.eventPropertiesMaxBytes} bytes` };
  }
  if (
    typeof obj.temps_version === "string" &&
    obj.temps_version.length > limits.tempsVersionMaxChars
  ) {
    return { error: `temps_version exceeds ${limits.tempsVersionMaxChars} chars` };
  }

  if (obj.event_type === "cli_setup_step") {
    const allowed: Record<string, readonly string[]> = {
      step: ["preflight", "install", "verify", "context"],
      status: ["started", "completed", "failed"],
      method: ["ssh"],
      elapsed_bucket: ["under_minute", "under_five_minutes", "five_minutes_plus"],
    };
    for (const [key, values] of Object.entries(allowed)) {
      if (typeof properties[key] !== "string" || !values.includes(properties[key] as string)) {
        return { error: "invalid CLI setup properties" };
      }
    }
    if (typeof properties.cli_version !== "string" ||
        !/^\d+\.\d+\.\d+(?:[-+][A-Za-z0-9.-]+)?$/.test(properties.cli_version)) {
      return { error: "invalid CLI version" };
    }
    // Reject extra fields instead of trusting the generic PII blacklist.
    if (!isValidProperties(obj.properties) || Object.keys(obj.properties).some(
      key => !Object.hasOwn(allowed, key) && key !== "cli_version"
    )) return { error: "unexpected CLI setup property" };
    if (obj.temps_version !== undefined || obj.occurred_at !== undefined ||
        !/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i.test(obj.anonymous_id as string)) {
      return { error: "invalid CLI setup metadata" };
    }
  }

  let occurred_at: string | undefined;
  if (obj.occurred_at !== undefined) {
    const d = new Date(obj.occurred_at as string);
    if (isNaN(d.getTime())) {
      return { error: "occurred_at must be a valid ISO 8601 timestamp" };
    }
    occurred_at = d.toISOString();
  }

  return {
    anonymous_id: obj.anonymous_id,
    event_type: obj.event_type,
    properties,
    temps_version: typeof obj.temps_version === "string" ? obj.temps_version : undefined,
    occurred_at,
  };
}

export interface EventsRoutesDeps {
  // Background country backfill; enqueueing is synchronous and never touches
  // the database on the request path (see backfill.ts).
  backfill: CountryBackfillQueue;
  resolveCountry?: (req: Request) => string | null;
  // Per-IP event budget shared by both routes; a batch spends one per event.
  rateLimiter?: RateLimiter;
  // Rate-limit key for a request and its TCP peer; see rateLimitAddress.
  resolveClientIp?: (req: Request, peer: string | null) => string | null;
  limits?: EventLimits;
}

export function createEventsRoutes(pool: Pool, deps: EventsRoutesDeps) {
  const resolveCountry = deps.resolveCountry ?? countryForRequest;
  const resolveClientIp = deps.resolveClientIp ?? rateLimitAddress;
  const rateLimiter =
    deps.rateLimiter ?? createRateLimiter(ingestLimitsFromEnv().eventsPerMinute);
  const limits: EventLimits = deps.limits ?? ingestLimitsFromEnv();
  const batchMax = limits.eventsBatchMaxEvents;

  // No resolvable address (neither a forwarded header nor a peer, which only
  // happens when a handler is called outside the server) fails open; the body
  // and properties caps still apply either way.
  const overBudget = (req: Request, peer: string | null, cost: number): boolean => {
    const ip = resolveClientIp(req, peer);
    return ip !== null && rateLimiter.isLimited(ip, cost);
  };

  return {
    // POST /v1/events — single event
    // `peer` is the TCP peer address, from the server.
    async postEvent(req: Request, peer: string | null = null): Promise<Response> {
      // Budget first, so rejected payloads spend it too.
      if (overBudget(req, peer, 1)) return rateLimitedResponse();

      let body: unknown;
      try {
        body = await req.json();
      } catch {
        return Response.json({ error: "invalid JSON body" }, { status: 400 });
      }

      const parsed = parseEvent(body, limits);
      if ("error" in parsed) {
        return Response.json({ error: parsed.error }, { status: 422 });
      }

      // Derive country from the request IP (never stored) for this request.
      const country = resolveCountry(req);

      try {
        await insertEvent(pool, parsed, country);
      } catch (err) {
        log("error", "events", "db insert failed", errorFields(err));
        return Response.json({ error: "internal server error" }, { status: 500 });
      }
      deps.backfill.enqueue(backfillTargets([parsed]), country);

      return Response.json({ ok: true }, { status: 201 });
    },

    // POST /v1/events/batch — up to 100 events in one request
    async postBatch(req: Request, peer: string | null = null): Promise<Response> {
      // Spend the budget before validating, so neither batching nor a stream
      // of rejected requests gets more than the per-event budget: one unit
      // per event, one for a body that isn't JSON or has no events array, the
      // batch maximum for an oversized batch. Each request is charged once.
      let body: unknown;
      try {
        body = await req.json();
      } catch {
        if (overBudget(req, peer, 1)) return rateLimitedResponse();
        return Response.json({ error: "invalid JSON body" }, { status: 400 });
      }

      const b = body as BatchIngestBody;
      const cost = Array.isArray(b?.events)
        ? Math.min(Math.max(b.events.length, 1), batchMax)
        : 1;
      if (overBudget(req, peer, cost)) return rateLimitedResponse();

      if (!Array.isArray(b?.events)) {
        return Response.json({ error: "body must have an 'events' array" }, { status: 422 });
      }
      if (b.events.length === 0) {
        return Response.json({ error: "events array must not be empty" }, { status: 422 });
      }
      if (b.events.length > batchMax) {
        return Response.json(
          { error: `max ${batchMax} events per batch` },
          { status: 422 }
        );
      }

      const parsed: IngestBody[] = [];
      const errors: { index: number; error: string }[] = [];
      for (let i = 0; i < b.events.length; i++) {
        const result = parseEvent(b.events[i], limits);
        if ("error" in result) {
          errors.push({ index: i, error: result.error });
        } else {
          parsed.push(result);
        }
      }

      if (errors.length > 0) {
        return Response.json({ error: "validation failed", details: errors }, { status: 422 });
      }

      // One country for the whole batch — all events in a request share the
      // same client IP. Derived transiently; the IP is never stored.
      const country = resolveCountry(req);

      try {
        // Insert all events concurrently (pool handles connection reuse)
        await Promise.all(parsed.map((e) => insertEvent(pool, e, country)));
      } catch (err) {
        log("error", "events", "batch insert failed", errorFields(err));
        return Response.json({ error: "internal server error" }, { status: 500 });
      }
      // Queued only after the inserts succeeded, so the flush can't race them.
      deps.backfill.enqueue(backfillTargets(parsed), country);

      return Response.json({ ok: true, accepted: parsed.length }, { status: 201 });
    },
  };
}
