// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  ErrorIngestStatus,
  ForwardingDsnResponse,
  IngestDegradedReason,
  ProjectIngestStatus,
} from '@/api/client'
import { formatBytesBinary } from '@/lib/server-monitoring'

export type IngestVerdictTone = 'ok' | 'warn' | 'error'

export interface IngestVerdict {
  tone: IngestVerdictTone
  label: string
}

/** Backlog share above which the page says ingest is catching up. */
const CATCHING_UP_SHARE = 0.5

/**
 * One line for the state of error ingest, worst first: a low disk, a full
 * backlog, then a database outage (new events are refused, since DSN keys
 * are checked against it, and accepted ones wait on disk), then a long
 * backlog.
 */
export function ingestVerdict(
  status: Pick<
    ErrorIngestStatus,
    'disk_low' | 'spool_bytes' | 'spool_max_bytes' | 'database_available'
  >
): IngestVerdict {
  if (status.disk_low) {
    return { tone: 'error', label: 'Refusing events: disk is low' }
  }
  if (
    status.spool_max_bytes > 0 &&
    status.spool_bytes >= status.spool_max_bytes
  ) {
    return { tone: 'error', label: 'Refusing events: backlog is full' }
  }
  if (!status.database_available) {
    return {
      tone: 'error',
      label: 'Refusing events: database is unreachable',
    }
  }
  if (
    status.spool_max_bytes > 0 &&
    status.spool_bytes / status.spool_max_bytes > CATCHING_UP_SHARE
  ) {
    return { tone: 'warn', label: 'Catching up' }
  }
  return { tone: 'ok', label: 'Accepting events' }
}

/** Poll faster while something is wrong, so recovery shows up quickly. */
export function ingestPollMs(status: ErrorIngestStatus | undefined): number {
  return status && ingestVerdict(status).tone === 'ok' ? 15_000 : 5_000
}

/** A backlog reading, kept between polls to say where it is heading. */
export interface BacklogSample {
  bytes: number
  at: number
}

/** Change smaller than this per minute reads as steady. */
const STEADY_BYTES_PER_MIN = 1024

/**
 * "draining 1.2 MiB/min", "growing 300 KiB/min" or "steady", from the last
 * two polls; `null` until there are two.
 */
export function backlogTrend(
  previous: BacklogSample | undefined,
  current: BacklogSample | undefined
): string | null {
  if (!previous || !current || current.at <= previous.at) return null
  const perMinute =
    ((current.bytes - previous.bytes) * 60_000) / (current.at - previous.at)
  if (Math.abs(perMinute) < STEADY_BYTES_PER_MIN) return 'steady'
  const rate = `${formatBytesBinary(Math.abs(perMinute))}/min`
  return perMinute < 0 ? `draining ${rate}` : `growing ${rate}`
}

export interface RefusalRow {
  key: string
  reason: string
  events: number
  action: string | null
}

/**
 * Everything refused or lost since the server started, one row per reason
 * that happened. An empty list means nothing was.
 */
