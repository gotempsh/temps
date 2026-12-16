// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps analytics export`: events, a breakdown or a funnel as CSV,
 * streamed to a file or stdout without holding it in memory (ADR-126 D10).
 */

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { resolveAnalyticsProject } from './project.js'
import { exportBreakdownCsv, exportEventsCsv, exportFunnelCsv } from '../../api/sdk.gen.js'
import type { AggregationLevel, PropertyColumn } from '../../api/types.gen.js'
import { success } from '../../ui/output.js'
import { writeStream } from '../../lib/stream-output.js'
import { parsePositive } from './persons.js'

export const MAX_EXPORT_ROWS = 1_000_000
const LEVELS: AggregationLevel[] = ['events', 'sessions', 'visitors']

interface ExportOptions {
  project?: string
  start?: string
  end?: string
  environment?: string
  output?: string
}

export function parseMaxRows(raw: string): number {
  const rows = parsePositive(raw, '--max-rows')
  if (rows > MAX_EXPORT_ROWS) throw new Error(`--max-rows must be at most ${MAX_EXPORT_ROWS}`)
  return rows
}

export function parseLevel(raw: string): AggregationLevel {
  const level = LEVELS.find((l) => l === raw)
  if (!level) throw new Error(`--level must be one of ${LEVELS.join(', ')}`)
  return level
}

async function projectId(options: ExportOptions): Promise<number> {
  await requireAuth()
  await setupClient()
  return (await resolveAnalyticsProject(options.project)).id
}

/** Write a streamed CSV response to `--output` or stdout. */
async function save(
  result: { data?: unknown; error?: unknown; response?: Response },
  options: ExportOptions,
): Promise<void> {
  if (result.error || !result.response?.ok) throw new Error(getErrorMessage(result.error))
  const bytes = await writeStream(result.data as ReadableStream<Uint8Array> | null, options.output)
  if (options.output) success(`Wrote ${bytes} bytes to ${options.output}`)
}

function environment(options: ExportOptions): number | undefined {
  return options.environment ? parsePositive(options.environment, '--environment') : undefined
}

/** `--after-id` resumes a truncated export inside `--start`'s timestamp, so it needs `--start`. */
export function parseAfterId(raw: string | undefined, start: string | undefined): number | undefined {
  if (raw === undefined) return undefined
  if (!start) throw new Error('--after-id needs --start (both come from the #truncated row)')
  return parsePositive(raw, '--after-id')
}

async function events(
  options: ExportOptions & { event?: string; crawlers?: boolean; maxRows?: string; afterId?: string },
): Promise<void> {
  const query = {
    start: options.start,
    end: options.end,
    event_name: options.event,
    environment_id: environment(options),
    include_crawlers: options.crawlers ? true : undefined,
    max_rows: options.maxRows ? parseMaxRows(options.maxRows) : undefined,
    after_id: parseAfterId(options.afterId, options.start),
  }
  const project_id = await projectId(options)
  await save(await exportEventsCsv({ client, path: { project_id }, query, parseAs: 'stream' }), options)
}

async function breakdown(
  property: string,
  options: ExportOptions & { event?: string; level?: string; limit?: string },
): Promise<void> {
  const query = {
    group_by: property as PropertyColumn,
    start: options.start,
    end: options.end,
    event_name: options.event,
    aggregation_level: options.level ? parseLevel(options.level) : undefined,
    environment_id: environment(options),
    limit: options.limit ? parsePositive(options.limit, '--limit') : undefined,
  }
  const project_id = await projectId(options)
  await save(await exportBreakdownCsv({ client, path: { project_id }, query, parseAs: 'stream' }), options)
}

async function funnel(id: string, options: ExportOptions): Promise<void> {
  const funnel_id = parsePositive(id, 'funnel id')
  const query = { start: options.start, end: options.end, environment_id: environment(options) }
  const project_id = await projectId(options)
  await save(
    await exportFunnelCsv({ client, path: { project_id, funnel_id }, query, parseAs: 'stream' }),
    options,
  )
}

function common(command: Command): Command {
  return command
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--start <iso>', 'Period start (default 30 days before --end; at most 366 days)')
    .option('--end <iso>', 'Period end (default now)')
    .option('--environment <id>', 'Only this environment')
    .option('-o, --output <file>', 'Write the CSV to a file instead of stdout')
}

export function registerAnalyticsExportCommands(analytics: Command): void {
  const exports = analytics.command('export').description('Download events, a breakdown or a funnel as CSV')

  common(exports.command('events').description('Every event, oldest first, streamed (at most 1,000,000)'))
    .option('--event <name>', 'Only events with this name')
    .option('--crawlers', 'Include crawler traffic')
    .option('--max-rows <n>', `Stop after this many events (default and most ${MAX_EXPORT_ROWS})`)
    .option('--after-id <id>', 'Resume a truncated export: with --start, both from its #truncated row')
    .action(events)

  common(
    exports
      .command('breakdown <property>')
      .description('Top values of a property (country, browser, utm_source, pathname, ...)'),
  )
    .option('--event <name>', 'Only events with this name')
    .option('--level <level>', `Count ${LEVELS.join(', ')} (default events)`)
    .option('--limit <n>', 'Values, 1 to 100 (default 100)')
    .action(breakdown)

  common(exports.command('funnel <funnel-id>').description("A funnel's steps: completions, conversion, drop-off")).action(
    funnel,
  )
}
