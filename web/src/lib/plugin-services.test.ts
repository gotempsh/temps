// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import type { ServicePluginResponse } from '@/api/client/types.gen'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { everyPluginService, pluginServiceNamed } from './plugin-services'

afterEach(restoreAllMockApis)

const plugin = (name: string) =>
  ({ name, project_id: 1, environment_id: 1 }) as ServicePluginResponse

/** A Temps with `names` as its plugins, answering a page per request. */
function temps(names: string[], total = names.length) {
  const queries: string[] = []
  mockApi({
    'GET /x/plugins/services': (request) => {
      const query = new URL(request.url).searchParams
      queries.push(query.toString())
      const named = query.get('name')
      const matching = named ? names.filter((name) => name === named) : names
      const page = Number(query.get('page') ?? 1)
      const size = Number(query.get('page_size') ?? 20)
      return jsonResponse({
        configured: true,
        plugins: matching.slice((page - 1) * size, page * size).map(plugin),
        total: named ? matching.length : total,
        page,
        page_size: size,
        retired: [{ name: 'legacy', reason: 'Installed as an executable' }],
      })
    },
  })
  return queries
}

test('every plugin is read, a page of a hundred at a time', async () => {
  const names = Array.from({ length: 230 }, (_, index) => `plugin-${index}`)
  const queries = temps(names)
  const all = await everyPluginService()
  expect(queries).toEqual([
    'page=1&page_size=100',
    'page=2&page_size=100',
    'page=3&page_size=100',
  ])
  expect(all.plugins.map(({ name }) => name)).toEqual(names)
  expect(all.total).toBe(230)
  // What the first page says about the server is kept.
  expect(all.configured).toBe(true)
  expect(all.retired).toHaveLength(1)
})

test('a list longer than fifty pages is read to its end', async () => {
  const names = Array.from({ length: 5_001 }, (_, index) => `plugin-${index}`)
  const queries = temps(names)
  const all = await everyPluginService()
  expect(queries).toHaveLength(51)
  expect(all.plugins).toHaveLength(5_001)
  expect(all.plugins[5_000]?.name).toBe('plugin-5000')
  expect(all.total).toBe(5_001)
})

test('a list that fits one page is one request', async () => {
  const queries = temps(['reports', 'audit'])
  const all = await everyPluginService()
  expect(queries).toEqual(['page=1&page_size=100'])
  expect(all.plugins).toHaveLength(2)
})

test('reading stops at a page with nothing on it, whatever the total says', async () => {
  // Plugins were removed while the list was read: the total of the first
  // page is never reached.
  const names = Array.from({ length: 100 }, (_, index) => `plugin-${index}`)
  const queries = temps(names, 5_000)
  const all = await everyPluginService()
  expect(queries).toHaveLength(2)
  expect(all.plugins).toHaveLength(100)
  expect(all.total).toBe(100)
})

test('one plugin is asked for by name, wherever it sorts', async () => {
  const names = Array.from({ length: 230 }, (_, index) => `plugin-${index}`)
  const queries = temps(names)
  const found = await pluginServiceNamed('plugin-229')
  expect(queries).toEqual(['name=plugin-229'])
  expect(found.plugins.map(({ name }) => name)).toEqual(['plugin-229'])
})
