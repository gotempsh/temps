// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  credentialPolicySchema,
  policyFormValues,
  policyRequest,
} from './credential-policy-form'

test('a policy survives the form unchanged', () => {
  for (const policy of [
    { max_lifetime_days: null, require_expiry: false, unused_warning_days: 90 },
    { max_lifetime_days: 30, require_expiry: true, unused_warning_days: null },
  ]) {
    expect(policyRequest(policyFormValues(policy))).toEqual(policy)
  }
})

test('blank means no limit, never zero', () => {
  expect(
    policyRequest({
      maxLifetimeDays: ' ',
      requireExpiry: false,
      unusedWarningDays: '',
    })
  ).toEqual({
    max_lifetime_days: null,
    require_expiry: false,
    unused_warning_days: null,
  })
})

test('refuses what the server refuses', () => {
  const parse = (maxLifetimeDays: string) =>
    credentialPolicySchema.safeParse({
      maxLifetimeDays,
      requireExpiry: false,
      unusedWarningDays: '',
    }).success
  for (const ok of ['', '1', '3650']) expect(parse(ok)).toBe(true)
  for (const bad of ['0', '3651', '-1', '1.5', 'ten']) {
    expect(parse(bad)).toBe(false)
  }
})
