// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { z } from 'zod'
import type {
  CreatePublicPortRequest,
  PortRange,
  PublicPort,
  PublicPortPool,
  PublicPortProtocol,
  PublicPortsResponse,
  UpdatePublicPortPoolRequest,
} from '@/api/client/types.gen'

/** What turns the feature on, where Temps starts on a machine. */
export const PUBLIC_PORTS_SETTING = 'TEMPS_PUBLIC_PORTS_ENABLED=true'

/** The type of the refusal that names a port somebody else holds. */
export const PORT_TAKEN_PROBLEM = 'https://temps.sh/probs/public-port-taken'

/** What an empty pool is offered as its first value. */
export const SUGGESTED_POOL = '20000-29999'

/** How often a port that is being closed is read again. */
const CLOSING_REFRESH_MS = 2_000
/** How often a port that waits for a deployment is read again. */
const WAITING_REFRESH_MS = 10_000

export function formatPortRange({ start, end }: PortRange): string {
  return start === end ? String(start) : `${start}-${end}`
}

export function formatPortRanges(ranges: readonly PortRange[]): string {
  return ranges.map(formatPortRange).join(', ')
}

export function portInPool(port: number, pool: readonly PortRange[]): boolean {
  return pool.some((range) => range.start <= port && port <= range.end)
}

export type ParsedRanges =
  | { ranges: PortRange[]; error?: undefined }
  | { ranges?: undefined; error: string }

/**
 * "20000-29999, 25565" as ranges, or what to correct. An empty text is an
 * empty pool. Only what cannot be sent is refused here: which ports a server
 * keeps for itself is the server's to say, and it merges what overlaps.
 */
export function parsePortRanges(text: string): ParsedRanges {
  const ranges: PortRange[] = []
  for (const part of text.split(/[,\n]/)) {
    const entry = part.trim()
    if (!entry) continue
    const match = /^(\d+)(?:\s*[-–]\s*(\d+))?$/.exec(entry)
    if (!match) {
      return {
        error: `"${entry}" is not a port or a range such as ${SUGGESTED_POOL}.`,
      }
    }
    const start = Number(match[1])
    const end = Number(match[2] ?? match[1])
    if (start < 1 || end > 65535 || start > 65535 || end < 1) {
      return { error: `${entry}: use ports from 1 to 65535.` }
    }
    if (start > end) {
      return { error: `${entry}: put the lower port first.` }
    }
    ranges.push({ start, end })
  }
  return { ranges }
}

export const PROTOCOL_LABEL: Record<PublicPortProtocol, string> = {
  tcp: 'TCP',
  udp: 'UDP',
}

/** "7777/udp", as a firewall rule or `docker run -p` writes it. */
export function portLabel(port: {
  public_port: number
  transport: PublicPortProtocol
}): string {
  return `${port.public_port}/${port.transport}`
}

/** A list that does not say why a port is in its state leaves the reason out. */
type StatedPort = Pick<PublicPort, 'state'> & { state_reason?: string | null }

/** Whether nothing is closing a port that was to close, which its reason says. */
export function couldNotClose(port: StatedPort): boolean {
  return port.state === 'releasing' && Boolean(port.state_reason)
}

/** The word and tone for a port's state, in the console's status vocabulary. */
export function publicPortStatus(port: StatedPort): {
  tone: 'ok' | 'warn' | 'error' | 'running'
  label: string
} {
  if (couldNotClose(port)) return { tone: 'error', label: 'Could not close' }
  switch (port.state) {
    case 'active':
      return { tone: 'ok', label: 'Open' }
    case 'pending':
      return { tone: 'warn', label: 'Not open yet' }
    case 'failed':
      return { tone: 'error', label: 'Failed' }
    case 'releasing':
      return { tone: 'running', label: 'Closing' }
  }
}

/** How soon to read the ports again; `false` once nothing is moving. */
export function publicPortsRefetchInterval(
  ports: readonly StatedPort[] | undefined
): number | false {
  if (!ports) return false
  if (
    ports.some((port) => port.state === 'releasing' && !couldNotClose(port))
  ) {
    return CLOSING_REFRESH_MS
  }
  return ports.some((port) => port.state !== 'active')
    ? WAITING_REFRESH_MS
    : false
}

/** Whether clients can be connected through the port now. */
function isOpen(port: StatedPort): boolean {
  return port.state === 'active' || couldNotClose(port)
}

