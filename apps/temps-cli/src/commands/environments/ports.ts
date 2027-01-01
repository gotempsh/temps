// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// `temps environments ports ...`: the public TCP and UDP ports clients use to
// reach an environment without the HTTP proxy, such as a game server's.
import type { Command } from 'commander'
import { client } from '../../lib/api-client.js'
import {
  createEnvironmentPublicPort,
  deleteEnvironmentPublicPort,
  getEnvironmentPublicPorts,
} from '../../api/sdk.gen.js'
import type {
  CreatePublicPortRequest,
  PublicPort,
  PublicPortProtocolChoice,
  PublicPortsResponse,
} from '../../api/types.gen.js'
import { call, confirmRisk, connect, parseIntegerFlag } from '../../lib/command-kit.js'
import { ValidationError } from '../../utils/errors.js'
import { info, json, keyValue, newline, success, warning } from '../../ui/output.js'
import { printTable, statusBadge } from '../../ui/table.js'
import { describeRanges, parseNode } from '../nodes/public-ports.js'
import { resolveTarget, type Target } from './workload.js'

const PROTOCOLS: PublicPortProtocolChoice[] = ['tcp', 'udp', 'both']

interface TargetOptions {
  project?: string
  json?: boolean
}

export interface AddOptions extends TargetOptions {
  containerPort?: string
  protocol?: string
  publicPort?: string
  name?: string
  service?: string
  node?: string
  yes?: boolean
}

interface RemoveOptions extends TargetOptions {
  yes?: boolean
}

const ADD_EXAMPLES = `
Examples:
  A game server that listens on 7777/udp:
    $ temps environments ports add production -p game --container-port 7777 --protocol udp
  One service of a Compose stack, on a port of your choice:
    $ temps environments ports add production -p game --service server \\
        --container-port 25565 --protocol tcp --public-port 25565

The port opens at the next deployment.
`

export function registerEnvironmentPortsCommands(environments: Command): void {
  const ports = environments
    .command('ports')
    .description('Public TCP and UDP ports, for game servers and anything else that is not HTTP')

  ports
    .command('list <environment>')
    .alias('ls')
    .description('List the public ports of an environment and whether each is open')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--json', 'Output in JSON format')
    .action(listCmd)

  ports
    .command('add <environment>')
    .description('Open a public port; it takes effect at the next deployment')
    .option('-p, --project <project>', 'Project slug or ID')
    .requiredOption('--container-port <port>', 'Where your server listens inside the container')
    .requiredOption('--protocol <protocol>', `One of: ${PROTOCOLS.join(', ')}`)
    .option('--public-port <port>', "What clients connect to (default: the container's port when it is free, otherwise any free one)")
    .option('--name <name>', 'A label for the port (default: port-<container port>)')
    .option('--service <service>', 'The Compose service that listens; needed when the stack has more than one')
    .option('--node <node>', 'The server to open it on (node id; 0 or "control-plane"), for an environment that is not tied to one yet')
    .option('-y, --yes', 'Accept what opening the port changes without being asked')
    .option('--json', 'Output in JSON format')
    .addHelpText('after', ADD_EXAMPLES)
    .action(addCmd)

  ports
    .command('remove <environment> <port>')
    .alias('rm')
    .description('Close a public port, given as its name, its id or <public port>/<protocol>; a port that is open closes with a new deployment')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-y, --yes', 'Skip confirmation')
    .option('--json', 'Output in JSON format')
    .action(removeCmd)
}

/** The request for `add`'s flags, or a `ValidationError`. Runs before any request. */
export function buildAddPortRequest(options: AddOptions): CreatePublicPortRequest {
  const protocol = options.protocol?.trim().toLowerCase()
  if (!PROTOCOLS.includes(protocol as PublicPortProtocolChoice)) {
    throw new ValidationError(`Unknown --protocol "${options.protocol ?? ''}"; use one of: ${PROTOCOLS.join(', ')}`)
  }
  const containerPort = parseIntegerFlag(options.containerPort ?? '', '--container-port', 1, 65535)
  const body: CreatePublicPortRequest = {
    name: options.name?.trim() || `port-${containerPort}`,
    transport: protocol as PublicPortProtocolChoice,
    container_port: containerPort,
  }
  if (options.publicPort !== undefined) {
    body.public_port = parseIntegerFlag(options.publicPort, '--public-port', 1, 65535)
  }
  if (options.service?.trim()) body.service_name = options.service.trim()
  if (options.node !== undefined) body.node_id = parseNode(options.node, '--node')
  return body
}

/** What adding a port changes that somebody should agree to first. */
export function addPortWarnings(name: string, status: PublicPortsResponse): string[] {
  const lines: string[] = []
  if (status.ports.length === 0) {
    lines.push(
      `${name} will run one replica on one server, and each deployment will stop it before the new version starts. ` +
        `It gets ${status.stop_timeout_seconds} seconds to save and exit.`,
    )
  }
  if (status.unprotected_by.length > 0) {
    lines.push(
      `The port does not go through the Temps proxy, so these will not protect it: ${status.unprotected_by.join(', ')}.`,
    )
  }
  return lines
}

