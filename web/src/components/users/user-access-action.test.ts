// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  userAccessActionCopy,
  userAccessActionDone,
} from './user-access-action'

/** The title the confirmation dialog builds from the copy. */
function title(copy: { verb: string; resourceType: string }, name: string) {
  return `${copy.verb} ${copy.resourceType} ${name}?`
}

test('resetting single sign-on says it unlinks and signs out', () => {
  const copy = userAccessActionCopy('reset_sso_link')
  expect(title(copy, 'Pat')).toBe('Reset single sign-on for Pat?')
  expect(copy.consequences).toContain('signs out all of their sessions')
})

test('signing out everywhere says what it keeps', () => {
  const copy = userAccessActionCopy('revoke_sessions')
  expect(title(copy, 'Pat')).toBe('Sign out every session of Pat?')
  expect(copy.consequences).toContain('API keys are kept')
})

test('the result counts the sessions it ended', () => {
  expect(userAccessActionDone('revoke_sessions', 'Pat', 1)).toBe(
    'Pat signed out of 1 session'
  )
  expect(
    userAccessActionDone('reset_sso_link', 'Pat', 3, 'Company directory')
  ).toBe('Company directory link reset for Pat; 3 sessions signed out')
})
