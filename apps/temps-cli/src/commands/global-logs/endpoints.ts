// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps logs` commands that map one to one onto an API operation, declared
 * as typed tables (see `src/lib/endpoint.ts`).
 */

import type { Command } from 'commander'
import {
  getLogContext,
  getSavedSearch,
  globalLogAggregate,
  globalLogAttributeKeys,
  globalLogCapabilities,
  globalLogFacetsAttrs,
  globalLogHistogram,
  ingestLogs,
  logIngestBudget,
  purgeProjectLogs,
  searchLogs,
  tailLogs,
  updateSavedSearch,
} from '../../api/sdk.gen.js'
import { endpoint, topGroup } from '../../lib/endpoint.js'
import { colors, header, icons, info, newline, warning } from '../../ui/output.js'
import { printTable, type TableColumn } from '../../ui/table.js'
import { levelColor } from './index.js'

/** One line of `POST /logs/search`; see `LogSearchLine` in the API. */
interface ProjectSearchLine {
  timestamp: string
  level: string
  service: string
  container_id: string
  message: string
  /** Set when `--context-lines` was requested; see `LineContext` in the API. */
  context?: {
    before?: ProjectSearchContextLine[]
    after?: ProjectSearchContextLine[]
  } | null
}

/** A neighbour of a match; see `ContextLine` in the API. */
interface ProjectSearchContextLine {
  timestamp: string
  level: string
  message: string
}

/** A table row: a match, or one of its context lines (rendered muted). */
type ProjectSearchRow = ProjectSearchLine & { isContext?: boolean }

/**
 * Interleave each match with the context lines the server returned for it.
 * The server already merges overlapping windows (a neighbour shared by two
 * matches is attached to the earlier one only), so rows are emitted as-is.
 * Context lines carry no service or container; they inherit the match's,
 * since a context window never crosses containers.
 */
export function projectSearchRows(lines: ProjectSearchLine[]): ProjectSearchRow[] {
  return lines.flatMap((line) => {
    const asRow = (ctx: ProjectSearchContextLine): ProjectSearchRow => ({
      timestamp: ctx.timestamp,
      level: ctx.level,
      service: line.service,
      container_id: line.container_id,
      message: ctx.message,
      isContext: true,
    })
    return [
      ...(line.context?.before ?? []).map(asRow),
      line,
      ...(line.context?.after ?? []).map(asRow),
    ]
  })
}

/** The reply of `POST /logs/search`. */
interface ProjectSearchReply {
  lines?: ProjectSearchLine[]
  next_cursor?: string | null
  partial?: boolean
  scanned_back_to?: string | null
}

