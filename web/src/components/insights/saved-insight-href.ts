// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { SavedInsightDefinition } from '@/api/client/types.gen'
import {
  DIMENSIONS,
  type DimensionKey,
} from '@/components/analytics/DimensionList-shared'
import {
  breakdownAggregation,
  breakdownCustomEventsOnly,
} from '@/components/analytics/breakdown-export'
import {
  ALL_ENVIRONMENTS,
  ENVIRONMENT_PARAM,
  LEGACY_ENVIRONMENT_PARAM,
} from '@/lib/project-environment-selection'
import { RETENTION_COHORT_COUNTS } from './reports/retention-grid'
import { WHAT_CHANGED_WINDOWS } from './reports/what-changed-params'

const DAY = 86_400_000

export const SAVED_INSIGHT_KINDS: {
  value: SavedInsightDefinition['kind']
  label: string
}[] = [
  { value: 'what_changed', label: 'What changed' },
  { value: 'impact', label: 'Impact' },
  { value: 'retention', label: 'Retention' },
  { value: 'funnel_drop_off', label: 'Funnel drop-off' },
  { value: 'breakdown', label: 'Breakdown' },
]

export function savedInsightKindLabel(
  kind: SavedInsightDefinition['kind']
): string {
  return SAVED_INSIGHT_KINDS.find((k) => k.value === kind)?.label ?? kind
}

function query(params: Record<string, string | number | null | undefined>) {
  const search = new URLSearchParams()
  for (const [key, value] of Object.entries(params))
    if (value !== null && value !== undefined && value !== '')
      search.set(key, String(value))
  const text = search.toString()
  return text ? `?${text}` : ''
}

/** The analytics page a breakdown column is shown on, if one shows it. */
export function dimensionOfColumn(column: string): DimensionKey | null {
  // The events page lists custom events by name; see `breakdownCustomEventsOnly`.
  if (column === 'event_name') return 'events'
  for (const key of Object.keys(DIMENSIONS) as DimensionKey[])
    if (DIMENSIONS[key].groupBy === column) return key
  return null
}

/**
 * The environment a link opens in: the saved one (by id, which the project
 * bar turns into its slug), or every environment when none was saved.
 */
function environmentParam(environmentId: number | null | undefined) {
  return environmentId
    ? { [LEGACY_ENVIRONMENT_PARAM]: environmentId }
    : { [ENVIRONMENT_PARAM]: ALL_ENVIRONMENTS }
}

/**
 * The console page that runs a saved insight, with its settings in the URL.
 * Opening it is running it: the console never calls `run_path` itself.
 * `null` when no page shows that report, or when a page would show it with
 * different settings than were saved (an environment the page does not
 * filter by, a window it does not offer): those stay API-only rather than
 * open as a different report.
 */
export function savedInsightHref(
  definition: SavedInsightDefinition,
  projectSlug: string,
  now: number
): string | null {
  const analytics = `/projects/${projectSlug}/analytics`
  switch (definition.kind) {
    case 'retention': {
      // The page shows as many periods as cohorts, for every environment.
      const cohorts = definition.cohorts ?? 8
      if (
        definition.environment_id ||
        !(RETENTION_COHORT_COUNTS as readonly number[]).includes(cohorts) ||
        (definition.periods !== null &&
          definition.periods !== undefined &&
          definition.periods !== cohorts)
      )
        return null
      return `${analytics}/insights/retention${query({
        start_event: definition.start_event,
        return_event: definition.return_event,
        cohorts: definition.cohorts,
        split: definition.split,
        flag: definition.flag_key,
      })}`
    }
    case 'impact':
      return `${analytics}/insights/impact${query({
        change_kind: definition.change_kind,
        change_id: definition.change_id,
        at: definition.at,
        window_hours: definition.window_hours,
        goal_id: definition.goal_id,
        metrics: definition.metrics?.join(','),
      })}`
    case 'what_changed': {
      const window = String(definition.window_hours ?? 24)
      if (!WHAT_CHANGED_WINDOWS.some((w) => w.value === window)) return null
      return `${analytics}/insights/what-changed${query({
        metric: definition.metric,
        window,
        goal: definition.goal_id,
        limit: definition.limit,
      })}`
    }
    case 'funnel_drop_off':
      // The funnel page counts every environment.
      if (definition.environment_id) return null
      return `${analytics}/funnels/${definition.funnel_id}${query({
        step: definition.step,
        days: definition.window_days ?? 30,
      })}`
    case 'breakdown': {
      const dimension = dimensionOfColumn(definition.group_by)
      // A dimension page counts one thing over every event: events on the
      // events page, visitors on the others. A breakdown saved without a
      // level runs as events, like the API's default.
      // The events page lists custom events only: a breakdown over every
      // event would open there as a different report.
      if (
        !dimension ||
        definition.event_name ||
        Boolean(definition.custom_events_only) !==
          breakdownCustomEventsOnly(dimension) ||
        (definition.aggregation_level ?? 'events') !==
          breakdownAggregation(dimension)
      )
        return null
      const days = definition.window_days ?? 30
      return `${analytics}/dimensions/${dimension}${query({
        filter: 'custom',
        from: new Date(now - days * DAY).toISOString(),
        to: new Date(now).toISOString(),
        limit: definition.limit,
        ...environmentParam(definition.environment_id),
      })}`
    }
  }
}
