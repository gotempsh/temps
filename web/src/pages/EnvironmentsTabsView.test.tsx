// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { toast } from 'sonner'
import { installBrowserWindow } from '@/test/dom'
import { getEnvironmentsOptions } from '@/api/client/@tanstack/react-query.gen'
import type { ProjectResponse } from '@/api/client'
import { client } from '@/api/client/client.gen'
import { EnvironmentsTabsView } from './EnvironmentsTabsView'

installBrowserWindow()
afterEach(cleanup)

test('a service with no environments gets an empty state, not a second page title', () => {
  const query = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  query.setQueryData(
    getEnvironmentsOptions({ path: { project_id: 17 } }).queryKey,
    []
  )
  const view = render(
    <QueryClientProvider client={query}>
      <MemoryRouter>
        <EnvironmentsTabsView
          project={{ id: 17, slug: 'synthetic' } as ProjectResponse}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )

  // The section tab already says "Environments".
  expect(view.queryByRole('heading', { name: 'Environments' })).toBeNull()
  expect(view.getByText('No environments')).toBeTruthy()
  expect(view.getByRole('button', { name: 'New environment' })).toBeTruthy()
})

test('an environment that waits for a second person is not announced as a failure', async () => {
  const query = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  const before = client.getConfig()
  let asked = 0
  client.setConfig({
    baseUrl: 'http://localhost/api',
    fetch: (async () => {
      asked += 1
      return new Response(
        JSON.stringify({
          title: 'Approval Required',
          error_code: 'APPROVAL_REQUIRED',
          approval_request_id: 12,
        }),
        {
          status: 403,
          headers: { 'content-type': 'application/problem+json' },
        }
      )
    }) as unknown as typeof fetch,
  })
  query.setQueryData(
    getEnvironmentsOptions({ path: { project_id: 17 } }).queryKey,
    []
  )
  const failure = spyOn(toast, 'error')
  try {
    const view = render(
      <QueryClientProvider client={query}>
        <MemoryRouter>
          <EnvironmentsTabsView
            project={{ id: 17, slug: 'synthetic' } as ProjectResponse}
          />
        </MemoryRouter>
      </QueryClientProvider>
    )
    fireEvent.click(view.getByRole('button', { name: 'New environment' }))
    fireEvent.change(await view.findByLabelText('Environment name'), {
      target: { value: 'Production' },
    })
    fireEvent.change(view.getByLabelText('Git branch'), {
      target: { value: 'feature' },
    })
    fireEvent.click(view.getByRole('button', { name: 'Create Environment' }))

    await waitFor(() => expect(asked).toBe(1))
    await waitFor(() =>
      expect(view.queryByLabelText('Environment name')).toBeNull()
    )
    expect(failure).not.toHaveBeenCalled()
  } finally {
    failure.mockRestore()
    client.setConfig(before)
  }
})
