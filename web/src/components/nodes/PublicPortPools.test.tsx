// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/react'
import type { ReactElement } from 'react'
import { MemoryRouter } from 'react-router'
import type { PublicPortPool, UserResponse } from '@/api/client'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { NodePublicPortsCard } from './NodePublicPortsCard'
import { PublicPortPoolsCard } from './PublicPortPoolsCard'

installBrowserWindow()
afterEach(() => {
  cleanup()
  restoreAllMockApis()
})

const POOLS = '/nodes/public-port-pools'

function pool(overrides: Partial<PublicPortPool> = {}): PublicPortPool {
  return {
    node_id: 0,
    name: 'control-plane',
    capability: {
      configured: true,
      reason_code: null,
      reason: null,
      setup_path: null,
    },
    ranges: [{ start: 20000, end: 29999 }],
    publish_address: null,
    effective_publish_address: '10.0.0.2',
    public_address: null,
    ephemeral_range: { start: 32768, end: 60999 },
    ports: [],
    revision: 41,
    ...overrides,
  }
}

const closed = (reason_code: string, reason: string) => ({
  capability: {
    configured: false,
    reason_code,
    reason,
    setup_path: null,
  },
  ranges: [],
})

const newClient = () =>
  new QueryClient({
    defaultOptions: {
      queries: { retry: false },
      mutations: { retry: false },
    },
  })

