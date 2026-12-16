// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps analytics impact` and `temps analytics deploy-impact`: did a
 * deployment, a flag change, an alarm or any instant move visitors,
 * conversion, bounce, errors, latency or revenue (ADR-126 D4)?
 */

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { resolveAnalyticsProject } from './project.js'
import { getChangeImpact, getDeploymentImpact, listDeploymentImpacts } from '../../api/sdk.gen.js'
import type { ChangeKind, ImpactComparison, ImpactMetric, ImpactResponse } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { newline, header, json, colors, info, warning } from '../../ui/output.js'
import { parsePositive } from './persons.js'

export const IMPACT_METRICS: ImpactMetric[] = [
  'visitors',
  'conversion',
  'bounce_rate',
  'error_rate',
  'p95_latency',
  'revenue',
]

export function parseImpactMetric(raw: string): ImpactMetric {
  const metric = raw.trim().toLowerCase() as ImpactMetric
  if (!IMPACT_METRICS.includes(metric)) {
    throw new Error(`--metric must be one of ${IMPACT_METRICS.join(', ')}; got "${raw}"`)
  }
  return metric
}

/** `--metrics a,b` checked locally, so a typo fails before the request. */
export function parseImpactMetrics(raw: string): string {
  return raw
    .split(',')
    .map((part) => part.trim())
    .filter(Boolean)
    .map((part) => parseImpactMetric(part))
    .join(',')
}

export interface ChangeOptions {
  deployment?: string
  flagChange?: string
  alarm?: string
  at?: string
}

/** Exactly one of the four ways to name the change. */
export function changeFromOptions(
  options: ChangeOptions,
): { change_kind: ChangeKind; change_id?: number; at?: string } {
  const given = [options.deployment, options.flagChange, options.alarm, options.at].filter(
    (value) => value !== undefined,
  )
  if (given.length !== 1) {
    throw new Error('Name the change with exactly one of --deployment, --flag-change, --alarm and --at')
  }
  if (options.deployment !== undefined) {
    return { change_kind: 'deployment', change_id: parsePositive(options.deployment, '--deployment') }
  }
  if (options.flagChange !== undefined) {
    return { change_kind: 'flag_change', change_id: parsePositive(options.flagChange, '--flag-change') }
  }
  if (options.alarm !== undefined) {
    return { change_kind: 'alarm', change_id: parsePositive(options.alarm, '--alarm') }
  }
  return { change_kind: 'instant', at: options.at }
}

function formatValue(comparison: ImpactComparison, value: number | null | undefined): string {
  if (value === null || value === undefined) return 'n/a'
  if (comparison.unit === 'ratio') return `${(value * 100).toFixed(2)}%`
  if (comparison.unit === 'milliseconds') return `${Math.round(value)} ms`
  const rounded = Math.round(value * 10) / 10
  return comparison.currency ? `${rounded} ${comparison.currency}/h` : `${rounded}/h`
}

/** One line per metric: before → after, verdict and why. */
export function describeComparison(comparison: ImpactComparison): string {
  const before = formatValue(comparison, comparison.before.value)
  const after = formatValue(comparison, comparison.after.value)
  const relative =
    comparison.relative_change === null || comparison.relative_change === undefined
      ? ''
      : ` (${comparison.relative_change >= 0 ? '+' : ''}${(comparison.relative_change * 100).toFixed(1)}%)`
  return `${comparison.metric}: ${before} → ${after}${relative}  ${comparison.verdict}: ${comparison.verdict_reason}`
}

function printImpact(response: ImpactResponse): void {
  header(`${response.change.label} (${response.change.kind}, ${response.change.at})`)
  info(colors.muted(`${response.window_hours} h before and after`))
  for (const comparison of response.comparisons) {
    const line = describeComparison(comparison)
    if (comparison.verdict === 'regressed') warning(line)
    else info(line)
  }
  for (const missing of response.unavailable) {
    const where = missing.setup_path ? ` (set up at ${missing.setup_path})` : ''
    info(colors.muted(`${missing.metric}: ${missing.reason}${where}`))
  }
  newline()
}

interface ImpactOptions extends ChangeOptions {
  project?: string
  metrics?: string
  goalId?: string
  windowHours?: string
  json?: boolean
}

