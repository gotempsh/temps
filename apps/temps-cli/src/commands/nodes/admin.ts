// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Operator actions on one worker node: inspect it and its containers, drain,
 * undrain and remove it, its build limits and public ingress, and an
 * environment's workload mode.
 */

import type { Command } from 'commander'
import { client } from '../../lib/api-client.js'
import {
  adminApproveNodeLabels,
  adminCheckNodePublicIngress,
  adminDrainNode,
  adminDrainStatus,
  adminGetEnvironmentWorkloadMode,
  adminGetNode,
  adminGetNodeBuildLimits,
  adminGetNodePublicIngressSettings,
  adminListNodeContainers,
  adminListNodes,
  adminRemoveNode,
  adminSetEnvironmentWorkloadMode,
  adminSetNodeBuildLimits,
  adminSetNodePublicIngress,
  adminUndrainNode,
  adminUpdateNodePublicIngressLease,
  adminUpdateNodePublicIngressSettings,
} from '../../api/sdk.gen.js'
import type {
  BuildLimits,
  EnvironmentWorkloadMode,
  NodeInfoResponse,
  SetNodeBuildLimitsRequest,
  UpdatePublicIngressSettingsRequest,
} from '../../api/types.gen.js'
import { call, confirmRisk, connect, output, parseIntegerFlag, type JsonOption } from '../../lib/command-kit.js'
import { colors, formatRelativeTime, header, icons, newline, warning } from '../../ui/output.js'
import { printTable, type TableColumn } from '../../ui/table.js'
import { sanitizeTerminalText } from '../../ui/terminal.js'
import { ValidationError } from '../../utils/errors.js'

const WORKLOAD_MODES: readonly EnvironmentWorkloadMode[] = ['legacy', 'shadow', 'enforce']

function nodeId(raw: string): number {
  return parseIntegerFlag(raw, '<node-id>', 1)
}

export interface BuildLimitFlags {
  timeout?: string
  concurrency?: string
  queueWait?: string
}

/** A read's `revision`, sent back as `expected_revision` so the server refuses the write (409) when someone saved in between. */
function expectedRevision(current: { revision?: string }): { expected_revision?: string } {
  return typeof current.revision === 'string' ? { expected_revision: current.revision } : {}
}

/** Build limits from flags over the current ones; `null` when no flag was given. */
export function buildLimitsRequest(
  current: BuildLimits & { revision?: string },
  flags: BuildLimitFlags,
): SetNodeBuildLimitsRequest | null {
  if (flags.timeout === undefined && flags.concurrency === undefined && flags.queueWait === undefined) return null
  return {
    ...expectedRevision(current),
    build_timeout_seconds:
      flags.timeout === undefined ? current.build_timeout_seconds : parseIntegerFlag(flags.timeout, '--timeout', 1),
    concurrency: flags.concurrency === undefined ? current.concurrency : parseIntegerFlag(flags.concurrency, '--concurrency', 1),
    queue_wait_seconds:
      flags.queueWait === undefined ? current.queue_wait_seconds : parseIntegerFlag(flags.queueWait, '--queue-wait', 0),
  }
}

export interface IngressFlags {
  enable?: boolean
  disable?: boolean
  httpPort?: string
  httpsPort?: string
  listenAddress?: string
  publicAddress?: string
}

/** The public-ingress settings to save; `null` when no flag was given. Empty addresses mean automatic. */
export function ingressSettingsRequest(
  current: UpdatePublicIngressSettingsRequest & { revision?: string },
  flags: IngressFlags,
): UpdatePublicIngressSettingsRequest | null {
  if (flags.enable && flags.disable) throw new ValidationError('Pass --enable or --disable, not both')
  const given = [flags.enable, flags.disable, flags.httpPort, flags.httpsPort, flags.listenAddress, flags.publicAddress]
  if (given.every((v) => v === undefined)) return null
  const port = (raw: string | undefined, flag: string, fallback: number | null | undefined) =>
    raw === undefined ? (fallback ?? null) : parseIntegerFlag(raw, flag, 1, 65535)
  const address = (raw: string | undefined, fallback: string | null | undefined) =>
    raw === undefined ? (fallback ?? null) : raw.trim() || null
  return {
    ...expectedRevision(current),
    enabled: flags.enable ? true : flags.disable ? false : current.enabled,
    http_port: port(flags.httpPort, '--http-port', current.http_port),
    https_port: port(flags.httpsPort, '--https-port', current.https_port),
    listen_address: address(flags.listenAddress, current.listen_address),
    public_address: address(flags.publicAddress, current.public_address),
  }
}

const LEASE_UNITS: Record<string, number> = { s: 1, m: 60, h: 3600, d: 86_400 }
const MIN_LEASE_SECS = 300
const MAX_LEASE_SECS = 30 * 86_400

