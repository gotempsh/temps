// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps settings reachability`: whether the internet reaches this server on
 * ports 80 and 443, measured by a reachability observer that connects back
 * (`/system/public-reach`). The console shows the same under Settings →
 * Public reachability.
 */

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { ValidationError } from '../../utils/errors.js'
import { getPublicReach, measurePublicReach, setPublicReachObserver } from '../../api/sdk.gen.js'
import type { PortReach, PublicReachMeasurement, PublicReachStatus } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { newline, header, icons, json, info, keyValue, success, warning } from '../../ui/output.js'

/** One line for a port, e.g. "Port 443 not reachable: Connections to port 443 were refused." */
export function portLine(port: PortReach, measured: boolean): string {
  const state =
    port.state === 'reachable' ? 'reachable' : port.state === 'not_reachable' ? 'not reachable' : 'not measured'
  return measured ? `Port ${port.port} ${state}: ${port.detail}` : `Port ${port.port} ${state}`
}

/**
 * What one measurement says overall. A port the observer could not measure is
 * neither reachable nor unreachable, so a result with one is incomplete
 * unless another port was definitely not reachable.
 */
export function measurementVerdict(
  measurement: Pick<PublicReachMeasurement, 'measured' | 'ports'>,
): 'unmeasured' | 'reachable' | 'not_reachable' | 'incomplete' {
  if (!measurement.measured) return 'unmeasured'
  if (measurement.ports.some((port) => port.state === 'not_reachable')) return 'not_reachable'
  if (measurement.ports.length === 0 || measurement.ports.some((port) => port.state === 'unmeasured')) return 'incomplete'
  return 'reachable'
}

/** The headline after `settings reachability measure`, and whether it is good news. */
export function measurementHeadline(measurement: Pick<PublicReachMeasurement, 'measured' | 'ports'>): {
  ok: boolean
  text: string
} {
  switch (measurementVerdict(measurement)) {
    case 'unmeasured':
      return { ok: false, text: 'Reachability could not be measured' }
    case 'reachable':
      return { ok: true, text: 'The internet reaches ports 80 and 443' }
    case 'not_reachable':
      return { ok: false, text: 'Not every port is reachable' }
    case 'incomplete':
      return { ok: false, text: 'The measurement is incomplete: at least one port could not be measured' }
  }
}

/** What `settings reachability` prints, without colour, one entry per line. */
export function statusLines(status: PublicReachStatus): string[] {
  const lines = [`Observer: ${status.observer_url ?? 'not configured'}`]
  if (!status.configured) {
    lines.push(status.reason ?? 'Reachability cannot be measured here.')
    if (!status.observer_url) {
      lines.push('Set one with: temps settings reachability set-observer https://observer.example.com')
    }
    return lines
  }
  return [...lines, ...measurementLines(status.last_measurement ?? null)]
}

/** The result of one measurement, or that none was taken since the server started. */
export function measurementLines(measurement: PublicReachMeasurement | null): string[] {
  if (!measurement) return ['Not measured since this server started. Run: temps settings reachability measure']
  const lines = [`Measured at ${measurement.measured_at}`]
  if (!measurement.measured && measurement.reason) lines.push(measurement.reason)
  for (const port of measurement.ports) lines.push(portLine(port, measurement.measured))
  return lines
}

function apiError(error: unknown): Error {
  return new Error(getErrorMessage(error))
}

async function showReachability(options: { json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()
  const status = await withSpinner('Fetching public reachability...', async () => {
    const { data, error } = await getPublicReach({ client })
    if (error || !data) throw apiError(error)
    return data
  })
  if (options.json) {
    json(status)
    return
  }
  newline()
  header(`${icons.info} Public reachability`)
  for (const line of statusLines(status)) info(line)
  newline()
}

async function measureReachability(_options: unknown, command: Command): Promise<void> {
  const options = command.optsWithGlobals<{ json?: boolean }>()
  await requireAuth()
  await setupClient()
  const measurement = await withSpinner('Asking the observer to connect back on ports 80 and 443...', async () => {
    const { data, error } = await measurePublicReach({ client })
    if (error || !data) throw apiError(error)
    return data
  })
  if (options.json) {
    json(measurement)
    return
  }
  newline()
  const headline = measurementHeadline(measurement)
  if (headline.ok) success(headline.text)
  else warning(headline.text)
  for (const line of measurementLines(measurement)) info(line)
  newline()
}

async function setObserver(url: string | undefined, _options: unknown, command: Command): Promise<void> {
  // `--json` may be given before the subcommand, where `reachability` itself takes it.
  const options = command.optsWithGlobals<{ clear?: boolean; json?: boolean }>()
  if (options.clear && url) throw new ValidationError('Pass an observer URL or --clear, not both')
  if (!options.clear && !url) throw new ValidationError('Pass the observer URL, or --clear to remove it')
  await requireAuth()
  await setupClient()
  const observer_url = options.clear ? null : (url as string)
  const status = await withSpinner('Saving the reachability observer...', async () => {
    const { data, error } = await setPublicReachObserver({ client, body: { observer_url } })
    if (error || !data) throw apiError(error)
    return data
  })
  if (options.json) {
    json(status)
    return
  }
  newline()
  success(observer_url ? 'Reachability observer saved' : 'Reachability observer removed')
  keyValue('Observer', status.observer_url ?? 'not configured')
  newline()
}

export function registerReachabilityCommands(settings: Command): void {
  const reachability = settings
    .command('reachability')
    .description('Whether the internet reaches this server on ports 80 and 443')
    .option('--json', 'Output in JSON format')
    .action(showReachability)

  reachability
    .command('measure')
    .description('Ask the reachability observer to connect back on ports 80 and 443 now')
    .option('--json', 'Output in JSON format')
    .action(measureReachability)

  reachability
    .command('set-observer [url]')
    .description('Set the https URL of the reachability observer, or remove it with --clear')
    .option('--clear', 'Remove the observer')
    .option('--json', 'Output in JSON format')
    .action(setObserver)
}
