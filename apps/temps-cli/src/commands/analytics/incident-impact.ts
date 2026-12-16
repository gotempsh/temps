// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps analytics incident-impact` (ADR-126 D6): what an alarm, an uptime
 * incident or a window cost in visitors, conversions and revenue, against
 * the same weekday and hour of the weeks before.
 */

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { resolveAnalyticsProject } from './project.js'
import { getIncidentImpact } from '../../api/sdk.gen.js'
import type { IncidentMetric, IncidentSource } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { newline, header, json, colors, info } from '../../ui/output.js'
import { parsePositive } from './persons.js'

export interface IncidentOptions {
  alarm?: string
  incident?: string
  start?: string
  end?: string
}

/** Exactly one of `--alarm`, `--incident`, or `--start` with `--end`. */
export function incidentSelector(options: IncidentOptions): {
  source: IncidentSource
  id?: number
  start?: string
  end?: string
} {
  const chosen = [options.alarm !== undefined, options.incident !== undefined, options.start !== undefined || options.end !== undefined]
  if (chosen.filter(Boolean).length !== 1) {
    throw new Error('Give exactly one of --alarm <id>, --incident <id>, or --start and --end')
  }
  if (options.alarm !== undefined) return { source: 'alarm', id: parsePositive(options.alarm, '--alarm') }
  if (options.incident !== undefined) {
    return { source: 'uptime_incident', id: parsePositive(options.incident, '--incident') }
  }
  if (options.start === undefined || options.end === undefined) throw new Error('--start and --end go together')
  return { source: 'window', start: options.start, end: options.end }
}

function amount(metric: IncidentMetric, value: number): string {
  if (metric.metric === 'revenue') return `${metric.currency ?? ''} ${(value / 100).toFixed(2)}`.trim()
  return Number.isInteger(value) ? `${value}` : value.toFixed(1)
}

/** One metric as a line: during, usual, shortfall and verdict. */
export function describeIncidentMetric(metric: IncidentMetric): string {
  const name = metric.metric === 'conversions' ? `conversions (goal ${metric.goal_id})` : metric.metric
  const usual =
    metric.baseline_mean === null || metric.baseline_mean === undefined
      ? 'no earlier week'
      : `usually ${amount(metric, metric.baseline_mean)}`
  const shortfall =
    metric.estimated_shortfall === null || metric.estimated_shortfall === undefined
      ? ''
      : `, about ${amount(metric, metric.estimated_shortfall)} lost`
  return `${name}: ${amount(metric, metric.during)} during, ${usual}${shortfall}. ${metric.verdict.replaceAll('_', ' ')}: ${metric.verdict_reason}`
}

async function incidentImpact(
  options: IncidentOptions & { project?: string; goalId?: string; json?: boolean },
): Promise<void> {
  const selector = incidentSelector(options)
  const goal_id = options.goalId === undefined ? undefined : parsePositive(options.goalId, '--goal-id')
  await requireAuth()
  await setupClient()
  const projectId = (await resolveAnalyticsProject(options.project)).id
  const response = await withSpinner('Comparing the incident with earlier weeks...', async () => {
    const { data, error } = await getIncidentImpact({
      client,
      path: { project_id: projectId },
      query: { ...selector, goal_id },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(response)
    return
  }
  const incident = response.incident
  header(`${incident.label} (${response.window_minutes} minutes${incident.ongoing ? ', still open' : ''})`)
  info(colors.muted(`${incident.start} to ${incident.end}; ${response.baseline_weeks} earlier weeks compared`))
  for (const metric of response.metrics) info(describeIncidentMetric(metric))
  for (const missing of response.unavailable) {
    info(colors.muted(`${missing.metric}: ${missing.reason}${missing.setup_path ? ` (${missing.setup_path})` : ''}`))
  }
  newline()
}

export function registerAnalyticsIncidentImpactCommands(analytics: Command): void {
  analytics
    .command('incident-impact')
    .description('Visitors, conversions and revenue an alarm or incident cost, against the same hours of earlier weeks')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--alarm <id>', 'An alarm: from when it fired until it resolved')
    .option('--incident <id>', 'An uptime incident: from its start until it resolved')
    .option('--start <iso>', 'Window start, with --end (5 minutes to 7 days)')
    .option('--end <iso>', 'Window end')
    .option('--goal-id <id>', "The goal for conversions (default the project's first)")
    .option('--json', 'Output in JSON format')
    .action(incidentImpact)
}
