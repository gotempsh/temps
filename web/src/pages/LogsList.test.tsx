// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import type { EnvironmentResponse, ProjectResponse } from '@/api/client'
import { client } from '@/api/client/client.gen'
import { restoreApiClient } from '@/test/api-client'
import {
  ProjectEnvironmentContext,
  type ProjectEnvironmentContextValue,
} from '@/components/project-frame/project-environment-context'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { AiAssistantProvider } from '@/components/ai/AiAssistantContext'
import { useAiAssistant } from '@/components/ai/AiAssistantContext-shared'
import { installBrowserWindow } from '@/test/dom'
import LogsList from './LogsList'

installBrowserWindow()
const originalConfig = client.getConfig()
afterEach(() => {
  cleanup()
  restoreApiClient(originalConfig)
})

/** Shows what the page tells the assistant. */
function PageContextProbe() {
  const { pageContext } = useAiAssistant()
  return <pre data-testid="page-context">{pageContext?.value ?? ''}</pre>
}

/** Renders the logs page under a project bar and records every log query. */
function renderWithBar(
  selection: ProjectEnvironmentContextValue['selection'],
  path = '/logs?env=staging',
  respond?: (url: URL) => Response,
  barState: Partial<ProjectEnvironmentContextValue> = {}
) {
  const requests: URL[] = []
  client.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      (input: RequestInfo | URL) => {
        const url = new URL(input instanceof Request ? input.url : input)
        if (!url.pathname.endsWith('/otel/logs')) {
          // Other reads (the setup prompt's signal status) stay pending: a
          // logs body would not have their shape.
          return new Promise<Response>(() => {})
        }
        requests.push(url)
        if (respond) return Promise.resolve(respond(url))
        return new Promise<Response>(() => {})
      },
      { preconnect: fetch.preconnect }
    ),
  })
  const bar = {
    environments: selection.environment ? [selection.environment] : [],
    selection,
    select: () => {},
    isPending: false,
    isError: false,
    retry: () => {},
    ...barState,
  } as unknown as ProjectEnvironmentContextValue
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={[path]}>
        <AiAssistantProvider>
          <BreadcrumbProvider>
            <ProjectEnvironmentContext.Provider value={bar}>
              <LogsList
                project={
                  {
                    id: 17,
                    slug: 'synthetic',
                    name: 'synthetic',
                  } as ProjectResponse
                }
              />
              <PageContextProbe />
            </ProjectEnvironmentContext.Provider>
          </BreadcrumbProvider>
        </AiAssistantProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  return requests
}

test('the logs list asks only for the environment the bar picked', async () => {
  const staging = {
    id: 5,
    name: 'Staging',
    slug: 'staging',
  } as EnvironmentResponse
  const requests = renderWithBar({
    environment: staging,
    all: false,
    source: 'url',
  } as ProjectEnvironmentContextValue['selection'])

  await waitFor(() => expect(requests.length).toBeGreaterThan(0))
  expect(
    requests.every((url) => url.searchParams.get('environment_id') === '5')
  ).toBe(true)
})

test('with every environment picked, the logs list sends no environment', async () => {
  const requests = renderWithBar({
    environment: undefined,
    all: true,
    source: 'default',
  } as unknown as ProjectEnvironmentContextValue['selection'])

  await waitFor(() => expect(requests.length).toBeGreaterThan(0))
  expect(requests.some((url) => url.searchParams.has('environment_id'))).toBe(
    false
  )
})

test('a pinned workload lifts the environment the bar picked', async () => {
  const staging = {
    id: 5,
    name: 'Staging',
    slug: 'staging',
  } as EnvironmentResponse
  const requests = renderWithBar(
    {
      environment: staging,
      all: false,
      source: 'url',
    } as ProjectEnvironmentContextValue['selection'],
    '/logs?env=staging&workload_kind=sandbox&workload_id=42'
  )

  await waitFor(() => expect(requests.length).toBeGreaterThan(0))
  expect(
    requests.every(
      (url) =>
        !url.searchParams.has('environment_id') &&
        url.searchParams.get('workload_kind') === 'sandbox' &&
        url.searchParams.get('workload_id') === '42'
    )
  ).toBe(true)
})

