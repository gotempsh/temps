// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { AggregationLevel, PropertyColumn } from '@/api/client/types.gen'
import { DIMENSIONS, type DimensionKey } from './DimensionList-shared'

/** The breakdown column a dimension page shows; events group by name. */
export function breakdownColumn(
  dimension: DimensionKey
): PropertyColumn | null {
  const config = DIMENSIONS[dimension]
  if (config.useEventsCount) return 'event_name'
  return config.groupBy ?? null
}

/**
 * What a dimension page counts, so its CSV and a saved breakdown count the
 * same: events on the events page, visitors on every other.
 */
export function breakdownAggregation(
  dimension: DimensionKey
): AggregationLevel {
  return DIMENSIONS[dimension].useEventsCount ? 'events' : 'visitors'
}

/**
 * The events page lists custom events only (no page views, page leaves,
 * heartbeats or unnamed events), so its CSV and saved breakdown do too.
 */
export function breakdownCustomEventsOnly(dimension: DimensionKey): boolean {
  return DIMENSIONS[dimension].useEventsCount === true
}

/** Whole days a range spans, within the 1 to 90 a saved breakdown keeps. */
export function breakdownWindowDays(
  start: Date | undefined,
  end: Date | undefined
): number {
  if (!start || !end) return 30
  const days = Math.round((end.getTime() - start.getTime()) / 86_400_000)
  return Math.min(90, Math.max(1, days))
}
