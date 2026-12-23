// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { CredentialPolicy } from '@/api/client'
import { extractProblemDetails } from '@/utils/errorHandling'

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

/** The limits a server has before an administrator sets any. */
export const DEFAULT_CREDENTIAL_POLICY: CredentialPolicy = {
  max_lifetime_days: null,
  require_expiry: false,
  unused_warning_days: 90,
}

const UNREADABLE_POLICY = 'https://temps.sh/probs/credential-policy-unreadable'

/**
 * Whether a read failed because the stored limits do not parse. Only then is
 * there nothing to lose by saving new ones without having read the old: any
 * other failure may hide limits that are in force.
 */
export function policyUnreadable(error: unknown): boolean {
  return extractProblemDetails(error)?.type === UNREADABLE_POLICY
}

const CHANGED_POLICY = 'https://temps.sh/probs/credential-policy-changed'

/**
 * Whether a save was refused because someone stored other limits after the
 * ones it was made from were read. Nothing was written.
 */
export function policyChanged(error: unknown): boolean {
  return extractProblemDetails(error)?.type === CHANGED_POLICY
}

/** Whether two sets of limits say the same. */
export function samePolicy(a: CredentialPolicy, b: CredentialPolicy): boolean {
  return (
    (a.max_lifetime_days ?? null) === (b.max_lifetime_days ?? null) &&
    a.require_expiry === b.require_expiry &&
    (a.unused_warning_days ?? null) === (b.unused_warning_days ?? null)
  )
}

/** The limits in one line, to name them in a message. */
export function policySummary(policy: CredentialPolicy): string {
  const lifetime =
    policy.max_lifetime_days == null
      ? 'no longest lifetime'
      : `longest lifetime ${dayCount(policy.max_lifetime_days)}`
  const unused =
    policy.unused_warning_days == null
      ? 'no warning for unused keys'
      : `a warning after ${dayCount(policy.unused_warning_days)} unused`
  return `${lifetime}, ${expiryRequired(policy) ? 'an expiry required' : 'no expiry required'}, ${unused}`
}
