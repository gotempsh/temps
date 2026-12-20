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
import { MemoryRouter } from 'react-router'
import type {
  EnvironmentResponse,
  ProjectResponse,
  UserResponse,
} from '@/api/client'
import { getEnvironmentQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { EnvironmentDetail } from './EnvironmentDetail'

installBrowserWindow()
afterEach(() => {
  cleanup()
  restoreAllMockApis()
})

const project = {
  id: 3,
  slug: 'app',
  name: 'app',
} as unknown as ProjectResponse
const environment = {
  id: 7,
  project_id: 3,
  name: 'production',
  slug: 'production',
  main_url: 'https://app-production.example.test',
  subdomain: 'app-production',
  deployment_config: { replicas: 1 },
} as unknown as EnvironmentResponse

/** The workload plane's environment endpoints: internal, operator-only. */
const WORKLOAD_PLANE_PATHS = [
  '/internal/environments/7/workload-mode',
  '/internal/environments/7/workload-isolation',
  '/internal/environments/7/placement/explain',
  '/internal/environments/7/placement/recommendation',
]

const newClient = () =>
  new QueryClient({
    defaultOptions: {
      queries: { retry: false },
      mutations: { retry: false },
    },
  })

function renderDetail(
  initialEnvironment: EnvironmentResponse,
  client: QueryClient = newClient()
) {
  return render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider
        value={{
          user: { id: 1, role: 'admin' } as unknown as UserResponse,
          isLoading: false,
          error: null,
          logout: async () => {},
          refetch: () => {},
        }}
      >
        <MemoryRouter>
          <EnvironmentDetail
            project={project}
            environmentId={initialEnvironment.id}
            initialEnvironment={initialEnvironment}
          />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}
test('environment settings neither show nor ask for the workload plane', async () => {
  const api = mockApi({
    'GET /projects/3/environments/7': () => jsonResponse(environment),
    // Still served to operators: answered, so a regression would render.
    'GET /internal/environments/7/workload-mode': () =>
      jsonResponse({ environment_id: 7, workload_mode: 'legacy' }),
  })
  // As an instance admin: the one role the workload plane card spoke to.
  const view = renderDetail(environment)

  // The cards beside where it used to be have loaded and asked their APIs.
  await waitFor(() => {
    expect(view.getAllByText('Volumes').length).toBeGreaterThan(0)
    expect(
      api.calls.some((call) =>
        call.path.startsWith('/internal/environments/7/volumes')
      )
    ).toBe(true)
  })

  expect(view.queryByText('Workload Plane')).toBeNull()
  for (const mode of ['Shadow', 'Switch to Enforce'])
    expect(view.queryByText(mode)).toBeNull()
  expect(
    api.calls.filter((call) => WORKLOAD_PLANE_PATHS.includes(call.path))
  ).toEqual([])
})

// The page keeps the environment it was given and never refetches it, so a
// save that only invalidated other keys left the switch on "Off": the next
// click sent `true` again instead of turning exec off.
test('the container exec switch shows the saved value and the next click sends the opposite', async () => {
  const sent: unknown[] = []
  mockApi({
    'PUT /projects/3/environments/7/settings': async (request) => {
      const body = (await request.json()) as { container_exec_enabled: boolean }
      sent.push(body)
      return jsonResponse({
        ...environment,
        deployment_config: {
          ...environment.deployment_config,
          containerExecEnabled: body.container_exec_enabled,
        },
      })
    },
  })
  const view = renderDetail({
    ...environment,
    deployment_config: {
      ...environment.deployment_config,
      containerExecEnabled: false,
    },
  } as EnvironmentResponse)

  const toggle = () =>
    view.getByRole('switch', { name: 'Allow container exec' })
  expect(toggle().getAttribute('aria-checked')).toBe('false')

  await act(async () => {
    fireEvent.click(toggle())
  })
  await waitFor(() =>
    expect(toggle().getAttribute('aria-checked')).toBe('true')
  )
  await waitFor(() => expect(toggle().hasAttribute('disabled')).toBe(false))

  await act(async () => {
    fireEvent.click(toggle())
  })
  await waitFor(() =>
    expect(toggle().getAttribute('aria-checked')).toBe('false')
  )

  expect(sent).toEqual([
    { container_exec_enabled: true },
    { container_exec_enabled: false },
  ])
})

type Detail = ReturnType<typeof renderDetail>
type Settings = { security?: unknown; container_exec_enabled?: boolean }

/** Answers environment saves like the server, recording each one. */
function recordSaves(stored: EnvironmentResponse): Settings[] {
  const sent: Settings[] = []
  mockApi({
    'PUT /projects/3/environments/7/settings': async (request) => {
      const body = (await request.json()) as Settings
      sent.push(body)
      stored = {
        ...stored,
        deployment_config: {
          ...stored.deployment_config,
          ...('security' in body ? { security: body.security } : {}),
          ...('container_exec_enabled' in body
            ? { containerExecEnabled: body.container_exec_enabled }
            : {}),
        },
      } as EnvironmentResponse
      return jsonResponse(stored)
    },
  })
  return sent
}

const rateLimiting = (view: Detail) => view.getByLabelText('Rate limiting')
const shownLimits = (view: Detail) =>
  rateLimiting(view).querySelector('[aria-checked="true"]')?.textContent
const chooseLimits = (view: Detail, name: string) =>
  fireEvent.click(within(rateLimiting(view)).getByText(name))
const saveConfiguration = (view: Detail) =>
  fireEvent.submit(rateLimiting(view).closest('form')!)

// The page never refetches the environment it was given, so a save that only
// invalidated a key no query uses left the cached environment as it was:
// shown again, it had lost the saved limit.
test('saved rate limits are still shown when the settings are opened again', async () => {
  const sent = recordSaves(environment)
  const client = newClient()
  const first = renderDetail(environment, client)
  chooseLimits(first, 'On')
  fireEvent.change(first.getByLabelText('Max requests per minute'), {
    target: { value: '3' },
  })
  saveConfiguration(first)
  await waitFor(() => expect(sent).toHaveLength(1))
  const key = getEnvironmentQueryKey({
    path: { project_id: 3, env_id: 7 },
  })
  await waitFor(() =>
    expect(
      client.getQueryData<EnvironmentResponse>(key)?.deployment_config?.security
        ?.rateLimiting?.maxRequestsPerMinute
    ).toBe(3)
  )
  first.unmount()

  // Opened again from the environment the caller had before the save.
  const again = renderDetail(environment, client)
  expect(shownLimits(again)).toBe('On')
  expect(
    (again.getByLabelText('Max requests per minute') as HTMLInputElement).value
  ).toBe('3')
  // Saving something else leaves them alone.
  fireEvent.click(again.getByLabelText(/^Password protection/))
  saveConfiguration(again)
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1]).not.toHaveProperty('security')
})

test('a container exec change keeps a rate limiting change not saved yet', async () => {
  const sent = recordSaves(environment)
  const view = renderDetail(environment)
  chooseLimits(view, 'Off')

  // The exec card stores its answer under the environment's key, which gives
  // the configuration card a new object for the same environment.
  await act(async () => {
    fireEvent.click(view.getByRole('switch', { name: 'Allow container exec' }))
  })
  await waitFor(() => expect(sent).toHaveLength(1))
  await waitFor(() =>
    expect(
      view
        .getByRole('switch', { name: 'Allow container exec' })
        .getAttribute('aria-checked')
    ).toBe('true')
  )
  expect(shownLimits(view)).toBe('Off')

  saveConfiguration(view)
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1].security).toEqual({
    rateLimiting: { enabled: false, whitelistIps: [], blacklistIps: [] },
  })
})
