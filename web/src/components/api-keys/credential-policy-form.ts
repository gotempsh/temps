// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { z } from 'zod'
import type {
  CredentialPolicy,
  UpdateCredentialPolicyRequest,
} from '@/api/client'
import { POLICY_MAX_DAYS } from '@/lib/credential-policy'

const daysOrBlank = z
  .string()
  .trim()
  .refine(
    (value) =>
      value === '' ||
      (/^\d+$/.test(value) &&
        Number(value) >= 1 &&
        Number(value) <= POLICY_MAX_DAYS),
    `Enter 1 to ${POLICY_MAX_DAYS} days, or leave it blank`
  )

export const credentialPolicySchema = z.object({
  maxLifetimeDays: daysOrBlank,
  requireExpiry: z.boolean(),
  unusedWarningDays: daysOrBlank,
})

export type CredentialPolicyFormValues = z.infer<typeof credentialPolicySchema>

const days = (value: number | null | undefined) =>
  value == null ? '' : String(value)

export function policyFormValues(
  policy: CredentialPolicy
): CredentialPolicyFormValues {
  return {
    maxLifetimeDays: days(policy.max_lifetime_days),
    requireExpiry: policy.require_expiry === true,
    unusedWarningDays: days(policy.unused_warning_days),
  }
}

/**
 * What to save. `replaces` is the limits the form was showing: the server
 * refuses the save when someone stored others in between, instead of putting
 * these back over theirs. Left out, the save replaces whatever is stored,
 * which is how limits that cannot be read are repaired.
 */
export function policyRequest(
  values: CredentialPolicyFormValues,
  replaces?: CredentialPolicy
): UpdateCredentialPolicyRequest {
  const parse = (value: string) =>
    value.trim() === '' ? null : Number(value.trim())
  return {
    max_lifetime_days: parse(values.maxLifetimeDays),
    require_expiry: values.requireExpiry,
    unused_warning_days: parse(values.unusedWarningDays),
    ...(replaces ? { replaces } : {}),
  }
}
