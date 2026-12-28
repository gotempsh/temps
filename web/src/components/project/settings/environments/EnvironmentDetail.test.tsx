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
  client: QueryClient = newClient(),
  /** Read the environment from the server, as a reopened page does. */
  fetched = false,
  shownProject: ProjectResponse = project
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
            project={shownProject}
            environmentId={initialEnvironment.id}
            initialEnvironment={fetched ? undefined : initialEnvironment}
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

const IMAGE_SOURCE = '/projects/3/environments/7/image-source'

// Moving a project outside Temps keeps the image source it had. The settings
// page is where that is said and where it is removed, so the card is asked
// for there too.
test('a project hosted elsewhere still shows the image its environment follows', async () => {
  const api = mockApi({
    [`GET ${IMAGE_SOURCE}`]: () =>
      jsonResponse({
        configured: true,
        available: false,
        unavailable_reason:
          'Project 3 cannot follow an image: it runs outside Temps',
        source: {
          id: 1,
          project_id: 3,
          environment_id: 7,
          image: 'ghcr.io/org/app',
          registry_host: 'ghcr.io',
          repository: 'org/app',
          policy: 'tag',
          tag: 'latest',
          semver_range: null,
          tag_pattern: null,
          interval_seconds: 300,
          paused: false,
          next_scan_at: new Date(Date.now() + 3_600_000).toISOString(),
          last_scan_at: null,
          last_scan_status: null,
          last_scan_error: null,
          consecutive_failures: 0,
          last_seen_tag: null,
          last_seen_digest: null,
          last_attempted_tag: null,
          last_attempted_digest: null,
          last_attempted_at: null,
          configured_by: 1,
          created_at: '2026-12-23T10:00:00Z',
          updated_at: '2026-12-23T10:00:00Z',
        },
      }),
  })
  const view = renderDetail(environment, newClient(), false, {
    ...project,
    hosting: 'external',
  } as unknown as ProjectResponse)

  expect(
    await view.findByText('This environment cannot follow an image')
  ).toBeTruthy()
  expect(view.getByRole('button', { name: 'Stop following' })).toBeTruthy()
  expect(api.called('GET', IMAGE_SOURCE)).toBe(true)
})