async function showImpact(options: ImpactOptions): Promise<void> {
  const change = changeFromOptions(options)
  const metrics = options.metrics === undefined ? undefined : parseImpactMetrics(options.metrics)
  const goal_id = options.goalId === undefined ? undefined : parsePositive(options.goalId, '--goal-id')
  const window_hours =
    options.windowHours === undefined ? undefined : parsePositive(options.windowHours, '--window-hours', 168)
  await requireAuth()
  await setupClient()
  const projectId = (await resolveAnalyticsProject(options.project)).id
  const response = await withSpinner('Comparing before and after...', async () => {
    const { data, error } =
      change.change_kind === 'deployment' && change.change_id !== undefined
        ? await getDeploymentImpact({
            client,
            path: { project_id: projectId, deployment_id: change.change_id },
            query: { metrics, goal_id, window_hours },
          })
        : await getChangeImpact({
            client,
            path: { project_id: projectId },
            query: {
              change_kind: change.change_kind,
              change_id: change.change_id,
              at: change.at,
              metrics,
              goal_id,
              window_hours,
            },
          })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(response)
    return
  }
  printImpact(response)
}

async function listImpacts(options: {
  project?: string
  metric?: string
  goalId?: string
  environmentId?: string
  windowHours?: string
  page?: string
  pageSize?: string
  json?: boolean
}): Promise<void> {
  const metric = options.metric === undefined ? undefined : parseImpactMetric(options.metric)
  const goal_id = options.goalId === undefined ? undefined : parsePositive(options.goalId, '--goal-id')
  const environment_id =
    options.environmentId === undefined ? undefined : parsePositive(options.environmentId, '--environment-id')
  const window_hours =
    options.windowHours === undefined ? undefined : parsePositive(options.windowHours, '--window-hours', 168)
  const page = options.page === undefined ? undefined : parsePositive(options.page, '--page')
  const page_size =
    options.pageSize === undefined ? undefined : parsePositive(options.pageSize, '--page-size', 100)
  await requireAuth()
  await setupClient()
  const projectId = (await resolveAnalyticsProject(options.project)).id
  const result = await withSpinner('Comparing recent deployments...', async () => {
    const { data, error } = await listDeploymentImpacts({
      client,
      path: { project_id: projectId },
      query: { metric, goal_id, environment_id, window_hours, page, page_size },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(result)
    return
  }
  header(`Deployments (${result.total})`)
  for (const deployment of result.deployments) {
    const title = `#${deployment.deployment_id} ${deployment.commit_message ?? deployment.commit_sha ?? ''}`.trim()
    if (deployment.comparison) {
      const line = `${title}  ${describeComparison(deployment.comparison)}`
      if (deployment.comparison.verdict === 'regressed') warning(line)
      else info(line)
    } else {
      info(`${title}  ${colors.muted(deployment.unavailable_reason ?? 'not measurable')}`)
    }
  }
  if (result.total_pages > result.page) {
    info(colors.muted(`Page ${result.page} of ${result.total_pages}; next: --page ${result.page + 1}`))
  }
  newline()
}

export function registerAnalyticsImpactCommands(analytics: Command): void {
  analytics
    .command('impact')
    .description(
      'Did a deployment, flag change, alarm or instant move visitors, conversion, bounce, errors, latency or revenue?',
    )
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--deployment <id>', 'A deployment: compared around when it became ready')
    .option('--flag-change <id>', 'The audit log id of a feature flag change')
    .option('--alarm <id>', 'An alarm: the after window is while it fired')
    .option('--at <iso>', 'Any instant, ISO 8601')
    .option('--metrics <list>', `Comma-separated, from ${IMPACT_METRICS.join(', ')} (default all)`)
    .option('--goal-id <id>', 'Goal for the conversion metric (default the first goal)')
    .option('--window-hours <n>', 'Hours on each side, 1 to 168 (default 24)')
    .option('--json', 'Output in JSON format')
    .action(showImpact)

  analytics
    .command('deploy-impact')
    .description('Recent deployments, newest first, each with its impact on one metric')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--metric <metric>', `One of ${IMPACT_METRICS.join(', ')} (default error_rate)`)
    .option('--goal-id <id>', 'Goal for the conversion metric')
    .option('--environment-id <id>', "Only this environment's deployments")
    .option('--window-hours <n>', 'Hours on each side, 1 to 168 (default 24)')
    .option('--page <n>', 'Page, from 1')
    .option('--page-size <n>', 'Deployments per page, 1 to 100 (default 20)')
    .option('--json', 'Output in JSON format')
    .action(listImpacts)
}
