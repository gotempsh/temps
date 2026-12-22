// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { CredentialPolicy } from '@/api/client'

const DAY_MS = 24 * 60 * 60 * 1000

/** The most days the policy's fields take. */
export const POLICY_MAX_DAYS = 3650

/** Whether a new credential living `days` stays within the server's limit. */
export function withinLifetime(
  policy: Pick<CredentialPolicy, 'max_lifetime_days'> | undefined,
  days: number
): boolean {
  const max = policy?.max_lifetime_days
  return max == null || days <= max
}

/**
 * The last day a date input may offer for a new credential. A date means the
 * start of that day in UTC, so the day the limit falls on is still within it.
 */
export function latestExpiryDate(
  policy: Pick<CredentialPolicy, 'max_lifetime_days'> | undefined,
  now: number = Date.now()
): string | undefined {
  const max = policy?.max_lifetime_days
  if (max == null) return undefined
  return new Date(now + max * DAY_MS).toISOString().slice(0, 10)
}

/** Whether a new credential has to be given an expiry. */
export function expiryRequired(policy: CredentialPolicy | undefined): boolean {
  return (
    policy !== undefined &&
    (policy.require_expiry === true || policy.max_lifetime_days != null)
  )
}

export function dayCount(days: number): string {
  return `${days} ${days === 1 ? 'day' : 'days'}`
}
