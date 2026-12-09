// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  RetentionCohort,
  RetentionPeriod,
  RetentionSplitKind,
} from '@/api/client/types.gen'

export const RETENTION_COHORT_COUNTS = [4, 8, 12] as const

/** One row of the cohort table: a cohort week, possibly one segment of it. */
export interface RetentionRow {
  key: string
  week: string
  segment: string | null
  visitors: number
  /** Indexed by period; `undefined` for a week that has not started. */
  periods: (RetentionPeriod | undefined)[]
}

const WEEK = new Intl.DateTimeFormat('en-GB', {
  day: 'numeric',
  month: 'short',
  timeZone: 'UTC',
})

/** "Week of 1 Dec": cohorts start on Monday, UTC. */
export function cohortWeekLabel(cohortStart: string): string {
  return `Week of ${WEEK.format(new Date(cohortStart))}`
}

export function segmentLabel(
  segment: string | null | undefined,
  split: RetentionSplitKind | null | undefined
): string | null {
  if (!split) return null
  if (segment === 'error_in_first_session') return 'Error in first session'
  if (segment === 'no_error_in_first_session') return 'No error'
  if (segment == null) return 'Not exposed to the flag'
  return segment
}

/** The table rows and how many weeks the widest cohort reaches. */
export function retentionRows(
  cohorts: RetentionCohort[],
  split: RetentionSplitKind | null | undefined
): { rows: RetentionRow[]; periodCount: number } {
  let periodCount = 0
  const rows = cohorts.map((cohort) => {
    const periods: (RetentionPeriod | undefined)[] = []
    for (const period of cohort.periods) {
      periods[period.period] = period
      periodCount = Math.max(periodCount, period.period + 1)
    }
    return {
      key: `${cohort.cohort_start}:${cohort.segment ?? ''}`,
      week: cohortWeekLabel(cohort.cohort_start),
      segment: segmentLabel(cohort.segment, split),
      visitors: cohort.visitors,
      periods,
    }
  })
  return { rows, periodCount }
}

/**
 * A cell's background on one sequential hue: the rate sets how much of the
 * chart colour shows, so the strongest retention reads darkest.
 */
export function cellShade(rate: number): string {
  const share = Math.round(Math.min(1, Math.max(0, rate)) * 85) + 5
  return `color-mix(in oklab, var(--chart-1) ${share}%, transparent)`
}

/** Text over a shaded cell stays readable once the fill is dark. */
export function cellTextClass(rate: number): string {
  return rate >= 0.5 ? 'text-primary-foreground' : 'text-foreground'
}

export function fmtRate(rate: number): string {
  return `${Math.round(rate * 1000) / 10}%`
}

export function isCookielessRefusal(error: unknown): boolean {
  const problem = (error ?? {}) as { status?: number; type?: string }
  return (
    problem.status === 422 &&
    typeof problem.type === 'string' &&
    problem.type.endsWith('-unavailable-cookieless')
  )
}
