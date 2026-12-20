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
  projectName: (projectId: number) => string
) => {
  if (!projectFilter) return 'All projects'
  if (projects.length === 0) return 'No projects left'
  const names = [...new Set(projects.map((row) => row.project_id))].map(
    projectName
  )
  return names.length > 2
    ? `${names.slice(0, 2).join(', ')} +${names.length - 2}`
    : names.join(', ')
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

// An update carries only the fields that differ from the saved route, so a save never writes back
// a value (enabled, destinations, filters) the user did not change, as it stood when the page
// loaded: another operator's change made meanwhile stands. Choosing every project on a route whose
// projects were deleted changes `project_filter` and sends the empty list that lifts it.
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

// What the rule's notifications carry, so coverage matches the routes they really reach.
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
