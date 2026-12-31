// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { CredentialLimits } from '@/api/client'

const DAY_MS = 24 * 60 * 60 * 1000

/** Whether a new credential living `days` stays within the server's limit. */
export function withinLifetime(
  limits: Pick<CredentialLimits, 'max_lifetime_days'> | undefined,
  days: number
): boolean {
  const max = limits?.max_lifetime_days
  return max == null || days <= max
}

/**
 * The last day a date input may offer for a new credential. A date means the
 * start of that day in UTC, so the day the limit falls on is still within it.
 */
export function latestExpiryDate(
  limits: Pick<CredentialLimits, 'max_lifetime_days'> | undefined,
  now: number = Date.now()
): string | undefined {
  const max = limits?.max_lifetime_days
  if (max == null) return undefined
  return new Date(now + max * DAY_MS).toISOString().slice(0, 10)
}

/** Whether a new credential has to be given an expiry. */
export function expiryRequired(limits: CredentialLimits | undefined): boolean {
  return (
    limits !== undefined &&
    (limits.require_expiry === true || limits.max_lifetime_days != null)
  )
}

export function dayCount(days: number): string {
  return `${days} ${days === 1 ? 'day' : 'days'}`
}

/**
 * What the server points out about a working key or token that nobody used
 * for its warning period. `unusedWarningDays` is the period when it is known.
 */
export function unusedNote(unusedWarningDays?: number | null): string {
  return unusedWarningDays
    ? `Not used for ${dayCount(unusedWarningDays)}`
    : 'Not used for a long time'
}