/**
 * `--lease`: how long the node keeps serving its last snapshot without the
 * control plane. `default` (7 days) is sent as `null`; otherwise seconds or a
 * number with `s`, `m`, `h` or `d`, from 5 minutes to 30 days, as the API checks.
 */
export function leaseSecsFlag(raw: string): number | null {
  const value = raw.trim().toLowerCase()
  if (value === 'default') return null
  const match = value.match(/^(\d+)([smhd]?)$/)
  const unit = LEASE_UNITS[match?.[2] || 's']
  if (!match?.[1] || unit === undefined)
    throw new ValidationError(`--lease "${raw}" is not a duration: use e.g. 5m, 1d, 7d, 30d, a number of seconds, or default`)
  const secs = Number(match[1]) * unit
  if (secs < MIN_LEASE_SECS || secs > MAX_LEASE_SECS)
    throw new ValidationError(`--lease ${raw} is outside 5m to 30d (${MIN_LEASE_SECS} to ${MAX_LEASE_SECS} seconds)`)
  return secs
}

function labelMap(labels: unknown): Map<string, unknown> {
  return labels && typeof labels === 'object' && !Array.isArray(labels) ? new Map(Object.entries(labels)) : new Map()
}

/** What approving `requested` changes, one line per label, sorted by key. */
export function labelChangeLines(current: unknown, requested: unknown): string[] {
  const before = labelMap(current)
  const after = labelMap(requested)
  const text = (value: unknown) => (typeof value === 'string' ? value : JSON.stringify(value))
  return [...new Set([...before.keys(), ...after.keys()])].sort().flatMap((key) => {
    const from = before.get(key)
    const to = after.get(key)
    if (!before.has(key)) return [`+ ${key}=${text(to)}`]
    if (!after.has(key)) return [`- ${key}=${text(from)}`]
    if (JSON.stringify(from) === JSON.stringify(to)) return []
    // `true` and `"true"` are different labels.
    const shown = text(from) === text(to) ? JSON.stringify : text
    return [`${key}: ${shown(from)} -> ${shown(to)}`]
  })
}

/**
 * How long a node has been silent, for the `Heartbeat` column. A node that
 * has never reported one (it registered but its agent never called home)
 * says so rather than showing an empty cell.
 */
export function describeHeartbeat(node: Pick<NodeInfoResponse, 'last_heartbeat'>): string {
  return node.last_heartbeat ? formatRelativeTime(node.last_heartbeat) : 'never'
}

/**
 * The address an operator can reach the node on. A node that joined outbound
 * has no public address, only its mesh/private one, so the private address is
 * shown when `address` is empty rather than leaving the column blank.
 */
export function describeAddress(node: Pick<NodeInfoResponse, 'address' | 'private_address'>): string {
  return node.address || node.private_address || 'joined outbound'
}

