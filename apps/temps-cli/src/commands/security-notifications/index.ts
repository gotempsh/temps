// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { getSecurityNotifications, updateSecurityNotifications } from '../../api/sdk.gen.js'
import type {
  SecurityNotificationEventResponse,
  SecurityNotificationsResponse,
  UpdateSecurityNotificationsRequest,
} from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { newline, header, json, colors, success, keyValue, warning, info } from '../../ui/output.js'

interface ShowOptions {
  json?: boolean
}

export function registerSecurityNotificationsCommands(program: Command): void {
  const security = program
    .command('security-notifications')
    .alias('security-alerts')
    .description('Notify administrators when security-relevant changes happen')

  security
    .command('show')
    .alias('get')
    .description('List security notifications, whether each is sent and whether they can be delivered')
    .option('--json', 'Output in JSON format')
    .action(showAction)

  security
    .command('enable')
    .description('Send the given security notifications (keys from `show`)')
    .argument('<keys...>', 'Notification keys')
    .action((keys: string[]) => toggleAction(keys, true))

  security
    .command('disable')
    .description('Stop sending the given security notifications (keys from `show`)')
    .argument('<keys...>', 'Notification keys')
    .action((keys: string[]) => toggleAction(keys, false))
}

/**
 * The request that turns `keys` on or off. Every key must be one the server
 * listed, and a notification that cannot be turned off is refused here with
 * the reason, before a request is sent.
 */
export function buildToggleRequest(
  keys: string[],
  enabled: boolean,
  events: SecurityNotificationEventResponse[],
): UpdateSecurityNotificationsRequest {
  if (keys.length === 0) {
    throw new Error('Name at least one notification key')
  }
  const known = new Map(events.map((event) => [event.key, event]))
  const unknown = keys.filter((key) => !known.has(key))
  if (unknown.length > 0) {
    throw new Error(
      `Unknown security notification key(s): ${unknown.join(', ')}. Available: ${events.map((e) => e.key).join(', ')}`,
    )
  }
  if (!enabled) {
    const alwaysOn = keys.filter((key) => known.get(key)?.can_be_turned_off === false)
    if (alwaysOn.length > 0) {
      throw new Error(
        `${alwaysOn.join(', ')} cannot be turned off: it reports changes to where security notifications go`,
      )
    }
  }
  return { events: [...new Set(keys)].map((key) => ({ key, enabled })) }
}

/** What has been lost since the server started, or `null` when nothing was. */
export function describeLosses(settings: SecurityNotificationsResponse): string | null {
  const parts: string[] = []
  if (settings.dropped_events > 0) {
    parts.push(
      `${settings.dropped_events} dropped before reaching the notifier (queue of ${settings.queue_capacity} full, or notifier stopped)`,
    )
  }
  if (settings.failed_events > 0) {
    parts.push(`${settings.failed_events} failed`)
  }
  if (settings.undelivered_events > 0) {
    parts.push(`${settings.undelivered_events} accepted by no destination`)
  }
  return parts.length > 0 ? `Since the server started: ${parts.join(', ')}` : null
}

async function fetchSettings(): Promise<SecurityNotificationsResponse> {
  const { data, error } = await getSecurityNotifications({ client })
  if (error || !data) {
    throw new Error(getErrorMessage(error))
  }
  return data
}

async function showAction(options: ShowOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const settings = await withSpinner('Fetching security notifications...', fetchSettings)

  if (options.json) {
    json(settings)
    return
  }

  if (!settings.configured) {
    newline()
    warning(settings.reason ?? 'Security notifications have nowhere to go')
    if (settings.setup_path) {
      info(`Set up a destination in the console: ${settings.setup_path}`)
    }
  }
  const losses = describeLosses(settings)
  if (losses) {
    warning(losses)
  }

  header('Security notifications')
  for (const event of settings.events) {
    const state = event.enabled ? colors.success('on') : colors.muted('off')
    const always = event.can_be_turned_off ? '' : colors.muted(' (always on)')
    keyValue(event.key, `${state}${always}  ${event.label} [${event.severity}]`)
  }

  header('Delivery')
  for (const delivery of settings.delivery) {
    const state = delivery.configured
      ? colors.success(`${delivery.provider_count} provider(s)`)
      : colors.warning(delivery.reason ?? 'not delivered')
    keyValue(delivery.severity, state)
  }
  newline()
}

async function toggleAction(keys: string[], enabled: boolean): Promise<void> {
  await requireAuth()
  await setupClient()

  const current = await withSpinner('Fetching security notifications...', fetchSettings)
  const body = buildToggleRequest(keys, enabled, current.events)

  await withSpinner('Updating security notifications...', async () => {
    const { error } = await updateSecurityNotifications({ client, body })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success(`${enabled ? 'Enabled' : 'Disabled'}: ${body.events.map((event) => event.key).join(', ')}`)
}
