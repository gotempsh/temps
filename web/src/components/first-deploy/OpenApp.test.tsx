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
    environment_id: 3,
    is_current: true,
    status: 'completed',
    url: 'hello-1.localho.st',
    environment: { id: 3, primary_url, primary_extent, domains: [primary_url] },
  }) as unknown as DeploymentResponse

const AWAKE = {
  'GET /projects/7/environments/3': () => jsonResponse({ sleeping: false }),
}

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
  mockApi(AWAKE)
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

test('an address worked out from older settings does not replace a newer change', async () => {
  browserAt('http://192.168.1.20:8080/')
  const settings = (preview_domain: string, revision: string) => ({
    preview_domain,
    external_url: null,
    revision,
    letsencrypt: { email: null, environment: 'production' },
  })
  let sent: Record<string, unknown> | undefined
  mockApi({
    'GET /settings': () => jsonResponse(settings('localho.st', 'a')),
    'PUT /settings': async (request) => {
      sent = (await request.json()) as Record<string, unknown>
      return jsonResponse({ message: 'ok', revision: 'c' })
    },
  })
  const client = newClient()
  const view = show(deployment(LOCAL, 'this_computer'), 'admin', client)
  const button = await view.findByRole('button', {
    name: 'Use network address',
  })
  // Someone else's change is read, and the click lands before it is shown.
  client.setQueryData(['platform-settings'], settings('apps.example.com', 'b'))
  fireEvent.click(button)
  await waitFor(() => expect(sent).toBeTruthy())
  expect(sent?.expected_revision).toBe('a')
})

test('settings an administrator left cached offer nothing to someone else', async () => {
  browserAt('http://192.168.1.20:8080/')
  mockApi({})
  const client = newClient()
  client.setQueryData(['platform-settings'], { preview_domain: 'localho.st' })
  const view = show(deployment(LOCAL, 'this_computer'), 'user', client)
  expect(view.container.textContent).toContain('Ask an administrator')
  expect(view.queryByRole('button')).toBeNull()
})

test('settings that could not be read are said so, with a retry, not taken for a missing address', async () => {
  browserAt('http://192.168.1.20:8080/')
  let down = true
  mockApi({
    'GET /settings': () =>
      down
        ? jsonResponse({ title: 'Forbidden', detail: 'Not now' }, 403)
        : jsonResponse({
            preview_domain: 'localho.st',
            external_url: null,
            revision: 'a',
            letsencrypt: { email: null, environment: 'production' },
          }),
  })
  const view = show(deployment(LOCAL, 'this_computer'))
  const retry = await view.findByRole('button', { name: 'Retry' })
  expect(view.container.textContent).toContain('Not now')
  expect(view.container.textContent).not.toContain("server's IP address")
  expect(view.getByRole('link', { name: 'open it here' })).toBeTruthy()

  down = false
  fireEvent.click(retry)
  await view.findByRole('button', { name: 'Use network address' })
})

test('a network link the browser cannot open comes with what to do about it', async () => {
  browserAt('http://192.168.1.20:8080/')
  mockApi(AWAKE)
  answers = false
  const view = show(deployment(NETWORK, 'network'))
  expect(view.getByRole('link', { name: /Open app/ })).toBeTruthy()
  await view.findByText(
    '192.168.1.20 hello-production.192-168-1-20.sslip.io',
    undefined,
    { timeout: 4_000 }
  )
})

test('an address nobody can open is explained instead of linked', async () => {
  browserAt('http://192.168.1.20:8080/')
  mockApi(AWAKE)
  const address = 'https://hello-production.apps.example.com'
  const current = {
    ...deployment(address, ''),
    url: 'https://hello-1.apps.example.com',
  }
  current.environment = {
    ...current.environment,
    primary_url: null,
    primary_extent: null,
    domains: [address],
    no_address_reason: 'No DNS record exists yet.',
  } as unknown as DeploymentResponse['environment']
  const view = show(current)
  expect(view.container.textContent).toContain('No DNS record exists yet.')
  expect(view.queryByRole('link', { name: /Open app/ })).toBeNull()
  expect(view.container.textContent).not.toContain('apps.example.com')
  expect(view.getByRole('link', { name: 'Add domain' })).toBeTruthy()
  expect(asked).toEqual([])
})

test('a link that opens says how far it reaches', async () => {
  browserAt('http://192.168.1.20:8080/')
  mockApi(AWAKE)
  const view = show(deployment(NETWORK, 'network'))
  await waitFor(() => expect(asked).toEqual([NETWORK]))
  expect(view.getByText('Reachable on your network')).toBeTruthy()
  expect(view.queryByText(/could not open it/)).toBeNull()
})

test('an app that opened and no longer does says so after the next check', async () => {
  browserAt('http://192.168.1.20:8080/')
  mockApi(AWAKE)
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

test('an app that sleeps when idle is not kept awake by the check', async () => {
  browserAt('http://192.168.1.20:8080/')
  mockApi({
    'GET /projects/7/environments/3': () =>
      jsonResponse({
        sleeping: false,
        deployment_config: { onDemand: true, idleTimeoutSeconds: 300 },
      }),
  })
  const client = newClient()
  const view = show(deployment(NETWORK, 'network'), 'admin', client)
  await waitFor(() =>
    expect(client.getQueryData(['opens-from-here', NETWORK])).toBeNull()
  )
  expect(asked).toEqual([])
  expect(view.getByRole('link', { name: /Open app/ })).toBeTruthy()
})

test('an app that is asleep is not woken by the check, and is asked once it runs', async () => {
  browserAt('http://192.168.1.20:8080/')
  let sleeping: boolean | undefined = true
  const api = mockApi({
    'GET /projects/7/environments/3': () =>
      sleeping === undefined
        ? jsonResponse({ title: 'Unavailable' }, 503)
        : jsonResponse({ sleeping }),
  })
  const client = newClient()
  const key = ['opens-from-here', NETWORK]
  const view = show(deployment(NETWORK, 'network'), 'admin', client)
  await waitFor(() => expect(client.getQueryData(key)).toBeNull())
  expect(api.called('GET', '/projects/7/environments/3')).toBe(true)
  expect(view.getByRole('link', { name: /Open app/ })).toBeTruthy()

  // Nor when it cannot be told whether it sleeps.
  sleeping = undefined
  await client.refetchQueries({ queryKey: key })
  expect(asked).toEqual([])
  expect(view.queryByText(/could not open it/)).toBeNull()

  sleeping = false
  await client.refetchQueries({ queryKey: key })
  expect(asked).toEqual([NETWORK])
  expect(client.getQueryData(key)).toBe(true)
})
