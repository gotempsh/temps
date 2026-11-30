// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { fillsContentBox } from './content-box'

test('the assistant and a plugin page fill the content box', () => {
  expect(fillsContentBox('/chat')).toBe(true)
  expect(fillsContentBox('/plugins/reports')).toBe(true)
  expect(fillsContentBox('/plugins/reports/app/21')).toBe(true)
})

test('every other page keeps the padding of the content box', () => {
  expect(fillsContentBox('/projects')).toBe(false)
  // The list of plugins is a settings page, not a plugin's own page.
  expect(fillsContentBox('/settings/plugins')).toBe(false)
  expect(fillsContentBox('/chat/history')).toBe(false)
})
