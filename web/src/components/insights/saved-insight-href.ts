// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { SavedInsightDefinition } from '@/api/client/types.gen'
import { DIMENSIONS } from '@/components/analytics/DimensionList-shared'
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
export function dimensionOfColumn(column: string): string | null {
  if (column === 'event_name' || column === 'event_type') return 'events'
  for (const [key, config] of Object.entries(DIMENSIONS))
    if (config.groupBy === column) return key
  return null
}

/**
 * The console page that runs a saved insight, with its settings in the URL.
 * Opening it is running it: the console never calls `run_path` itself.
 * `null` when no page shows that report.
 */
export function savedInsightHref(
  definition: SavedInsightDefinition,
  projectSlug: string,
  now: number
): string | null {
  const analytics = `/projects/${projectSlug}/analytics`
  switch (definition.kind) {
    case 'retention':
      return `${analytics}/insights/retention${query({
        start_event: definition.start_event,
        return_event: definition.return_event,
        cohorts: definition.cohorts,
        split: definition.split,
        flag: definition.flag_key,
      })}`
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
      const hours = String(definition.window_hours ?? 24)
      const window = WHAT_CHANGED_WINDOWS.some((w) => w.value === hours)
        ? hours
        : '24'
      return `${analytics}/insights/what-changed${query({
        metric: definition.metric,
        window,
        goal: definition.goal_id,
      })}`
    }
    case 'funnel_drop_off':
      return `${analytics}/funnels/${definition.funnel_id}${query({
        step: definition.step,
        days: definition.window_days ?? 30,
      })}`
    case 'breakdown': {
      const dimension = dimensionOfColumn(definition.group_by)
      if (!dimension) return null
      const days = definition.window_days ?? 30
      return `${analytics}/dimensions/${dimension}${query({
        filter: 'custom',
        from: new Date(now - days * DAY).toISOString(),
        to: new Date(now).toISOString(),
      })}`
    }
  }
}