/** What closing a port does, for the confirmation that names it. */
export function removePortConsequence(
  port: PublicPort,
  ports: readonly PublicPort[]
): string {
  // One that could not be closed still has the container that answers on it.
  const open = isOpen(port)
  const twin = ports.find(
    (other) =>
      other.id !== port.id &&
      other.public_port === port.public_port &&
      isOpen(other)
  )
  return [
    open
      ? `Clients connected to ${port.address} are disconnected. Temps deploys again without this port, so the environment is briefly down.`
      : `Nothing is connected through ${port.address} yet.`,
    'Another project can claim the port afterwards.',
    twin ? `${portLabel(twin)} stays open.` : '',
  ]
    .filter(Boolean)
    .join(' ')
}

/** A server a first port can be opened on. */
export type PortServer = {
  nodeId: number
  name: string
  publicAddress: string | null
  pool: PortRange[]
}

/**
 * The servers a claim can choose between: the one the environment is on, and,
 * while it is not tied to one and the viewer can read the pools, every other
 * server that opens ports.
 */
export function portServers(
  data: Pick<
    PublicPortsResponse,
    'capability' | 'server' | 'can_choose_server'
  >,
  pools: readonly PublicPortPool[] | undefined
): PortServer[] {
  const own: PortServer[] = data.capability.configured
    ? [
        {
          nodeId: data.server.node_id,
          name: data.server.name,
          publicAddress: data.server.public_address ?? null,
          pool: data.server.pool,
        },
      ]
    : []
  if (!data.can_choose_server) return own
  const others = (pools ?? [])
    .filter(
      (pool) =>
        pool.capability.configured && pool.node_id !== data.server.node_id
    )
    .map((pool) => ({
      nodeId: pool.node_id,
      name: pool.name,
      publicAddress:
        pool.public_address ?? pool.effective_publish_address ?? null,
      pool: pool.ranges,
    }))
  return [...own, ...others]
}

const portNumber = (message: string) =>
  z.number({ error: message }).int(message).min(1, message).max(65535, message)

/**
 * The form behind "Add port". An out-of-pool port is refused here because the
 * pool is on screen; everything that can change meanwhile (a port somebody
 * else just took) is the server's to refuse.
 */
export function addPortSchema({
  servers,
  needsService,
  needsAcknowledgement,
}: {
  servers: readonly PortServer[]
  needsService: boolean
  needsAcknowledgement: boolean
}) {
  return z
    .object({
      serverId: z.number(),
      serviceName: z.string().trim(),
      transport: z.enum(['tcp', 'udp', 'both']),
      containerPort: portNumber('Enter the port your server listens on.'),
      // An empty number input reads as NaN: Temps picks a free port.
      publicPort: z
        .union([z.number().int('Enter a whole port number.'), z.nan()])
        .optional(),
      name: z
        .string()
        .trim()
        .regex(
          /^[A-Za-z0-9_-]{1,32}$/,
          'Use 1 to 32 letters, digits, "-" or "_".'
        ),
      acknowledged: z.boolean(),
    })
    .superRefine((values, context) => {
      if (needsService && !values.serviceName) {
        context.addIssue({
          code: 'custom',
          path: ['serviceName'],
          message: 'Name the service that listens on this port.',
        })
      }
      const server = servers.find((s) => s.nodeId === values.serverId)
      const port = values.publicPort
      if (
        port !== undefined &&
        !Number.isNaN(port) &&
        server &&
        !portInPool(port, server.pool)
      ) {
        context.addIssue({
          code: 'custom',
          path: ['publicPort'],
          message: `Port ${port} is not open on ${server.name}. Ports you can use: ${formatPortRanges(server.pool)}.`,
        })
      }
      if (needsAcknowledgement && !values.acknowledged) {
        context.addIssue({
          code: 'custom',
          path: ['acknowledged'],
          message: 'Confirm that the port can be open without them.',
        })
      }
    })
}

export type AddPortValues = z.infer<ReturnType<typeof addPortSchema>>

/** The request, leaving out what the server decides on its own. */
export function addPortBody(
  values: AddPortValues,
  data: Pick<PublicPortsResponse, 'server' | 'unprotected_by' | 'compose'>
): CreatePublicPortRequest {
  const body: CreatePublicPortRequest = {
    name: values.name.trim(),
    transport: values.transport,
    container_port: values.containerPort,
  }
  const service = values.serviceName.trim()
  if (data.compose && service) body.service_name = service
  if (values.publicPort !== undefined && !Number.isNaN(values.publicPort)) {
    body.public_port = values.publicPort
  }
  if (values.serverId !== data.server.node_id) body.node_id = values.serverId
  if (data.unprotected_by.length > 0) {
    body.acknowledge_unprotected = values.acknowledged
  }
  return body
}

