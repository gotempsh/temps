// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps analytics saved`: analytics questions a project keeps to run again,
 * each with the API path that answers it from current data (ADR-126 D10).
 */

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { resolveAnalyticsProject } from './project.js'
import {
  createSavedInsight,
  deleteSavedInsight,
  getSavedInsight,
  listSavedInsights,
  updateSavedInsight,
} from '../../api/sdk.gen.js'
import type { SavedInsightDefinition, SavedInsightResponse } from '../../api/types.gen.js'
import { newline, header, json, colors, info, success, cancelled } from '../../ui/output.js'
import { promptConfirm } from '../../ui/prompts.js'
import { parsePositive } from './persons.js'

export const KINDS = ['retention', 'impact', 'what_changed', 'funnel_drop_off', 'breakdown'] as const

interface ProjectOptions {
  project?: string
  json?: boolean
}

export function parseKind(raw: string): string {
  if (!(KINDS as readonly string[]).includes(raw)) throw new Error(`--kind must be one of ${KINDS.join(', ')}`)
  return raw
}

/**
 * `--definition` as a definition: a JSON object with a known `kind`. The
 * server checks every parameter; this only catches a malformed argument.
 */
export function parseDefinition(raw: string): SavedInsightDefinition {
  let value: unknown
  try {
    value = JSON.parse(raw)
  } catch (error) {
    throw new Error(`--definition is not JSON: ${error instanceof Error ? error.message : String(error)}`)
  }
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    throw new Error('--definition must be a JSON object, e.g. {"kind":"what_changed","metric":"error_rate"}')
  }
  const kind = (value as { kind?: unknown }).kind
  if (typeof kind !== 'string') throw new Error(`--definition needs a "kind": ${KINDS.join(', ')}`)
  parseKind(kind)
  return value as SavedInsightDefinition
}

/** One saved insight as a line. */
export function describeSavedInsight(insight: SavedInsightResponse): string {
  return `#${insight.id} ${insight.name} [${insight.definition.kind}] → ${insight.run_operation_id}`
}

async function projectId(options: ProjectOptions): Promise<number> {
  await requireAuth()
  await setupClient()
  return (await resolveAnalyticsProject(options.project)).id
}

function unwrap<T>(result: { data?: T; error?: unknown }): T {
  if (result.error || !result.data) throw new Error(getErrorMessage(result.error))
  return result.data
}

function printInsight(insight: SavedInsightResponse, options: ProjectOptions): void {
  if (options.json) {
    json(insight)
    return
  }
  info(describeSavedInsight(insight))
  if (insight.description) info(colors.muted(insight.description))
  info(`Run: GET ${insight.run_path}`)
}

async function list(
  options: ProjectOptions & { kind?: string; page?: string; pageSize?: string },
): Promise<void> {
  const query = {
    kind: options.kind ? parseKind(options.kind) : undefined,
    page: options.page ? parsePositive(options.page, '--page') : undefined,
    page_size: options.pageSize ? parsePositive(options.pageSize, '--page-size') : undefined,
  }
  const project_id = await projectId(options)
  const response = unwrap(await listSavedInsights({ client, path: { project_id }, query }))
  if (options.json) {
    json(response)
    return
  }
  newline()
  header(`Saved insights (${response.total})`)
  if (response.items.length === 0) {
    info('None yet. Save one with: temps analytics saved create --name <name> --definition <json>')
    return
  }
  for (const insight of response.items) info(describeSavedInsight(insight))
  if (response.total_pages > 1) info(colors.muted(`Page ${response.page} of ${response.total_pages}`))
}

async function show(id: string, options: ProjectOptions): Promise<void> {
  const saved_insight_id = parsePositive(id, 'saved insight id')
  const project_id = await projectId(options)
  printInsight(unwrap(await getSavedInsight({ client, path: { project_id, saved_insight_id } })), options)
}

async function create(
  options: ProjectOptions & { name: string; description?: string; definition: string },
): Promise<void> {
  const definition = parseDefinition(options.definition)
  const project_id = await projectId(options)
  const insight = unwrap(
    await createSavedInsight({
      client,
      path: { project_id },
      body: { name: options.name, description: options.description ?? null, definition },
    }),
  )
  if (!options.json) success(`Saved insight ${insight.id} created`)
  printInsight(insight, options)
}

async function update(
  id: string,
  options: ProjectOptions & { name?: string; description?: string; definition?: string },
): Promise<void> {
  const saved_insight_id = parsePositive(id, 'saved insight id')
  const definition = options.definition ? parseDefinition(options.definition) : null
  if (options.name === undefined && options.description === undefined && definition === null) {
    throw new Error('Nothing to change: pass --name, --description or --definition')
  }
  const project_id = await projectId(options)
  const insight = unwrap(
    await updateSavedInsight({
      client,
      path: { project_id, saved_insight_id },
      body: { name: options.name ?? null, description: options.description ?? null, definition },
    }),
  )
  printInsight(insight, options)
}

async function remove(id: string, options: ProjectOptions & { yes?: boolean }): Promise<void> {
  const saved_insight_id = parsePositive(id, 'saved insight id')
  if (!options.yes) {
    const confirmed = await promptConfirm({ message: 'Delete this saved insight? No data is deleted.', default: false })
    if (!confirmed) {
      cancelled()
      return
    }
  }
  const project_id = await projectId(options)
  const insight = unwrap(await deleteSavedInsight({ client, path: { project_id, saved_insight_id } }))
  if (options.json) json(insight)
  else success(`Saved insight ${insight.id} deleted`)
}

export function registerAnalyticsSavedCommands(analytics: Command): void {
  const saved = analytics
    .command('saved')
    .description('Analytics questions kept to run again, each with the path that answers it now')

  saved
    .command('list')
    .description('List saved insights, newest first')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--kind <kind>', `Only one kind: ${KINDS.join(', ')}`)
    .option('--page <n>', 'Page, from 1')
    .option('--page-size <n>', 'Per page (default 20, at most 100)')
    .option('--json', 'Output in JSON format')
    .action(list)

  saved
    .command('show <saved-insight-id>')
    .description('Show a saved insight and the path that runs it')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--json', 'Output in JSON format')
    .action(show)

  saved
    .command('create')
    .description('Save an analytics question')
    .option('-p, --project <project>', 'Project slug or ID')
    .requiredOption('--name <name>', 'Unique in the project, 1 to 200 characters')
    .option('--description <text>', 'What it answers')
    .requiredOption(
      '--definition <json>',
      `The question: {"kind": ${KINDS.map((k) => `"${k}"`).join(' | ')}, ...that endpoint's parameters}`,
    )
    .option('--json', 'Output in JSON format')
    .action(create)

  saved
    .command('update <saved-insight-id>')
    .description('Rename, describe or redefine a saved insight')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--name <name>', 'New name')
    .option('--description <text>', 'New description; an empty one clears it')
    .option('--definition <json>', 'New definition')
    .option('--json', 'Output in JSON format')
    .action(update)

  saved
    .command('delete <saved-insight-id>')
    .description('Delete a saved insight (no data is deleted)')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-y, --yes', 'Skip confirmation')
    .option('--json', 'Output in JSON format')
    .action(remove)
}
