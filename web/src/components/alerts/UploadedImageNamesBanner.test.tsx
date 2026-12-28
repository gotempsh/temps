// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render } from '@testing-library/react'
import type { ReactNode } from 'react'
import { MemoryRouter } from 'react-router'
import { listUploadedImageNamesQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { client as apiClient } from '@/api/client/client.gen'
import type {
  DockerDiskUsage,
  DockerDiskUsageCategory,
  ServerImageNamesResponse,
} from '@/api/client/types.gen'
import { ServerMonitoring } from '@/components/monitoring/ServerMonitoring'
import { UploadedImageNamesCard } from '@/components/monitoring/UploadedImageNamesCard'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { UploadedImageNamesBanner } from './UploadedImageNamesBanner'

installBrowserWindow()
const realFetch = globalThis.fetch
const realBaseUrl = apiClient.getConfig().baseUrl
afterEach(() => {
  cleanup()
  localStorage.clear()
  globalThis.fetch = realFetch
  apiClient.setConfig({ baseUrl: realBaseUrl })
})

const done: ServerImageNamesResponse = {
  node_id: 0,
  completed_at: '2026-12-27T12:00:00Z',
  removed_count: 3,
  removed: [
    { name: 'web:1', image_id: 'sha256:aa' },
    { name: 'web:2', image_id: 'sha256:bb' },
  ],
  kept_count: 1,
  kept: [
    {
      name: 'tool:1',
      image_id: 'sha256:aa',
      reason: 'container',
      container: 'helper',
    },
  ],
}

const away: ServerImageNamesResponse = {
  node_id: 3,
  node_name: 'worker-3',
  last_error: 'the server is offline',
  removed_count: 0,
  removed: [],
  kept_count: 0,
  kept: [],
}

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

function show(
  content: ReactNode,
  servers: ServerImageNamesResponse[],
  role = 'admin',
  client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
) {
  client.setQueryData(listUploadedImageNamesQueryKey(), { servers })
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <AuthContext.Provider
          value={{
            user: {
              id: 1,
              name: 'Operator',
              username: 'operator',
              avatar_url: '',
              mfa_enabled: false,
              role,
            },
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          {content}
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('tells an administrator how many names went and links the list', () => {
  const view = show(<UploadedImageNamesBanner />, [done, away])
  const text = view.getByRole('status').textContent
  expect(text).toContain('Temps removed 3 names from uploaded images')
  expect(text).toContain('kept 1 that may be in use')
  expect(
    view.getByRole('link', { name: 'Show names' }).getAttribute('href')
  ).toBe('/monitoring/server#uploaded-image-names')
})

test('is not shown to members, nor when no name was removed', () => {
  expect(
    show(<UploadedImageNamesBanner />, [done], 'user').queryByRole('status')
  ).toBeNull()
  cleanup()
  expect(
    show(<UploadedImageNamesBanner />, [
      away,
      { ...done, removed_count: 0, removed: [] },
    ]).queryByRole('status')
  ).toBeNull()
})

test('stays dismissed until more names are removed', () => {
  let view = show(<UploadedImageNamesBanner />, [done])
  fireEvent.click(
    view.getByRole('button', { name: 'Dismiss uploaded image notice' })
  )
  expect(view.queryByRole('status')).toBeNull()
  view.unmount()
  view = show(<UploadedImageNamesBanner />, [done])
  expect(view.queryByRole('status')).toBeNull()
  view.unmount()
  view = show(<UploadedImageNamesBanner />, [
    done,
    { ...away, removed_count: 1 },
  ])
  expect(view.getByRole('status').textContent).toContain('4 names')
})

test('a console left open asks again for names removed since', async () => {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  const view = show(<UploadedImageNamesBanner />, [], 'admin', client)
  expect(view.queryByRole('status')).toBeNull()
  const intervals = client
    .getQueryCache()
    .findAll({ queryKey: listUploadedImageNamesQueryKey() })
    .flatMap((query) => query.observers)
    .map((observer) => observer.options.refetchInterval)
  expect(intervals).toEqual([300_000])

  client.setQueryData(listUploadedImageNamesQueryKey(), { servers: [done] })
  const notice = await view.findByRole('status')
  expect(notice.textContent).toContain('3 names')
  view.unmount()
  client.clear()
})

test('the server page lists every server with names or a failed look', () => {
  const view = show(<UploadedImageNamesCard />, [
    done,
    away,
    {
      ...done,
      node_id: 4,
      node_name: 'worker-4',
      removed_count: 0,
      removed: [],
      kept_count: 0,
      kept: [],
    },
  ])
  const control = view.getByRole('region', { name: 'Control plane' })
  expect(control.textContent).toContain('web:1 sha256:aa')
  expect(control.textContent).toContain('1 name more in the server log.')
  expect(control.textContent).toContain(
    'tool:1: the container helper was created from it'
  )
  expect(view.getByRole('region', { name: 'worker-3' }).textContent).toContain(
    'Not finished, tried again later: the server is offline'
  )
  expect(view.queryByRole('region', { name: 'worker-4' })).toBeNull()
})

test('the server page says nothing when there is nothing to tell', () => {
  const view = show(<UploadedImageNamesCard />, [])
  expect(view.container.textContent).toBe('')
  cleanup()
  expect(
    show(<UploadedImageNamesCard />, [done], 'user').container.textContent
  ).toBe('')
})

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
  const view = show(<ServerMonitoring />, [done])
  await view.findByText('Metric collection is not set up')
  expect(
    view.getByRole('region', { name: 'Control plane' }).textContent
  ).toContain('web:1 sha256:aa')
})
