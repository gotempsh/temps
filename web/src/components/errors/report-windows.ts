// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** Look-back windows of a report, in days, the default first. */
export const DAY_WINDOWS = [
  { value: '7', label: '7d' },
  { value: '1', label: '24h' },
  { value: '30', label: '30d' },
  { value: '90', label: '90d' },
] as const

export type DayWindow = (typeof DAY_WINDOWS)[number]['value']

export function dayWindow(value: string | undefined): DayWindow {
  return DAY_WINDOWS.find((w) => w.value === value)?.value ?? '7'
}

/** `start`/`end` of the last `days` days, ending at `now` rounded to the minute. */
export function lastDays(
  days: number,
  now: number
): { start: string; end: string } {
  const end = Math.floor(now / 60_000) * 60_000
  return {
    start: new Date(end - days * 86_400_000).toISOString(),
    end: new Date(end).toISOString(),
  }
}
