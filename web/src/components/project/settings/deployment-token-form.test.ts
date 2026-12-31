// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  unusedTokenNote,
  validateDeploymentTokenInput,
} from './deployment-token-form'

const inDays = (days: number) =>
  new Date(Date.now() + days * 24 * 60 * 60 * 1000).toISOString()
const limits = {
  max_lifetime_days: 30,
  require_expiry: false,
  unused_warning_days: 90,
}
const validate = (expiresAt: string, limit?: typeof limits) =>
  validateDeploymentTokenInput('ci', expiresAt, ['*'], limit)

test('without a limit a token may never expire', () => {
  expect(validate('')).toBeNull()
  expect(validate(inDays(400))).toBeNull()
})

test('a longest lifetime requires an expiry within it', () => {
  expect(validate('', limits)).toBe('Expiration is required.')
  expect(validate(inDays(29), limits)).toBeNull()
  expect(validate(inDays(32), limits)).toBe(
    'Expiration must be within 30 days.'
  )
})

test('only a token the server marks unused gets the note', () => {
  expect(unusedTokenNote({ unused: false }, 90)).toBeNull()
  expect(unusedTokenNote({}, 90)).toBeNull()
  expect(unusedTokenNote({ unused: true }, 90)).toBe('Not used for 90 days')
  // The limits could not be read: the server still marked the token.
  expect(unusedTokenNote({ unused: true })).toBe('Not used for a long time')
})
