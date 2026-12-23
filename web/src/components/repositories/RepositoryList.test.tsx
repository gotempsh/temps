// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render } from '@testing-library/react'
import { listConnectionsQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { PresetContext } from '@/contexts/PresetContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { RepositoryList } from './RepositoryList'

installBrowserWindow()
afterEach(cleanup)

test('compact authenticated lists show cached presets without live scans', async () => {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(listConnectionsQueryKey(), {
    connections: [{ id: 7, has_authenticated_credentials: true }],
  })
  const api = mockApi({
    'GET /git-connections/7/repositories': () =>
      jsonResponse({
        repositories: [
          {
            id: 12,
            owner: 'example',
            name: 'docs',
            full_name: 'example/docs',
            preset: [{ preset: 'static', presetLabel: 'Static site' }],
          },
          { id: 13, owner: 'example', name: 'api', full_name: 'example/api' },
        ],
        total_count: 2,
      }),
  })
  const view = render(
    <QueryClientProvider client={client}>
      <PresetContext.Provider
        value={{
          presets: [],
          isLoading: false,
          error: null,
          getPresetBySlug: () => undefined,
        }}
      >
        <RepositoryList connectionId={7} compactMode showHeader={false} />
      </PresetContext.Provider>
    </QueryClientProvider>
  )

  await view.findByTitle('Static site')
  expect(view.getByLabelText('Detected presets for example/api')).toBeTruthy()
  expect(api.calls.filter(({ path }) => path.endsWith('/preset/live'))).toEqual(
    []
  )
  api.restore()
})
