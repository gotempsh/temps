// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { DeploymentResponse, UserResponse } from '@/api/client'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { OpenApp } from './OpenApp'

installBrowserWindow()

const happyDom = (globalThis as { happyDOM?: { setURL(url: string): void } })
  .happyDOM
const browserAt = (url: string) => happyDom?.setURL(url)
const nativeFetch = globalThis.fetch
let asked: string[] = []
let answers = true

beforeEach(() => {
  asked = []
  answers = true
  // The app itself, asked by the browser rather than through the API.
  globalThis.fetch = (async (url: string) => {
    asked.push(String(url))
    if (!answers) throw new TypeError('Failed to fetch')
    return new Response('')
  }) as unknown as typeof fetch
})
afterEach(() => {
  cleanup()
  globalThis.fetch = nativeFetch
  browserAt('http://localhost/')
})

const LOCAL = 'http://hello-production.localho.st:8080'
const NETWORK = 'http://hello-production.192-168-1-20.sslip.io:8080'

const deployment = (primary_url: string, primary_extent: string) =>
  ({
    id: 9,
    project_id: 7,
    is_current: true,
    status: 'completed',
    url: 'hello-1.localho.st',
    environment: { id: 3, primary_url, primary_extent, domains: [primary_url] },
  }) as unknown as DeploymentResponse

const newClient = () =>
  new QueryClient({
    defaultOptions: { queries: { retry: false, retryDelay: 1 } },
  })

function show(
  current: DeploymentResponse,
  role: 'admin' | 'user' = 'admin',
  client: QueryClient = newClient()
) {
  const view = render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider
        value={{
          user: { id: 1, role } as unknown as UserResponse,
          isLoading: false,
          error: null,
          logout: async () => {},
          refetch: () => {},
        }}
      >
        <MemoryRouter>
          <OpenApp deployment={current} projectSlug="hello" />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
  return view
}

test('on the server itself the localho.st link is offered: it opens there', async () => {
  browserAt('http://localhost:8080/')
  mockApi({})
  const view = show(deployment(LOCAL, 'this_computer'))
  expect(
    view.getByRole('link', { name: /Open app/ }).getAttribute('href')
  ).toBe(LOCAL)
  await waitFor(() => expect(asked).toContain(LOCAL))
})

test('from another computer no dead link is offered, but one click names apps on the network', async () => {
  browserAt('http://192.168.1.20:8080/projects')
  let saved: Record<string, unknown> | undefined
  mockApi({
    'GET /settings': () =>
      jsonResponse({
        preview_domain: 'localho.st',
        external_url: null,
        revision: 'a',
        letsencrypt: { email: null, environment: 'production' },
        ...saved,
      }),
    'PUT /settings': async (request) => {
      saved = (await request.json()) as Record<string, unknown>
      return jsonResponse({ message: 'ok', revision: 'b' })
    },
  })
  const view = show(deployment(LOCAL, 'this_computer'))
  const button = await view.findByRole('button', {
    name: 'Use network address',
  })
  expect(view.queryByRole('link', { name: /Open app/ })).toBeNull()
  // This browser may still be the server's own, opened at its IP address.
  expect(
    view.getByRole('link', { name: 'open it here' }).getAttribute('href')
  ).toBe(LOCAL)
  expect(view.container.textContent).not.toContain('not on this one')
  expect(view.getByText('192-168-1-20.sslip.io')).toBeTruthy()
  expect(view.container.textContent).toContain('for anyone on your network')
  fireEvent.click(button)
  await waitFor(() =>
    expect(saved?.preview_domain).toBe('192-168-1-20.sslip.io')
  )
})

test('someone who cannot change the instance is told who can', async () => {
  browserAt('http://192.168.1.20:8080/')
  const api = mockApi({})
  const view = show(deployment(LOCAL, 'this_computer'), 'user')
  expect(view.container.textContent).toContain('Ask an administrator')
  expect(view.queryByRole('button')).toBeNull()
  expect(api.called('GET', '/settings')).toBe(false)
})

test('a network link the browser cannot open comes with what to do about it', async () => {
  browserAt('http://192.168.1.20:8080/')
  mockApi({})
  answers = false
  const view = show(deployment(NETWORK, 'network'))
  expect(view.getByRole('link', { name: /Open app/ })).toBeTruthy()
  await view.findByText(
    '192.168.1.20 hello-production.192-168-1-20.sslip.io',
    undefined,
    { timeout: 4_000 }
  )
})

test('a link that opens says how far it reaches', async () => {
  browserAt('http://192.168.1.20:8080/')
  mockApi({})
  const view = show(deployment(NETWORK, 'network'))
  await waitFor(() => expect(asked).toEqual([NETWORK]))
  expect(view.getByText('Reachable on your network')).toBeTruthy()
  expect(view.queryByText(/could not open it/)).toBeNull()
})

test('an app that opened and no longer does says so after the next check', async () => {
  browserAt('http://192.168.1.20:8080/')
  mockApi({})
  const client = newClient()
  const view = show(deployment(NETWORK, 'network'), 'admin', client)
  await waitFor(() =>
    expect(client.getQueryData(['opens-from-here', NETWORK])).toBe(true)
  )
  expect(view.queryByText(/could not open it/)).toBeNull()

  answers = false
  void client.invalidateQueries({ queryKey: ['opens-from-here', NETWORK] })
  await view.findByText(/could not open it/, undefined, { timeout: 4_000 })
})
