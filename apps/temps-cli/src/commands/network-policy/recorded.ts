// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps network-policy recorded` and `allow`: turn what an environment was
 * recorded connecting to into allow rules, after the operator has seen it.
 */

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { applyEgressProposal, getEgressProposal } from '../../api/sdk.gen.js'
import type {
  ApplyEgressProposalResponse,
  DestinationToAllow,
  EgressProposal,
  ProposedDestination,
} from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { printTable, type TableColumn } from '../../ui/table.js'
import { promptConfirm } from '../../ui/prompts.js'
import { cancelled, colors, header, icons, info, json, newline, success, warning } from '../../ui/output.js'
import { parseId } from './parse.js'

/** The most destinations the server takes in one request. */
export const MAX_APPLIED = 200
const MAX_DAYS = 30

export function parseDays(value: string | undefined): number | undefined {
  if (value === undefined) return undefined
  const days = parseId('--days', value)
  if (days > MAX_DAYS) throw new Error(`Invalid --days '${value}': expected 1 to ${MAX_DAYS}`)
  return days
}

/** `203.0.113.7:443` or `[2001:db8::7]:443`: how a destination is named to `allow`. */
export function endpointOf(destination: ProposedDestination): string | null {
  const { address, port } = destination
  if (address == null || port == null) return null
  return address.includes(':') ? `[${address}]:${port}` : `${address}:${port}`
}

/** Whether `--destination <value>` names this destination: its host (every
 * address of it), its host and port, or its address and port. */
function names(value: string, destination: ProposedDestination): boolean {
  if (value === endpointOf(destination)) return true
  if (destination.host == null) return false
  const host = destination.host.toLowerCase()
  const wanted = value.toLowerCase()
  return wanted === host || wanted === `${host}:${destination.port}`
}

/** The destinations to send: those picked, that no rule allows yet, each
 * address and port once. Throws when a `--destination` names nothing. */
export function chooseDestinations(
  proposal: Pick<EgressProposal, 'destinations'>,
  options: { all?: boolean; destination?: string[] },
): DestinationToAllow[] {
  const wanted = options.destination ?? []
  if (options.all && wanted.length > 0) {
    throw new Error('Use --all or --destination, not both')
  }
  if (!options.all && wanted.length === 0) {
    throw new Error('Choose what to allow with --destination <host or address:port>, or --all')
  }
  for (const value of wanted) {
    if (!proposal.destinations.some((d) => endpointOf(d) !== null && names(value, d))) {
      throw new Error(`'${value}' is not among the recorded destinations that can be allowed`)
    }
  }
  const chosen = new Map<string, DestinationToAllow>()
  for (const destination of proposal.destinations) {
    const endpoint = endpointOf(destination)
    const { address, port, host } = destination
    if (endpoint === null || address == null || port == null) continue
    if (destination.already_allowed || chosen.has(endpoint)) continue
    if (!options.all && !wanted.some((value) => names(value, destination))) continue
    chosen.set(endpoint, { address, port, ...(host == null ? {} : { host }) })
  }
  if (chosen.size > MAX_APPLIED) {
    throw new Error(`${chosen.size} destinations chosen; at most ${MAX_APPLIED} are allowed at once`)
  }
  return [...chosen.values()]
}

/** How many of the endpoints meant a rule allows already. `chooseDestinations`
 * leaves them out, so the server never sees them. */
export function countAllowed(
  proposal: Pick<EgressProposal, 'destinations'>,
  options: { all?: boolean; destination?: string[] },
): number {
  const allowed = new Set<string>()
  for (const destination of proposal.destinations) {
    const endpoint = endpointOf(destination)
    if (endpoint === null || !destination.already_allowed) continue
    if (options.all || options.destination?.some((value) => names(value, destination))) allowed.add(endpoint)
  }
  return allowed.size
}

/** What to tell the operator when `chooseDestinations` left nothing to add. */
export function nothingToAdd(proposal: Pick<EgressProposal, 'destinations'>, allowed: number): string {
  if (proposal.destinations.length === 0) {
    return 'Nothing to allow: no outbound connections were recorded in this window'
  }
  if (allowed === 0) return 'Nothing to allow: no recorded connection has both an address and a port'
  return 'Everything chosen is already allowed'
}

/** The outcome for the operator: the server's, with the endpoints that were
 * left out of the request because a rule allows them. */
export function outcome(
  result: ApplyEgressProposalResponse,
  allowed: number,
  proposal: Pick<EgressProposal, 'warnings'>,
): ApplyEgressProposalResponse & Pick<EgressProposal, 'warnings'> {
  return { ...result, already_allowed: result.already_allowed + allowed, warnings: proposal.warnings }
}

/** What is about to be allowed, one line each. */
export function choices(destinations: DestinationToAllow[]): string[] {
  return destinations.map(({ address, port, host }) => `${address} port ${port}${host ? ` (${host})` : ''}`)
}

