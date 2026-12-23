// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The sidebar as a tree of what the user owns: projects, each with its
 * services and the databases they use, then one Server row for every
 * record of the server. Data (logs, errors, traces) is not an entry of the
 * tree; it is shown on the page of the thing it belongs to. This module
 * holds the tree's rules, apart from how it is drawn.
 */

import { usesRuntimeHealth } from '@/components/dashboard/project-card-health'
import {
  reachNote,
  reachStatus,
  type ReachSummaryInput,
} from '@/lib/reach-summary'
import { resolveConsoleScope } from '@/lib/console-scope'
import { resolveServerLocation } from '@/lib/server-navigation'
import { orderProjectList, type Deployed } from '@/lib/project-order'

/**
 * Where a page sits: under Projects, or one of the Server page's tabs
 * (databases, domains, servers), which the Server row stands for.
 */
export type TreeBranchId = 'projects' | 'databases' | 'domains' | 'servers'

/** The branches the Server row stands for. */
export const SERVER_BRANCHES: readonly TreeBranchId[] = [
  'databases',
  'domains',
  'servers',
]

/** The server areas each branch stands for, by area id. */
const BRANCH_OF_AREA: Record<string, TreeBranchId> = {
  projects: 'projects',
  logs: 'projects',
  errors: 'projects',
  traces: 'projects',
  analytics: 'projects',
  alerts: 'projects',
  databases: 'databases',
  domains: 'domains',
  servers: 'servers',
}

/** Record pages of a branch: `/storage/12`, `/domains/4`, a node. */
const RECORD_PATHS: [TreeBranchId, RegExp][] = [
  ['databases', /^\/storage\/(\d+)(?:\/|$)/],
  ['domains', /^\/domains\/(\d+)(?:\/|$)/],
  ['servers', /^\/settings\/nodes\/(\d+)(?:\/|$)/],
]

export interface TreeLocation {
  /** The branch the page belongs to; absent in Settings and elsewhere. */
  branch?: TreeBranchId
  /** The project (an API project group) shown, by slug. */
  groupSlug?: string
  /** The service (an API project) shown, by slug. */
  serviceSlug?: string
  /** The database, domain or server shown, by id. */
  recordId?: number
}

/** Where a URL sits in the tree, so its ancestors open on their own. */
export function locateInTree(pathname: string): TreeLocation {
  const scope = resolveConsoleScope(pathname)
  if (scope.kind === 'project')
    return { branch: 'projects', groupSlug: scope.groupSlug }
  if (scope.kind === 'service')
    return { branch: 'projects', serviceSlug: scope.serviceSlug }
  for (const [branch, pattern] of RECORD_PATHS) {
    const match = pathname.match(pattern)
    if (match) return { branch, recordId: Number(match[1]) }
  }
  const area = resolveServerLocation(pathname).area
  return { branch: area ? BRANCH_OF_AREA[area.id] : undefined }
}

/** What a row says about its entity, in a colour and in words. */
export interface TreeState {
  tone: 'ok' | 'warn' | 'bad' | 'idle'
  label: string
  /** Said in words even though it is not trouble ("This computer only"). */
  said?: boolean
  /**
   * Whether visitors can get to it, when that is not simply yes. A second
   * status in its own colour: an app is "Up · not reachable", never one
   * merged verdict.
   */
  reach?: { tone: 'warn' | 'bad'; label: string }
}

const TONE_RANK: Record<TreeState['tone'], number> = {
  idle: 0,
  ok: 1,
  warn: 2,
  bad: 3,
}

/** The words a row's dot stands for: "Degraded", "Up · not reachable". */
export function rowStateLabel(state: TreeState): string {
  return state.reach ? `${state.label} · ${state.reach.label}` : state.label
}

/** The colour a row's dot takes: the worse of its two states. */
export function rowStateTone(state: TreeState): TreeState['tone'] {
  if (!state.reach) return state.tone
  return TONE_RANK[state.reach.tone] > TONE_RANK[state.tone]
    ? state.reach.tone
    : state.tone
}

