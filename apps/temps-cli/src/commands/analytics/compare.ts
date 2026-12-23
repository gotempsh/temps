// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps analytics compare`: visitors, sessions, page views and bounce rate
 * in a period against the period of the same length before it, the numbers
 * the console's analytics overview leads with.
 */

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { resolveAnalyticsProject } from './project.js'
import { getAnalyticsOverviewSummary } from '../../api/sdk.gen.js'
import type { OverviewSummaryCounts } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { newline, header, json, colors, info } from '../../ui/output.js'
import { ENVIRONMENT_FILTER } from './scope.js'
import { parsePeriod } from './period.js'

/**
 * A count's change against the previous period: "+12%", "-8%", "new" when
 * the previous period had none, and nothing when both are zero.
 */
export function describeCountChange(current: number, previous: number): string {
  if (previous === 0) return current === 0 ? '' : 'new'
  const percent = Math.round(((current - previous) / previous) * 100)
  return `${percent > 0 ? '+' : ''}${percent}%`
}

/** A rate's change in percentage points: "+1.2 pt", "-3.0 pt". */
export function describeRateChange(current: number | null | undefined, previous: number | null | undefined): string {
  if (current == null || previous == null) return ''
  const points = current - previous
  return `${points > 0 ? '+' : ''}${points.toFixed(1)} pt`
}

/** One line per number, with its previous value and change. */
export function compareLines(current: OverviewSummaryCounts, previous: OverviewSummaryCounts): string[] {
  const counts: Array<[string, keyof OverviewSummaryCounts]> = [
    ['Visitors', 'visitors'],
    ['Sessions', 'sessions'],
    ['Page views', 'page_views'],
  ]
  const lines = counts.map(([label, key]) => {
    const now = current[key] as number
    const before = previous[key] as number
    const change = describeCountChange(now, before)
    return `${label.padEnd(12)}${now.toLocaleString('en-US').padStart(10)}  was ${before.toLocaleString('en-US')}${change ? `  ${change}` : ''}`
  })
  const rate = (value: number | null | undefined) => (value == null ? '—' : `${value.toFixed(1)}%`)
  const change = describeRateChange(current.bounce_rate, previous.bounce_rate)
  lines.push(
    `${'Bounce rate'.padEnd(12)}${rate(current.bounce_rate).padStart(10)}  was ${rate(previous.bounce_rate)}${change ? `  ${change}` : ''}`,
  )
  return lines
}

async function compare(options: { project?: string; period?: string; json?: boolean }): Promise<void> {
  const scope = await ENVIRONMENT_FILTER.read(options)
  const { startDate, endDate, label } = parsePeriod(options.period ?? '24h')
  await requireAuth()
  await setupClient()
  const projectId = (await resolveAnalyticsProject(options.project)).id
  const summary = await withSpinner('Comparing with the previous period...', async () => {
    const { data, error } = await getAnalyticsOverviewSummary({
      client,
      path: { project_id: projectId },
      query: { start_date: startDate, end_date: endDate, ...scope },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(summary)
    return
  }
  header(`Analytics, ${label}, against the period before`)
  info(colors.muted(`${summary.window.start} to ${summary.window.end}, against ${summary.previous_window.start} to ${summary.previous_window.end}`))
  newline()
  for (const line of compareLines(summary.current, summary.previous)) info(line)
  if (summary.current.visitors > 0) {
    const share = Math.round((summary.returning_visitors / summary.current.visitors) * 100)
    info(colors.muted(`${share}% of visitors had been here before`))
  }
  newline()
}

export function registerAnalyticsCompareCommands(analytics: Command): void {
  ENVIRONMENT_FILTER.addTo(
    analytics
      .command('compare')
      .description('Visitors, sessions, page views and bounce rate against the previous period of the same length')
      .option('-p, --project <project>', 'Project slug or ID')
      .option('--period <period>', 'Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 24h, 7d, 30d); at most 366 days', '24h')
      .option('--json', 'Output in JSON format'),
  ).action(compare)
}
