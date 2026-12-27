// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render } from '@testing-library/react'
import type { ReactNode } from 'react'
import { MemoryRouter } from 'react-router'
import { listUploadedImageNamesQueryKey } from '@/api/client/@tanstack/react-query.gen'
import type { ServerImageNamesResponse } from '@/api/client/types.gen'
import { UploadedImageNamesCard } from '@/components/monitoring/UploadedImageNamesCard'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { UploadedImageNamesBanner } from './UploadedImageNamesBanner'

afterEach(() => {
  cleanup()
  localStorage.clear()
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

function show(
  content: ReactNode,
  servers: ServerImageNamesResponse[],
  role = 'admin'
) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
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
