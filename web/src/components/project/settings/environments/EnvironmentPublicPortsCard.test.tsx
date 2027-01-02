// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { Toaster, toast } from 'sonner'
import type {
  EnvironmentResponse,
  PublicPort,
  PublicPortsResponse,
  UserResponse,
} from '@/api/client'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { EnvironmentPublicPortsCard } from './EnvironmentPublicPortsCard'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
  restoreAllMockApis()
})

const PORTS = '/projects/3/environments/8/public-ports'

function response(
  overrides: Partial<PublicPortsResponse> = {}
): PublicPortsResponse {
  return {
    capability: {
      configured: true,
      reason_code: null,
      reason: null,
      setup_path: null,
    },
    server: {
      node_id: 0,
      name: 'control-plane',
      public_address: 'play.example.com',
      public_address_configured: true,
      pool: [{ start: 7000, end: 7999 }],
    },
    can_choose_server: false,
    ports: [],
    unprotected_by: [],
    stop_timeout_seconds: 60,
    compose: true,
    services: [
      {
        name: 'server',
        suggested_ports: [{ container_port: 7777, transport: 'udp' }],
      },
    ],
    blockers: [],
    ...overrides,
  }
}

function port(overrides: Partial<PublicPort> = {}): PublicPort {
  return {
    id: 1,
    name: 'game',
    service_name: 'server',
    transport: 'udp',
    container_port: 7777,
    public_port: 7777,
    state: 'active',
    state_reason: null,
    address: 'play.example.com:7777',
    created_at: '2026-01-01T00:00:00Z',
    ...overrides,
  }
}

function closed(reason_code: string, reason: string, setup_path?: string) {
  return {
    configured: false,
    reason_code,
    reason,
    setup_path: setup_path ?? null,
  }
}

