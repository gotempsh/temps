// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { elevationSummary } from './PendingRoleElevationsCard'

test('a request says what was asked for, through which provider, and what is held', () => {
  expect(
    elevationSummary({
      user_id: 4,
      user_name: 'Pat',
      user_email: 'pat@example.test',
      provider_id: 2,
      provider_name: 'Example SSO',
      requested_role: 'admin',
      granted_role: 'user',
      requested_at: '2026-01-15T10:30:00Z',
    })
  ).toBe('Asked for ADMIN through Example SSO; holds USER until confirmed')
})
