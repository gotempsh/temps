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

/**
 * Whole days a range spans, within the 90 a saved breakdown keeps at most.
 * `null` for a range under a day, which cannot be saved: kept as one day it
 * would reopen as a different report.
 */
export function breakdownWindowDays(
  start: Date | undefined,
  end: Date | undefined
): number | null {
  if (!start || !end) return 30
  const span = end.getTime() - start.getTime()
  // A minute of slack: "last 24 hours" need not be exact to the millisecond.
  if (span < 86_400_000 - 60_000) return null
  return Math.min(90, Math.max(1, Math.round(span / 86_400_000)))
}

/** The rows a saved breakdown asked for (`?limit=`), 1 to 100. */
export function breakdownLimit(value: string | null): number | undefined {
  const limit = Number(value)
  return Number.isInteger(limit) && limit >= 1 && limit <= 100
    ? limit
    : undefined
}
