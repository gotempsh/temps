// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { getProjectIsolation, setProjectIsolation } from '../../api/sdk.gen.js'
import type {
  NodeProjectIsolationResponse,
  ProjectIsolationFlow,
  ProjectIsolationResponse,
} from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { promptConfirm } from '../../ui/prompts.js'
import { printTable, type TableColumn } from '../../ui/table.js'
import {
  newline,
  header,
  icons,
  json,
  colors,
  success,
  info,
  warning,
  keyValue,
  cancelled,
} from '../../ui/output.js'

export const ISOLATION_MODES = ['off', 'observe', 'enforce'] as const
export type IsolationMode = (typeof ISOLATION_MODES)[number]

export function parseIsolationMode(value: string): IsolationMode {
  const mode = ISOLATION_MODES.find((allowed) => allowed === value)
  if (!mode) {
    throw new Error(`Invalid mode '${value}': expected one of ${ISOLATION_MODES.join(', ')}`)
  }
  return mode
}

export function describeFlow(flow: ProjectIsolationFlow): string {
  return `${flow.from.name} → ${flow.to.name} (${flow.protocol}/${flow.port})`
}

/** The `rules create` command that lets a flow through under `enforce`. */
export function allowCommand(flow: ProjectIsolationFlow): string {
  const peerKind = flow.to.kind === 'service' ? 'service' : 'workload'
  const peer = flow.to.kind === 'service' ? String(flow.to.id) : `${flow.to.kind}/${flow.to.id}`
  return [
    'temps network-policy rules create',
    `--subject-kind ${flow.from.kind} --subject-id ${flow.from.id}`,
    `--direction egress --action allow --peer-kind ${peerKind} --peer ${peer}`,
    `--protocol ${flow.protocol} --port ${flow.port}`,
  ].join(' ')
}

/** What a change into or out of `enforce` does to running workloads, or `null`
 * when it changes nothing they can reach. */
export function changeConsequence(current: ProjectIsolationResponse, mode: IsolationMode): string | null {
  if (current.mode === mode) return null
  if (mode === 'enforce') {
    if (current.mode === 'off') {
      return "Nothing has been observed yet, so what this would cut is unknown. 'temps network-policy isolation set observe' lists the traffic between projects without blocking it."
    }
    const count = current.flows.length
    if (count === 0) {
      return 'No traffic between projects was seen in the last hour. Traffic rarer than that would be blocked too.'
    }
    return `${count} ${count === 1 ? 'connection' : 'connections'} between projects seen in the last hour will be blocked, unless a rule allows them.`
  }
  if (current.mode === 'enforce') {
    return 'Workloads of different projects will be able to reach each other again.'
  }
  return null
}

function nodeColumns(): TableColumn<NodeProjectIsolationResponse>[] {
  return [
    { header: 'Node', key: 'name', color: (v) => colors.bold(v) },
    {
      header: 'State',
      key: 'state',
      color: (v) => (v === 'enforcing' ? colors.success(v) : v === 'off' ? v : colors.warning(v)),
    },
    { header: 'Node mode', key: 'node_mode' },
    { header: 'No project', accessor: (n) => String(n.unattributed_containers) },
    { header: 'Why', accessor: (n) => n.reason ?? '' },
  ]
}

function printIsolation(isolation: ProjectIsolationResponse): void {
  keyValue('Mode', isolation.mode)
  keyValue('Isolated', isolation.configured ? 'yes, every node confirmed it' : 'no')
  if (isolation.reason) {
    if (isolation.mode === 'enforce') warning(isolation.reason)
    else info(isolation.reason)
  }
  if (isolation.mode === 'off') {
    info("Run 'temps network-policy isolation set observe' to list the traffic between projects without blocking it.")
    return
  }
  if (isolation.nodes.length > 0) {
    newline()
    printTable(isolation.nodes, nodeColumns(), { style: 'minimal' })
  }
  if (isolation.nodes.some((node) => node.unattributed_containers > 0)) {
    info("'No project' counts containers that belong to no project; they are not isolated.")
  }
  newline()
  if (isolation.flows.length === 0) {
    const looking = isolation.nodes.some((node) => node.state === 'observing' || node.state === 'enforcing')
    info(looking ? 'No traffic between projects in the last hour.' : 'No node is observing traffic yet.')
    return
  }
  header('Traffic between projects, last hour')
  for (const flow of isolation.flows) {
    console.log(`  ${describeFlow(flow)}`)
    console.log(`    ${colors.muted(allowCommand(flow))}`)
  }
}

async function loadIsolation(): Promise<ProjectIsolationResponse> {
  return withSpinner('Loading project isolation...', async () => {
    const { data, error } = await getProjectIsolation({ client })
    if (error) throw new Error(`Failed to get project isolation: ${getErrorMessage(error)}`)
    if (!data) throw new Error('Failed to get project isolation: empty response')
    return data
  })
}

async function showAction(options: { json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()
  const isolation = await loadIsolation()
  if (options.json) {
    json(isolation)
    return
  }
  newline()
  header(`${icons.info} Project isolation`)
  printIsolation(isolation)
  newline()
}

async function setAction(
  value: string,
  options: { json?: boolean; force?: boolean; yes?: boolean },
): Promise<void> {
  const mode = parseIsolationMode(value)
  await requireAuth()
  await setupClient()

  if (!options.force && !options.yes) {
    const consequence = changeConsequence(await loadIsolation(), mode)
    if (consequence) {
      if (options.json) {
        throw new Error(`${consequence} Pass --yes to go ahead.`)
      }
      warning(consequence)
      const confirmed = await promptConfirm({
        message: `Set project isolation to ${mode}?`,
        default: false,
      })
      if (!confirmed) {
        cancelled()
        return
      }
    }
  }

  const isolation = await withSpinner('Updating project isolation...', async () => {
    const { data, error } = await setProjectIsolation({ client, body: { mode } })
    if (error) throw new Error(`Failed to set project isolation: ${getErrorMessage(error)}`)
    if (!data) throw new Error('Failed to set project isolation: empty response')
    return data
  })
  if (options.json) {
    json(isolation)
    return
  }
  success(`Project isolation set to ${colors.primary(isolation.mode)}`)
  printIsolation(isolation)
}

export function registerIsolationCommands(netpol: Command): void {
  const isolation = netpol
    .command('isolation')
    .description('Keep workloads of different projects from reaching each other on the nodes')

  isolation
    .command('show')
    .description('Show the setting, what each node confirmed, and recent traffic between projects')
    .option('--json', 'Output in JSON format')
    .action(showAction)

  isolation
    .command('set <mode>')
    .description(
      'Set project isolation: off, observe (list traffic between projects, block nothing) or enforce (block it unless a rule allows it)',
    )
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation (alias for --force)')
    .option('--json', 'Output in JSON format')
    .action(setAction)
}
