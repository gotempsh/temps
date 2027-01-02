// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import * as projectPages from './project-pages'

const { ALL_PAGES, projectPageFor, ...pages } = projectPages
const source = readFileSync(join(import.meta.dir, 'ProjectDetail.tsx'), 'utf8')

/** `<Route path="x" element={<Page` pairs written in the service page. */
const routes = [
  ...source.matchAll(/<Route\s+path="([^"*:][^"]*)"\s+element=\{\s*<(\w+)/g),
].filter(([, , element]) => element in pages)

test('every page of a service is downloaded in the background', () => {
  for (const [name, page] of Object.entries(pages)) {
    expect([name, ALL_PAGES.includes(page)]).toEqual([name, true])
  }
})

test('each route starts the download of the page it shows', () => {
  expect(routes.length).toBeGreaterThan(50)
  for (const [, path, element] of routes) {
    const url = `/projects/storefront/${path.replace('/*', '/7').replace(/:\w+/g, '7')}`
    // A telemetry page both kinds of service have, and the hosted one differs.
    if (path === 'settings/telemetry') continue
    expect([
      path,
      projectPageFor(url) === pages[element as keyof typeof pages],
    ]).toEqual([path, true])
  }
})

test('addresses that are not a service page start nothing', () => {
  for (const url of [
    '/',
    '/projects',
    '/domains',
    '/p/shop',
    '/login',
    '/projects/new',
    '/projects/import/7',
    '/projects/import-wizard',
  ]) {
    expect(projectPageFor(url)).toBeUndefined()
  }
})
