// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** The drop-off explanation and the funnel export read at most this many days. */
export const DROP_OFF_MAX_DAYS = 90

const DAY = 86_400_000

/**
 * A range as the API's `start`/`end`, clamped to its last `maxDays` days;
 * `days` is the whole days it spans, for a saved insight's window.
 */
export function clampToDays(
  from: Date | undefined,
  to: Date | undefined,
  maxDays: number
): { start?: string; end?: string; days?: number; clamped: boolean } {
  if (!from || !to) return { clamped: false }
  const earliest = to.getTime() - maxDays * DAY
  const clamped = from.getTime() < earliest
  const start = clamped ? new Date(earliest) : from
  return {
    start: start.toISOString(),
    end: to.toISOString(),
    days: Math.max(
      1,
      Math.min(maxDays, Math.round((to.getTime() - start.getTime()) / DAY))
    ),
    clamped,
  }
}

/** The last `days` days, ending at `now`; undefined outside 1 to 90. */
export function daysRange(
  days: number,
  now: number
): { from: Date; to: Date } | undefined {
  if (!Number.isSafeInteger(days) || days < 1 || days > DROP_OFF_MAX_DAYS)
    return undefined
  return { from: new Date(now - days * DAY), to: new Date(now) }
}