test('a preview environment is not asked for an image source', async () => {
  const api = mockApi({})
  const view = renderDetail({
    ...environment,
    is_preview: true,
  } as unknown as EnvironmentResponse)

  await waitFor(() => {
    expect(
      api.calls.some((call) =>
        call.path.startsWith('/internal/environments/7/volumes')
      )
    ).toBe(true)
  })
  expect(api.called('GET', IMAGE_SOURCE)).toBe(false)
  expect(view.queryByText('Image source')).toBeNull()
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

/** A promise to hold a save's answer back with, and the call that lets it go. */
function held() {
  let release!: () => void
  const pending = new Promise<void>((resolve) => {
    release = resolve
  })
  return { pending, release }
}

test('fields edited while a save is on its way keep the newer edit', async () => {
  const answer = held()
  const sent: Array<Settings & { cpu_request?: number | null }> = []
  mockApi({
    'PUT /projects/3/environments/7/settings': async (request) => {
      const body = (await request.json()) as Settings & {
        cpu_request: number | null
        memory_request: number | null
      }
      sent.push(body)
      await answer.pending
      return jsonResponse({
        ...environment,
        deployment_config: {
          ...environment.deployment_config,
          cpuRequest: body.cpu_request,
          memoryRequest: body.memory_request,
          security: body.security,
        },
      })
    },
  })
  const client = newClient()
  const view = renderDetail(environment, client)
  chooseLimits(view, 'Off')
  saveConfiguration(view)
  await waitFor(() => expect(sent).toHaveLength(1))

  fireEvent.change(view.getByPlaceholderText('e.g., 0.1'), {
    target: { value: '2' },
  })
  fireEvent.change(view.getByPlaceholderText('e.g., 128'), {
    target: { value: '256' },
  })
  await act(async () => answer.release())
  // The answer is stored under the environment's key the page reads.
  await waitFor(() =>
    expect(
      client.getQueryData<EnvironmentResponse>(
        getEnvironmentQueryKey({ path: { project_id: 3, env_id: 7 } })
      )?.deployment_config?.security
    ).toBeTruthy()
  )

  expect(
    (view.getByPlaceholderText('e.g., 0.1') as HTMLInputElement).value
  ).toBe('2')
  expect(
    (view.getByPlaceholderText('e.g., 128') as HTMLInputElement).value
  ).toBe('256')
  expect(shownLimits(view)).toBe('Off')
})

test('a configuration answer older than the switch leaves container exec on', async () => {
  const answer = held()
  const sent: Settings[] = []
  const config = {
    ...environment.deployment_config,
    containerExecEnabled: false,
  }
  mockApi({
    'PUT /projects/3/environments/7/settings': async (request) => {
      const body = (await request.json()) as Settings
      sent.push(body)
      if ('container_exec_enabled' in body) {
        return jsonResponse({
          ...environment,
          updated_at: '2026-01-01T00:00:02Z',
          deployment_config: { ...config, containerExecEnabled: true },
        })
      }
      await answer.pending
      return jsonResponse({
        ...environment,
        updated_at: '2026-01-01T00:00:01Z',
        deployment_config: { ...config, security: body.security },
      })
    },
  })
  const view = renderDetail({
    ...environment,
    updated_at: '2026-01-01T00:00:00Z',
    deployment_config: config,
  } as EnvironmentResponse)
  const exec = () => view.getByRole('switch', { name: 'Allow container exec' })

  chooseLimits(view, 'Off')
  saveConfiguration(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  await act(async () => {
    fireEvent.click(exec())
  })
  await waitFor(() => expect(exec().getAttribute('aria-checked')).toBe('true'))

  await act(async () => {
    answer.release()
    await new Promise((resolve) => setTimeout(resolve, 50))
  })
  expect(exec().getAttribute('aria-checked')).toBe('true')
})

test('an exec answer older than a configuration answer still sets container exec', async () => {
  // The server applied the switch first, so its answer is the older one, and
  // it arrives last.
  const execAnswer = held()
  const sent: Settings[] = []
  const config = {
    ...environment.deployment_config,
    containerExecEnabled: false,
  }
  mockApi({
    'PUT /projects/3/environments/7/settings': async (request) => {
      const body = (await request.json()) as Settings
      sent.push(body)
      if ('container_exec_enabled' in body) {
        await execAnswer.pending
        return jsonResponse({
          ...environment,
          updated_at: '2026-01-01T00:00:01Z',
          deployment_config: { ...config, containerExecEnabled: true },
        })
      }
      return jsonResponse({
        ...environment,
        updated_at: '2026-01-01T00:00:02Z',
        deployment_config: {
          ...config,
          containerExecEnabled: true,
          security: body.security,
        },
      })
    },
  })
  const view = renderDetail({
    ...environment,
    updated_at: '2026-01-01T00:00:00Z',
    deployment_config: config,
  } as EnvironmentResponse)
  const exec = () => view.getByRole('switch', { name: 'Allow container exec' })

  await act(async () => {
    fireEvent.click(exec())
  })
  await waitFor(() => expect(sent).toHaveLength(1))
  chooseLimits(view, 'Off')
  saveConfiguration(view)
  await waitFor(() => expect(sent).toHaveLength(2))
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 50))
  })

  await act(async () => execAnswer.release())
  await waitFor(() => expect(exec().getAttribute('aria-checked')).toBe('true'))
  await waitFor(() => expect(exec().hasAttribute('disabled')).toBe(false))
})