export function registerNodesAdminCommands(nodes: Command): void {
  nodes
    .command('list')
    .alias('ls')
    .description('List the nodes of the cluster with the ids the other node commands take')
    .option('--json', 'Output in JSON format')
    .action(async (options: JsonOption) => {
      await connect()
      const result = await call('Could not list the nodes', () => adminListNodes({ client }))
      if (options.json) {
        output(result, options)
        return
      }
      const rows = result.nodes ?? []
      newline()
      header(`${icons.globe} Nodes (${rows.length})`)
      if (rows.length === 0) {
        console.log(`  ${colors.muted('No nodes registered. Add one with:')} temps nodes pair create --address <node-public-ip>`)
        newline()
        return
      }
      const columns: TableColumn<NodeInfoResponse>[] = [
        { header: 'ID', key: 'id' },
        { header: 'Name', key: 'name', color: (value) => colors.bold(value) },
        { header: 'Role', key: 'role' },
        { header: 'Status', key: 'status' },
        { header: 'Address', accessor: describeAddress },
        { header: 'Heartbeat', accessor: describeHeartbeat, color: (value) => colors.muted(value) },
      ]
      printTable(rows, columns, { style: 'minimal' })
      newline()
    })

  nodes
    .command('show <node-id>')
    .description('Show one node: status, addresses, labels and capacity')
    .option('--json', 'Output in JSON format')
    .action(async (id: string, options: JsonOption) => {
      const node = nodeId(id)
      await connect()
      output(await call(`Could not read node ${node}`, () => adminGetNode({ client, path: { node_id: node } })), options, `Node ${node}`)
    })

  nodes
    .command('approve-labels <node-id>')
    .description('Approve the scheduling labels a worker asks for (it asks with `temps agent labels`)')
    .option('-y, --yes', 'Approve whatever it asks for now, without showing it first')
    .option('--json', 'Output in JSON format')
    .action(async (id: string, options: JsonOption & { yes?: boolean }) => {
      const node = nodeId(id)
      await connect()
      const current = await call(`Could not read node ${node}`, () => adminGetNode({ client, path: { node_id: node } }))
      // `{}` is a request too: to have no labels.
      const requested = current.reported_labels
      if (requested === null || requested === undefined) {
        throw new ValidationError(`Node ${node} asks for no other labels`)
      }
      const lines = [`Labels decide what is placed on node ${node}. It asks for:`, ...labelChangeLines(current.labels, requested).map(sanitizeTerminalText)]
      if (!(await confirmRisk(lines, 'Approve these labels?', options.yes))) return
      const result = await call(`Could not approve the labels of node ${node}`, () =>
        adminApproveNodeLabels({ client, path: { node_id: node }, body: { labels: requested } }),
      )
      output(result, options, undefined, `Labels of node ${node} approved`)
    })

  nodes
    .command('containers <node-id>')
    .description('List the containers running on a node')
    .option('--json', 'Output in JSON format')
    .action(async (id: string, options: JsonOption) => {
      const node = nodeId(id)
      await connect()
      const result = await call(`Could not list the containers of node ${node}`, () =>
        adminListNodeContainers({ client, path: { node_id: node } }),
      )
      output(result, options, `Containers on node ${node}`)
    })

  const drain = nodes
    .command('drain <node-id>')
    .description('Stop scheduling on a node and move its replicas elsewhere (redeploys the affected environments)')
    .option('--status', 'Only show drain progress')
    .option('-y, --yes', 'Do not ask for confirmation')
    .option('--json', 'Output in JSON format')
  drain.action(async (id: string, options: JsonOption & { status?: boolean; yes?: boolean }) => {
    const node = nodeId(id)
    await connect()
    if (options.status) {
      output(await call(`Could not read the drain status of node ${node}`, () => adminDrainStatus({ client, path: { node_id: node } })), options, `Drain of node ${node}`)
      return
    }
    if (!(await confirmRisk([`Draining node ${node} redeploys every environment with replicas on it.`], `Drain node ${node}?`, options.yes))) return
    const result = await call(`Could not drain node ${node}`, () => adminDrainNode({ client, path: { node_id: node } }))
    output(result, options, undefined, `Node ${node} is draining. Follow it with: temps nodes drain ${node} --status`)
    if (!options.json) for (const line of result.warnings ?? []) warning(sanitizeTerminalText(line))
  })

  nodes
    .command('undrain <node-id>')
    .description('Let a drained node accept new deployments again')
    .option('--json', 'Output in JSON format')
    .action(async (id: string, options: JsonOption) => {
      const node = nodeId(id)
      await connect()
      output(await call(`Could not undrain node ${node}`, () => adminUndrainNode({ client, path: { node_id: node } })), options, undefined, `Node ${node} accepts deployments again`)
    })

  nodes
    .command('remove <node-id>')
    .alias('rm')
    .description('Remove a drained node from the cluster and from every placement that targets it')
    .option('--force', 'Remove even if the node is not drained (its containers are not moved first)')
    .option('-y, --yes', 'Do not ask for confirmation')
    .option('--json', 'Output in JSON format')
    .action(async (id: string, options: JsonOption & { force?: boolean; yes?: boolean }) => {
      const node = nodeId(id)
      await connect()
      const lines = [`Removing node ${node} takes it out of the cluster and every placement that targets it.`]
      if (options.force) lines.push('--force skips the drain check: containers still on it are not rescheduled first.')
      if (!(await confirmRisk(lines, `Remove node ${node}?`, options.yes))) return
      const result = await call(`Could not remove node ${node}`, () =>
        adminRemoveNode({ client, path: { node_id: node }, query: options.force ? { force: true } : undefined }),
      )
      output(result, options, undefined, `Node ${node} removed`)
    })

  nodes
    .command('build-limits <node-id>')
    .description("Show a worker node's build limits, or change them with flags")
    .option('--timeout <seconds>', 'Longest a build may run')
    .option('--concurrency <n>', 'Builds that may run at once')
    .option('--queue-wait <seconds>', 'Longest a build may wait for a slot')
    .option('--json', 'Output in JSON format')
    .action(async (id: string, options: JsonOption & BuildLimitFlags) => {
      const node = nodeId(id)
      await connect()
      const current = await call(`Could not read the build limits of node ${node}`, () =>
        adminGetNodeBuildLimits({ client, path: { node_id: node } }),
      )
      const next = buildLimitsRequest(current, options)
      if (!next) {
        output(current, options, `Build limits of node ${node}`)
        return
      }
      const saved = await call(`Could not save the build limits of node ${node}`, () =>
        adminSetNodeBuildLimits({ client, path: { node_id: node }, body: next }),
      )
      output(saved, options, undefined, `Build limits of node ${node} saved`)
    })

  nodes
    .command('public-ingress <node-id>')
    .description('Show or change whether a node serves public HTTP(S) traffic itself, and on which ports and addresses')
    .option('--enable', 'Serve public traffic on this node')
    .option('--disable', 'Stop serving public traffic on this node')
    .option('--http-port <port>', 'HTTP port to listen on')
    .option('--https-port <port>', 'HTTPS port to listen on')
    .option('--listen-address <addr>', 'Local address to bind ("" for automatic)')
    .option('--public-address <addr>', 'Address DNS points at ("" for the listen address)')
    .option('--lease <duration>', 'How long it keeps serving without the control plane: 5m to 30d, or default (7d)')
    .option('--toggle-only', 'Only flip enabled with --enable/--disable, without saving ports or addresses')
    .option('--check', 'Check from the control plane that the node answers on its public address')
    .option('-y, --yes', 'Do not ask before disabling')
    .option('--json', 'Output in JSON format')
    .action(async (id: string, options: JsonOption & IngressFlags & { check?: boolean; toggleOnly?: boolean; yes?: boolean; lease?: string }) => {
      const node = nodeId(id)
      // Before any branch: --toggle-only and --check must not pick one of two contradictory switches.
      if (options.enable && options.disable) throw new ValidationError('Pass --enable or --disable, not both')
      const lease = options.lease === undefined ? undefined : leaseSecsFlag(options.lease)
      await connect()
      if (lease !== undefined) {
        const saved = await call(`Could not save the ingress lease of node ${node}`, () =>
          adminUpdateNodePublicIngressLease({ client, path: { node_id: node }, body: { lease_secs: lease } }),
        )
        // Alone, the lease is the whole change; with other flags they follow.
        if (ingressSettingsRequest(saved, options) === null && !options.check && !options.toggleOnly) {
          output(saved, options, undefined, `Ingress lease of node ${node} saved: ${saved.effective_lease_secs} seconds`)
          return
        }
      }
      if (options.check) {
        output(await call(`Could not check the public ingress of node ${node}`, () => adminCheckNodePublicIngress({ client, path: { node_id: node } })), options, `Public ingress check of node ${node}`)
        return
      }
      if (options.disable && !(await confirmRisk([`Node ${node} stops serving public traffic; DNS pointing at it fails.`], 'Disable public ingress?', options.yes))) return
      if (options.toggleOnly) {
        if (!options.enable && !options.disable) throw new ValidationError('--toggle-only needs --enable or --disable')
        const result = await call(`Could not change the public ingress of node ${node}`, () =>
          adminSetNodePublicIngress({ client, path: { node_id: node }, body: { enabled: Boolean(options.enable) } }),
        )
        output(result, options, undefined, `Public ingress ${options.enable ? 'enabled' : 'disabled'} on node ${node}`)
        return
      }
      const current = await call(`Could not read the public ingress of node ${node}`, () =>
        adminGetNodePublicIngressSettings({ client, path: { node_id: node } }),
      )
      const next = ingressSettingsRequest(current, options)
      if (!next) {
        output(current, options, `Public ingress of node ${node}`)
        return
      }
      const saved = await call(`Could not save the public ingress of node ${node}`, () =>
        adminUpdateNodePublicIngressSettings({ client, path: { node_id: node }, body: next }),
      )
      output(saved, options, undefined, `Public ingress of node ${node} saved`)
    })

  nodes
    .command('workload-mode <environment-id> [mode]')
    .description(`Show an environment's workload mode, or set it (${WORKLOAD_MODES.join(', ')}); operator-only`)
    .option('-y, --yes', 'Do not ask before changing it')
    .option('--json', 'Output in JSON format')
    .action(async (envId: string, mode: string | undefined, options: JsonOption & { yes?: boolean }) => {
      const environment = parseIntegerFlag(envId, '<environment-id>', 1)
      if (mode !== undefined && !WORKLOAD_MODES.includes(mode as EnvironmentWorkloadMode)) {
        throw new ValidationError(`Unknown workload mode "${mode}": use one of ${WORKLOAD_MODES.join(', ')}`)
      }
      await connect()
      if (mode === undefined) {
        output(await call(`Could not read the workload mode of environment ${environment}`, () => adminGetEnvironmentWorkloadMode({ client, path: { environment_id: environment } })), options, `Environment ${environment}`)
        return
      }
      if (!(await confirmRisk([`Changing the workload mode of environment ${environment} changes how its workloads are placed.`], `Set it to ${mode}?`, options.yes))) return
      const result = await call(`Could not set the workload mode of environment ${environment}`, () =>
        adminSetEnvironmentWorkloadMode({ client, path: { environment_id: environment }, body: { workload_mode: mode as EnvironmentWorkloadMode } }),
      )
      output(result, options, undefined, `Environment ${environment} workload mode: ${mode}`)
    })
}
