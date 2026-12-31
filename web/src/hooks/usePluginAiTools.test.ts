// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  onlineManager,
  QueryClient,
  QueryObserver,
} from '@tanstack/react-query'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { pluginAiToolsOptions } from './usePluginAiTools'

afterEach(restoreAllMockApis)

const queries = () =>
  new QueryClient({ defaultOptions: { queries: { retry: false } } })

const TOOLS = {
  actor_id: '00000000-0000-4000-8000-000000000001',
  installation_revision: 'binary-one',
  enabled: true,
  tools: [{ name: 'plugin.reports.list', access: 'read', description: 'List' }],
}

test('reads the tools of the plugin named', async () => {
  const api = mockApi({
    'GET /x/plugins/reports/ai-tools': () => jsonResponse(TOOLS),
  })
  expect(
    await queries().fetchQuery(pluginAiToolsOptions('reports'))
  ).toMatchObject({ enabled: true, tools: [{ access: 'read' }] })
  expect(api.calls).toEqual([
    { method: 'GET', path: '/x/plugins/reports/ai-tools' },
  ])
})

test('the read is sent when the browser reports no connection', async () => {
  const api = mockApi({
    'GET /x/plugins/reports/ai-tools': () => jsonResponse(TOOLS),
  })
  onlineManager.setOnline(false)
  try {
    const client = queries()
    const read = client.fetchQuery(pluginAiToolsOptions('reports'))
    // Held back, it would never be sent and never end.
    const held = new Promise((resolve) => setTimeout(resolve, 200, 'held'))
    expect(await Promise.race([read, held])).toMatchObject({ enabled: true })
    expect(api.calls).toHaveLength(1)
  } finally {
    onlineManager.setOnline(true)
  }
})

test('the tools are read again when the connection returns', async () => {
  const api = mockApi({
    'GET /x/plugins/reports/ai-tools': () => jsonResponse(TOOLS),
  })
  // Mounted as the console's is, which is what tells it of the connection.
  const client = queries()
  client.mount()
  const watching = new QueryObserver(client, pluginAiToolsOptions('reports'))
  const leave = watching.subscribe(() => {})
  try {
    await new Promise((resolve) => setTimeout(resolve, 20))
    expect(api.calls).toHaveLength(1)
    onlineManager.setOnline(false)
    onlineManager.setOnline(true)
    await new Promise((resolve) => setTimeout(resolve, 20))
    expect(api.calls).toHaveLength(2)
  } finally {
    onlineManager.setOnline(true)
    leave()
    client.unmount()
  }
})

test('a read that gets no answer in time fails, and the request is left', async () => {
  const seen = { asked: 0, left: 0 }
  mockApi({
    // A server that never answers, as `fetch` reports one: until it is left.
    'GET /x/plugins/reports/ai-tools': (request) =>
      new Promise<Response>((_, reject) => {
        seen.asked++
        const leave = () => {
          seen.left++
          reject(new DOMException('Timed out', 'TimeoutError'))
        }
        if (request.signal.aborted) leave()
        else request.signal.addEventListener('abort', leave)
      }),
  })
  await expect(
    queries().fetchQuery(pluginAiToolsOptions('reports', 20))
  ).rejects.toBeDefined()
  expect(seen).toEqual({ asked: 1, left: 1 })
})
