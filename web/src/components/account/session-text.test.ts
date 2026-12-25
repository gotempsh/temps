// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { sessionIssued, sessionOrigin } from './session-text'

const base = {
  id: 1,
  created_at: null,
  expires_at: '2026-01-22T10:30:00Z',
  last_seen_at: '2026-01-15T12:05:00Z',
  sso_provider_id: null,
  sso_provider_name: null,
  current: false,
}

test('a session says how it was opened', () => {
  expect(sessionOrigin(base)).toBe('Password sign-in')
  expect(
    sessionOrigin({
      ...base,
      sso_provider_id: 2,
      sso_provider_name: 'Example SSO',
    })
  ).toBe('Single sign-on (Example SSO)')
  // A provider removed since the sign-in has no name left to show.
  expect(sessionOrigin({ ...base, sso_provider_id: 2 })).toBe('Single sign-on')
})

test('a session from before sign-in times were kept says so', () => {
  expect(sessionIssued(base)).toBe(
    'Signed in before sign-in times were recorded'
  )
  expect(
    sessionIssued({ ...base, created_at: '2026-01-15T10:30:00Z' })
  ).toStartWith('Signed in ')
})