function renderCard(
  role = 'user',
  environment: Partial<EnvironmentResponse> = { current_deployment_id: 5 }
) {
  return render(
    <QueryClientProvider
      client={
        new QueryClient({
          defaultOptions: {
            queries: { retry: false },
            mutations: { retry: false },
          },
        })
      }
    >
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
          <EnvironmentPublicPortsCard
            project={{
              id: 3,
              source_type: 'git',
              preset: 'dockercompose',
            }}
            environment={
              {
                id: 8,
                name: 'production',
                ...environment,
              } as EnvironmentResponse
            }
          />
          <Toaster />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

test('turned off, it says what to set and keeps what is open removable', async () => {
  mockApi({
    [`GET ${PORTS}`]: () =>
      jsonResponse(
        response({
          capability: closed('turned_off', 'Public ports are turned off.'),
          ports: [port()],
        })
      ),
  })
  const view = renderCard()
  await view.findByText('Public ports are off on this server')
  expect(view.getByText('TEMPS_PUBLIC_PORTS_ENABLED=true')).toBeTruthy()
  expect(view.getByText('7777/udp')).toBeTruthy()
  expect(view.getByText(/stay open until you remove them/)).toBeTruthy()
  expect(view.getByRole('button', { name: /Remove game/ })).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Add port' })).toBeNull()
})

test('a server without a pool links to where an administrator opens one', async () => {
  const path = '/settings/nodes/0/networking#public-ports'
  mockApi({
    [`GET ${PORTS}`]: () =>
      jsonResponse(
        response({ capability: closed('no_pool', 'No ports are open.', path) })
      ),
  })
  const view = renderCard('admin')
  const link = await view.findByRole('link', { name: 'Open ports' })
  expect(link.getAttribute('href')).toBe(path)
})

test('someone who cannot open them is told who can', async () => {
  mockApi({
    [`GET ${PORTS}`]: () =>
      jsonResponse(
        response({ capability: closed('no_pool', 'No ports are open.') })
      ),
  })
  const view = renderCard()
  await view.findByText(/Ask an administrator to set it up on control-plane/)
  expect(view.queryByRole('link', { name: 'Open ports' })).toBeNull()
})

test('each state says what happens next, and UDP is never called confirmed', async () => {
  mockApi({
    [`GET ${PORTS}`]: () =>
      jsonResponse(
        response({
          ports: [
            port(),
            port({ id: 2, name: 'query', state: 'pending' }),
            port({
              id: 3,
              name: 'rcon',
              state: 'failed',
              state_reason: 'port 7779 is already in use on the host',
            }),
            port({ id: 4, name: 'old', state: 'releasing' }),
            port({
              id: 5,
              name: 'stuck',
              state: 'releasing',
              state_reason: 'Still open: the image is gone',
            }),
          ],
        })
      ),
  })
  const view = renderCard()
  const rows = within(
    await view.findByRole('list', { name: 'Public ports' })
  ).getAllByRole('listitem')
  const row = (index: number) => within(rows[index])
  expect(row(0).getByText('Open')).toBeTruthy()
  expect(row(0).getByText(/cannot confirm UDP from outside/)).toBeTruthy()
  expect(row(0).queryByRole('button', { name: 'Redeploy' })).toBeNull()
  expect(row(1).getByText('Not open yet')).toBeTruthy()
  expect(row(1).getByRole('button', { name: 'Redeploy' })).toBeTruthy()
  expect(
    row(2).getByText('port 7779 is already in use on the host')
  ).toBeTruthy()
  expect(row(3).getByText('Closing')).toBeTruthy()
  expect(row(3).queryByRole('button', { name: /Remove/ })).toBeNull()
  // Nothing is closing it any more, so it can be asked again.
  expect(row(4).getByText('Could not close')).toBeTruthy()
  expect(row(4).getByText('Still open: the image is gone')).toBeTruthy()
  expect(row(4).getByRole('button', { name: /Remove/ })).toBeTruthy()
})

test('nothing offers to redeploy an environment that never ran', async () => {
  mockApi({
    [`GET ${PORTS}`]: () =>
      jsonResponse(response({ ports: [port({ state: 'pending' })] })),
  })
  const view = renderCard('user', { current_deployment_id: null })
  await view.findByText('Opens when this environment is first deployed.')
  expect(view.queryByRole('button', { name: 'Redeploy' })).toBeNull()
})

test('a blocker is named and adding does nothing until it is gone', async () => {
  mockApi({
    [`GET ${PORTS}`]: () =>
      jsonResponse(
        response({
          blockers: [{ code: 'replicas', message: 'It runs 3 replicas.' }],
        })
      ),
  })
  const view = renderCard()
  await view.findByText('It runs 3 replicas.')
  fireEvent.click(view.getByRole('button', { name: 'Add port' }))
  expect(view.queryByRole('dialog')).toBeNull()
})

test('a suggestion fills the form and the port is claimed', async () => {
  const sent: unknown[] = []
  mockApi({
    [`GET ${PORTS}`]: () =>
      jsonResponse(response({ ports: sent.length ? [port()] : [] })),
    [`POST ${PORTS}`]: async (request) => {
      sent.push(await request.json())
      return jsonResponse({ ports: [port({ state: 'pending' })] }, 201)
    },
  })
  const view = renderCard()
  fireEvent.click(await view.findByRole('button', { name: 'Add port' }))
  const dialog = within(await view.findByRole('dialog'))
  expect(dialog.getByText('Deployments will have downtime')).toBeTruthy()
  fireEvent.click(dialog.getByRole('button', { name: '7777/udp' }))
  fireEvent.click(dialog.getByRole('button', { name: 'Add port' }))
  await waitFor(() =>
    expect(sent).toEqual([
      {
        name: 'game',
        transport: 'udp',
        container_port: 7777,
        public_port: 7777,
        service_name: 'server',
      },
    ])
  )
  await waitFor(() => expect(view.queryByRole('dialog')).toBeNull())
  await view.findByText('Port added')
})

test('before the first deployment the Compose service is typed', async () => {
  const sent: { service_name?: string }[] = []
  const api = mockApi({
    [`GET ${PORTS}`]: () => jsonResponse(response({ services: [] })),
    [`POST ${PORTS}`]: async (request) => {
      sent.push(await request.json())
      return jsonResponse({ ports: [port({ state: 'pending' })] }, 201)
    },
  })
  const view = renderCard('user', { current_deployment_id: null })
  fireEvent.click(await view.findByRole('button', { name: 'Add port' }))
  const dialog = within(await view.findByRole('dialog'))
  fireEvent.change(dialog.getByLabelText('Container port'), {
    target: { value: '7777' },
  })
  fireEvent.click(dialog.getByRole('button', { name: 'Add port' }))
  await dialog.findByText('Name the service that listens on this port.')
  expect(api.called('POST', PORTS)).toBe(false)

  fireEvent.change(dialog.getByLabelText('Service'), {
    target: { value: ' game ' },
  })
  fireEvent.click(dialog.getByRole('button', { name: 'Add port' }))
  await waitFor(() => expect(sent.length).toBe(1))
  expect(sent[0].service_name).toBe('game')
})

test('protections that will not apply are acknowledged before anything is sent', async () => {
  const sent: { acknowledge_unprotected?: boolean }[] = []
  const api = mockApi({
    [`GET ${PORTS}`]: () =>
      jsonResponse(response({ unprotected_by: ['Password protection'] })),
    [`POST ${PORTS}`]: async (request) => {
      sent.push(await request.json())
      return jsonResponse({ ports: [port()] }, 201)
    },
  })
  const view = renderCard()
  fireEvent.click(await view.findByRole('button', { name: 'Add port' }))
  const dialog = within(await view.findByRole('dialog'))
  expect(dialog.getByText(/Password protection/)).toBeTruthy()
  fireEvent.click(dialog.getByRole('button', { name: '7777/udp' }))
  fireEvent.click(dialog.getByRole('button', { name: 'Add port' }))
  await dialog.findByText('Confirm that the port can be open without them.')
  expect(api.called('POST', PORTS)).toBe(false)

  fireEvent.click(dialog.getByRole('checkbox'))
  fireEvent.click(dialog.getByRole('button', { name: 'Add port' }))
  await waitFor(() => expect(sent.length).toBe(1))
  expect(sent[0].acknowledge_unprotected).toBe(true)
})

test('a port somebody took is said on its field, and the form stays', async () => {
  mockApi({
    [`GET ${PORTS}`]: () => jsonResponse(response({ ports: [port()] })),
    [`POST ${PORTS}`]: () =>
      jsonResponse(
        {
          type: 'https://temps.sh/probs/public-port-taken',
          title: 'Port taken',
          detail: "UDP port 7777 on server 'control-plane' is already taken",
        },
        409
      ),
  })
  const view = renderCard()
  fireEvent.click(await view.findByRole('button', { name: 'Add port' }))
  const dialog = within(await view.findByRole('dialog'))
  // The environment already has one, so how it deploys does not change.
  expect(dialog.queryByText('Deployments will have downtime')).toBeNull()
  fireEvent.click(dialog.getByRole('button', { name: '7777/udp' }))
  fireEvent.click(dialog.getByRole('button', { name: 'Add port' }))
  await dialog.findByText(
    /is already taken\. Leave it empty to get a free port\./
  )
})

test('a server with no free port left is not solved by an empty field', async () => {
  mockApi({
    [`GET ${PORTS}`]: () => jsonResponse(response()),
    [`POST ${PORTS}`]: () =>
      jsonResponse(
        {
          title: 'No Free Public Port',
          detail: "Every port of server 'control-plane' is taken.",
        },
        409
      ),
  })
  const view = renderCard()
  fireEvent.click(await view.findByRole('button', { name: 'Add port' }))
  const dialog = within(await view.findByRole('dialog'))
  fireEvent.click(dialog.getByRole('button', { name: '7777/udp' }))
  fireEvent.click(dialog.getByRole('button', { name: 'Add port' }))
  await dialog.findByText("Every port of server 'control-plane' is taken.")
  expect(dialog.getByText('Could not add the port')).toBeTruthy()
  expect(dialog.queryByText(/Leave it empty to get a free port\.$/)).toBeNull()
})

const OTHER_SERVER = {
  node_id: 4,
  name: 'worker-1',
  capability: {
    configured: true,
    reason_code: null,
    reason: null,
    setup_path: null,
  },
  ranges: [{ start: 20000, end: 29999 }],
  publish_address: null,
  effective_publish_address: '10.0.0.4',
  public_address: null,
  ephemeral_range: { start: 32768, end: 60999 },
  ports: [],
  revision: 1,
}

test('a port that was only suggested follows the server', async () => {
  const sent: { public_port?: number; node_id?: number }[] = []
  mockApi({
    [`GET ${PORTS}`]: () => jsonResponse(response({ can_choose_server: true })),
    'GET /nodes/public-port-pools': () =>
      jsonResponse({ servers: [OTHER_SERVER] }),
    [`POST ${PORTS}`]: async (request) => {
      sent.push(await request.json())
      return jsonResponse({ ports: [port({ state: 'pending' })] }, 201)
    },
  })
  const view = renderCard('admin')
  fireEvent.click(await view.findByRole('button', { name: 'Add port' }))
  const dialog = within(await view.findByRole('dialog'))
  await dialog.findByRole('combobox')
  fireEvent.click(dialog.getByRole('button', { name: '7777/udp' }))
  const publicPort = dialog.getByLabelText(
    'Public port (optional)'
  ) as HTMLInputElement
  expect(publicPort.value).toBe('7777')
  fireEvent.keyDown(dialog.getByRole('combobox'), { key: 'ArrowDown' })
  fireEvent.click(await view.findByRole('option', { name: /worker-1/ }))
  await waitFor(() => expect(publicPort.value).toBe(''))
  fireEvent.click(dialog.getByRole('button', { name: 'Add port' }))
  await waitFor(() => expect(sent.length).toBe(1))
  expect(sent[0].node_id).toBe(4)
  expect(sent[0].public_port).toBeUndefined()
})

test('the stop timeout is reached by leaving the dialog', async () => {
  mockApi({ [`GET ${PORTS}`]: () => jsonResponse(response()) })
  const view = renderCard()
  fireEvent.click(await view.findByRole('button', { name: 'Add port' }))
  const dialog = within(await view.findByRole('dialog'))
  fireEvent.click(dialog.getByRole('button', { name: 'stop timeout' }))
  await waitFor(() => expect(view.queryByRole('dialog')).toBeNull())
})

test('servers that could not be read are not servers without ports', async () => {
  let fail = true
  mockApi({
    [`GET ${PORTS}`]: () =>
      jsonResponse(
        response({
          can_choose_server: true,
          capability: closed('no_pool', 'No ports are open.'),
        })
      ),
    'GET /nodes/public-port-pools': () =>
      fail
        ? jsonResponse({ title: 'Error', detail: 'The database is away.' }, 500)
        : jsonResponse({ servers: [OTHER_SERVER] }),
  })
  const view = renderCard('admin')
  await view.findByText('Could not load the other servers')
  fail = false
  fireEvent.click(view.getByRole('button', { name: /retry|try again/i }))
  await view.findByRole('button', { name: 'Add port' })
  expect(view.queryByText('Could not load the other servers')).toBeNull()
})

test('a refused write turns the section read-only', async () => {
  mockApi({
    [`GET ${PORTS}`]: () => jsonResponse(response({ ports: [port()] })),
    [`DELETE ${PORTS}/1`]: () =>
      jsonResponse({ title: 'Forbidden', detail: 'You may only read.' }, 403),
  })
  const view = renderCard()
  fireEvent.click(await view.findByRole('button', { name: /Remove game/ }))
  const dialog = within(await view.findByRole('alertdialog'))
  expect(dialog.getByText(/are disconnected/)).toBeTruthy()
  fireEvent.click(dialog.getByRole('button', { name: 'Remove' }))
  await view.findByText('Read-only')
  expect(
    (view.getByRole('button', { name: /Remove game/ }) as HTMLButtonElement)
      .disabled
  ).toBe(true)
})

test('a failed load can be tried again', async () => {
  let fail = true
  mockApi({
    [`GET ${PORTS}`]: () =>
      fail
        ? jsonResponse({ title: 'Error', detail: 'The database is away.' }, 500)
        : jsonResponse(response()),
  })
  const view = renderCard()
  await view.findByText('The database is away.')
  fail = false
  fireEvent.click(view.getByRole('button', { name: /retry|try again/i }))
  await view.findByText(/No public ports yet/)
})
