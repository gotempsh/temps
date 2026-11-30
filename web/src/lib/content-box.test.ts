// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { matchRoutes } from 'react-router'
import { fillsContentBox, PLUGIN_PAGE_ROUTE } from './content-box'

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

// The router matches a plugin's page in any letter case and does not take
// `/plugins/` alone for one. The layout has to agree, or a plugin opens in
// the padded box and the "not found" page in the clipped one.
test('a plugin page is recognised exactly where the router opens one', () => {
  const routes = [{ path: PLUGIN_PAGE_ROUTE, id: 'plugin' }, { path: '*' }]
  const opensPlugin = (pathname: string) =>
    (matchRoutes(routes, pathname) ?? []).some(
      (match) => match.route.id === 'plugin'
    )
  for (const pathname of [
    '/plugins/reports',
    '/Plugins/reports',
    '/PLUGINS/Reports/app/21',
    // The router decodes an address before it matches it.
    '/pl%75gins/reports',
    '/%70lugins/reports/app/21',
    '/plugins/%72eports',
    '/plugins/%2F',
    '/plugins/%zz',
    '/plugins/',
    '/plugins',
    '/pluginsx/reports',
    '/settings/plugins',
  ])
    expect([pathname, fillsContentBox(pathname)]).toEqual([
      pathname,
      opensPlugin(pathname),
    ])
  expect(fillsContentBox('/Plugins/reports')).toBe(true)
  expect(fillsContentBox('/pl%75gins/reports')).toBe(true)
  expect(fillsContentBox('/plugins/')).toBe(false)
})