test('a configuration answer shows container exec turned on elsewhere', async () => {
  // Another operator enabled exec; this tab then saves an unrelated change.
  const config = {
    ...environment.deployment_config,
    containerExecEnabled: false,
  }
  const sent: Settings[] = []
  mockApi({
    'PUT /projects/3/environments/7/settings': async (request) => {
      const body = (await request.json()) as Settings
      sent.push(body)
      return jsonResponse({
        ...environment,
        updated_at: '2026-01-01T00:00:02Z',
        deployment_config: {
          ...config,
          containerExecEnabled: true,
          security: body.security,
        },
      })
    },
  })
  const view = renderDetail({
    ...environment,
    updated_at: '2026-01-01T00:00:00Z',
    deployment_config: config,
  } as EnvironmentResponse)
  const exec = () => view.getByRole('switch', { name: 'Allow container exec' })
  expect(exec().getAttribute('aria-checked')).toBe('false')

  chooseLimits(view, 'Off')
  saveConfiguration(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  await waitFor(() => expect(exec().getAttribute('aria-checked')).toBe('true'))
})

test('a read of the environment that predates the exec switch does not undo it', async () => {
  let stored = {
    ...environment,
    updated_at: '2026-01-01T00:00:00Z',
    deployment_config: {
      ...environment.deployment_config,
      containerExecEnabled: false,
    },
  } as EnvironmentResponse
  const staleRead = held()
  let reads = 0
  mockApi({
    'GET /projects/3/environments/7': async () => {
      reads += 1
      const copy = stored
      // The second read starts before the switch and answers after it.
      if (reads === 2) await staleRead.pending
      return jsonResponse(copy)
    },
    'PUT /projects/3/environments/7/settings': async (request) => {
      const body = (await request.json()) as Settings
      stored = {
        ...stored,
        updated_at: '2026-01-01T00:00:01Z',
        deployment_config: {
          ...stored.deployment_config,
          containerExecEnabled: body.container_exec_enabled,
        },
      } as EnvironmentResponse
      return jsonResponse(stored)
    },
  })
  const client = newClient()
  const view = renderDetail(stored, client, true)
  const exec = () => view.getByRole('switch', { name: 'Allow container exec' })
  await waitFor(() => expect(exec().getAttribute('aria-checked')).toBe('false'))

  // The page reads the environment again; the switch is used meanwhile.
  const key = getEnvironmentQueryKey({ path: { project_id: 3, env_id: 7 } })
  void client.refetchQueries({ queryKey: key })
  await waitFor(() => expect(reads).toBe(2))
  await act(async () => {
    fireEvent.click(exec())
  })
  await waitFor(() => expect(exec().getAttribute('aria-checked')).toBe('true'))

  await act(async () => {
    staleRead.release()
    await new Promise((resolve) => setTimeout(resolve, 50))
  })
  // The older read, answered last, is not stored over the switch's answer.
  expect(exec().getAttribute('aria-checked')).toBe('true')
  // A read asked for after the save settles it.
  await waitFor(() => expect(reads).toBeGreaterThanOrEqual(3))
  await waitFor(() => expect(client.isFetching({ queryKey: key })).toBe(0))
  expect(exec().getAttribute('aria-checked')).toBe('true')
})

test('a failed refresh after a save keeps the settings and an unsaved edit', async () => {
  let stored = {
    ...environment,
    deployment_config: {
      ...environment.deployment_config,
      containerExecEnabled: false,
    },
  } as EnvironmentResponse
  let reads = 0
  mockApi({
    // The read after the save fails.
    'GET /projects/3/environments/7': () => {
      reads += 1
      return reads === 1
        ? jsonResponse(stored)
        : jsonResponse({ title: 'Unavailable' }, 503)
    },
    'PUT /projects/3/environments/7/settings': async (request) => {
      const body = (await request.json()) as Settings
      stored = {
        ...stored,
        deployment_config: {
          ...stored.deployment_config,
          containerExecEnabled: body.container_exec_enabled,
        },
      } as EnvironmentResponse
      return jsonResponse(stored)
    },
  })
  const view = renderDetail(stored, newClient(), true)
  const cpu = () => view.getByPlaceholderText('e.g., 0.1') as HTMLInputElement
  await waitFor(() => expect(cpu()).toBeTruthy())
  fireEvent.change(cpu(), { target: { value: '2' } })

  await act(async () => {
    fireEvent.click(view.getByRole('switch', { name: 'Allow container exec' }))
  })
  await waitFor(() => expect(reads).toBe(2))
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 50))
  })

  // The settings stay, with the edit not saved yet.
  expect(view.queryByText('Error loading environment')).toBeNull()
  expect(cpu().value).toBe('2')
  expect(
    view
      .getByRole('switch', { name: 'Allow container exec' })
      .getAttribute('aria-checked')
  ).toBe('true')
})

test('renaming the subdomain asks again how far the address reaches', async () => {
  let name = 'app-production'
  mockApi({
    'PATCH /projects/3/environments/7/subdomain': async (request) => {
      name = ((await request.json()) as { subdomain: string }).subdomain
      return jsonResponse({
        ...environment,
        subdomain: name,
        main_url: `https://${name}.example.test`,
      })
    },
    'GET /projects/3/environments/7/reachability': () =>
      jsonResponse({
        deployed: true,
        state: 'reachable',
        summary: `Public at ${name}.example.test`,
        addresses: [
          {
            address: `${name}.example.test`,
            audience: 'public',
            source: 'generated',
            state: 'reachable',
            reason: '',
            findings: [],
          },
        ],
      }),
  })
  const view = renderDetail(environment)
  await view.findByRole('link', { name: /app-production\.example\.test/ })

  const field = view.getByRole('textbox', { name: 'Subdomain' })
  fireEvent.change(field, { target: { value: 'shop' } })
  await act(async () => {
    fireEvent.submit(field.closest('form')!)
  })

  await view.findByRole('link', { name: /shop\.example\.test/ })
  expect(
    view.queryByRole('link', { name: /app-production\.example\.test/ })
  ).toBeNull()
})