/** The label a new port starts with. */
export function defaultPortName(
  ports: readonly Pick<PublicPort, 'name'>[],
  containerPort: number | undefined
): string {
  if (ports.length === 0) return 'game'
  return containerPort === undefined || Number.isNaN(containerPort)
    ? ''
    : `port-${containerPort}`
}

/** A server's pool form. */
export const poolSchema = z
  .object({
    ports: z.string(),
    publicAddress: z
      .string()
      .trim()
      .refine(
        (address) => !address || isClientAddress(address),
        'Enter an IP address or a hostname, without a port or scheme.'
      ),
    publishAddress: z
      .string()
      .trim()
      .refine(
        (address) => !address || isIpv4(address),
        'Enter one IPv4 address of this server.'
      )
      .refine(
        (address) => address !== '0.0.0.0',
        'Choose one address of this server, not every one.'
      )
      .refine(
        (address) => !isIpv4(address) || reachable(address),
        'Choose an address that other machines can reach.'
      ),
  })
  .superRefine((values, context) => {
    const { error } = parsePortRanges(values.ports)
    if (error) {
      context.addIssue({ code: 'custom', path: ['ports'], message: error })
    }
  })

export type PoolValues = z.infer<typeof poolSchema>

function isIpv4(text: string): boolean {
  const parts = text.split('.')
  return (
    parts.length === 4 &&
    parts.every((part) => /^\d{1,3}$/.test(part) && Number(part) <= 255)
  )
}

/** Whether the server would publish on this IPv4 address. */
function reachable(address: string): boolean {
  const [a, b] = address.split('.').map(Number)
  const multicast = a >= 224 && a < 240
  return (
    a !== 127 &&
    !multicast &&
    !(a === 169 && b === 254) &&
    address !== '255.255.255.255'
  )
}

const HOST_LABEL = /^(?!-)[a-z0-9_-]{1,63}(?<!-)$/i

/** What clients can be given, by the rules the server has for it. */
function isClientAddress(address: string): boolean {
  if (isIpv4(address)) return address !== '0.0.0.0' && !/^127\./.test(address)
  if (address.includes(':')) {
    return (
      z.ipv6().safeParse(address).success &&
      address !== '::' &&
      address !== '::1'
    )
  }
  const name = address.replace(/\.$/, '')
  return (
    name.length <= 253 &&
    // All digits and dots is a mistyped IP address.
    !/^[\d.]+$/.test(name) &&
    name.split('.').every((label) => HOST_LABEL.test(label))
  )
}

/** Which DNS record a domain needs to reach `address`. */
export function dnsRecordFor(address: string): 'A' | 'AAAA' | 'CNAME' {
  if (isIpv4(address)) return 'A'
  return address.includes(':') ? 'AAAA' : 'CNAME'
}

/**
 * The whole pool: an address left empty goes back to the server's own.
 * `revision` is the pool the values were changed from, which the server
 * refuses once somebody else has saved another.
 */
export function poolBody(
  values: PoolValues,
  revision: number
): UpdatePublicPortPoolRequest {
  const { ranges = [] } = parsePortRanges(values.ports)
  return {
    ranges,
    publish_address: values.publishAddress.trim() || null,
    public_address: values.publicAddress.trim() || null,
    revision,
  }
}

export function publicPortsSettingsPath(nodeId: number): string {
  return `/settings/nodes/${nodeId}/networking#public-ports`
}

/** One word for a server's pool, for the list of servers. */
export function poolStatus(
  pool: Pick<PublicPortPool, 'capability' | 'ranges'>
): { tone: 'ok' | 'warn' | 'idle'; label: string } {
  switch (pool.capability.reason_code ?? null) {
    case null:
      return { tone: 'ok', label: 'Open' }
    case 'no_pool':
      return { tone: 'idle', label: 'No ports open' }
    case 'denied_by_host_policy':
      return { tone: 'warn', label: 'Refused' }
    case 'no_address':
      return { tone: 'warn', label: 'Needs an address' }
    case 'no_workloads':
      return { tone: 'idle', label: 'Runs no projects' }
    default:
      return { tone: 'idle', label: 'Off' }
  }
}
