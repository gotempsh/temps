// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  NotificationProviderResponse,
  NotificationRouteProject,
  NotificationSource,
} from '@/api/client/types.gen'

export const severityLabels: Record<string, string> = {
  debug: 'Debug',
  info: 'Info',
  warning: 'Warning',
  error: 'Error',
  critical: 'Critical',
  emergency: 'Emergency',
}

export const severities = Object.keys(severityLabels)

export const severityRangeLabel = (minimum: string, maximum: string) => {
  if (minimum === 'debug' && maximum === 'emergency') return 'All severities'
  if (minimum === maximum) return `${severityLabels[minimum]} only`
  if (maximum === 'emergency') return `${severityLabels[minimum]} and above`
  return `${severityLabels[minimum]} through ${severityLabels[maximum]}`
}

export const configuredSlackChannel = (
  provider: NotificationProviderResponse
) => {
  if (
    provider.provider_type !== 'slack' ||
    !provider.config ||
    typeof provider.config !== 'object'
  ) {
    return undefined
  }
  const channel = (provider.config as { channel?: unknown }).channel
  return typeof channel === 'string' && channel.trim()
    ? channel.trim()
    : undefined
}

export const notificationSourceLabels: Record<NotificationSource, string> = {
  uptime: 'Uptime',
  http_check: 'HTTP checks',
  cron_monitor: 'Cron monitors',
  error_tracking: 'Error tracking',
  metric_alert: 'Metric alerts',
  deployment: 'Deployments',
  platform: 'Platform',
}

export const notificationSourceDescriptions: Record<
  NotificationSource,
  string
> = {
  uptime: 'Monitors going down, degraded or back up',
  http_check: 'Scheduled HTTP and expiry checks',
  cron_monitor: 'Failed cron jobs and missed check-ins',
  error_tracking: 'New, regressed and frequent errors',
  metric_alert: 'Metric thresholds and experiment guardrails',
  deployment: 'Failed deployments, crashes and vulnerabilities',
  platform: 'TLS, disk, nodes, DNS, proxy and backups',
}

export const notificationSources = Object.keys(
  notificationSourceLabels
) as NotificationSource[]

export const routeSourcesLabel = (sources: readonly string[]) =>
  sources.length === 0
    ? 'All notification types'
    : sources
        .map(
          (source) =>
            notificationSourceLabels[source as NotificationSource] ?? source
        )
        .join(', ')

export const routeProjectsLabel = (
  projectFilter: boolean,
  projects: readonly NotificationRouteProject[],
  projectName: (projectId: number) => string,
  // The route also forwards projects the user cannot access, left out of `projects`.
  hasHiddenProjects = false
) => {
  if (!projectFilter) return 'All projects'
  if (projects.length === 0) return 'No projects left'
  const names = [...new Set(projects.map((row) => row.project_id))].map(
    projectName
  )
  const shown =
    names.length > 2
      ? `${names.slice(0, 2).join(', ')} +${names.length - 2}`
      : names.join(', ')
  return hasHiddenProjects ? `${shown}, and projects you cannot access` : shown
}

export const toggleSource = (
  sources: readonly string[],
  source: NotificationSource,
  checked: boolean
) =>
  checked
    ? [...sources.filter((candidate) => candidate !== source), source]
    : sources.filter((candidate) => candidate !== source)

export const toggleRouteProject = (
  rows: readonly NotificationRouteProject[],
  projectId: number,
  checked: boolean
): NotificationRouteProject[] => {
  const others = rows.filter((row) => row.project_id !== projectId)
  return checked ? [...others, { project_id: projectId }] : others
}

// No environment selected means every environment of the project.
export const toggleRouteEnvironment = (
  rows: readonly NotificationRouteProject[],
  projectId: number,
  environmentId: number,
  checked: boolean
): NotificationRouteProject[] => {
  const others = rows.filter((row) => row.project_id !== projectId)
  const current = rows
    .filter((row) => row.project_id === projectId && row.environment_id != null)
    .map((row) => row.environment_id as number)
  const environments = checked
    ? [...current.filter((id) => id !== environmentId), environmentId]
    : current.filter((id) => id !== environmentId)
  return environments.length === 0
    ? [...others, { project_id: projectId }]
    : [
        ...others,
        ...environments.map((environment_id) => ({
          project_id: projectId,
          environment_id,
        })),
      ]
}

const routeProjectKey = (row: NotificationRouteProject) =>
  `${row.project_id}:${row.environment_id ?? '*'}`

export const sameRouteProjects = (
  a: readonly NotificationRouteProject[],
  b: readonly NotificationRouteProject[]
) => {
  const left = new Set(a.map(routeProjectKey))
  const right = new Set(b.map(routeProjectKey))
  return left.size === right.size && [...left].every((key) => right.has(key))
}

export const sameRouteSources = (a: readonly string[], b: readonly string[]) =>
  a.length === b.length && a.every((source) => b.includes(source))

type RouteFilterDraft = {
  // Whether the route forwards only `projects`; still true when they were all deleted.
  project_filter: boolean
  projects: NotificationRouteProject[]
  sources: string[]
}

