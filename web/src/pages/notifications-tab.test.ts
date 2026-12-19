// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { channelsTab } from './notifications-tab'

test('the security events tab opens from its link', () => {
  expect(channelsTab('security')).toBe('security')
  expect(channelsTab('routes')).toBe('routes')
})

test('an unknown or missing tab opens providers', () => {
  expect(channelsTab(null)).toBe('providers')
  expect(channelsTab('anything')).toBe('providers')
})
