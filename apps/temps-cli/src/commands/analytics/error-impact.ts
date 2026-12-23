// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps analytics error-impact` and `temps analytics page-speed`
 * (ADR-126 D6): errors ranked by the people and revenue they reach, and
 * whether slow page loads convert less.
 */

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { resolveAnalyticsProject } from './project.js'
import { comparePageSpeedConversion, rankErrorsByImpact } from '../../api/sdk.gen.js'
import type { ErrorGroupImpact, Money, PageSpeedConversion, RevenueAmount } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { newline, header, json, colors, info } from '../../ui/output.js'
import { parsePositive } from './persons.js'

function percent(value?: number | null): string {
  return value === null || value === undefined ? 'n/a' : `${(value * 100).toFixed(1)}%`
}

/** `EUR 20.00 + USD 7.50 MRR`, from minor units. */
export function describeMoney(amounts: Money[], suffix: string): string | undefined {
  if (amounts.length === 0) return undefined
  return `${amounts.map((m) => `${m.currency} ${(m.amount_minor / 100).toFixed(2)}`).join(' + ')} ${suffix}`
}

function describeRevenue(amounts: RevenueAmount[]): string | undefined {
  if (amounts.length === 0) return undefined
  return `${amounts.map((m) => `${m.currency} ${m.amount.toFixed(2)}`).join(' + ')} goal revenue`
}

/** One error group as a line: who it reached, then the money. */
export function describeErrorGroup(group: ErrorGroupImpact): string {
  const reach = `${group.paying_customers} paying, ${group.persons} persons, ${group.visitors} visitors, ${group.events} events`
  const money = [describeMoney(group.mrr_at_risk, 'MRR'), describeRevenue(group.goal_revenue)].filter(Boolean)
  return `${group.title} (group ${group.error_group_id}, ${group.status}): ${reach}${money.length > 0 ? `; ${money.join('; ')}` : ''}`
}

/** One page as a line: fast against slow conversion and the verdict. */
export function describePage(page: PageSpeedConversion): string {
  const p75 = page.lcp_p75_ms === null || page.lcp_p75_ms === undefined ? 'n/a' : `${Math.round(page.lcp_p75_ms)} ms`
  return `${page.pathname}: LCP p75 ${p75}; fast ${percent(page.fast_conversion_rate)} of ${page.fast_visitors}, slow ${percent(page.slow_conversion_rate)} of ${page.slow_visitors}; ${page.verdict.replaceAll('_', ' ')}`
}

function optionalPositive(value: string | undefined, name: string): number | undefined {
  return value === undefined ? undefined : parsePositive(value, name)
}

async function errorImpact(options: {
  project?: string
  start?: string
  end?: string
  environmentId?: string
  page?: string
  pageSize?: string
  json?: boolean
}): Promise<void> {
  const environment_id = optionalPositive(options.environmentId, '--environment-id')
  const page = optionalPositive(options.page, '--page')
  const page_size = optionalPositive(options.pageSize, '--page-size')
  await requireAuth()
  await setupClient()
  const projectId = (await resolveAnalyticsProject(options.project)).id
  const response = await withSpinner('Ranking errors by who they reach...', async () => {
    const { data, error } = await rankErrorsByImpact({
      client,
      path: { project_id: projectId },
      query: { start: options.start, end: options.end, environment_id, page, page_size },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(response)
    return
  }
  header(`Errors by impact (${response.total} groups)`)
  info(colors.muted(`${response.window_start} to ${response.window_end}`))
  for (const group of response.error_groups) info(describeErrorGroup(group))
  if (response.events_without_visitor > 0) {
    info(colors.muted(`${response.events_without_visitor} error events had no visitor and are not ranked`))
  }
  if (response.total_pages > response.page) {
    info(colors.muted(`Page ${response.page} of ${response.total_pages}; use --page ${response.page + 1}`))
  }
  newline()
}

async function pageSpeed(options: {
  project?: string
  goalId?: string
  start?: string
  end?: string
  limit?: string
  json?: boolean
}): Promise<void> {
  const goal_id = optionalPositive(options.goalId, '--goal-id')
  const limit = optionalPositive(options.limit, '--limit')
  await requireAuth()
  await setupClient()
  const projectId = (await resolveAnalyticsProject(options.project)).id
  const response = await withSpinner('Comparing fast and slow page loads...', async () => {
    const { data, error } = await comparePageSpeedConversion({
      client,
      path: { project_id: projectId },
      query: { goal_id, start: options.start, end: options.end, limit },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(response)
    return
  }
  header(`Page speed against ${response.goal_name} (fast is LCP at most ${response.threshold_ms} ms)`)
  info(colors.muted(`${response.window_start} to ${response.window_end}`))
  for (const page of response.pages) info(describePage(page))
  newline()
}

export function registerAnalyticsErrorImpactCommands(analytics: Command): void {
  analytics
    .command('error-impact')
    .description('Errors ranked by the paying customers, persons and visitors they reach, with revenue at risk')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--start <iso>', 'Window start (default 7 days before --end, at most 90 days)')
    .option('--end <iso>', 'Window end (default now)')
    .option('--environment-id <id>', "Only this environment's errors")
    .option('--page <n>', 'Page, from 1')
    .option('--page-size <n>', 'Groups per page (default 20, at most 100)')
    .option('--json', 'Output in JSON format')
    .action(errorImpact)

  analytics
    .command('page-speed')
    .description('Whether visitors with slow page loads (LCP) convert less, per page')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--goal-id <id>', "The goal to compare (default the project's first)")
    .option('--start <iso>', 'Window start (default 30 days before --end, at most 90 days)')
    .option('--end <iso>', 'Window end (default now)')
    .option('--limit <n>', 'Most visited pages to compare (default 20, at most 100)')
    .option('--json', 'Output in JSON format')
    .action(pageSpeed)
}