export function refusalRows(status: ErrorIngestStatus): RefusalRow[] {
  const rows: RefusalRow[] = [
    {
      key: 'rate_limited',
      reason: 'Rate limited (429)',
      events: status.rate_limited_requests,
      action: "Raise the project's rate limit or sample in the SDK.",
    },
    {
      key: 'unknown_key',
      reason: 'Unknown DSN keys (429)',
      events: status.unknown_key_refused_requests,
      action: 'Check the DSN the SDK is configured with.',
    },
    {
      key: 'parse_budget',
      reason: 'Busy, parse memory full (503)',
      events: status.parse_budget_refused_requests,
      action: 'SDKs retry. Persistent: fewer concurrent senders.',
    },
    {
      key: 'saturated',
      reason: 'Busy, writer saturated (503)',
      events: status.rejected_saturated,
      action: 'SDKs retry.',
    },
    {
      key: 'spool_full',
      reason: 'Backlog full (503)',
      events: status.rejected_spool_full,
      action: 'Check the database, or raise the backlog size.',
    },
    {
      key: 'disk_low',
      reason: 'Disk low (503)',
      events: status.rejected_disk_low,
      action: 'Free disk space on the server.',
    },
    {
      key: 'write_failed',
      reason: 'Write failed (503)',
      events: status.rejected_write_failed,
      action: "Check the data directory's disk.",
    },
    {
      key: 'dead_lettered',
      reason: 'Dead-lettered',
      events: status.dead_lettered,
      action: 'Kept under error-spool/dead-letter in the data directory.',
    },
    {
      // The dead-letter area was full or could not be written: these were
      // not kept anywhere, so nothing points at files to recover.
      key: 'dead_letter_dropped',
      reason: 'Lost, dead-letter area full',
      events: status.dead_letter_dropped,
      action: 'Not kept. Fix the cause of the dead-letters, then free disk.',
    },
    {
      key: 'recovered',
      reason: 'Recovered after a crash',
      events: status.replayed_segments,
      action: null,
    },
  ]
  return rows.filter((row) => row.events > 0)
}

/**
 * Whether any event failed to reach the database for good, kept on disk for
 * recovery or lost outright, rather than merely retried.
 */
export function anyLost(status: ErrorIngestStatus): boolean {
  return status.dead_lettered + status.dead_letter_dropped > 0
}

/**
 * The project banner's sentence, or `null` while ingest takes events
 * normally. Only refusing and holding on disk are worth interrupting for.
 */
export function bannerMessage(
  reason: IngestDegradedReason | null | undefined
): { tone: 'warning' | 'error'; text: string } | null {
  switch (reason) {
    case 'disk_low':
      return {
        tone: 'error',
        text: 'This server is refusing error events: disk is low.',
      }
    case 'backlog_full':
      return {
        tone: 'error',
        text: 'This server is refusing error events: its backlog is full.',
      }
    case 'database_unavailable':
      return {
        tone: 'error',
        text: 'This server is refusing new error events: the database is unreachable. Events it already accepted are held on disk.',
      }
    default:
      return null
  }
}

/** The project's own 429s, for the banner when ingest is otherwise fine. */
export function rateLimitedLine(
  status: Pick<ProjectIngestStatus, 'rate_limited_requests'>
): string | null {
  const count = status.rate_limited_requests
  if (count <= 0) return null
  return `${count.toLocaleString()} ${count === 1 ? 'request was' : 'requests were'} refused for this service's rate limit since the server started.`
}

/**
 * The bench script's command line, pointed at this server. The script reads
 * the API token from `TEMPS_TOKEN` itself: passed as a flag, the token would
 * be visible to every account that can list the host's processes.
 */
export function benchCommand(origin: string): string {
  return `python3 scripts/error-ingest-bench.py \\
  --dsn ${origin.replace('://', '://PUBLIC_KEY@')}/PROJECT_ID \\
  --events 20000 --concurrency 64 \\
  --status-url ${origin}/api/error-tracking/ingest-status`
}

/** A forwarding DSN's state on the server status page. */
export function forwardingRowState(
  row: Pick<
    ForwardingDsnResponse,
    'last_error' | 'last_error_at' | 'last_success_at'
  >
): { tone: 'ok' | 'error' | 'idle'; label: string } {
  const lastError = row.last_error_at ? Date.parse(row.last_error_at) : null
  const lastSuccess = row.last_success_at
    ? Date.parse(row.last_success_at)
    : null
  if (row.last_error && lastError !== null && (lastSuccess ?? 0) <= lastError) {
    return { tone: 'error', label: 'Failing' }
  }
  if (lastSuccess !== null) return { tone: 'ok', label: 'Sending' }
  return { tone: 'idle', label: 'Nothing sent yet' }
}
