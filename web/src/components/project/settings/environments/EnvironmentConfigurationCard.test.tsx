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
import type { EnvironmentResponse, ProjectResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { EnvironmentConfigurationCard } from './EnvironmentConfigurationCard'

installBrowserWindow()
afterEach(() => {
  cleanup()
  restoreAllMockApis()
})

const WARNING =
  'Anti-affinity is on, but 2 replicas can only spread over 1 eligible node(s)'

function renderCard(placementWarning: string | null, nodes: unknown[]) {
  const nodesCalled = { count: 0 }
  mockApi({
    'GET /internal/nodes': () => {
      nodesCalled.count += 1
      return jsonResponse({ nodes })
    },
  })
  const project = { id: 3, slug: 'app' } as unknown as ProjectResponse
  const environment = {
    id: 7,
    project_id: 3,
    name: 'production',
    placement_warning: placementWarning,
    deployment_config: { replicas: 2, antiAffinity: true },
  } as unknown as EnvironmentResponse
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter>
        <EnvironmentConfigurationCard
          project={project}
          environment={environment}
          onUpdate={() => {}}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  return { view, nodesCalled }
}

test('the placement warning shows on an install with no active worker', async () => {
  const { view, nodesCalled } = renderCard(WARNING, [])
  await waitFor(() => expect(nodesCalled.count).toBeGreaterThan(0))
  expect(view.getByText(WARNING)).toBeTruthy()
  // The section it used to live in is hidden here.
  expect(view.queryByText('Anti-affinity')).toBeNull()
})

test('nothing is shown when placement has no problem', async () => {
  const { view, nodesCalled } = renderCard(null, [])
  await waitFor(() => expect(nodesCalled.count).toBeGreaterThan(0))
  expect(view.queryByText(/Replicas can.t spread/)).toBeNull()
})

test('submitting without blur saves the edited preferred node order', async () => {
  let submitted:
    { load_balancing?: { preferredNodeIds?: number[] } } | undefined
  const environment = {
    id: 1,
    name: 'production',
    slug: 'production',
    branch: 'main',
    deployment_config: {
      loadBalancing: { strategy: 'preferred_nodes', preferredNodeIds: [0] },
    },
  } as EnvironmentResponse
  const api = mockApi({
    'GET /internal/nodes': () => jsonResponse({ nodes: [] }),
    'PUT /projects/1/environments/1/settings': async (request) => {
      submitted = await request.json()
      return jsonResponse(environment)
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <EnvironmentConfigurationCard
          project={
            { id: 1, slug: 'example', source_type: 'manual' } as ProjectResponse
          }
          environment={environment}
          onUpdate={() => {}}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  const input = view.getByLabelText('Preferred node IDs, in priority order')
  fireEvent.change(input, { target: { value: '3, 5, 0' } })
  // Enter submits the form without blurring the focused input.
  fireEvent.submit(input.closest('form')!)
  await waitFor(() =>
    expect(submitted?.load_balancing?.preferredNodeIds).toEqual([3, 5, 0])
  )
  api.restore()
})

test('clearing a health number then disabling probes keeps the error reachable', async () => {
  const submissions: Array<{
    load_balancing: {
      healthCheck: { enabled: boolean; intervalSeconds: number }
    }
  }> = []
  const environment = {
    id: 1,
    name: 'production',
    slug: 'production',
    branch: 'main',
    deployment_config: {
      loadBalancing: {
        strategy: 'round_robin',
        healthCheck: {
          enabled: true,
          intervalSeconds: 2,
          timeoutSeconds: 2,
          unhealthyThreshold: 3,
          healthyThreshold: 2,
        },
      },
    },
  } as EnvironmentResponse
  mockApi({
    'GET /internal/nodes': () => jsonResponse({ nodes: [] }),
    'PUT /projects/1/environments/1/settings': async (request) => {
      submissions.push(await request.json())
      return jsonResponse(environment)
    },
  })
  const view = render(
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
      <MemoryRouter>
        <EnvironmentConfigurationCard
          project={
            { id: 1, slug: 'app', source_type: 'manual' } as ProjectResponse
          }
          environment={environment}
          onUpdate={() => {}}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  fireEvent.change(view.getByLabelText('Interval (seconds)'), {
    target: { value: '' },
  })
  fireEvent.click(view.getByLabelText('Active health checks'))
  fireEvent.submit(
    view.getByRole('button', { name: 'Save changes' }).closest('form')!
  )
  await waitFor(() =>
    expect(view.getByText('Enter a whole number from 1 to 3600')).toBeTruthy()
  )
  expect(submissions).toHaveLength(0)
  const interval = view.getByLabelText('Interval (seconds)')
  expect(interval.getAttribute('aria-invalid')).toBe('true')
  fireEvent.change(interval, { target: { value: '5' } })
  fireEvent.submit(interval.closest('form')!)
  await waitFor(() => expect(submissions).toHaveLength(1))
  expect(submissions[0].load_balancing.healthCheck).toMatchObject({
    enabled: false,
    intervalSeconds: 5,
  })
})

test('routing drafts survive refetch and reset for another environment', async () => {
  mockApi({ 'GET /internal/nodes': () => jsonResponse({ nodes: [] }) })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const initial = {
    id: 1,
    name: 'production',
    slug: 'production',
    branch: 'main',
    deployment_config: {
      loadBalancing: {
        strategy: 'preferred_nodes',
        preferredNodeIds: [0],
        healthCheck: { enabled: true, intervalSeconds: 2 },
      },
    },
  } as EnvironmentResponse
  const card = (environment: EnvironmentResponse) => (
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <EnvironmentConfigurationCard
          project={{ id: 1, source_type: 'manual' } as ProjectResponse}
          environment={environment}
          onUpdate={() => {}}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  const view = render(card(initial))
  fireEvent.change(
    view.getByLabelText('Preferred node IDs, in priority order'),
    { target: { value: '7, 0' } }
  )
  fireEvent.change(view.getByLabelText('Interval (seconds)'), {
    target: { value: '9' },
  })
  fireEvent.click(view.getByLabelText('Active health checks'))
  await act(async () => {
    view.rerender(
      card({
        ...initial,
        deployment_config: {
          loadBalancing: {
            ...initial.deployment_config!.loadBalancing!,
            preferredNodeIds: [3],
            healthCheck: { enabled: true, intervalSeconds: 4 },
          },
        },
      })
    )
  })
  expect(
    (
      view.getByLabelText(
        'Preferred node IDs, in priority order'
      ) as HTMLInputElement
    ).value
  ).toBe('7, 0')
  expect(
    view.getByLabelText('Active health checks').getAttribute('aria-checked')
  ).toBe('false')
  fireEvent.click(view.getByLabelText('Active health checks'))
  expect(
    (view.getByLabelText('Interval (seconds)') as HTMLInputElement).value
  ).toBe('9')
  await act(async () => {
    view.rerender(card({ ...initial, id: 2 }))
  })
  await waitFor(() =>
    expect(
      (
        view.getByLabelText(
          'Preferred node IDs, in priority order'
        ) as HTMLInputElement
      ).value
    ).toBe('0')
  )
  expect(
    (view.getByLabelText('Interval (seconds)') as HTMLInputElement).value
  ).toBe('2')
})

for (const strategy of ['round_robin', 'preferred_nodes'] as const) {
  for (const limit of [null, 12]) {
    test(`${strategy} shows an overflow limit only when applicable (${limit})`, () => {
      mockApi({ 'GET /internal/nodes': () => jsonResponse({ nodes: [] }) })
      const view = render(
        <QueryClientProvider client={new QueryClient()}>
          <MemoryRouter>
            <EnvironmentConfigurationCard
              project={{ id: 1, source_type: 'manual' } as ProjectResponse}
              environment={
                {
                  id: 1,
                  name: 'production',
                  deployment_config: {
                    loadBalancing: { strategy, maxInFlightPerReplica: limit },
                  },
                } as EnvironmentResponse
              }
              onUpdate={() => {}}
            />
          </MemoryRouter>
        </QueryClientProvider>
      )
      const input = view.queryByLabelText(
        'In-flight requests per replica before overflow'
      )
      expect(input !== null).toBe(strategy === 'preferred_nodes')
    })
  }
}

test('round robin rejects an invalid limit and keeps it editable', async () => {
  let submissions = 0
  const environment = {
    id: 1,
    name: 'production',
    branch: 'main',
    deployment_config: {
      loadBalancing: { strategy: 'round_robin', maxInFlightPerReplica: 0 },
    },
  } as EnvironmentResponse
  mockApi({
    'GET /internal/nodes': () => jsonResponse({ nodes: [] }),
    'PUT /projects/1/environments/1/settings': () => {
      submissions++
      return jsonResponse(environment)
    },
  })
  const view = render(
    <QueryClientProvider client={new QueryClient()}>
      <MemoryRouter>
        <EnvironmentConfigurationCard
          project={{ id: 1, source_type: 'manual' } as ProjectResponse}
          environment={environment}
          onUpdate={() => {}}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  const limit = view.getByLabelText(
    'In-flight requests per replica before overflow'
  )
  const form = limit.closest('form')!
  fireEvent.submit(form)
  await waitFor(() => expect(limit.getAttribute('aria-invalid')).toBe('true'))
  expect(submissions).toBe(0)
  fireEvent.change(limit, { target: { value: '' } })
  fireEvent.submit(form)
  await waitFor(() => expect(submissions).toBe(1))
})

for (const editDuringSave of [false, true]) {
  test(`saved routing refetch preserves only later edits (${editDuringSave})`, async () => {
    let finish!: () => void
    const pending = new Promise<void>((resolve) => {
      finish = resolve
    })
    let started = false
    let saved = false
    const initial = {
      id: 1,
      name: 'production',
      branch: 'main',
      deployment_config: {
        loadBalancing: { strategy: 'preferred_nodes', preferredNodeIds: [0] },
      },
    } as EnvironmentResponse
    mockApi({
      'GET /internal/nodes': () => jsonResponse({ nodes: [] }),
      'PUT /projects/1/environments/1/settings': async () => {
        started = true
        await pending
        return jsonResponse(initial)
      },
    })
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const card = (environment: EnvironmentResponse) => (
      <QueryClientProvider client={client}>
        <MemoryRouter>
          <EnvironmentConfigurationCard
            project={{ id: 1, source_type: 'manual' } as ProjectResponse}
            environment={environment}
            onUpdate={() => {
              saved = true
            }}
          />
        </MemoryRouter>
      </QueryClientProvider>
    )
    const view = render(card(initial))
    const input = view.getByLabelText(
      'Preferred node IDs, in priority order'
    ) as HTMLInputElement
    fireEvent.change(input, { target: { value: '7, 0' } })
    fireEvent.submit(input.closest('form')!)
    await waitFor(() => expect(started).toBe(true))
    if (editDuringSave) fireEvent.change(input, { target: { value: '8, 0' } })
    finish()
    await waitFor(() => expect(saved).toBe(true))
    await act(async () => {
      view.rerender(
        card({
          ...initial,
          deployment_config: {
            loadBalancing: {
              strategy: 'preferred_nodes',
              preferredNodeIds: [9, 0],
            },
          },
        })
      )
    })
    await waitFor(() =>
      expect(input.value).toBe(editDuringSave ? '8, 0' : '9, 0')
    )
  })
}

for (const editDuringSave of [false, true]) {
  test(`numeric drafts use the saved baseline without losing pending edits (${editDuringSave})`, async () => {
    let finish!: () => void
    const pending = new Promise<void>((resolve) => {
      finish = resolve
    })
    let started = false
    let saved = false
    const initial = {
      id: 1,
      name: 'production',
      branch: 'main',
      deployment_config: {
        loadBalancing: {
          strategy: 'round_robin',
          healthCheck: { enabled: true, intervalSeconds: 2 },
        },
      },
    } as EnvironmentResponse
    mockApi({
      'GET /internal/nodes': () => jsonResponse({ nodes: [] }),
      'PUT /projects/1/environments/1/settings': async () => {
        started = true
        await pending
        return jsonResponse(initial)
      },
    })
    const client = new QueryClient()
    const card = (environment: EnvironmentResponse) => (
      <QueryClientProvider client={client}>
        <MemoryRouter>
          <EnvironmentConfigurationCard
            project={{ id: 1, source_type: 'manual' } as ProjectResponse}
            environment={environment}
            onUpdate={() => {
              saved = true
            }}
          />
        </MemoryRouter>
      </QueryClientProvider>
    )
    const view = render(card(initial))
    const input = view.getByLabelText('Interval (seconds)') as HTMLInputElement
    fireEvent.change(input, { target: { value: '5' } })
    fireEvent.submit(input.closest('form')!)
    await waitFor(() => expect(started).toBe(true))
    if (editDuringSave) fireEvent.change(input, { target: { value: '2' } })
    finish()
    await waitFor(() => expect(saved).toBe(true))
    for (const intervalSeconds of [5, 6]) {
      await act(async () => {
        view.rerender(
          card({
            ...initial,
            deployment_config: {
              loadBalancing: {
                strategy: 'round_robin',
                healthCheck: { enabled: true, intervalSeconds },
              },
            },
          })
        )
      })
      expect(input.value).toBe(editDuringSave ? '2' : String(intervalSeconds))
    }
  })
}

test('invalid probe path stays reachable after disabling health checks', async () => {
  const submissions: Array<{
    load_balancing: {
      healthCheck: { enabled: boolean; path: string | null }
    }
  }> = []
  const environment = {
    id: 1,
    name: 'production',
    slug: 'production',
    branch: 'main',
    deployment_config: {
      loadBalancing: {
        strategy: 'round_robin',
        healthCheck: {
          enabled: true,
          intervalSeconds: 2,
          timeoutSeconds: 2,
          unhealthyThreshold: 3,
          healthyThreshold: 2,
        },
      },
    },
  } as EnvironmentResponse
  mockApi({
    'GET /internal/nodes': () => jsonResponse({ nodes: [] }),
    'PUT /projects/1/environments/1/settings': async (request) => {
      submissions.push(await request.json())
      return jsonResponse(environment)
    },
  })
  const view = render(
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
      <MemoryRouter>
        <EnvironmentConfigurationCard
          project={
            { id: 1, slug: 'app', source_type: 'manual' } as ProjectResponse
          }
          environment={environment}
          onUpdate={() => {}}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  fireEvent.change(view.getByLabelText('Probe path'), {
    target: { value: 'ready' },
  })
  fireEvent.click(view.getByLabelText('Active health checks'))
  fireEvent.submit(
    view.getByRole('button', { name: 'Save changes' }).closest('form')!
  )
  await waitFor(() =>
    expect(
      view.getByText(
        'Use a path starting with /, without fragments or backslashes (maximum 2048 bytes)'
      )
    ).toBeTruthy()
  )
  expect(submissions).toHaveLength(0)
  const interval = view.getByLabelText('Probe path')
  expect(interval.getAttribute('aria-invalid')).toBe('true')
  fireEvent.change(interval, { target: { value: '/ready?full=true' } })
  fireEvent.submit(interval.closest('form')!)
  await waitFor(() => expect(submissions).toHaveLength(1))
  expect(submissions[0].load_balancing.healthCheck).toMatchObject({
    enabled: false,
    path: '/ready?full=true',
  })
})

type StoredSecurity = NonNullable<
  EnvironmentResponse['deployment_config']
>['security']

/** The card for one stored security configuration, and the saves it sends. */
function renderSecurity(
  security: StoredSecurity,
  projectSecurity?: StoredSecurity
) {
  const sent: Record<string, unknown>[] = []
  const environmentWith = (id: number, stored: StoredSecurity) =>
    ({
      id,
      name: 'production',
      slug: 'production',
      branch: 'main',
      deployment_config: { security: stored },
    }) as EnvironmentResponse
  const environment = environmentWith(1, security)
  mockApi({
    'GET /internal/nodes': () => jsonResponse({ nodes: [] }),
    'PUT /projects/1/environments/1/settings': async (request) => {
      const body = await request.json()
      sent.push(body)
      // Like the server, the answer holds what is stored now.
      return jsonResponse(environmentWith(1, body.security ?? security))
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const card = (
    shown: EnvironmentResponse,
    serviceSecurity: StoredSecurity = projectSecurity
  ) => (
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <EnvironmentConfigurationCard
          project={
            {
              id: 1,
              slug: 'app',
              source_type: 'manual',
              deployment_config: { security: serviceSecurity },
            } as ProjectResponse
          }
          environment={shown}
          onUpdate={() => {}}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  const view = render(card(environment))
  /** What rate limiting shows: what it inherits, "Off" or "On". */
  const limits = () =>
    view.getByLabelText('Rate limiting').querySelector('[aria-checked="true"]')
      ?.textContent
  return {
    view,
    sent,
    limits,
    choose: (name: string) =>
      fireEvent.click(
        within(view.getByLabelText('Rate limiting')).getByText(name)
      ),
    save: () =>
      fireEvent.submit(
        view.getByRole('button', { name: 'Save changes' }).closest('form')!
      ),
    show: (id: number, stored: StoredSecurity) =>
      view.rerender(card(environmentWith(id, stored))),
  }
}

test('saving another environment setting leaves headers and rate limits as they are', async () => {
  const { view, sent, limits, save } = renderSecurity(undefined)
  expect(limits()).toBe('Inherit from service')
  fireEvent.click(view.getByLabelText(/^Password protection/))
  save()
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0]).not.toHaveProperty('security')
})

test('turning on environment rate limiting leaves headers alone', async () => {
  const { view, sent, choose, save } = renderSecurity(undefined)

  // Rate limits only show once they are on.
  expect(view.queryByLabelText('Max requests per minute')).toBeNull()
  choose('On')
  fireEvent.change(view.getByLabelText('Max requests per minute'), {
    target: { value: '30' },
  })
  save()
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0].security).toEqual({
    rateLimiting: {
      enabled: true,
      maxRequestsPerMinute: 30,
      whitelistIps: [],
      blacklistIps: [],
    },
  })
})

test("environment headers show the service's, with no switch that is not applied", () => {
  // The proxy adds the service's headers to every environment.
  const { view } = renderSecurity({
    headers: { enabled: true, preset: 'strict' },
  })
  expect(
    view.queryByRole('radiogroup', { name: 'Security headers' })
  ).toBeNull()
  expect(view.queryByLabelText('Header preset')).toBeNull()
  expect(
    view.getByText(
      'A setting saved for this environment (On, strict preset) is not applied.'
    )
  ).toBeTruthy()
  expect(
    view.getByRole('link', { name: 'Service headers' }).getAttribute('href')
  ).toBe('/projects/app/settings/security#security-headers')
})

test('environment headers that inherit say nothing of a saved setting', () => {
  const { view } = renderSecurity(undefined)
  expect(view.getByRole('link', { name: 'Service headers' })).toBeTruthy()
  expect(view.queryByText(/is not applied/)).toBeNull()
})

test('environment limits stored with no switch show, and Inherit clears them', async () => {
  // They replace the service's 60 a minute while the service limits.
  const { view, sent, limits, choose, save } = renderSecurity(
    { rateLimiting: { maxRequestsPerMinute: 3 } },
    { rateLimiting: { enabled: true, maxRequestsPerMinute: 60 } }
  )
  expect(limits()).toBeUndefined()
  expect(
    (view.getByLabelText('Max requests per minute') as HTMLInputElement).value
  ).toBe('3')
  expect(view.getByText(/Choose Inherit to clear them/)).toBeTruthy()

  choose('Inherit from service')
  expect(view.queryByLabelText('Max requests per minute')).toBeNull()
  save()
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0].security).toEqual({})
})

test('an environment on the older shared off shows that it keeps the instance limits', () => {
  // Even under a service that chooses nothing yet: a later choice of the
  // service's would not apply here.
  const { view, limits } = renderSecurity({ enabled: false })
  expect(limits()).toBeUndefined()
  expect(
    view.getByText(/limits are not applied here, only the global ones/)
  ).toBeTruthy()
})

test('a changed environment switch keeps the stored lists and never sends the password', async () => {
  const { sent, limits, choose, save } = renderSecurity(
    {
      enabled: false,
      headers: { preset: '' },
      rateLimiting: { whitelistIps: ['192.0.2.1'] },
      passwordProtection: { enabled: true, passwordHash: 'synthetic-hash' },
    },
    { rateLimiting: { enabled: true } }
  )
  // The older shared switch, off, withheld the service's limits here but not
  // the instance's, which is none of the three choices.
  expect(limits()).toBeUndefined()
  choose('On')
  save()
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0].security).toEqual({
    enabled: false,
    headers: { preset: '' },
    rateLimiting: {
      enabled: true,
      whitelistIps: ['192.0.2.1'],
      blacklistIps: [],
    },
  })
  expect(sent[0].password).toBeNull()
})

test('a second save before the refetch can undo the first one', async () => {
  const { sent, limits, choose, save } = renderSecurity(undefined)
  choose('Off')
  save()
  await waitFor(() => expect(sent).toHaveLength(1))
  await waitFor(() => expect(limits()).toBe('Off'))

  // `environment` is still the one from before the first save.
  choose('Inherit from service')
  await waitFor(() => {
    if (sent.length === 1) save()
    expect(sent).toHaveLength(2)
  })
  expect(sent[1].security).toEqual({})
})

test('another environment shows its own switches', () => {
  const { limits, choose, show } = renderSecurity({
    rateLimiting: { enabled: false },
  })
  choose('Inherit from service')
  show(2, { rateLimiting: { enabled: true } })
  expect(limits()).toBe('On')
})

test('a refetch of the same environment keeps a rate limiting change not saved yet', async () => {
  const { sent, limits, choose, save, show } = renderSecurity(undefined)
  choose('Off')
  // Another card saved a setting of its own: the same environment, new object.
  show(1, undefined)
  expect(limits()).toBe('Off')
  save()
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0].security).toEqual({
    rateLimiting: { enabled: false, whitelistIps: [], blacklistIps: [] },
  })
})

test('an edited limit keeps an address another operator blocked meanwhile', async () => {
  const { view, sent, save, show } = renderSecurity({
    rateLimiting: { enabled: true, maxRequestsPerMinute: 10 },
  })
  fireEvent.change(view.getByLabelText('Max requests per minute'), {
    target: { value: '3' },
  })
  // A refresh brings the address blocked elsewhere.
  show(1, {
    rateLimiting: {
      enabled: true,
      maxRequestsPerMinute: 10,
      blacklistIps: ['198.51.100.7'],
    },
  })
  save()
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0].security).toEqual({
    rateLimiting: {
      enabled: true,
      maxRequestsPerMinute: 3,
      whitelistIps: [],
      blacklistIps: ['198.51.100.7'],
    },
  })
})