const state = (tone: TreeState['tone'], label: string): TreeState => ({
  tone,
  label,
})

/**
 * A service's state from its uptime monitors, and beside it whether visitors
 * can get to it when they cannot, or not everywhere. A service nothing checks
 * has none: the tree does not claim it is healthy. One with no address to
 * check (a private worker) or no port (a background worker) is read from the
 * health checks reported for its containers.
 */
export function serviceState(
  status: string | undefined,
  runtimeStatus?: string | null,
  reachable?: ReachSummaryInput | null
): TreeState | undefined {
  const answers = answersState(status, runtimeStatus)
  // Nothing deployed has nothing to reach; a background worker has no
  // address. An app that only opens on this computer is said on its
  // Domains row, not on every row of a local install.
  if (!answers || status === 'not_deployed' || status === 'not_applicable')
    return answers
  const note = reachNote(reachable)
  if (!note || note.tone === 'idle' || note.tone === 'ok') return answers
  return { ...answers, reach: { tone: note.tone, label: note.label } }
}

/** Whether the app answers: "Up", "Down", or what its containers report. */
function answersState(
  status: string | undefined,
  runtimeStatus?: string | null
): TreeState | undefined {
  if (usesRuntimeHealth(status))
    switch (runtimeStatus) {
      case 'healthy':
        return state('ok', 'Healthy')
      case 'unhealthy':
        return state('bad', 'Unhealthy')
      default:
        return undefined
    }
  switch (status) {
    case 'operational':
      return state('ok', 'Up')
    case 'degraded':
      return state('warn', 'Degraded')
    case 'down':
      return state('bad', 'Down')
    case 'not_deployed':
      return state('idle', 'Not deployed')
    default:
      return undefined
  }
}

/**
 * What a service's Domains row says: whether visitors can get to it, or that
 * it only opens on this computer. `undefined` until reachability judged it.
 */
export function reachRowState(
  reach: ReachSummaryInput | null | undefined
): TreeState | undefined {
  const status = reachStatus(reach)
  if (!status) return undefined
  return status.tone === 'idle'
    ? { tone: 'idle', label: status.label, said: true }
    : state(status.tone, status.label)
}

/**
 * What a service's Domains row says, from both things it knows: whether
 * visitors can get in, and the state of each domain. A broken route is said
 * first. A domain in trouble that reachability does not judge (a redirect
 * domain not pointed yet, a certificate whose renewal failed) is still said,
 * counted, rather than hidden behind "Reachable".
 */
export function domainsRowState(
  reach: ReachSummaryInput | null | undefined,
  domains: readonly (TreeState | undefined)[]
): TreeState | undefined {
  const route = reachRowState(reach)
  const counted = countedState(domains, 'Active')
  const inTrouble = (candidate: TreeState | undefined) =>
    candidate?.tone === 'warn' || candidate?.tone === 'bad'
  if (inTrouble(route)) return route
  if (inTrouble(counted)) return counted
  return route ?? counted
}

export function databaseState(status: string): TreeState | undefined {
  switch (status) {
    case 'running':
    case 'active':
    case 'ready':
      return state('ok', 'Running')
    case 'error':
    case 'failed':
      return state('bad', 'Failed')
    case 'unavailable':
      return state('bad', 'Node lost')
    case 'pending':
    case 'initializing':
    case 'creating':
    case 'starting':
      return state('warn', 'Starting')
    case 'stopped':
      return state('idle', 'Stopped')
    default:
      return undefined
  }
}

export function domainState(status: string): TreeState | undefined {
  switch (status) {
    case 'active':
      return state('ok', 'Active')
    case 'active_renewal_failed':
      return state('warn', 'Renewal failed')
    case 'failed':
      return state('bad', 'Failed')
    case 'pending':
    case 'pending_dns':
    case 'dns_configured':
      return state('warn', 'Pending')
    // A service's custom domain another service already serves.
    case 'hostname_conflict':
      return state('bad', 'Conflict')
    default:
      return undefined
  }
}

