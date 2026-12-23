// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps settings outbound`: every address the server contacts, as a table,
 * JSON or a plain list for a firewall, and the switch that stops the calls it
 * makes on its own.
 */
import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { client, setupClient } from '../../lib/api-client.js'
import { getOutboundConnections, updatePrivateServer } from '../../api/sdk.gen.js'
import type { OutboundConnection, OutboundConnectionsResponse, UpdatePrivateServerRequest } from '../../api/types.gen.js'
import { ValidationError } from '../../utils/errors.js'
import { withSpinner } from '../../ui/spinner.js'
import { info, json, keyValue, newline, success } from '../../ui/output.js'
import { fail } from '../../lib/command-kit.js'

export interface OutboundOptions {
  json?: boolean
  allowlist?: boolean
  private?: boolean
  public?: boolean
  publicAddress?: string
  clearPublicAddress?: boolean
}

const TRIGGERS: Record<string, string> = {
  automatic: 'On its own',
  configured: 'For something you connected',
  on_request: 'Only when asked',
}

/** The setting to save from the flags over the current one, or `null` when no flag changes it. */
export function buildPrivateServer(
  current: Pick<OutboundConnectionsResponse, 'private_server' | 'public_address'>,
  options: OutboundOptions,
): UpdatePrivateServerRequest | null {
  if (options.private && options.public) throw new ValidationError('Pass --private or --public, not both')
  if (options.publicAddress !== undefined && options.clearPublicAddress) {
    throw new ValidationError('Pass --public-address or --clear-public-address, not both')
  }
  const enabled = options.private ? true : options.public ? false : undefined
  if (enabled === undefined && options.publicAddress === undefined && !options.clearPublicAddress) return null
  return {
    enabled: enabled ?? current.private_server,
    public_address: options.clearPublicAddress ? null : (options.publicAddress ?? current.public_address ?? null),
  }
}

/** One `host<TAB>ports` line per address this server may contact now, sorted and without repeats. */
export function allowlistLines(destinations: OutboundConnection[]): string[] {
  const ports = new Map<string, Set<string>>()
  for (const destination of destinations) {
    if (destination.stopped) continue
    for (const host of destination.hosts) {
      const known = ports.get(host) ?? new Set<string>()
      for (const port of destination.ports) known.add(port)
      ports.set(host, known)
    }
  }
  return [...ports].sort(([a], [b]) => a.localeCompare(b)).map(([host, known]) => `${host}\t${[...known].sort().join(',')}`)
}

export function registerOutboundCommand(settings: Command): void {
  settings
    .command('outbound')
    .description('List every address this server contacts and what stops it, or make the server private')
    .option('--allowlist', 'Print only host and ports, for a firewall')
    .option('--private', 'Stop the calls Temps makes on its own (updates, usage data, downloaded lists, address lookups)')
    .option('--public', 'Allow them again')
    .option('--public-address <ip>', 'Address DNS records should point at, instead of asking a third party')
    .option('--clear-public-address', 'Forget the address')
    .option('--json', 'Output in JSON format')
    .action(outboundAction)
}

async function outboundAction(options: OutboundOptions): Promise<void> {
  await requireAuth()
  await setupClient()
  const { state, changed } = await withSpinner('Outgoing connections...', async () => {
    const current = await getOutboundConnections({ client })
    if (current.error || !current.data) fail('Could not read the outgoing connections', current.error)
    const body = buildPrivateServer(current.data, options)
    if (!body) return { state: current.data, changed: false }
    const saved = await updatePrivateServer({ client, body })
    if (saved.error || !saved.data) fail('Could not save the private server setting', saved.error)
    return { state: saved.data, changed: true }
  })
  if (options.json) {
    json(state)
    return
  }
  if (options.allowlist) {
    for (const line of allowlistLines(state.destinations)) console.log(line)
    // Not on stdout, which goes into a firewall.
    console.error('Not listed: addresses you entered yourself, such as an S3 endpoint, an SMTP server or a self-hosted Git server.')
    return
  }
  if (changed) success(state.private_server ? 'This server is private: Temps makes no calls on its own' : 'Temps may make its own calls')
  newline()
  keyValue('Private server', state.private_server ? 'yes' : 'no')
  keyValue('Public address', state.public_address ?? (state.private_server ? 'not set' : 'looked up when needed'))
  for (const [trigger, heading] of Object.entries(TRIGGERS)) {
    const group = state.destinations.filter((destination) => destination.trigger === trigger)
    if (!group.length) continue
    newline()
    info(heading)
    for (const destination of group) {
      console.log(`  ${destination.title}${destination.stopped ? ' (stopped)' : ''}`)
      console.log(`    ${destination.hosts.join(', ')} (${destination.ports.join(', ')})`)
      console.log(`    ${destination.purpose}`)
      console.log(`    Stop it: ${destination.stopped_by}`)
    }
  }
  if (state.private_server && !state.public_address) {
    newline()
    info('No public address is set. DNS checks that need it will ask for it: temps settings outbound --public-address <ip>')
  }
  newline()
}
