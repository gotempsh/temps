// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { searchLogs } from '@/api/client/sdk.gen'
import type { SearchLogsRequest } from '@/api/client/types.gen'
import {
  keepPreviousData,
  useInfiniteQuery,
  useQuery,
} from '@tanstack/react-query'

// ── Types matching the Rust SearchLogsResponse ─────────────────────────

export type LogLevel = 'ERROR' | 'WARN' | 'INFO' | 'DEBUG' | 'TRACE'
export type LogStream = 'stdout' | 'stderr'

export interface ContextLine {
  timestamp: string
  level: LogLevel
  message: string
  fields: Record<string, unknown> | null
  /**
   * Decimal-string `line_id`. It is a 64-bit value seeded from Unix
   * nanoseconds, far past `Number.MAX_SAFE_INTEGER` — compare it, never parse
   * it.
   */
  line_id: string
  is_match: boolean
}

export interface LineContext {
  before: ContextLine[]
  after: ContextLine[]
}

export interface LogSearchLine {
  timestamp: string
  level: LogLevel
  /** stdout or stderr. */
  stream: LogStream
  service: string
  message: string
  fields: Record<string, unknown> | null
  /** Decimal-string line identity — see {@link ContextLine.line_id}. */
  line_id: string
  deploy_id: number | null
  /**
   * Container this line came from — lets the UI tag/group a combined view, and
   * the second component of the line's `(timestamp, container_id, line_id)`
   * identity.
   */
  container_id?: string
  /** Worker node id (null/absent = control-plane-local). */
  node_id?: number | null
  /** Human-readable node name for display. */
  node_name?: string | null
  /** Raw grep -C surrounding lines, present only when contextLines > 0. */
  context?: LineContext | null
}

/** A distinct container/node/service available in the queried scope — used to
    populate the filter dropdowns with the full set of options regardless of the
    active container/node filter. */
export interface LogSource {
  container_id: string
  service: string
  node_id?: number | null
  node_name?: string | null
}

export interface SearchLogsResponse {
  /** Oldest first, so a terminal-style viewer appends newer lines at the bottom. */
  lines: LogSearchLine[]
  /**
   * Keyset cursor for the next (older) page; `null` means the window has been
   * read to its start. A page may carry a cursor and no lines: the server's
   * search budget ran out before it found a match (see `partial`).
   */
  next_cursor: string | null
  /**
   * The search budget ran out before this page could be proven complete, so
   * counts so far are a lower bound. `next_cursor` resumes the scan.
   */
  partial: boolean
  /** How far back a partial page got before the budget ran out. */
  scanned_back_to?: string | null
  /** Full set of sources for the scope (first page only). */
  available_sources?: LogSource[]
}

export interface LogSearchParams {
  projectId: number
  /**
   * When set, search an imported/managed external service's logs instead of a
   * project's. `projectId` is ignored server-side in this mode.
   */
  externalServiceId?: number
  startTime?: string
  endTime?: string
  levels?: LogLevel[]
  services?: string[]
  envs?: string[]
  text?: string
  cursor?: string
  pageSize?: number
  /** grep -C: raw lines to show before AND after each match (0 = off). */
  contextLines?: number
  /** Filter to logs emitted by a single deployment (deployments.id). */
  deployId?: number
  /** Filter to specific containers (Docker container IDs). Empty/undefined = all. */
  containerIds?: string[]
  /** Filter to specific worker nodes (node_id). Empty/undefined = all nodes. */
  nodeIds?: number[]
  /** Bump to force a brand-new query (busts the infinite-query cache so the
      viewer collapses back to a single newest page and re-tails). Ignored by
      the plain {@link useLogHistory} hook. */
  refreshKey?: number
}

// ── API call ───────────────────────────────────────────────────────────

/**
 * Fetch one page of `POST /logs/search`. Shared by the first-page query and
 * every "load older" continuation so both send the same filters (a cursor is
 * only valid for the exact filter set it was issued for) and both surface the
 * server's Problem detail on failure.
 */