export function serverState(status: string): TreeState | undefined {
  switch (status) {
    case 'active':
      return state('ok', 'Active')
    case 'draining':
      return state('warn', 'Draining')
    case 'drained':
      return state('warn', 'Drained')
    case 'offline':
      return state('bad', 'Offline')
    default:
      return undefined
  }
}

const SEVERITY: Record<TreeState['tone'], number> = {
  idle: 0,
  ok: 1,
  warn: 2,
  bad: 3,
}

/**
 * What a folded project says for its services: the worst of what is known,
 * counted when it is bad news ("2 down"), so trouble shows without opening
 * it. Unknown services do not count either way.
 */
export function worstState(
  states: readonly (TreeState | undefined)[]
): TreeState | undefined {
  let worst: TreeState | undefined
  for (const candidate of states) {
    if (
      candidate &&
      (!worst || SEVERITY[candidate.tone] > SEVERITY[worst.tone])
    )
      worst = candidate
  }
  if (!worst) return worst
  const reach = worstReach(states)
  const { reach: _own, ...answers } = worst
  if (worst.tone === 'ok' || worst.tone === 'idle')
    return reach ? { ...answers, reach } : answers
  const same = states.filter((candidate) => candidate?.label === worst.label)
  const counted =
    same.length > 1
      ? state(worst.tone, `${same.length} ${worst.label.toLowerCase()}`)
      : answers
  return reach ? { ...counted, reach } : counted
}

/**
 * The reach trouble a folded project says for its services, counted like
 * the rest ("2 not reachable"): a route that broke under a service that is
 * up must still show without opening the project.
 */
function worstReach(
  states: readonly (TreeState | undefined)[]
): TreeState['reach'] {
  const notes = states.flatMap((candidate) => candidate?.reach ?? [])
  const worst = notes.find((note) => note.tone === 'bad') ?? notes[0]
  if (!worst) return undefined
  const same = notes.filter((note) => note.label === worst.label)
  return same.length > 1
    ? { tone: worst.tone, label: `${same.length} ${worst.label}` }
    : worst
}

/**
 * What one row says for several records (the Server row for every node and
 * database, a service's Domains row for its domains): trouble counted ("1
 * offline"), since one of several is not all of them; otherwise `healthy`,
 * once anything is known.
 */
export function countedState(
  states: readonly (TreeState | undefined)[],
  healthy = 'Healthy'
): TreeState | undefined {
  const worst = worstState(states)
  if (!worst) return undefined
  if (worst.tone === 'ok' || worst.tone === 'idle') return state('ok', healthy)
  const label = worst.label.replace(/^\d+ /, '').toLowerCase()
  const count = states.filter(
    (candidate) => candidate?.label.toLowerCase() === label
  ).length
  return state(worst.tone, `${count} ${label}`)
}

export interface ServiceNode extends Deployed {
  id: number
  name: string
  slug: string
  source_type?: string | null
}

/** A top-level row under Projects. */
export type ProjectNode =
  | {
      kind: 'project'
      key: string
      id: number
      name: string
      slug: string
      services: ServiceNode[]
    }
  /** A service that belongs to no project is listed beside them. */
  | { kind: 'service'; key: string; service: ServiceNode }

/**
 * The rows under Projects: every project with its services and the services
 * that are in none, in the Projects page's order (`orderProjectList`).
 */
export function projectNodes(
  groups: readonly {
    id: number
    name: string
    slug: string
    projects: readonly ServiceNode[]
  }[],
  services: readonly ServiceNode[]
): ProjectNode[] {
  const grouped = new Set<number>()
  for (const group of groups)
    for (const member of group.projects) grouped.add(member.id)
  // The Projects page's order, so the sidebar lists them the same way.
  return orderProjectList(
    groups,
    services.filter((service) => !grouped.has(service.id)),
    {
      group: (group): ProjectNode => ({
        kind: 'project',
        key: `project:${group.id}`,
        id: group.id,
        name: group.name,
        slug: group.slug,
        services: [...group.projects],
      }),
      service: (service): ProjectNode => ({
        kind: 'service',
        key: `service:${service.id}`,
        service,
      }),
    }
  )
}

