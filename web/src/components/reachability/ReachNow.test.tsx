// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ReachNow } from './ReachNow'

installBrowserWindow()
afterEach(cleanup)

const address = {
  address: 'app.internal.example.com',
  audience: 'public',
  source: 'custom_domain',
  state: 'unknown',
  reason: 'Temps opened it from the server.',
  extent: 'network',
  internal: {
    state: 'reachable',
    extent: 'network',
    url: 'http://app.internal.example.com:8080/',
    reason: '',
  },
}

function show(addresses: unknown[], deployed = true) {
  const api = mockApi({
    'GET /projects/7/environments/3/reachability': () =>
      jsonResponse({ state: 'unknown', summary: '', deployed, addresses }),
  })
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <ReachNow projectId={7} environmentId={3} />
    </QueryClientProvider>
  )
  return { api, view }
}

test('an app on the network says so, links where it opened, and is said not to be public', async () => {
  const { view } = show([address])
  await view.findByText('Reachable on your network')
  expect(
    view
      .getByRole('link', { name: 'app.internal.example.com:8080' })
      .getAttribute('href')
  ).toBe('http://app.internal.example.com:8080/')
  expect(view.getByText('Not open from the internet')).toBeTruthy()
})

test('an address for listed tailnet users is not said to be open from the internet', async () => {
  const { view } = show([
    {
      ...address,
      audience: 'tailnet_users',
      network: 'Tailscale',
      state: 'reachable',
      internal: undefined,
    },
  ])
  await view.findByText('Reachable on your network')
  expect(view.getByText('Listed tailnet users only')).toBeTruthy()
  expect(view.queryByText('Open from the internet')).toBeNull()
})

test('a public app that broke says that, and where it still opens', async () => {
  const { view } = show([
    { ...address, lost_internet_at: '2026-12-01T10:00:00Z' },
  ])
  await view.findByText('Not reachable from the internet')
  expect(view.getByText('Reachable on your network')).toBeTruthy()
})

test('nothing is said of an environment with nothing deployed', async () => {
  const { api, view } = show([address], false)
  await waitFor(() =>
    expect(api.called('GET', '/projects/7/environments/3/reachability')).toBe(
      true
    )
  )
  await waitFor(() => expect(view.container.textContent).toBe(''))
})
