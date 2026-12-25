// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** The bounds the server enforces on `session_lifetime_hours`. */
export const SESSION_LIFETIME_HOURS_MIN = 1
export const SESSION_LIFETIME_HOURS_MAX = 90 * 24
export const DEFAULT_SESSION_LIFETIME_HOURS = 7 * 24

/** A message for an out-of-range lifetime, or `true` when it is valid. */
export function validateSessionLifetimeHours(value: number): true | string {
  if (!Number.isInteger(value)) {
    return 'Enter a whole number of hours'
  }
  if (
    value < SESSION_LIFETIME_HOURS_MIN ||
    value > SESSION_LIFETIME_HOURS_MAX
  ) {
    return `Enter between ${SESSION_LIFETIME_HOURS_MIN} and ${SESSION_LIFETIME_HOURS_MAX} hours (90 days)`
  }
  return true
}

/** The bounds the server enforces on `session_idle_minutes`. */
export const SESSION_IDLE_MINUTES_MIN = 5
export const SESSION_IDLE_MINUTES_MAX = 7 * 24 * 60

/** The idle limit in a text field: empty is no limit, `null` to the server. */
export function parseSessionIdleMinutes(text: string): number | null {
  return text.trim() === '' ? null : Number(text)
}

/** A message for an out-of-range idle limit, or `true` when it is valid. */
export function validateSessionIdleMinutes(text: string): true | string {
  const minutes = parseSessionIdleMinutes(text)
  if (minutes === null) return true
  if (!Number.isInteger(minutes)) return 'Enter a whole number of minutes'
  if (
    minutes < SESSION_IDLE_MINUTES_MIN ||
    minutes > SESSION_IDLE_MINUTES_MAX
  ) {
    return `Enter between ${SESSION_IDLE_MINUTES_MIN} and ${SESSION_IDLE_MINUTES_MAX} minutes (7 days), or leave empty for no limit`
  }
  return true
}

/** "7 days", "36 hours": how long a sign-in lasts, for the hint under the field. */
export function describeSessionLifetime(hours: number): string {
  if (!Number.isFinite(hours) || hours <= 0) return ''
  if (hours % 24 === 0) {
    const days = hours / 24
    return days === 1 ? '1 day' : `${days} days`
  }
  return hours === 1 ? '1 hour' : `${hours} hours`
}