/** Answers the environment's query with no logs and the project-wide one with `projectLogs`. */
function emptyEnvironment(projectLogs: number) {
  return (url: URL) => {
    const lines = url.searchParams.has('environment_id') ? 0 : projectLogs
    const data = Array.from({ length: lines }, () => ({
      body: 'a line',
      severity: 'INFO',
      timestamp: '2026-01-01T00:00:00Z',
    }))
    return new Response(JSON.stringify({ count: data.length, data }), {
      headers: { 'Content-Type': 'application/json' },
    })
  }
}

const stagingSelection = {
  environment: { id: 5, name: 'Staging', slug: 'staging' },
  all: false,
  source: 'url',
} as ProjectEnvironmentContextValue['selection']

test('an empty environment of a project with logs elsewhere shows a filtered empty state', async () => {
  const requests = renderWithBar(
    stagingSelection,
    '/logs?env=staging',
    emptyEnvironment(1)
  )

  expect(await screen.findByText('No logs in Staging')).toBeTruthy()
  expect(screen.getByRole('button', { name: 'All environments' })).toBeTruthy()
  expect(screen.queryByText('No telemetry logs yet')).toBeNull()
  expect(requests.some((url) => !url.searchParams.has('environment_id'))).toBe(
    true
  )
})

test('an empty environment of a project with no logs at all shows the setup prompt', async () => {
  renderWithBar(stagingSelection, '/logs?env=staging', emptyEnvironment(0))

  expect(await screen.findByText('No telemetry logs yet')).toBeTruthy()
  expect(screen.queryByText('No logs in Staging')).toBeNull()
})

/** A JSON response holding `lines` log records. */
function logsResponse(lines: number, status = 200) {
  const data = Array.from({ length: lines }, (_, i) => ({
    body: `line ${i}`,
    severity: 'INFO',
    timestamp: '2026-01-01T00:00:00Z',
  }))
  return new Response(JSON.stringify({ count: data.length, data }), {
    status,
    headers: { 'Content-Type': 'application/json' },
  })
}

test('an empty later page steps back instead of diagnosing the environment', async () => {
  const requests = renderWithBar(stagingSelection, '/logs?env=staging', (url) =>
    logsResponse(url.searchParams.get('offset') === '0' ? 50 : 0)
  )

  fireEvent.click(await screen.findByRole('button', { name: 'Next page' }))
  await waitFor(() =>
    expect(
      requests.some((url) => url.searchParams.get('offset') === '50')
    ).toBe(true)
  )
  // Back on the first page, with its logs.
  expect(await screen.findByRole('button', { name: 'Next page' })).toBeTruthy()
  expect(screen.queryByText('No logs in Staging')).toBeNull()
  expect(screen.queryByText('No telemetry logs yet')).toBeNull()
  expect(requests.some((url) => !url.searchParams.has('environment_id'))).toBe(
    false
  )
})

test('a failed check of the other environments offers a retry, not the setup prompt', async () => {
  const requests = renderWithBar(
    stagingSelection,
    '/logs?env=staging',
    (url) =>
      url.searchParams.has('environment_id')
        ? logsResponse(0)
        : new Response(JSON.stringify({ title: 'unavailable' }), {
            status: 503,
            headers: { 'Content-Type': 'application/json' },
          })
  )

  expect(
    await screen.findByText('Could not check other environments')
  ).toBeTruthy()
  expect(screen.queryByText('No telemetry logs yet')).toBeNull()
  const probes = () =>
    requests.filter((url) => !url.searchParams.has('environment_id')).length
  const before = probes()
  fireEvent.click(screen.getByRole('button', { name: 'Retry' }))
  await waitFor(() => expect(probes()).toBeGreaterThan(before))
})

