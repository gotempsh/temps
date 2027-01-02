// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, cleanup, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ProjectDeployments } from './ProjectDeployments'

installBrowserWindow()
afterEach(cleanup)

const deployment = (id: number, status: string) => ({
  id,
  project_id: 7,
  environment_id: 3,
  status,
  is_current: status === 'completed',
  created_at: '2026-01-01T00:00:00Z',
  url: 'hello-1.example.test',
  environment: {
    id: 3,
    name: 'production',
    slug: 'production',
    domains: ['hello.example.test'],
    primary_url: 'https://hello.example.test',
    primary_extent: 'internet',
  },
})

function show(
  deployments: unknown[],
  respond: () => Response = () =>
    jsonResponse({ deployments, total: deployments.length }),
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
) {
  mockApi({
    'GET /projects/7/deployments': () => respond(),
    'GET /projects/7/environments': () => jsonResponse([]),
  })
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <ProjectDeployments
          project={
            {
              id: 7,
              slug: 'hello',
              name: 'hello',
              source_type: 'manual',
            } as unknown as ProjectResponse
          }
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('a project that was never live shows its first deployment above the list', async () => {
  const view = show([deployment(1, 'running')])
  await view.findByRole('heading', { name: 'Deploying your app' })
  expect(view.getByRole('list', { name: 'Deployments' })).toBeTruthy()
})

test('a later deployment is in the list only', async () => {
  const view = show([deployment(2, 'running'), deployment(1, 'completed')])
  await view.findByRole('list', { name: 'Deployments' })
  expect(view.queryByRole('heading', { name: 'Deploying your app' })).toBeNull()
})

/** A list that loaded, and then whatever `next` answers to a refresh. */
async function refreshAfterLoad(
  next: () => Response,
  loaded = [deployment(2, 'completed')]
) {
  let respond = () =>
    jsonResponse({ deployments: loaded, total: loaded.length })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const view = show(loaded, () => respond(), client)
  if (loaded.length > 0) await view.findByRole('list', { name: 'Deployments' })
  else await view.findByText('No deployments')
  const refresh = (answer: () => Response) => {
    respond = answer
    return act(() => client.refetchQueries())
  }
  await refresh(next)
  return { view, refresh, loaded }
}

test('a failed refresh keeps the list with a note, which goes when a refresh works', async () => {
  const { view, refresh, loaded } = await refreshAfterLoad(() => {
    throw new TypeError('Failed to fetch')
  })
  await view.findByText(/Latest deployments unavailable/)
  expect(view.getByRole('list', { name: 'Deployments' })).toBeTruthy()
  expect(view.queryByText('Failed to load deployments')).toBeNull()

  await refresh(() => jsonResponse({ deployments: loaded, total: 1 }))
  await waitFor(() =>
    expect(view.queryByText(/Latest deployments unavailable/)).toBeNull()
  )
})

test('a server error on refresh is a note too; a lost permission takes the list away', async () => {
  const { view, refresh } = await refreshAfterLoad(() =>
    jsonResponse({ title: 'Internal Server Error' }, 500)
  )
  await view.findByText(/Latest deployments unavailable/)
  await refresh(() => jsonResponse({ title: 'Forbidden' }, 403))
  await view.findByText('Failed to load deployments')
  expect(view.queryByRole('list', { name: 'Deployments' })).toBeNull()
  // An outage after the refusal does not give the list back.
  await refresh(() => jsonResponse({ title: 'Internal Server Error' }, 500))
  await act(() => Bun.sleep(20))
  expect(view.getByText('Failed to load deployments')).toBeTruthy()
})

test('a failed refresh of an empty list says so', async () => {
  const { view } = await refreshAfterLoad(() => {
    throw new TypeError('Failed to fetch')
  }, [])
  await view.findByText(/Latest deployments unavailable/)
  expect(view.getByText('No deployments')).toBeTruthy()
})

test('a list that never loaded shows the error, not an empty list', async () => {
  const view = show([], () => {
    throw new TypeError('Failed to fetch')
  })
  await view.findByText('Failed to load deployments')
  expect(view.queryByText(/Latest deployments unavailable/)).toBeNull()
})
