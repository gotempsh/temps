// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps analytics retention` (ADR-126 D10): do visitors come back, week
 * after week?
 */

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { resolveAnalyticsProject } from './project.js'
import { getRetention } from '../../api/sdk.gen.js'
import type { RetentionCohort, RetentionSplitKind } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { newline, header, json, colors, info } from '../../ui/output.js'
import { parsePositive } from './persons.js'

const SPLITS: RetentionSplitKind[] = ['flag_variant', 'error_in_first_session']

export function parseSplit(value: string): RetentionSplitKind {
  const split = SPLITS.find((s) => s === value.trim())
  if (!split) throw new Error(`--split must be one of ${SPLITS.join(', ')}`)
  return split
}

/** One cohort as a row: week, segment, size, then each week's rate. */
export function describeCohort(cohort: RetentionCohort): string {
  const week = cohort.cohort_start.slice(0, 10)
  const segment = cohort.segment ? ` [${cohort.segment}]` : ''
  const rates = cohort.periods
    .map((p) => `${(p.rate * 100).toFixed(0)}%${p.complete ? '' : '*'}`)
    .join('  ')
  return `${week}${segment} (${cohort.visitors}): ${rates}`
}

async function retention(options: {
  project?: string
  startEvent?: string
  returnEvent?: string
  cohorts?: string
  periods?: string
  start?: string
  environmentId?: string
  split?: string
  flagKey?: string
  json?: boolean
}): Promise<void> {
  const cohorts = options.cohorts === undefined ? undefined : parsePositive(options.cohorts, '--cohorts')
  const periods = options.periods === undefined ? undefined : parsePositive(options.periods, '--periods')
  const environment_id =
    options.environmentId === undefined ? undefined : parsePositive(options.environmentId, '--environment-id')
  const split = options.split === undefined ? undefined : parseSplit(options.split)
  await requireAuth()
  await setupClient()
  const projectId = (await resolveAnalyticsProject(options.project)).id
  const response = await withSpinner('Building weekly cohorts...', async () => {
    const { data, error } = await getRetention({
      client,
      path: { project_id: projectId },
      query: {
        start_event: options.startEvent,
        return_event: options.returnEvent,
        cohorts,
        periods,
        start: options.start,
        environment_id,
        split,
        flag_key: options.flagKey,
      },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(response)
    return
  }
  header(`Retention: ${response.start_event} then ${response.return_event}`)
  info(colors.muted('Week (visitors): share returning in week 0, 1, 2... (* still in progress)'))
  if (response.cohorts.length === 0) info('No visitor started a cohort in these weeks')
  for (const cohort of response.cohorts) info(describeCohort(cohort))
  newline()
}

export function registerAnalyticsRetentionCommands(analytics: Command): void {
  analytics
    .command('retention')
    .description('Weekly cohorts and the share of visitors returning each week after')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--start-event <name>', 'Event that starts a cohort (default a page view)')
    .option('--return-event <name>', 'Event that counts as returning (default a page view)')
    .option('--cohorts <n>', 'Weekly cohorts, 1 to 12 (default 8)')
    .option('--periods <n>', 'Weeks followed after each cohort, 1 to 12 (default 8)')
    .option('--start <iso>', "Any instant in the first cohort's week (default: last cohort is this week)")
    .option('--environment-id <id>', "Only this environment's events")
    .option('--split <kind>', `Split each cohort: ${SPLITS.join(' or ')}`)
    .option('--flag-key <key>', 'The flag for --split flag_variant')
    .option('--json', 'Output in JSON format')
    .action(retention)
}
