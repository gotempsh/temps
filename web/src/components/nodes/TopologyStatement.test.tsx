// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render } from '@testing-library/react'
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
    'Applications and builds run on the same machine as the console, the database credentials and the installation key.',
  workloads_share_control_plane: true,
  profile: 'full',
  control_plane: {
    roles: [
      'console_api',
      'public_ingest',
      'key_material',
      'public_proxy',
      'database',
      'workloads',
      'builds',
    ],
    key_material: 'data_directory',
    database: 'local_address',
    public_proxy: 'in_process',
  },
  proxies: [],
  workers: {
    total: 0,
    active: 0,
    applications: 0,
    builders: 0,
    edges: 0,
    public_ingress: 0,
  },
  docs_url: DOCS_URL,
}

function renderStatement(respond: () => Response) {
  mockApi({ 'GET /platform/topology': respond })
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <TopologyStatement />
    </QueryClientProvider>
  )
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

test('separated workloads link to what the layout protects instead', async () => {
  const summary =
    'Applications and builds run on 2 worker nodes, never on the control plane, which holds the database credentials and the installation key.'
  const view = renderStatement(() =>
    jsonResponse({
      ...singleHost,
      layout: 'separate_workloads',
      summary,
      workloads_share_control_plane: false,
      profile: 'control-plane',
      workers: { ...singleHost.workers, total: 2, active: 2, applications: 2 },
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
