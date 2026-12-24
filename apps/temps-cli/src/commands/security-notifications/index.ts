// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { getSecurityNotifications, updateSecurityNotifications } from '../../api/sdk.gen.js'
import type {
  SecurityNotificationDestinationResponse,
  SecurityNotificationEventResponse,
  SecurityNotificationsResponse,
  UpdateSecurityNotificationsRequest,
} from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { newline, header, json, colors, success, keyValue, warning, info } from '../../ui/output.js'
import { sanitizeTerminalText } from '../../ui/terminal.js'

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
    .description('List security notifications, whether each is sent and which destinations receive them')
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

  security
    .command('approve')
    .description('Send security notifications to the given destinations (keys from `show`)')
    .argument('<destinations...>', 'Destination keys, such as provider:3 or temps_cloud')
    .action((keys: string[]) => destinationsAction(keys, true))

  security
    .command('remove')
    .description('Stop sending security notifications to the given destinations (keys from `show`)')
    .argument('<destinations...>', 'Destination keys, such as provider:3 or temps_cloud')
    .action((keys: string[]) => destinationsAction(keys, false))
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
): Required<Pick<UpdateSecurityNotificationsRequest, 'events'>> {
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

/**
 * The request that approves or removes the destinations named by `keys`.
 * Every key must be one the server listed.
 */
export function buildDestinationsRequest(
  keys: string[],
  approved: boolean,
  destinations: SecurityNotificationDestinationResponse[],
): Required<Pick<UpdateSecurityNotificationsRequest, 'destinations'>> {
  if (keys.length === 0) {
    throw new Error('Name at least one destination key')
  }
  if (destinations.length === 0) {
    throw new Error('No notification provider is configured, so there is no destination to choose')
  }
  const known = new Set(destinations.map((destination) => destination.key))
  const unknown = keys.filter((key) => !known.has(key))
  if (unknown.length > 0) {
    throw new Error(`Unknown destination key(s): ${unknown.join(', ')}. Available: ${[...known].join(', ')}`)
  }
  return { destinations: [...new Set(keys)].map((key) => ({ key, approved })) }
}

/** What to do when nobody receives security notifications, or `null`. */
export function describeSetup(settings: SecurityNotificationsResponse): string | null {
  if (settings.destinations.length === 0) {
    return `Add a notification provider in the console: ${settings.setup_path ?? '/settings/notifications/new'}`
  }
  // Approved already, so approving again would not help.
  if (!settings.destinations.some((destination) => destination.enabled)) {
    return `Enable or connect a destination in the console: ${settings.setup_path ?? '/settings/notifications'}`
  }
  return 'Choose who receives them with `temps security-notifications approve <destination>`'
}

/**
 * Says which of the destinations just approved still receive nothing because
 * they are disabled or not connected, or `null` when all of them do.
 */
export function describeDisabled(
  chosen: { key: string }[],
  destinations: SecurityNotificationDestinationResponse[],
): string | null {
  const keys = new Set(chosen.map((destination) => destination.key))
  const disabled = destinations.filter((destination) => keys.has(destination.key) && !destination.enabled)
  if (disabled.length === 0) {
    return null
  }
  return `Disabled or not connected, so nothing is sent there until it is turned on: ${disabled.map((destination) => destination.key).join(', ')}`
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
  if (settings.partly_delivered_events > 0) {
    parts.push(`${settings.partly_delivered_events} not accepted by every approved destination or recipient`)
  }
  return parts.length > 0 ? `Since the server started: ${parts.join(', ')}` : null
}

/**
 * What `show` prints under a notification: the server's description of what
 * it reports and what it leaves out, or `null` when the server sent none.
 */
export function describeCoverage(event: Pick<SecurityNotificationEventResponse, 'description'>): string | null {
  const description = event.description.trim()
  return description.length > 0 ? description : null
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
    const hint = describeSetup(settings)
    if (hint) {
      info(hint)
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
    const coverage = describeCoverage(event)
    if (coverage) {
      console.log(`    ${colors.muted(sanitizeTerminalText(coverage))}`)
    }
  }

  header('Who receives them')
  if (settings.destinations.length === 0) {
    info('No notification provider is configured')
  }
  for (const destination of settings.destinations) {
    const state = destination.approved ? colors.success('approved') : colors.muted('not approved')
    const disabled = destination.enabled ? '' : colors.warning(' (disabled)')
    keyValue(destination.key, `${state}${disabled}  ${destination.name} [${destination.destination_type}]`)
  }
  newline()
}

async function toggleAction(keys: string[], enabled: boolean): Promise<void> {
  await requireAuth()
  await setupClient()

  const current = await withSpinner('Fetching security notifications...', fetchSettings)
  const body = buildToggleRequest(keys, enabled, current.events)

  await save(body)

  success(`${enabled ? 'Enabled' : 'Disabled'}: ${body.events.map((event) => event.key).join(', ')}`)
}

async function destinationsAction(keys: string[], approved: boolean): Promise<void> {
  await requireAuth()
  await setupClient()

  const current = await withSpinner('Fetching security notifications...', fetchSettings)
  const body = buildDestinationsRequest(keys, approved, current.destinations)

  await save(body)

  success(
    `${approved ? 'Approved for' : 'No longer receiving'} security notifications: ${body.destinations.map((destination) => destination.key).join(', ')}`,
  )
  const disabled = approved ? describeDisabled(body.destinations, current.destinations) : null
  if (disabled) {
    warning(disabled)
  }
}

async function save(body: UpdateSecurityNotificationsRequest): Promise<void> {
  await withSpinner('Updating security notifications...', async () => {
    const { error } = await updateSecurityNotifications({ client, body })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })
}