/** How to restrict the environment without undoing its ingress profile. */
export function restrictHint(id: number): string[] {
  return [
    `They restrict nothing yet. When the list is complete: temps network-policy profile set deployment ${id} --egress restricted`,
    `If an ingress profile was set (temps network-policy effective deployment ${id}), pass it too with --ingress: one left out goes back to its default`,
  ]
}

function columns(): TableColumn<ProposedDestination>[] {
  return [
    { header: 'Host', accessor: (d) => d.host ?? '(address only)', color: (v) => colors.bold(v) },
    { header: 'Address', accessor: (d) => endpointOf(d) ?? 'not recorded' },
    { header: 'Connections', key: 'connections' },
    {
      header: 'Allowed',
      accessor: (d) => (d.already_allowed ? 'yes' : 'no'),
      color: (v) => (v === 'yes' ? colors.success(v) : v),
    },
  ]
}

async function fetchProposal(environmentId: number, days: number | undefined): Promise<EgressProposal> {
  return withSpinner('Reading recorded connections...', async () => {
    const { data, error } = await getEgressProposal({
      client,
      path: { subject_kind: 'deployment', subject_id: environmentId },
      query: { days },
    })
    if (error) {
      throw new Error(
        `Failed to read the recorded destinations of environment ${environmentId}: ${getErrorMessage(error)}`,
      )
    }
    if (!data) throw new Error(`Failed to read environment ${environmentId}: empty response`)
    return data
  })
}

function printWarnings(proposal: EgressProposal): void {
  for (const item of proposal.warnings) warning(item.message)
}

async function recordedAction(idArg: string, options: { days?: string; json?: boolean }): Promise<void> {
  const id = parseId('environment id', idArg)
  const days = parseDays(options.days)
  await requireAuth()
  await setupClient()
  const proposal = await fetchProposal(id, days)
  if (options.json) {
    json(proposal)
    return
  }
  newline()
  header(`${icons.info} Recorded destinations of environment ${id} (${proposal.destinations.length})`)
  printWarnings(proposal)
  if (proposal.destinations.length === 0) {
    info('No outbound connections recorded in this window')
  } else {
    printTable(proposal.destinations, columns(), { style: 'minimal' })
    info(`Allow some of them: temps network-policy allow ${id} --destination <host or address:port>`)
  }
  newline()
}

interface AllowOptions {
  destination?: string[]
  all?: boolean
  days?: string
  yes?: boolean
  json?: boolean
}

async function allowAction(idArg: string, options: AllowOptions): Promise<void> {
  const id = parseId('environment id', idArg)
  const days = parseDays(options.days)
  await requireAuth()
  await setupClient()
  const proposal = await fetchProposal(id, days)
  const destinations = chooseDestinations(proposal, options)
  const allowed = countAllowed(proposal, options)
  // Also with --yes: that skips the question, not what the list may be missing.
  // They go to stderr, so --json output stays clean.
  printWarnings(proposal)
  if (destinations.length === 0) {
    if (options.json) json(outcome({ created: [], already_allowed: 0 }, allowed, proposal))
    else info(nothingToAdd(proposal, allowed))
    return
  }
  if (!options.yes) {
    // On stderr with the question, which --json asks as well.
    for (const line of choices(destinations)) console.error(line)
    const confirmed = await promptConfirm({
      message: `Allow environment ${id} to reach these ${destinations.length} destination(s)?`,
      default: false,
      toStderr: options.json,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }
  const result = await withSpinner('Adding rules...', async () => {
    const { data, error } = await applyEgressProposal({
      client,
      path: { subject_kind: 'deployment', subject_id: id },
      body: { destinations },
    })
    if (error) throw new Error(`Failed to allow destinations of environment ${id}: ${getErrorMessage(error)}`)
    if (!data) throw new Error(`Failed to allow destinations of environment ${id}: empty response`)
    return data
  })
  if (options.json) {
    json(outcome(result, allowed, proposal))
    return
  }
  success(`${result.created.length} rule(s) added to environment ${id}`)
  const before = result.already_allowed + allowed
  if (before > 0) info(`${before} of those chosen were already allowed`)
  if (proposal.egress_profile !== 'restricted') {
    for (const line of restrictHint(id)) info(line)
  }
}

export function registerRecordedDestinationCommands(netpol: Command): void {
  netpol
    .command('recorded <environmentId>')
    .description('List the destinations an environment was recorded connecting to, as a proposed allow-list')
    .option('--days <n>', `How many days to look back (1-${MAX_DAYS}, default ${MAX_DAYS})`)
    .option('--json', 'Output in JSON format')
    .action(recordedAction)

  netpol
    .command('allow <environmentId>')
    .description('Add allow rules for recorded destinations. The egress profile is not changed')
    .option('--destination <host|address:port...>', 'A recorded host (every address of it) or address and port')
    .option('--all', 'Every recorded destination')
    .option('--days <n>', `How many days to look back (1-${MAX_DAYS}, default ${MAX_DAYS})`)
    .option('-y, --yes', 'Skip confirmation')
    .option('--json', 'Output in JSON format')
    .action(allowAction)
}
