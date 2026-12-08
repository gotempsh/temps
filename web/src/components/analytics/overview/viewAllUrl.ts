// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** The range the overview shows when the URL names none. */
const DEFAULT_FILTER = '24hours'

/**
 * `path` with the overview's date filter (`filter`, `from`, `to`) carried
 * over from `searchParams` (its default, `24hours`, when it has none),
 * plus any `extra` parameters.
 */
export function withAnalyticsRange(
  path: string,
  searchParams: URLSearchParams,
  extra?: Record<string, string>
): string {
  const params = new URLSearchParams()
  // The overview's own default, written out: a report with another default
  // (conversions shows 30 days) must open on the range the card counted.
  params.set('filter', searchParams.get('filter') ?? DEFAULT_FILTER)
  for (const key of ['from', 'to']) {
    const value = searchParams.get(key)
    if (value) params.set(key, value)
  }
  for (const [key, value] of Object.entries(extra ?? {})) params.set(key, value)
  const qs = params.toString()
  return `${path}${qs ? `?${qs}` : ''}`
}

/**
 * Build the URL for a "View all" dimension page while preserving the current
 * date-filter query params (filter / from / to) from the overview.
 */
export function buildAnalyticsDimensionUrl(
  projectSlug: string,
  dimension: string,
  searchParams: URLSearchParams
): string {
  return withAnalyticsRange(
    `/projects/${projectSlug}/analytics/dimensions/${dimension}`,
    searchParams
  )
}

/** The Pages report, or one page of it with `path`, in the overview's range. */
export function buildAnalyticsPagesUrl(
  projectSlug: string,
  searchParams: URLSearchParams,
  path?: string
): string {
  return withAnalyticsRange(
    `/projects/${projectSlug}/analytics/pages`,
    searchParams,
    path === undefined ? undefined : { path }
  )
}

/** An event's own page, in the overview's range. */
export function buildAnalyticsEventUrl(
  projectSlug: string,
  eventName: string,
  searchParams: URLSearchParams
): string {
  return withAnalyticsRange(
    `/projects/${projectSlug}/analytics/events/${encodeURIComponent(eventName)}`,
    searchParams
  )
}