const sameValue = (a: unknown, b: unknown) => {
  if (Array.isArray(a) && Array.isArray(b)) {
    const left = [...a].sort()
    const right = [...b].sort()
    return (
      left.length === right.length &&
      left.every((value, index) => Object.is(value, right[index]))
    )
  }
  return Object.is(a, b)
}

// A route names at most this many projects and single environments; the API refuses more.
export const MAX_ROUTE_PROJECT_ROWS = 100

// An update carries only the fields that differ from the saved route, so a save never writes back
// a value (enabled, destinations, filters) the user did not change, as it stood when the page
// loaded: another operator's change made meanwhile stands. Choosing every project on a route whose
// projects were deleted changes `project_filter` and sends the empty list that lifts it.
//
// `saved` must be the route the form shows the draft on top of: the caller sends its `updated_at`
// as `expected_updated_at`, and the server refuses the update when the route was saved since, so
// a list computed from an older read never puts back what someone else removed.
export const routeUpdateBody = <T extends RouteFilterDraft>(
  saved: T,
  draft: T
): Partial<Omit<T, 'project_filter'>> => {
  const { projects, sources, project_filter, ...rest } = draft
  const projectsChanged =
    saved.project_filter !== project_filter ||
    !sameRouteProjects(saved.projects, projects)
  const changed = Object.fromEntries(
    Object.entries(rest).filter(
      ([key, value]) => !sameValue(value, saved[key as keyof T])
    )
  ) as Partial<Omit<T, 'project_filter'>>
  return {
    ...changed,
    ...(projectsChanged ? { projects } : {}),
    ...(sameRouteSources(saved.sources, sources) ? {} : { sources }),
  }
}

// The destinations a form shows: the saved ones with the user's own ticks and unticks applied, so
// a refetch that adds or removes another destination still shows through, and a save does not put
// back one another operator removed meanwhile.
export const applyProviderToggles = (
  saved: readonly number[],
  toggles: Readonly<Record<number, boolean>>
): number[] => {
  const kept = saved.filter((id) => toggles[id] !== false)
  const added = Object.entries(toggles)
    .filter(([, checked]) => checked)
    .map(([id]) => Number(id))
    .filter((id) => !kept.includes(id))
  return [...kept, ...added]
}

// The notification types a form shows: the saved ones with the user's own ticks and unticks
// applied, like the destinations. A type another operator removed meanwhile is not put back by a
// save that changed a different type.
export const applySourceToggles = (
  saved: readonly string[],
  toggles: Readonly<Record<string, boolean>>
): string[] => {
  const kept = saved.filter((source) => toggles[source] !== false)
  const added = Object.entries(toggles)
    .filter(([source, checked]) => checked && !kept.includes(source))
    .map(([source]) => source)
  return [...kept, ...added]
}

// Records a change of the shown types from `current` to `next`. A tick that puts a type back as
// it is saved is forgotten, so ticking a type and unticking it again changes nothing.
export const recordSourceChange = (
  saved: readonly string[],
  toggles: Readonly<Record<string, boolean>>,
  current: readonly string[],
  next: readonly string[]
): Record<string, boolean> => {
  const result = { ...toggles }
  for (const source of new Set([...current, ...next])) {
    const checked = next.includes(source)
    if (checked === current.includes(source)) continue
    if (checked === saved.includes(source)) delete result[source]
    else result[source] = checked
  }
  return result
}

// Whether the draft forwards more than the saved route in a way the user may not have chosen:
// the route was saved by someone else while they edited (`stale`), and their changes applied on
// top of it leave no project, or no notification type, where the saved route has a filter. The
// form then asks before it saves a route for every project or every type.
export const routeFilterLifted = (
  stale: boolean,
  saved: RouteFilterDraft,
  draft: RouteFilterDraft
) =>
  stale &&
  ((saved.project_filter && !draft.project_filter) ||
    (saved.sources.length > 0 && draft.sources.length === 0))

// The user's own project changes on a route, per project: for each project they changed, the
// rows they chose for it (none: removed), and whether they chose "All projects", which drops every
// saved row. A project they did not touch keeps whatever the saved route has for it.
export type RouteProjectEdits = {
  cleared: boolean
  overrides: Record<number, NotificationRouteProject[]>
}

export const noRouteProjectEdits = (): RouteProjectEdits => ({
  cleared: false,
  overrides: {},
})

// The projects a form shows: the saved ones (none after "All projects"), with each project the
// user changed replaced by their choice for it. A refetch that adds or removes another operator's
// project still shows through, a save does not put back one another operator removed meanwhile,
// and a project is never forwarded both whole and by environment: the user's choice for a project
// replaces the saved rows of that project entirely.
export const applyRouteProjectEdits = (
  saved: readonly NotificationRouteProject[],
  edits: RouteProjectEdits
): NotificationRouteProject[] => {
  const base = edits.cleared ? [] : saved
  const overridden = new Set(Object.keys(edits.overrides).map(Number))
  return [
    ...base.filter((row) => !overridden.has(row.project_id)),
    ...Object.values(edits.overrides).flat(),
  ]
}

