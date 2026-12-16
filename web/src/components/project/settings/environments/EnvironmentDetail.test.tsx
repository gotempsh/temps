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
} from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type {
  EnvironmentResponse,
  ProjectResponse,
  UserResponse,
} from '@/api/client'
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

function renderDetail(initialEnvironment: EnvironmentResponse) {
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
