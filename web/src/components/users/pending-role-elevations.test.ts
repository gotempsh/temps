// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { elevationSummary } from './pending-role-elevations'

test('a request says what was asked for, through which provider, and what that sign-in gave', () => {
  expect(
    elevationSummary({
      user_id: 4,
      request_id: '6f1c0a52-7d3e-4b8f-9a61-2c5d8e0f4b17',
      user_name: 'Pat',
      user_email: 'pat@example.test',
      provider_id: 2,
      provider_name: 'Example SSO',
      requested_role: 'admin',
      granted_role: 'user',
      requested_at: '2026-01-15T10:30:00Z',
    })
  ).toBe('Asked for ADMIN through Example SSO; given USER at sign-in')
})