const rowsOf = (rows: readonly NotificationRouteProject[], projectId: number) =>
  rows.filter((row) => row.project_id === projectId)

// Records a change of the shown projects from `current` to `next`: each project whose rows changed
// takes the rows `next` has for it. A choice that puts a project back as it is saved is forgotten,
// so ticking a project and unticking it again changes nothing. An empty `next` is "All projects".
export const recordRouteProjectChange = (
  saved: readonly NotificationRouteProject[],
  edits: RouteProjectEdits,
  current: readonly NotificationRouteProject[],
  next: readonly NotificationRouteProject[]
): RouteProjectEdits => {
  if (next.length === 0) return { cleared: true, overrides: {} }
  const base = edits.cleared ? [] : saved
  const overrides = { ...edits.overrides }
  const projectIds = new Set([...current, ...next].map((row) => row.project_id))
  for (const projectId of projectIds) {
    const chosen = rowsOf(next, projectId)
    if (sameRouteProjects(rowsOf(current, projectId), chosen)) continue
    if (sameRouteProjects(rowsOf(base, projectId), chosen))
      delete overrides[projectId]
    else overrides[projectId] = chosen
  }
  return { cleared: edits.cleared, overrides }
}

// Whether the user changed the projects at all, so the saved filter state stands otherwise.
export const routeProjectsEdited = (edits: RouteProjectEdits) =>
  edits.cleared || Object.keys(edits.overrides).length > 0

// Applies a form edit and keeps only the fields it actually changed. The form shows
// `{ ...saved, ...changes }`, so a refetch of the saved route (another operator narrowed it
// meanwhile) still shows through every field this user left alone, and a later save of the
// name does not write back the filters as they were when the page first loaded.
export function applyDraftEdit<T extends object>(
  saved: T,
  changes: Partial<T>,
  edit: (current: T) => T
): Partial<T> {
  const current = { ...saved, ...changes } as T
  const next = edit(current)
  const result: Partial<T> = { ...changes }
  for (const key of Object.keys(next) as (keyof T)[]) {
    if (!Object.is(next[key], current[key])) {
      result[key] = next[key]
    }
  }
  return result
}

// A new route has no stored filter state: the project list alone decides it.
export const routeCreateBody = <T extends RouteFilterDraft>(draft: T) => {
  const { project_filter: _projectFilter, ...body } = draft
  return body
}

// What the rule's notifications carry, so coverage matches the routes they really reach. Without
// a project the question is about notifications that carry none, which routes filtered by project
// do not receive.
export function coverageQuery({
  severity,
  projectId,
  environment,
  source,
}: {
  severity: string
  projectId?: number
  /** An environment id, `'none'` when notifications carry none, or unknown. */
  environment?: number | 'none'
  source?: NotificationSource
}) {
  return {
    severity,
    ...(projectId != null ? { project_id: projectId } : {}),
    ...(environment === 'none'
      ? { without_environment: true }
      : environment != null && projectId != null
        ? { environment_id: environment }
        : {}),
    ...(source ? { source } : {}),
  }
}

// The environment a metric rule's notifications carry, as `coverageQuery` takes it: the saved
// rule's own (a rule a deployment's config declares watches one environment), or none, which is
// what a rule created in the console carries, new or reopened.
export function metricRuleCoverageEnvironment(
  rule: { environment_id?: number | null } | null
): number | 'none' {
  return rule?.environment_id ?? 'none'
}

/**
 * Environments whose coverage the notice asks about, one request each. A
 * project can have many (preview environments), so the rest are named as
 * unchecked rather than fetched.
 */
export const MAX_ENVIRONMENT_COVERAGE_CHECKS = 10

/** The environments to ask coverage for, and how many are left unchecked. */
export function environmentsToCheck<T>(environments: T[]): {
  checked: T[]
  unchecked: number
} {
  const checked = environments.slice(0, MAX_ENVIRONMENT_COVERAGE_CHECKS)
  return { checked, unchecked: environments.length - checked.length }
}

// What the add-provider page says once a provider exists. A provider usually starts with a route
// for every notification; the server says in `route_notice` when it got a narrower one, or none,
// and then the page must not claim it receives them all.
export function providerAddedMessage(
  kind: string,
  provider: { route_notice?: string | null }
): string {
  return provider.route_notice
    ? `${kind} provider added. ${provider.route_notice}.`
    : `${kind} provider added with a route for all notifications.`
}

// What a cron monitor's missed or failed check-in alarm carries, so coverage counts only the
// routes that deliver it: the monitor's project, the cron monitor source, the severity the
// monitor's alarm uses (warning unless it chose another), and the monitor's own environment
// (none for a monitor of the whole project). Without a monitor, before one exists, the
// environment is unknown and a route for any of them counts.
export const cronAlarmCoverageQuery = (
  projectId: number,
  monitor?: {
    environment_id?: number | null
    config?: { severity?: string | null } | null
  }
) =>
  coverageQuery({
    severity: monitor?.config?.severity ?? 'warning',
    projectId,
    source: 'cron_monitor',
    environment: monitor ? (monitor.environment_id ?? 'none') : undefined,
  })
