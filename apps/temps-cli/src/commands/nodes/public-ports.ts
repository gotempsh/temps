// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// `temps nodes public-ports ...`: which TCP and UDP ports each server lets
// projects open, and who uses them.
import type { Command } from 'commander'
import { client } from '../../lib/api-client.js'
import { listPublicPortPools, updatePublicPortPool } from '../../api/sdk.gen.js'
import type {
  PortRange,
  PublicPortPool,
  UpdatePublicPortPoolRequest,
} from '../../api/types.gen.js'
import { call, connect, type JsonOption } from '../../lib/command-kit.js'
import { ValidationError } from '../../utils/errors.js'
import { info, json, keyValue, newline, success, warning } from '../../ui/output.js'
import { printTable, statusBadge } from '../../ui/table.js'
import { parseResourceNodeId } from './resources.js'

export interface SetPoolOptions extends JsonOption {
  ports?: string
  publicAddress?: string
  publishAddress?: string
}

const SET_EXAMPLES = `
Examples:
  Let projects open 20000 to 29999 and the Minecraft port on the control plane:
    $ temps nodes public-ports set control-plane --ports 20000-29999,25565
  Give clients a name instead of the server's own address:
    $ temps nodes public-ports set 4 --public-address play.example.com
  Stop giving out ports (none may be in use):
    $ temps nodes public-ports set 4 --ports none
`

export function registerNodesPublicPortsCommands(nodes: Command): void {
  const publicPorts = nodes
    .command('public-ports')
    .description('TCP and UDP ports that projects can open on each server')

  publicPorts
    .command('list')
    .alias('ls')
    .description("Show each server's ports, whether it opens any, and who uses them")
    .option('--json', 'Output in JSON format')
    .action(listAction)

  publicPorts
    .command('set <node>')
    .description('Choose the ports projects can open on a server (node id; 0 or "control-plane"). What is left out keeps its value')
    .option('--ports <ranges>', 'Ports and ranges, e.g. 20000-29999,25565; "none" gives out no ports')
    .option('--public-address <address>', 'What clients connect to: an IP address or a hostname; "auto" for the address ports are opened on')
    .option('--publish-address <address>', 'The IPv4 address of the server to open ports on; "auto" for its default one')
    .option('--json', 'Output in JSON format')
    .addHelpText('after', SET_EXAMPLES)
    .action(setAction)
}

/** A server named as a node id, where `0` or `control-plane` is the control plane. */
export function parseNode(value: string, what: string): number {
  const id = parseResourceNodeId(value)
  if (id === null) throw new ValidationError(`${what} must be a node id, or 0 or "control-plane" for the control plane (got "${value}")`)
  return id
}

export function describeRanges(ranges: PortRange[]): string {
  return ranges.map(({ start, end }) => (start === end ? String(start) : `${start}-${end}`)).join(', ')
}

/** `20000-29999,25565` as ranges; `none` as no ports. */
export function parsePortRanges(value: string): PortRange[] {
  if (value.trim().toLowerCase() === 'none') return []
  const ranges = value
    .split(',')
    .map((entry) => entry.trim())
    .filter(Boolean)
    .map((entry) => {
      const match = /^(\d+)(?:\s*-\s*(\d+))?$/.exec(entry)
      if (!match) throw new ValidationError(`--ports: "${entry}" is not a port or a range such as 20000-29999`)
      const start = Number(match[1])
      const end = Number(match[2] ?? match[1])
      if (start < 1 || start > end || end > 65535) {
        throw new ValidationError(`--ports: "${entry}" is not a range of ports from 1 to 65535, lower one first`)
      }
      return { start, end }
    })
  if (ranges.length === 0) throw new ValidationError('--ports needs at least one port, or "none" to give out no ports')
  return ranges
}

/**
 * The server replaces its whole pool, so what was not given keeps its value,
 * and `revision` makes it refuse if that value changed since it was read.
 */
export function buildPoolRequest(options: SetPoolOptions, current: PublicPortPool): UpdatePublicPortPoolRequest {
  const address = (given: string | undefined, kept: string | null | undefined) => {
    if (given === undefined) return kept ?? null
    const text = given.trim()
    return text === '' || text.toLowerCase() === 'auto' ? null : text
  }
  return {
    ranges: options.ports === undefined ? current.ranges : parsePortRanges(options.ports),
    public_address: address(options.publicAddress, current.public_address),
    publish_address: address(options.publishAddress, current.publish_address),
    revision: current.revision,
  }
}

async function fetchPools(): Promise<PublicPortPool[]> {
  const { servers } = await call(
    'Could not list the public ports',
    () => listPublicPortPools({ client }),
    'Fetching public ports...',
  )
  return servers
}

function clientsUse(pool: PublicPortPool): string {
  return pool.public_address ?? pool.effective_publish_address ?? '-'
}

async function listAction(options: JsonOption): Promise<void> {
  await connect()
  const servers = await fetchPools()
  if (options.json) {
    json({ servers })
    return
  }
  newline()
  printTable(servers, [
    { header: 'ID', key: 'node_id' },
    { header: 'Server', key: 'name' },
    { header: 'Ports', accessor: (pool) => describeRanges(pool.ranges) || '-' },
    { header: 'Clients connect to', accessor: clientsUse },
    { header: 'In use', accessor: (pool) => String(pool.ports.length) },
  ])
  for (const pool of servers) {
    if (pool.capability.reason) warning(`${pool.name}: ${pool.capability.reason}`)
  }
  const used = servers.flatMap((pool) => pool.ports.map((port) => ({ ...port, server: pool.name })))
  newline()
  if (used.length === 0) {
    info('No project uses a public port')
    return
  }
  printTable(used, [
    { header: 'Port', accessor: (port) => `${port.public_port}/${port.transport}` },
    { header: 'Server', key: 'server' },
    { header: 'Used by', accessor: (port) => [port.project_slug, port.environment_name].filter(Boolean).join('/') },
    { header: 'State', accessor: (port) => port.state, color: (value) => statusBadge(value) },
  ])
  newline()
}

async function setAction(node: string, options: SetPoolOptions): Promise<void> {
  const nodeId = parseNode(node, '<node>')
  if (options.ports === undefined && options.publicAddress === undefined && options.publishAddress === undefined) {
    throw new ValidationError('Pass at least one of --ports, --public-address or --publish-address')
  }
  // Wrong ranges are refused before anything is sent.
  if (options.ports !== undefined) parsePortRanges(options.ports)
  await connect()
  const current = (await fetchPools()).find((pool) => pool.node_id === nodeId)
  if (!current) throw new Error(`No server ${nodeId} that runs projects. See them with: temps nodes public-ports list`)
  const saved = await call(
    'Could not save the ports',
    () => updatePublicPortPool({ client, path: { node_id: nodeId }, body: buildPoolRequest(options, current) }),
    'Saving...',
  )
  if (options.json) {
    json(saved)
    return
  }
  success(`Saved the public ports of ${saved.name}`)
  keyValue('Ports', describeRanges(saved.ranges) || 'none')
  keyValue('Clients connect to', clientsUse(saved))
  if (saved.capability.reason) warning(saved.capability.reason)
}
