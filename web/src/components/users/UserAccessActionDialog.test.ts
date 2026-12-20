// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  userAccessActionCopy,
  userAccessActionDone,
} from './UserAccessActionDialog'

test('resetting single sign-on says it unlinks and signs out', () => {
  const copy = userAccessActionCopy('reset_sso_link', 'Pat')
  expect(copy.title).toBe('Reset single sign-on for Pat?')
  expect(copy.description).toContain('signs out all of their sessions')
  expect(copy.confirm).toBe('Reset link')
})

test('signing out everywhere says what it keeps', () => {
  const copy = userAccessActionCopy('revoke_sessions', 'Pat')
  expect(copy.title).toBe('Sign out Pat everywhere?')
  expect(copy.description).toContain('API keys are kept')
  expect(copy.confirm).toBe('Sign out')
})

test('the result counts the sessions it ended', () => {
  expect(userAccessActionDone('revoke_sessions', 'Pat', 1)).toBe(
    'Pat signed out of 1 session'
  )
  expect(userAccessActionDone('reset_sso_link', 'Pat', 3)).toBe(
    'Single sign-on reset for Pat; 3 sessions signed out'
  )
})