test('Refresh over a custom window re-checks the rest of the project too', async () => {
  // The project-wide check first finds nothing; a log then arrives in
  // another environment. Refresh must ask again, not keep the cached empty
  // answer and its setup prompt.
  let projectLogs = 0
  const requests = renderWithBar(
    stagingSelection,
    '/logs?env=staging&range=custom:2026-01-01T00:00:00.000Z/2026-01-02T00:00:00.000Z',
    (url) => emptyEnvironment(projectLogs)(url)
  )

  expect(await screen.findByText('No telemetry logs yet')).toBeTruthy()
  const probes = () =>
    requests.filter((url) => !url.searchParams.has('environment_id')).length
  const before = probes()
  projectLogs = 1
  fireEvent.click(screen.getByRole('button', { name: 'Refresh' }))
  await waitFor(() => expect(probes()).toBeGreaterThan(before))
  expect(await screen.findByText('No logs in Staging')).toBeTruthy()
  expect(screen.getByRole('button', { name: 'All environments' })).toBeTruthy()
  expect(screen.queryByText('No telemetry logs yet')).toBeNull()
})

test('a trace link lifts the environment the bar remembered', async () => {
  // "Open in Logs explorer" on a staging trace carries only `?trace=`; the
  // bar may still remember production.
  const production = {
    id: 1,
    name: 'Production',
    slug: 'production',
  } as EnvironmentResponse
  const requests = renderWithBar(
    {
      environment: production,
      all: false,
      source: 'remembered',
    } as ProjectEnvironmentContextValue['selection'],
    '/logs?trace=0123456789abcdef0123456789abcdef'
  )

  await waitFor(() => expect(requests.length).toBeGreaterThan(0))
  expect(
    requests.every(
      (url) =>
        !url.searchParams.has('environment_id') &&
        url.searchParams.get('trace_id') === '0123456789abcdef0123456789abcdef'
    )
  ).toBe(true)
})

test('the logs wait for the environment list before asking for any logs', async () => {
  // Before the list loads the bar cannot resolve `?env=staging`, so its
  // selection is empty; querying now would list every environment.
  const requests = renderWithBar(
    {
      environment: undefined,
      all: false,
      source: 'fallback',
    } as unknown as ProjectEnvironmentContextValue['selection'],
    '/logs?env=staging',
    () => logsResponse(1),
    { isPending: true }
  )

  await new Promise((resolve) => setTimeout(resolve, 50))
  expect(requests.length).toBe(0)
  expect(screen.queryByText('line 0')).toBeNull()
})

test('a failed environment list shows a retry instead of unfiltered logs', async () => {
  let retried = 0
  const requests = renderWithBar(
    {
      environment: undefined,
      all: false,
      source: 'fallback',
    } as unknown as ProjectEnvironmentContextValue['selection'],
    '/logs?env=staging',
    () => logsResponse(1),
    { isError: true, retry: () => void retried++ }
  )

  expect(await screen.findByText('Could not load environments')).toBeTruthy()
  fireEvent.click(screen.getByRole('button', { name: 'Retry' }))
  expect(retried).toBe(1)
  expect(requests.length).toBe(0)
})

test('the assistant is told which environment the logs show', async () => {
  renderWithBar(stagingSelection, '/logs?env=staging', () => logsResponse(1))

  await waitFor(() =>
    expect(screen.getByTestId('page-context').textContent).toContain(
      'Environment: "Staging" (environment id: 5).'
    )
  )
})

test('the assistant is not told every environment while a named one loads', async () => {
  renderWithBar(
    {
      environment: undefined,
      all: false,
      source: 'fallback',
    } as unknown as ProjectEnvironmentContextValue['selection'],
    '/logs?env=staging',
    () => logsResponse(1),
    { isPending: true }
  )

  await waitFor(() =>
    expect(screen.getByTestId('page-context').textContent).toContain(
      'Environment: the selected environment is still loading'
    )
  )
  expect(screen.getByTestId('page-context').textContent).not.toContain(
    'all environments'
  )
})