/**
 * `nodes` with the service shown among them. The tree reads one page of
 * services, so on a large server the one open may be past it: it is added
 * as a row of its own, so its views are still listed under it.
 */
export function withShownService(
  nodes: readonly ProjectNode[],
  shown: ServiceNode | undefined
): ProjectNode[] {
  if (!shown) return [...nodes]
  const listed = nodes.some((node) =>
    node.kind === 'project'
      ? node.services.some((service) => service.id === shown.id)
      : node.service.id === shown.id
  )
  if (listed) return [...nodes]
  return [
    ...nodes,
    { kind: 'service', key: `service:${shown.id}`, service: shown },
  ]
}

/**
 * The first `limit` rows of a list, and how many are left out. The row being
 * shown is always among them: it takes the last place when it falls past
 * the limit, so the tree never loses where the user is.
 */
export function capRows<T>(
  rows: readonly T[],
  limit: number,
  isCurrent: (row: T) => boolean
): { shown: T[]; more: number } {
  if (rows.length <= limit) return { shown: [...rows], more: 0 }
  const shown = rows.slice(0, limit)
  const current = rows.findIndex(isCurrent)
  if (current >= limit) shown[limit - 1] = rows[current]
  return { shown, more: rows.length - limit }
}

/** One service whose databases an open project asks for. */
export interface DatabaseRequest {
  /** The project's tree key. */
  key: string
  service: ServiceNode
}

/**
 * The services whose databases are asked for, open project by open
 * project, at most `limit` in all, and the projects left with some not
 * asked for. The tree never asks more than `limit` at once, however many
 * projects are open.
 */
export function databaseRequests(
  projects: readonly { key: string; services: readonly ServiceNode[] }[],
  limit: number
): { requests: DatabaseRequest[]; truncated: Set<string> } {
  const requests: DatabaseRequest[] = []
  const truncated = new Set<string>()
  for (const project of projects)
    for (const service of project.services) {
      if (requests.length >= limit) {
        truncated.add(project.key)
        break
      }
      requests.push({ key: project.key, service })
    }
  return { requests, truncated }
}

/**
 * The projects listed on a server with more than `limit`: the one shown,
 * those in trouble, those opened recently (most recent first), then the
 * rest in their order, up to `limit`. Those picked keep their order in the
 * full list (the Projects page's order), so the sidebar never disagrees
 * with the page and a row does not move as the user opens another; trouble
 * shows on the row's badge. With `limit` or fewer, every project is listed
 * as it is.
 */
export function pickProjects<T extends { key: string }>(
  nodes: readonly T[],
  limit: number,
  rules: {
    isCurrent: (node: T) => boolean
    inTrouble: (node: T) => boolean
    /** Keys of the projects opened recently, most recent first. */
    recent: readonly string[]
  }
): { shown: T[]; more: number } {
  if (nodes.length <= limit) return { shown: [...nodes], more: 0 }
  const chosen = new Set<string>()
  const add = (node: T) => {
    if (chosen.size < limit) chosen.add(node.key)
  }
  nodes.filter(rules.isCurrent).forEach(add)
  nodes.filter(rules.inTrouble).forEach(add)
  const byKey = new Map(nodes.map((node) => [node.key, node]))
  for (const key of rules.recent) {
    const node = byKey.get(key)
    if (node) add(node)
  }
  nodes.forEach(add)
  const shown = nodes.filter((node) => chosen.has(node.key))
  return { shown, more: nodes.length - shown.length }
}

/** Projects remembered as opened recently in this browser. */
export const RECENT_PROJECTS = 8

/** `key` first in the recent list, which stays at most `RECENT_PROJECTS`. */
export function withRecent(recent: readonly string[], key: string): string[] {
  return [key, ...recent.filter((other) => other !== key)].slice(
    0,
    RECENT_PROJECTS
  )
}