export function portLabel(port: PublicPort): string {
  return `${port.public_port}/${port.transport}`
}

/** The one port `ref` names, or an error that says what there is. */
export function findPort(ports: PublicPort[], ref: string): PublicPort {
  const wanted = ref.trim().toLowerCase()
  const byLabel = ports.filter((port) => portLabel(port) === wanted)
  const byName = ports.filter((port) => port.name.toLowerCase() === wanted)
  const byId = ports.filter((port) => String(port.id) === wanted)
  const found = [byLabel, byName, byId].find((matches) => matches.length > 0) ?? []
  const list = (some: PublicPort[]) => some.map((port) => `${portLabel(port)} (${port.name}, id ${port.id})`).join(', ')
  const [port] = found
  if (port && found.length === 1) return port
  if (port) {
    throw new ValidationError(`"${ref}" names more than one port: ${list(found)}. Name it as <public port>/<protocol>`)
  }
  throw new ValidationError(
    ports.length === 0 ? 'This environment has no public ports' : `No public port "${ref}". There are: ${list(ports)}`,
  )
}

function pathOf(target: Target) {
  return { project_id: target.projectId, environment_id: target.environmentId }
}

/**
 * Every request here names the project and the environment together, so a
 * numeric ID can stand without the project's list of environments, which a
 * key limited to one environment is refused.
 */
async function read(project: string | undefined, environment: string) {
  await connect()
  const target = await resolveTarget(project, environment, { idWhenListRefused: true })
  const status = await call(
    'Could not read the public ports',
    () => getEnvironmentPublicPorts({ client, path: pathOf(target) }),
    'Fetching public ports...',
  )
  return { target, status, name: `${target.projectSlug}/${target.environmentSlug}` }
}

function printPorts(ports: PublicPort[]): void {
  printTable(ports, [
    { header: 'Name', key: 'name' },
    { header: 'Address', key: 'address' },
    { header: 'Protocol', accessor: (port) => port.transport.toUpperCase() },
    { header: 'Container', accessor: (port) => `${port.service_name ? `${port.service_name}:` : ''}${port.container_port}` },
    { header: 'State', accessor: (port) => port.state, color: (value) => statusBadge(value) },
  ])
  for (const port of ports) {
    if (port.state_reason) warning(`${port.name}: ${port.state_reason}`)
  }
}

async function listCmd(environment: string, options: TargetOptions): Promise<void> {
  const { target, status, name } = await read(options.project, environment)
  if (options.json) {
    json(status)
    return
  }
  newline()
  keyValue('Environment', name)
  keyValue('Server', status.server.name)
  if (status.server.pool.length > 0) keyValue('Ports projects can use', describeRanges(status.server.pool))
  newline()
  if (!status.capability.configured && status.capability.reason) warning(status.capability.reason)
  for (const blocker of status.blockers) warning(blocker.message)
  if (status.ports.length > 0) {
    printPorts(status.ports)
    newline()
    return
  }
  info(
    `No public ports. Open one with: temps environments ports add ${target.environmentSlug} -p ${target.projectSlug} --container-port 7777 --protocol udp`,
  )
}

async function addCmd(environment: string, options: AddOptions): Promise<void> {
  const body = buildAddPortRequest(options)
  const { target, status, name } = await read(options.project, environment)
  const confirmed = await confirmRisk(addPortWarnings(name, status), 'Open this port?', options.yes, options.json)
  if (!confirmed) return
  // Only for what was just shown, or accepted beforehand with --yes: the
  // server refuses the port if more would be left out.
  if (status.unprotected_by.length > 0) body.acknowledge_unprotected = true
  const created = await call(
    'Could not add the port',
    () => createEnvironmentPublicPort({ client, path: pathOf(target), body }),
    'Adding the port...',
  )
  if (options.json) {
    json(created)
    return
  }
  for (const port of created.ports) {
    success(`${name} will be reachable at ${port.address} over ${port.transport.toUpperCase()} after its next deployment`)
  }
}

async function removeCmd(environment: string, ref: string, options: RemoveOptions): Promise<void> {
  const { target, status, name } = await read(options.project, environment)
  const port = findPort(status.ports, ref)
  const confirmed = await confirmRisk(
    [
      port.state === 'active'
        ? `Clients connected to ${port.address} are disconnected, and ${name} is deployed again without the port.`
        : `${name} gives up ${port.address}; another project can then use it.`,
    ],
    `Remove ${port.name} (${portLabel(port)})?`,
    options.yes,
    options.json,
  )
  if (!confirmed) return
  const removed = await call(
    'Could not remove the port',
    () => deleteEnvironmentPublicPort({ client, path: { ...pathOf(target), port_id: port.id } }),
    'Removing the port...',
  )
  if (options.json) {
    json(removed)
    return
  }
  success(
    removed.freed
      ? `Removed ${port.name} (${portLabel(port)})`
      : `Closing ${port.name} (${portLabel(port)}); it is free once ${name} runs without it`,
  )
}