function isProjectSearchReply(value: unknown): value is ProjectSearchReply {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

/**
 * Print a page of project log lines, and say so when it is only a page.
 *
 * The generic field dump printed `lines` as one long JSON string and left
 * `next_cursor` in the noise, so a full page read as the complete answer: a
 * search that returned the page size exactly, with a cursor for more, was
 * reported as the total. Here the paging state is the last thing on screen
 * and is never omitted.
 */
function renderProjectSearch(reply: unknown): void {
  if (!isProjectSearchReply(reply)) {
    info('No reply body.')
    return
  }
  const lines = reply.lines ?? []
  newline()
  header(`${icons.info} Log lines (${lines.length} ${lines.length === 1 ? 'line' : 'lines'}, oldest first)`)

  if (lines.length === 0) {
    newline()
    info('No log lines matched. Widen --start-time/--end-time or drop a filter.')
  } else {
    newline()
    const columns: TableColumn<ProjectSearchRow>[] = [
      {
        header: 'Time',
        accessor: (line) => new Date(line.timestamp).toISOString(),
        color: (value) => colors.muted(value),
      },
      {
        header: 'Level',
        key: 'level',
        color: (value, row) => (row.isContext ? colors.muted(value) : levelColor(value)),
      },
      { header: 'Service', accessor: (line) => line.service },
      {
        header: 'Container',
        accessor: (line) => line.container_id.slice(0, 12),
        color: (value) => colors.muted(value),
      },
      {
        header: 'Message',
        accessor: (line) => (line.message.length > 100 ? `${line.message.slice(0, 100)}\u2026` : line.message),
        color: (value, row) => (row.isContext ? colors.muted(value) : value),
      },
    ]
    printTable(projectSearchRows(lines), columns, { style: 'minimal' })
  }

  newline()
  if (reply.partial) {
    // The store's time/byte budget ran out before this page could be proven
    // complete, so the count above is a lower bound. Two runs of the same
    // closed window can stop at different points; only the cursor walk is
    // guaranteed to cover the window.
    warning(
      reply.scanned_back_to
        ? `Partial result: searched back to ${reply.scanned_back_to} before the server's search budget ran out. The count above is a lower bound, not the total.`
        : "Partial result: the server's search budget ran out. The count above is a lower bound, not the total.",
    )
  }
  if (reply.next_cursor) {
    // The cursor remembers the window it was issued for, so a continuation
    // may drop --start-time/--end-time; the other filters must be repeated
    // unchanged or the server rejects the cursor as a different search.
    info(`More lines match. Continue with --cursor ${reply.next_cursor} and the same filters.`)
  } else if (lines.length > 0 && !reply.partial) {
    info('End of results for this window.')
  }
  newline()
}

export function registerGlobalLogsEndpoints(program: Command): void {
  const group = topGroup(program, 'logs', "logs")

  endpoint(group, getLogContext, {
    name: "get-context",
    description: "Get context lines surrounding a specific log line",
    query: {
      timestamp: { kind: 'string!', help: "Target line timestamp (RFC 3339)" },
      container_id: { kind: 'string!', help: "Target line container ID" },
      line_id: { kind: 'string!', help: "Target line_id, as a decimal string" },
      lines: { kind: 'int', help: "Context lines before and after (default: 25, max 50)" },
    },
  })

  endpoint(group, globalLogAggregate, {
    name: "global-aggregate",
    description: "Global log aggregate",
    query: {
      start_time: { kind: 'string!', help: "Window start (RFC 3339)" },
      end_time: { kind: 'string!', help: "Window end (RFC 3339)" },
      source: { kind: 'string', help: "Source kind (default: all)", values: ["collected","application","service"] },
      projects: { kind: 'strings', help: "Project selectors (repeatable)" },
      external_services: { kind: 'strings', help: "External service selectors (repeatable)" },
      scopes: { kind: 'strings', help: "Scope selectors (repeatable)" },
      levels: { kind: 'strings', help: "Levels (repeatable)", values: ["TRACE","DEBUG","INFO","WARN","ERROR"] },
      envs: { kind: 'strings', help: "Environments (repeatable)" },
      services: { kind: 'strings', help: "Services (repeatable)" },
      container_ids: { kind: 'strings', help: "Container ids (repeatable)" },
      node_ids: { kind: 'ints', help: "Node ids (repeatable)" },
      deploy_id: { kind: 'int', help: "Deployment id" },
      group_by: { kind: 'string!', help: "Comma-separated label names and/or attr:<name>" },
      metric: { kind: 'string!', help: "count | count_distinct:<k> | avg:<k> | p50:<k> | p95:<k> | p99:<k> | max:<k> | sum:<k>" },
      limit: { kind: 'int', help: "Max rows returned (default 50, cap 1000)" },
      attr: { kind: 'strings!', help: "Repeatable attribute predicate: <key><op><value> or <key>?" },
    },
  })

  endpoint(group, globalLogAttributeKeys, {
    name: "global-attribute-keys",
    description: "Global log attribute keys",
    query: {
      start_time: { kind: 'string!', help: "Window start (RFC 3339)" },
      end_time: { kind: 'string!', help: "Window end (RFC 3339)" },
      source: { kind: 'string', help: "Source kind (default: all)", values: ["collected","application","service"] },
      projects: { kind: 'strings', help: "Project selectors (repeatable)" },
      external_services: { kind: 'strings', help: "External service selectors (repeatable)" },
      scopes: { kind: 'strings', help: "Scope selectors (repeatable)" },
      levels: { kind: 'strings', help: "Levels (repeatable)", values: ["TRACE","DEBUG","INFO","WARN","ERROR"] },
      envs: { kind: 'strings', help: "Environments (repeatable)" },
      services: { kind: 'strings', help: "Services (repeatable)" },
      container_ids: { kind: 'strings', help: "Container ids (repeatable)" },
      node_ids: { kind: 'ints', help: "Node ids (repeatable)" },
      deploy_id: { kind: 'int', help: "Deployment id" },
      limit: { kind: 'int', help: "Max keys returned (default/cap 1000)" },
    },
  })

  endpoint(group, globalLogCapabilities, {
    name: "global-capabilities",
    description: "Global log capabilities",
  })

  endpoint(group, globalLogFacetsAttrs, {
    name: "global-facets-attrs",
    description: "Global log facets attrs",
    query: {
      start_time: { kind: 'string!', help: "Window start (RFC 3339)" },
      end_time: { kind: 'string!', help: "Window end (RFC 3339)" },
      source: { kind: 'string', help: "Source kind (default: all)", values: ["collected","application","service"] },
      projects: { kind: 'strings', help: "Project selectors (repeatable)" },
      external_services: { kind: 'strings', help: "External service selectors (repeatable)" },
      scopes: { kind: 'strings', help: "Scope selectors (repeatable)" },
      levels: { kind: 'strings', help: "Levels (repeatable)", values: ["TRACE","DEBUG","INFO","WARN","ERROR"] },
      envs: { kind: 'strings', help: "Environments (repeatable)" },
      services: { kind: 'strings', help: "Services (repeatable)" },
      container_ids: { kind: 'strings', help: "Container ids (repeatable)" },
      node_ids: { kind: 'ints', help: "Node ids (repeatable)" },
      deploy_id: { kind: 'int', help: "Deployment id" },
      keys: { kind: 'string!', help: "Comma-separated label names or attr:<name>" },
      attr: { kind: 'strings!', help: "Repeatable attribute predicate: <key><op><value> or <key>?" },
      limit: { kind: 'int', help: "Max values per key (default/cap 1000)" },
    },
  })

  endpoint(group, globalLogHistogram, {
    name: "global-histogram",
    description: "Global log histogram",
    query: {
      start_time: { kind: 'string!', help: "Window start (RFC 3339)" },
      end_time: { kind: 'string!', help: "Window end (RFC 3339)" },
      source: { kind: 'string', help: "Source kind (default: all)", values: ["collected","application","service"] },
      projects: { kind: 'strings', help: "Project selectors (repeatable)" },
      external_services: { kind: 'strings', help: "External service selectors (repeatable)" },
      scopes: { kind: 'strings', help: "Scope selectors (repeatable)" },
      levels: { kind: 'strings', help: "Levels (repeatable)", values: ["TRACE","DEBUG","INFO","WARN","ERROR"] },
      envs: { kind: 'strings', help: "Environments (repeatable)" },
      services: { kind: 'strings', help: "Services (repeatable)" },
      container_ids: { kind: 'strings', help: "Container ids (repeatable)" },
      node_ids: { kind: 'ints', help: "Node ids (repeatable)" },
      deploy_id: { kind: 'int', help: "Deployment id" },
      bucket_secs: { kind: 'int', help: "Bucket width in seconds (default 60)" },
      group_by: { kind: 'string', help: "One label name or attr:<name> to split series by" },
      max_groups: { kind: 'int', help: "Max series before folding the rest into \"other\" (default 8)" },
      attr: { kind: 'strings!', help: "Repeatable attribute predicate: <key><op><value> or <key>?" },
    },
  })

  endpoint(group, ingestLogs, {
    name: "ingest",
    description: "Ingest newline-delimited JSON log lines with a log ingest key",
    body: '@raw',
  }).description(
    'Ingest newline-delimited JSON log lines with a log ingest key. If the server fails while storing them, the lines before the failure are kept, and sending the input again stores those twice. Keep a copy of what you pipe in',
  )

  endpoint(group, logIngestBudget, {
    name: "ingest-budget",
    description: "The ingestion budget and the containers dropping lines over it, for the warnings on the log views",
  })

  endpoint(group, tailLogs, {
    name: "tail",
    description: "Live tail logs via Server-Sent Events",
    query: {
      project_id: { kind: 'string!', help: "Project ID" },
      service: { kind: 'string!', help: "Service name" },
      env: { kind: 'string!', help: "Environment" },
      levels: { kind: 'strings!', help: "Optional level filters" },
      text: { kind: 'string', help: "Optional text filter" },
    },
  })

  endpoint(group, purgeProjectLogs, {
    name: "purge",
    description: "Purge all logs for a project before a given timestamp",
    path: { project_id: 'project' },
    body: {
      before: { kind: 'string!', help: "Delete all logs before this timestamp (ISO 8601)" },
    },
    confirm: "This will purge all logs for a project before a given timestamp.",
  })

  endpoint(group, searchLogs, {
    name: "project-search",
    description: "Search one project's (or one database's) log lines, newest first, with a cursor for the next page",
    body: {
      project_id: { kind: 'int!', help: "Project ID (0 with --external-service-id searches a database's logs)" },
      external_service_id: { kind: 'int', help: "Search this external service's (database's) logs instead" },
      start_time: { kind: 'string', help: "Window start (RFC 3339; default: 1 hour ago)" },
      end_time: { kind: 'string', help: "Window end (RFC 3339; default: now)" },
      text: { kind: 'string', help: "Only lines containing this text" },
      levels: { kind: 'strings', help: "Only these levels (repeatable)", values: ["TRACE","DEBUG","INFO","WARN","ERROR"] },
      envs: { kind: 'strings', help: "Only these environments (repeatable)" },
      services: { kind: 'strings', help: "Only these services (repeatable)" },
      container_ids: { kind: 'strings', help: "Only these containers (repeatable)" },
      node_ids: { kind: 'ints', help: "Only lines from these nodes (repeatable)" },
      deploy_id: { kind: 'int', help: "Only lines from this deployment" },
      context_lines: { kind: 'int', help: "Lines of context around each match" },
      page_size: { kind: 'int', help: "Lines per page" },
      cursor: { kind: 'string', help: "Resume from a previous next_cursor" },
    },
    render: renderProjectSearch,
  })

  endpoint(group, getSavedSearch, {
    name: "get-saved-search",
    description: "Read one saved log search",
    path: { project_id: 'project', saved_search_id: 'int' },
  })

  endpoint(group, updateSavedSearch, {
    name: "update-saved-search",
    description: "Change a saved log search",
    path: { project_id: 'project', saved_search_id: 'int' },
    body: {
      description: { kind: 'string', help: "Absent leaves the description unchanged; an empty string clears it" },
      name: { kind: 'string', help: "Absent leaves the name unchanged" },
      pinned: 'bool',
      query: { kind: 'json', help: "The stored filter set of a saved search" },
      time_range: 'string',
    },
  })
}
