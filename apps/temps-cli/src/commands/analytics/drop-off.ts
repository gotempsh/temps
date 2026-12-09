// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps analytics drop-off`: why sessions leave a funnel at a step
 * (ADR-126 D6). Compares sessions that went on with those that stopped.
 */

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { resolveAnalyticsProject } from './project.js'
import { explainFunnelDropOff } from '../../api/sdk.gen.js'
import type { DropOffResponse, ShareDifference } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { newline, header, json, colors, info } from '../../ui/output.js'
import { parsePositive } from './persons.js'

function percent(value: number): string {
  return `${(value * 100).toFixed(1)}%`
}

/** `Safari: 50.0% of dropped, 10.0% of continued`. */
export function describeShare(share: ShareDifference): string {
  return `${share.value}: ${percent(share.dropped_share)} of dropped, ${percent(share.continued_share)} of continued`
}

/** The response as lines, findings first. */
export function describeDropOff(response: DropOffResponse): string[] {
  const lines = [...response.findings]
  if (response.errors.length > 0) {
    lines.push('Errors:')
    for (const error of response.errors) {
      lines.push(
        `  ${error.title} (group ${error.error_group_id}): ${percent(error.dropped_share)} of dropped, ${percent(error.continued_share)} of continued`,
      )
    }
  }
  const latency = response.latency
  if (latency) {
    const ms = (value?: number | null) => (value === null || value === undefined ? 'n/a' : `${Math.round(value)} ms`)
    lines.push(
      `Latency p95: ${ms(latency.dropped_p95_ms)} dropped, ${ms(latency.continued_p95_ms)} continued (${latency.dropped_requests} and ${latency.continued_requests} requests)`,
    )
  }
  for (const [label, list] of [
    ['Browsers', response.browsers],
    ['Devices', response.devices],
  ] as const) {
    if (list.length > 0) lines.push(`${label}: ${list.slice(0, 3).map(describeShare).join('; ')}`)
  }
  if (response.replays.dropped.length > 0) {
    lines.push(`Replays of dropped sessions: ${response.replays.dropped.map((r) => r.session_replay_id).join(', ')}`)
  }
  for (const missing of response.unavailable) lines.push(`${missing.section} unavailable: ${missing.reason}`)
  return lines
}

async function dropOff(
  funnelId: string,
  options: {
    project?: string
    step: string
    start?: string
    end?: string
    environmentId?: string
    json?: boolean
  },
): Promise<void> {
  const funnel_id = parsePositive(funnelId, 'funnel id')
  const step = parsePositive(options.step, '--step')
  const environment_id =
    options.environmentId === undefined ? undefined : parsePositive(options.environmentId, '--environment-id')
  await requireAuth()
  await setupClient()
  const projectId = (await resolveAnalyticsProject(options.project)).id
  const response = await withSpinner('Comparing sessions that stopped with those that went on...', async () => {
    const { data, error } = await explainFunnelDropOff({
      client,
      path: { project_id: projectId, funnel_id },
      query: { step, start: options.start, end: options.end, environment_id },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(response)
    return
  }
  header(`${response.funnel_name}: ${response.step_name} → ${response.next_step_name}`)
  info(colors.muted(`${response.window_start} to ${response.window_end}`))
  for (const line of describeDropOff(response)) info(line)
  newline()
}

export function registerAnalyticsDropOffCommands(analytics: Command): void {
  analytics
    .command('drop-off <funnel-id>')
    .description('Why sessions leave a funnel at a step: errors, latency, browsers and devices compared')
    .option('-p, --project <project>', 'Project slug or ID')
    .requiredOption('--step <n>', 'The step sessions reached, from 1 (not the last step)')
    .option('--start <iso>', 'Window start (default 30 days before --end, at most 90 days)')
    .option('--end <iso>', 'Window end (default now)')
    .option('--environment-id <id>', "Only this environment's events")
    .option('--json', 'Output in JSON format')
    .action(dropOff)
}