function renderAs(role: string, card: ReactElement, client = newClient()) {
  return render(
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
        <MemoryRouter>{card}</MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

const controlPlane = (
  <NodePublicPortsCard
    node={{ id: 0, name: 'control-plane', role: 'control-plane' }}
  />
)

test('an empty pool opens the suggested range in one click', async () => {
  let saved: unknown
  mockApi({
    [`GET ${POOLS}`]: () =>
      jsonResponse({
        servers: [
          pool(
            saved
              ? {}
              : { ...closed('no_pool', 'No ports are open.'), revision: 0 }
          ),
        ],
      }),
    'PUT /nodes/0/public-port-pool': async (request) => {
      saved = await request.json()
      return jsonResponse(pool())
    },
  })
  const view = renderAs('admin', controlPlane)
  fireEvent.click(await view.findByRole('button', { name: 'Open ports' }))
  await waitFor(() =>
    expect(saved).toEqual({
      ranges: [{ start: 20000, end: 29999 }],
      publish_address: null,
      public_address: null,
      revision: 0,
    })
  )
  await view.findByRole('button', { name: 'Save' })
})

test('a pool that was cleared stays cleared when an address is saved', async () => {
  let saved: unknown
  const cleared = closed('no_pool', 'No ports are open.')
  mockApi({
    [`GET ${POOLS}`]: () => jsonResponse({ servers: [pool(cleared)] }),
    'PUT /nodes/0/public-port-pool': async (request) => {
      saved = await request.json()
      return jsonResponse(
        pool({ ...cleared, public_address: 'play.example.com', revision: 42 })
      )
    },
  })
  const view = renderAs('admin', controlPlane)
  const ports = (await view.findByLabelText('Ports')) as HTMLInputElement
  expect(ports.value).toBe('')
  fireEvent.change(view.getByLabelText(/Address for clients/), {
    target: { value: 'play.example.com' },
  })
  fireEvent.click(view.getByRole('button', { name: 'Save' }))
  await waitFor(() =>
    expect(saved).toEqual({
      ranges: [],
      publish_address: null,
      public_address: 'play.example.com',
      revision: 41,
    })
  )
})

test('a range that cannot be sent is corrected in the form', async () => {
  const api = mockApi({
    [`GET ${POOLS}`]: () => jsonResponse({ servers: [pool()] }),
  })
  const view = renderAs('admin', controlPlane)
  fireEvent.change(await view.findByLabelText('Ports'), {
    target: { value: '300-200' },
  })
  fireEvent.click(view.getByRole('button', { name: 'Save' }))
  await view.findByText('300-200: put the lower port first.')
  expect(api.called('PUT', '/nodes/0/public-port-pool')).toBe(false)
})

test('the server says which ports it cannot take back', async () => {
  const detail = "The pool of server 'control-plane' cannot drop ports in use"
  mockApi({
    [`GET ${POOLS}`]: () => jsonResponse({ servers: [pool()] }),
    'PUT /nodes/0/public-port-pool': () =>
      jsonResponse({ title: 'Ports in use', detail }, 409),
  })
  const view = renderAs('admin', controlPlane)
  const ports = await view.findByLabelText('Ports')
  fireEvent.change(ports, { target: { value: '' } })
  fireEvent.click(view.getByRole('button', { name: 'Save' }))
  await view.findByText(detail)
  expect((ports as HTMLInputElement).value).toBe('')
})

test('what somebody else saved meanwhile is shown before it is replaced', async () => {
  const sent: { revision?: number }[] = []
  const theirs = pool({ ranges: [{ start: 7000, end: 7999 }], revision: 42 })
  mockApi({
    [`GET ${POOLS}`]: () =>
      jsonResponse({ servers: [sent.length ? theirs : pool()] }),
    'PUT /nodes/0/public-port-pool': async (request) => {
      const body = (await request.json()) as { revision?: number }
      sent.push(body)
      return body.revision === 42
        ? jsonResponse(
            pool({ ranges: [{ start: 25565, end: 25565 }], revision: 43 })
          )
        : jsonResponse(
            {
              type: 'https://temps.sh/probs/public-port-pool-changed',
              title: 'Pool Changed Meanwhile',
              detail: 'The pool was changed by somebody else.',
            },
            409
          )
    },
  })
  const view = renderAs('admin', controlPlane)
  const ports = (await view.findByLabelText('Ports')) as HTMLInputElement
  fireEvent.change(ports, { target: { value: '25565' } })
  fireEvent.click(view.getByRole('button', { name: 'Save' }))
  await view.findByText(/Now saved: 7000-7999\./)
  expect(ports.value).toBe('25565')
  await waitFor(() => {
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
    expect(sent[sent.length - 1]?.revision).toBe(42)
  })
  expect(sent[0].revision).toBe(41)
})

test('a refresh while typing does not make the edit one of the newer ports', async () => {
  let current = pool()
  const sent: { revision?: number }[] = []
  mockApi({
    [`GET ${POOLS}`]: () => jsonResponse({ servers: [current] }),
    'PUT /nodes/0/public-port-pool': async (request) => {
      sent.push((await request.json()) as { revision?: number })
      return jsonResponse({ title: 'Pool Changed Meanwhile' }, 409)
    },
  })
  const client = newClient()
  const view = renderAs('admin', controlPlane, client)
  const ports = (await view.findByLabelText('Ports')) as HTMLInputElement
  fireEvent.change(ports, { target: { value: '25565' } })
  current = pool({
    ranges: [{ start: 7000, end: 7999 }],
    public_address: 'play.example.com',
    revision: 42,
  })
  await act(() => client.refetchQueries())
  await view.findByDisplayValue('play.example.com')
  expect(ports.value).toBe('25565')
  fireEvent.click(view.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0].revision).toBe(41)
})

test('a server that runs no projects has nothing to set', async () => {
  const reason = "'control-plane' only builds images."
  mockApi({
    [`GET ${POOLS}`]: () =>
      jsonResponse({ servers: [pool(closed('no_workloads', reason))] }),
  })
  const view = renderAs('admin', controlPlane)
  await view.findByText(reason)
  expect(view.queryByLabelText('Ports')).toBeNull()
})

test('a private address for clients is pointed out', async () => {
  mockApi({
    [`GET ${POOLS}`]: () =>
      jsonResponse({ servers: [pool({ public_address: '10.0.0.2' })] }),
  })
  const view = renderAs('admin', controlPlane)
  await view.findByText(/Clients on the internet cannot reach 10\.0\.0\.2/)
})

const USED = {
  id: 9,
  name: 'game',
  transport: 'udp' as const,
  public_port: 27777,
  state: 'active' as const,
  project_id: 3,
  project_name: 'Arena',
  project_slug: 'arena',
  environment_id: 8,
  environment_name: 'production',
}

test('turned off, it says what to set and still lists what is open', async () => {
  mockApi({
    [`GET ${POOLS}`]: () =>
      jsonResponse({
        servers: [
          pool({
            ...closed('turned_off', 'Public ports are turned off.'),
            ports: [USED],
          }),
        ],
      }),
  })
  const view = renderAs('admin', controlPlane)
  await view.findByText('Public ports are off on control-plane')
  expect(view.getByText('TEMPS_PUBLIC_PORTS_ENABLED=true')).toBeTruthy()
  expect(view.getByText('27777/udp')).toBeTruthy()
  expect(
    view.getByRole('link', { name: 'Arena · production' }).getAttribute('href')
  ).toBe(
    '/projects/arena/environments/8?view=settings#setting-environment-public-ports'
  )
  expect(view.queryByLabelText('Ports')).toBeNull()
})

test('someone who is not an administrator sends no request', async () => {
  const api = mockApi({})
  const view = renderAs('user', controlPlane)
  await view.findByText(/Only administrators can open ports on a server/)
  expect(api.calls).toEqual([])
})

test('the list has one row per server and leads to each one', async () => {
  mockApi({
    [`GET ${POOLS}`]: () =>
      jsonResponse({
        servers: [
          pool({ ports: [USED] }),
          pool({
            node_id: 4,
            name: 'worker-1',
            ...closed('turned_off', 'Off.'),
          }),
        ],
      }),
  })
  const view = renderAs('admin', <PublicPortPoolsCard />)
  const rows = within(
    await view.findByRole('list', { name: 'Public ports by server' })
  ).getAllByRole('listitem')
  expect(rows.length).toBe(2)
  expect(within(rows[0]).getByText('20000-29999 · 1 in use')).toBeTruthy()
  expect(within(rows[1]).getByText('Off')).toBeTruthy()
  expect(
    view
      .getByRole('link', { name: 'Manage public ports on worker-1' })
      .getAttribute('href')
  ).toBe('/settings/nodes/4/networking#public-ports')
  // One server is on, so nobody needs to be told how to turn it on.
  expect(view.queryByText('TEMPS_PUBLIC_PORTS_ENABLED=true')).toBeNull()
})

test('off everywhere, the list says how to turn it on', async () => {
  mockApi({
    [`GET ${POOLS}`]: () =>
      jsonResponse({ servers: [pool(closed('turned_off', 'Off.'))] }),
  })
  const view = renderAs('admin', <PublicPortPoolsCard />)
  await view.findByText('TEMPS_PUBLIC_PORTS_ENABLED=true')
})