export async function fetchLogSearchPage(
  params: LogSearchParams
): Promise<SearchLogsResponse> {
  const body: SearchLogsRequest = {
    project_id: params.projectId,
  }

  if (params.externalServiceId != null)
    body.external_service_id = params.externalServiceId
  if (params.startTime) body.start_time = params.startTime
  if (params.endTime) body.end_time = params.endTime
  if (params.levels?.length) body.levels = params.levels
  if (params.services?.length) body.services = params.services
  if (params.envs?.length) body.envs = params.envs
  if (params.text) body.text = params.text
  if (params.cursor) body.cursor = params.cursor
  if (params.pageSize) body.page_size = params.pageSize
  if (params.contextLines && params.contextLines > 0)
    body.context_lines = params.contextLines
  if (params.deployId != null) body.deploy_id = params.deployId
  if (params.containerIds?.length) body.container_ids = params.containerIds
  if (params.nodeIds?.length) body.node_ids = params.nodeIds

  const response = await searchLogs({ body })

  // When the server returns a non-2xx status and throwOnError is false the
  // hey-api client resolves with { data: undefined }.  Throw explicitly so
  // React Query sets `error` and the UI shows the failure state instead of
  // crashing in getNextPageParam when it receives an undefined page.
  if (response.data == null) {
    const problem = response.error as
      { detail?: string; title?: string } | undefined
    throw new Error(
      problem?.detail ??
        problem?.title ??
        'Log search returned no data — the server may have returned an error'
    )
  }

  return response.data as SearchLogsResponse
}

// ── React Query hook ───────────────────────────────────────────────────

export function useLogHistory(params: LogSearchParams, enabled = true) {
  return useQuery({
    queryKey: [
      'log-history',
      params.projectId,
      params.externalServiceId,
      params.startTime,
      params.endTime,
      params.levels,
      params.services,
      params.envs,
      params.text,
      params.cursor,
      params.pageSize,
      params.contextLines,
      params.deployId,
      params.containerIds,
      params.nodeIds,
    ],
    queryFn: () => fetchLogSearchPage(params),
    enabled:
      enabled && (!!params.projectId || params.externalServiceId != null),
    staleTime: 1000 * 30, // 30 seconds
    placeholderData: keepPreviousData,
  })
}

/**
 * Infinite/tailing variant of {@link useLogHistory} for terminal-style viewers.
 *
 * The server bounds the first page (no cursor) to the *newest* `pageSize`
 * matches and returns them oldest→newest, so the caller can render newest at
 * the bottom and scroll to it on load. Each `fetchNextPage()` walks `next_cursor`
 * into strictly *older* lines — the caller prepends those at the top. Pages are
 * therefore concatenated as `[...pages].reverse().flatMap(p => p.lines)` to get
 * a single fully-ascending rope (oldest loaded at the top, newest at the bottom).
 *
 * Changing any filter (or bumping `refreshKey`) resets to a fresh newest page.
 */
export function useLogHistoryInfinite(
  params: Omit<LogSearchParams, 'cursor'>,
  enabled = true
) {
  return useInfiniteQuery({
    queryKey: [
      'log-history-infinite',
      params.projectId,
      params.externalServiceId,
      params.startTime,
      params.endTime,
      params.levels,
      params.services,
      params.envs,
      params.text,
      params.pageSize,
      params.contextLines,
      params.deployId,
      params.containerIds,
      params.nodeIds,
      params.refreshKey,
    ],
    queryFn: ({ pageParam }) =>
      fetchLogSearchPage({ ...params, cursor: pageParam ?? undefined }),
    initialPageParam: undefined as string | undefined,
    // lastPage is the most recently fetched (oldest) page; its next_cursor
    // points at the next-older page. Undefined stops the "load older" walk.
    getNextPageParam: (lastPage) => lastPage?.next_cursor ?? undefined,
    enabled:
      enabled && (!!params.projectId || params.externalServiceId != null),
    staleTime: 1000 * 30,
  })
}
