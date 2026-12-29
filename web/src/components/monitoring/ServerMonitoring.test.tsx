// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup } from '@testing-library/react'
import { client as apiClient } from '@/api/client/client.gen'
import type {
  DockerDiskUsage,
  DockerDiskUsageCategory,
} from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { done, showWithImageNames } from '@/test/uploaded-image-names'
import { ServerMonitoring } from './ServerMonitoring'

installBrowserWindow()
const realFetch = globalThis.fetch
const realBaseUrl = apiClient.getConfig().baseUrl
afterEach(() => {
  cleanup()
  globalThis.fetch = realFetch
  apiClient.setConfig({ baseUrl: realBaseUrl })
})

const nothing: DockerDiskUsageCategory = {
  active_count: 0,
  reclaimable_bytes: 0,
  size_bytes: 0,
  total_count: 0,
}

const diskUsage: DockerDiskUsage = {
  build_cache: nothing,
  collected_at: '2026-12-27T12:00:00Z',
  containers: nothing,
  images: nothing,
  total_bytes: 0,
  volumes: nothing,
}

test('the server page lists the names also without a metrics store', async () => {
  apiClient.setConfig({ baseUrl: 'http://localhost/api' })
  globalThis.fetch = (async (input: Request | string | URL) => {
    const { pathname } = new URL(
      input instanceof Request ? input.url : String(input)
    )
    const answer = (status: number, body: unknown) =>
      new Response(JSON.stringify(body), {
        status,
        headers: { 'content-type': 'application/json' },
      })
    if (pathname.includes('/metrics')) {
      return answer(503, { title: 'Metrics unavailable' })
    }
    return answer(200, pathname.endsWith('/docker-disk-usage') ? diskUsage : [])
  }) as typeof fetch
  const view = showWithImageNames(<ServerMonitoring />, [done])
  await view.findByText('Metric collection is not set up')
  expect(
    view.getByRole('region', { name: 'Control plane' }).textContent
  ).toContain('web:1 sha256:aa')
})
