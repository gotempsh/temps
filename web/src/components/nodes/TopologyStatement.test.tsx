// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { TopologyStatement } from './TopologyStatement'

installBrowserWindow()
afterEach(cleanup)

const DOCS_URL = 'https://temps.sh/docs/multi-node#trust-boundaries'

const singleHost = {
  layout: 'single_host',
  summary:
    'Applications and builds are placed on the same machine as the console, the database credentials and the installation key.',
  control_plane_workloads: 'placed_here',
  profile: 'full',
  control_plane: {
    roles: [
      'console_api',
      'public_ingest',
      'key_material',
      'public_proxy',
      'workloads',
      'builds',
    ],
    key_material: 'data_directory',
    database_address: 'local_address',
    public_proxy: 'in_process',
  },
  proxies: [],
  workers: {
    total: 0,
    active: 0,
    applications: 0,
    builders: 0,
    accepting_applications: 0,
    accepting_dedicated: 0,
    accepting_builds: 0,
    edges: 0,
    public_ingress: 0,
  },
  docs_url: DOCS_URL,
}

function renderStatement(respond: () => Response, refreshMs?: number) {
  const api = mockApi({ 'GET /platform/topology': respond })
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <TopologyStatement refreshMs={refreshMs} />
    </QueryClientProvider>
  )
  const reads = () =>
    api.calls.filter((call) => call.path === '/platform/topology').length
  return Object.assign(view, { reads })
}

test('a single host is stated in one line that links to the hardened layout', async () => {
  const view = renderStatement(() => jsonResponse(singleHost))
  expect(await view.findByText(singleHost.summary)).toBeTruthy()

  const link = view.getByRole('link', { name: 'Hardened layout' })
  expect(link.getAttribute('href')).toBe(DOCS_URL)
  expect(link.getAttribute('rel')).toBe('noopener noreferrer')
  // A statement, not a warning: nothing here is an alert.
  expect(view.queryByRole('alert')).toBeNull()
})

test('a control plane that takes no new workloads links to what that protects, with the caveat of the server', async () => {
  const summary =
    'New applications and builds are not placed on the control plane, which holds the database credentials and the installation key: 2 worker nodes can take them. Containers already running there are not checked.'
  const view = renderStatement(() =>
    jsonResponse({
      ...singleHost,
      layout: 'workers_only',
      summary,
      control_plane_workloads: 'not_placed_existing_unchecked',
      profile: 'control-plane',
      workers: {
        ...singleHost.workers,
        total: 2,
        active: 2,
        applications: 2,
        accepting_applications: 2,
      },
    })
  )
  expect(await view.findByText(summary)).toBeTruthy()
  expect(
    view.getByRole('link', { name: 'What this protects' }).getAttribute('href')
  ).toBe(DOCS_URL)
  expect(view.queryByRole('link', { name: 'Hardened layout' })).toBeNull()
})

test('a refused read says so and states nothing about the layout', async () => {
  const view = renderStatement(() =>
    jsonResponse({ status: 403, title: 'Forbidden', detail: 'Forbidden' }, 403)
  )
  expect(
    await view.findByText(
      'You do not have permission to read where each role runs.'
    )
  ).toBeTruthy()
  expect(view.queryByRole('link')).toBeNull()
})

test('a failed read shows the reason the server gave', async () => {
  const view = renderStatement(() =>
    jsonResponse(
      {
        status: 500,
        title: 'Topology Status Unavailable',
        detail:
          'Could not list the nodes for the topology status: connection reset',
      },
      500
    )
  )
  expect(
    await view.findByText(
      'Could not list the nodes for the topology status: connection reset'
    )
  ).toBeTruthy()
  expect(view.queryByRole('link')).toBeNull()
})

test('a worker whose heartbeat becomes recent is counted without a refresh or a roster change', async () => {
  const waiting =
    'New applications and builds are not placed on the control plane, which holds the database credentials and the installation key: no joined worker node can take them right now. Containers already running there are not checked.'
  const ready =
    'New applications and builds are not placed on the control plane, which holds the database credentials and the installation key: 1 worker node can take them. Containers already running there are not checked.'
  const workersOnly = {
    ...singleHost,
    layout: 'workers_only',
    control_plane_workloads: 'not_placed_existing_unchecked',
    profile: 'control-plane',
  }
  // The worker's row is the same in both answers but for its heartbeat:
  // after a console restart it is too old, then the worker reports again.
  let heartbeatIsRecent = false
  const view = renderStatement(
    () =>
      jsonResponse({
        ...workersOnly,
        summary: heartbeatIsRecent ? ready : waiting,
        workers: {
          ...singleHost.workers,
          total: 1,
          active: 1,
          applications: 1,
          accepting_applications: heartbeatIsRecent ? 1 : 0,
        },
      }),
    20
  )
  expect(await view.findByText(waiting)).toBeTruthy()

  heartbeatIsRecent = true

  expect(await view.findByText(ready)).toBeTruthy()
  expect(view.queryByText(waiting)).toBeNull()
})

test('a refused read is not asked again on the interval', async () => {
  const view = renderStatement(
    () =>
      jsonResponse(
        { status: 403, title: 'Forbidden', detail: 'Forbidden' },
        403
      ),
    20
  )
  expect(
    await view.findByText(
      'You do not have permission to read where each role runs.'
    )
  ).toBeTruthy()
  const reads = view.reads()

  await new Promise((resolve) => setTimeout(resolve, 150))

  expect(view.reads()).toBe(reads)
})

test('a failed read that is not a refusal is asked again and recovers', async () => {
  let failing = true
  const view = renderStatement(
    () =>
      failing
        ? jsonResponse(
            {
              status: 500,
              title: 'Topology Status Unavailable',
              detail: 'Could not list the nodes for the topology status',
            },
            500
          )
        : jsonResponse(singleHost),
    20
  )
  expect(
    await view.findByText('Could not list the nodes for the topology status')
  ).toBeTruthy()

  failing = false

  await waitFor(() => expect(view.queryByText(singleHost.summary)).toBeTruthy())
})