test('the assistant is told when the logs show every environment', async () => {
  renderWithBar(
    {
      environment: undefined,
      all: true,
      source: 'url',
    } as unknown as ProjectEnvironmentContextValue['selection'],
    '/logs?env=all',
    () => logsResponse(1)
  )

  await waitFor(() =>
    expect(screen.getByTestId('page-context').textContent).toContain(
      'Environment: all environments.'
    )
  )
})

test('a filtered empty environment checks the rest of the project with the same filters', async () => {
  // Network reports from a DSN with no environment carry none: the
  // environment view of `service=sentry.nel` is empty, the project is not.
  const requests = renderWithBar(
    stagingSelection,
    '/logs?env=staging&service=sentry.nel',
    emptyEnvironment(1)
  )

  expect(await screen.findByText('No logs in Staging')).toBeTruthy()
  expect(screen.getByRole('button', { name: 'All environments' })).toBeTruthy()
  expect(screen.queryByText('No logs found')).toBeNull()
  const probe = requests.find((url) => !url.searchParams.has('environment_id'))
  expect(probe?.searchParams.get('service_name')).toBe('sentry.nel')
})

test('filters that match nothing anywhere in the project still blame the filters', async () => {
  renderWithBar(
    stagingSelection,
    '/logs?env=staging&service=sentry.nel',
    emptyEnvironment(0)
  )

  expect(await screen.findByText('No logs found')).toBeTruthy()
  expect(screen.queryByText('No logs in Staging')).toBeNull()
})

const allSelection = {
  environment: undefined,
  all: true,
  source: 'url',
} as unknown as ProjectEnvironmentContextValue['selection']

test('every environment loads the logs while the environment list is still loading', async () => {
  const requests = renderWithBar(
    allSelection,
    '/logs?env=all&service=sentry.nel',
    () => logsResponse(1),
    { isPending: true }
  )

  expect(await screen.findByText('line 0')).toBeTruthy()
  expect(requests.some((url) => url.searchParams.has('environment_id'))).toBe(
    false
  )
})

test('every environment still shows the logs when the environment list fails', async () => {
  // A 403 or 503 on the list must not hide logs that need no environment.
  renderWithBar(
    allSelection,
    '/logs?env=all&service=sentry.nel',
    () => logsResponse(1),
    {
      isError: true,
    }
  )

  expect(await screen.findByText('line 0')).toBeTruthy()
  expect(screen.queryByText('Could not load environments')).toBeNull()
})

const rememberedAll = {
  environment: undefined,
  all: true,
  source: 'remembered',
} as unknown as ProjectEnvironmentContextValue['selection']

test('a remembered "all" does not stand in for an environment the URL names while the list loads', async () => {
  // Before the list loads the bar cannot resolve the URL's environment and
  // falls back to the remembered "All environments": querying now would
  // list every environment under a link that names one.
  for (const path of ['/logs?env=staging', '/logs?environment=5']) {
    const requests = renderWithBar(rememberedAll, path, () => logsResponse(1), {
      isPending: true,
    })
    await new Promise((resolve) => setTimeout(resolve, 50))
    expect(requests.length).toBe(0)
    expect(screen.queryByText('line 0')).toBeNull()
    cleanup()
  }
})

test('a remembered "all" with no environment in the URL loads without the list', async () => {
  const requests = renderWithBar(
    rememberedAll,
    '/logs?service=sentry.nel',
    () => logsResponse(1),
    { isPending: true }
  )

  expect(await screen.findByText('line 0')).toBeTruthy()
  expect(requests.some((url) => url.searchParams.has('environment_id'))).toBe(
    false
  )
})

test('a failed environment list still offers every environment', async () => {
  const selected: string[] = []
  renderWithBar(
    {
      environment: undefined,
      all: false,
      source: 'fallback',
    } as unknown as ProjectEnvironmentContextValue['selection'],
    '/logs?env=staging',
    () => logsResponse(1),
    { isError: true, select: (value: string) => void selected.push(value) }
  )

  expect(await screen.findByText('Could not load environments')).toBeTruthy()
  fireEvent.click(screen.getByRole('button', { name: 'All environments' }))
  expect(selected).toEqual(['all'])
})
