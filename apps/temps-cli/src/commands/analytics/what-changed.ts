// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps analytics what-changed` (ADR-126 D9): why did a metric move? The
 * window against the one before it, and the candidate causes ranked by a
 * deterministic score.
 */

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { resolveAnalyticsProject } from './project.js'
import { explainWhatChanged } from '../../api/sdk.gen.js'
import type { CandidateCause } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { newline, header, json, colors, info } from '../../ui/output.js'
import { parsePositive } from './persons.js'
import { IMPACT_METRICS, parseImpactMetric } from './impact.js'

/** One cause as a line: score, kind, title, then the evidence. */
export function describeCause(cause: CandidateCause): string {
  return `${cause.score.toFixed(2)}  ${cause.kind.replaceAll('_', ' ')}: ${cause.title}. ${cause.evidence}`
}

async function whatChanged(options: {
  project?: string
  metric: string
  start?: string
  end?: string
  goalId?: string
  limit?: string
  json?: boolean
}): Promise<void> {
  const metric = parseImpactMetric(options.metric)
  const goal_id = options.goalId === undefined ? undefined : parsePositive(options.goalId, '--goal-id')
  const limit = options.limit === undefined ? undefined : parsePositive(options.limit, '--limit')
  await requireAuth()
  await setupClient()
  const projectId = (await resolveAnalyticsProject(options.project)).id
  const response = await withSpinner('Looking for what changed...', async () => {
    const { data, error } = await explainWhatChanged({
      client,
      path: { project_id: projectId },
      query: { metric, start: options.start, end: options.end, goal_id, limit },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(response)
    return
  }
  header(`What changed in ${response.metric.replaceAll('_', ' ')}: ${response.direction}`)
  info(colors.muted(`${response.window.start} to ${response.window.end}, against the window before`))
  if (response.headline) info(response.headline.verdict_reason)
  else if (response.headline_unavailable) info(colors.muted(response.headline_unavailable))
  newline()
  if (response.causes.length === 0) info('No candidate cause in or just before the window')
  for (const cause of response.causes) {
    info(describeCause(cause))
    if (cause.api_path) info(colors.muted(`    ${cause.api_path}`))
  }
  if (response.candidates_considered > response.causes.length) {
    info(colors.muted(`${response.causes.length} of ${response.candidates_considered} candidates; use --limit for more`))
  }
  for (const missing of response.unavailable) info(colors.muted(`${missing.section}: ${missing.reason}`))
  newline()
}

export function registerAnalyticsWhatChangedCommands(analytics: Command): void {
  analytics
    .command('what-changed')
    .description('Why a metric moved: deploys, flag changes, incidents, errors, routes and channels ranked as causes')
    .option('-p, --project <project>', 'Project slug or ID')
    .requiredOption('--metric <metric>', `One of ${IMPACT_METRICS.join(', ')}`)
    .option('--start <iso>', 'Window start (default 24 hours before --end; 1 hour to 7 days)')
    .option('--end <iso>', 'Window end (default now)')
    .option('--goal-id <id>', "The goal for conversion (default the project's first)")
    .option('--limit <n>', 'Causes to show (default 10, at most 50)')
    .option('--json', 'Output in JSON format')
    .action(whatChanged)
}
