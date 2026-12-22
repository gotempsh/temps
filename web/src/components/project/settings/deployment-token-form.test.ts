// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { validateDeploymentTokenInput } from './deployment-token-form'

const inDays = (days: number) =>
  new Date(Date.now() + days * 24 * 60 * 60 * 1000).toISOString()
const policy = {
  max_lifetime_days: 30,
  require_expiry: false,
  unused_warning_days: 90,
}
const validate = (expiresAt: string, limit?: typeof policy) =>
  validateDeploymentTokenInput('ci', expiresAt, ['*'], limit)

test('without a policy a token may never expire', () => {
  expect(validate('')).toBeNull()
  expect(validate(inDays(400))).toBeNull()
})

test('a policy requires an expiry within its limit', () => {
  expect(validate('', policy)).toBe('Expiration is required.')
  expect(validate(inDays(29), policy)).toBeNull()
  expect(validate(inDays(32), policy)).toBe(
    'Expiration must be within 30 days.'
  )
})
