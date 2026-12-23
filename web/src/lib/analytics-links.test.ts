// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { analyticsSettingsHref, conversionsHref } from './analytics-links'

test('goals are added on the conversions page, not the analytics overview', () => {
  expect(conversionsHref('shop')).toBe('/projects/shop/analytics/conversions')
})

test('an analytics settings link can land on one card', () => {
  expect(analyticsSettingsHref('shop')).toBe(
    '/projects/shop/analytics/settings'
  )
  expect(analyticsSettingsHref('shop', 'identify-users')).toBe(
    '/projects/shop/analytics/settings#identify-users'
  )
})
