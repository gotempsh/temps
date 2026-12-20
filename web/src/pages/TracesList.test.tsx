// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, useLocation } from 'react-router'
import type { EnvironmentResponse, ProjectResponse } from '@/api/client'
import { client } from '@/api/client/client.gen'
import { restoreApiClient } from '@/test/api-client'
import {
  ProjectEnvironmentContext,
  type ProjectEnvironmentContextValue,
} from '@/components/project-frame/project-environment-context'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import {
  CONSOLE_MAX_SCROLL,
  ConsoleShell,
  NEAR_THE_END,
  expectOnlyConsoleScrolled,
} from '@/test/console-shell'
import { installBrowserWindow } from '@/test/dom'
import { installFakeScrollLayout } from '@/test/fake-scroll-layout'
import { ALL_ENVIRONMENTS } from '@/lib/project-environment-selection'
import TracesList from './TracesList'

installBrowserWindow()
const layout = installFakeScrollLayout()
const originalConfig = client.getConfig()
afterEach(() => {
  cleanup()
  restoreApiClient(originalConfig)
})

/** Shows the current query string, so the test can read the URL. */
function Location() {
  return <output data-testid="search">{useLocation().search}</output>
}

test('the traces list keeps the environment the bar put in the URL', async () => {
  const requests: URL[] = []
  client.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      (input: RequestInfo | URL) => {
        requests.push(new URL(input instanceof Request ? input.url : input))
        return new Promise<Response>(() => {})
      },
      { preconnect: fetch.preconnect }
    ),
  })
  const staging = {
    id: 5,
    name: 'staging',
    slug: 'staging',
  } as EnvironmentResponse
  const bar = {
    environments: [staging],
    selection: { environment: staging, all: false, source: 'url' },
    select: () => {},
  } as unknown as ProjectEnvironmentContextValue

  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={['/traces?env=staging&status=ERROR']}>
        <BreadcrumbProvider>
          <ProjectEnvironmentContext.Provider value={bar}>
            <TracesList
              project={{ id: 17, slug: 'synthetic' } as ProjectResponse}
            />
            <Location />
          </ProjectEnvironmentContext.Provider>
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )

  // The page rewrites its own filters into the URL; the bar's `env` stays.
  const search = () => view.getByTestId('search').textContent ?? ''
  await waitFor(() => expect(search()).toContain('status=ERROR'))
  expect(new URLSearchParams(search()).get('env')).toBe('staging')
  await waitFor(() =>
    expect(
      requests.some((url) => url.searchParams.get('environment_id') === '5')
    ).toBe(true)
  )
})

/** Renders the traces page for a service that has already received traces. */
function renderWithTraces(entry: string) {
  client.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      (input: RequestInfo | URL) => {
        const url = new URL(input instanceof Request ? input.url : input)
        if (url.pathname.endsWith('/otel/has-traces/17'))
          return Promise.resolve(Response.json({ has_traces: true }))
        return new Promise<Response>(() => {})
      },
      { preconnect: fetch.preconnect }
    ),
  })
  const bar = {
    environments: [],
    selection: { environment: null, all: true, source: 'default' },
    select: () => {},
  } as unknown as ProjectEnvironmentContextValue
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={[entry]}>
        <BreadcrumbProvider>
          <ProjectEnvironmentContext.Provider value={bar}>
            <ConsoleShell>
              <TracesList
                project={{ id: 17, slug: 'synthetic' } as ProjectResponse}
              />
            </ConsoleShell>
          </ProjectEnvironmentContext.Provider>
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('a link to #traces-setup opens the setup and scrolls to it even when traces exist', async () => {
  // The setup opens below the list, at the end of the page.
  layout.place('#traces-setup', NEAR_THE_END)
  const view = renderWithTraces('/traces#traces-setup')
  await waitFor(() =>
    expect(view.container.querySelector('#traces-setup')).not.toBeNull()
  )
  // The filter sync rewrites the URL without the hash on mount; the scroll
  // still has to happen, in the page and not the shell.
  await waitFor(() => expect(layout.scrolls.length).toBeGreaterThan(0))
  expectOnlyConsoleScrolled(layout, CONSOLE_MAX_SCROLL)
})

test('Setup opens the setup and scrolls the page to it, not the shell', async () => {
  layout.place('#traces-setup', NEAR_THE_END)
  const view = renderWithTraces('/traces')
  fireEvent.click(await view.findByRole('button', { name: 'Setup' }))
  await waitFor(() => expect(layout.scrolls.length).toBeGreaterThan(0))
  expectOnlyConsoleScrolled(layout, CONSOLE_MAX_SCROLL)
})

test('without the hash a service with traces keeps the setup closed', async () => {
  const view = renderWithTraces('/traces')
  // Give the has-traces probe time to answer before asserting absence.
  await new Promise((resolve) => setTimeout(resolve, 50))
  expect(view.container.querySelector('#traces-setup')).toBeNull()
})

// OTLP data from an app Temps does not run is stored project-wide, so an
// environment picker in its setup would change nothing.
test.each([
  { option: /Any language or framework/, label: 'any framework' },
  { option: /Next\.js/, label: 'a framework preset' },
])(
  'the OTLP setup for $label offers no environment picker and says the data is project-wide',
  async ({ option }) => {
    layout.place('#traces-setup', NEAR_THE_END)
    const view = renderWithTraces('/traces#traces-setup')
    fireEvent.click((await view.findAllByRole('button', { name: option }))[0])
    fireEvent.click(view.getByRole('button', { name: /^Continue/ }))
    await waitFor(() =>
      expect(view.container.textContent).toContain(
        'belong to the whole project'
      )
    )
    const setup = view.container.querySelector('#traces-setup')!
    expect(setup.textContent).not.toContain('Environment:')
    expect(within(setup as HTMLElement).queryByRole('combobox')).toBeNull()
  }
)

// A window Temps Cloud serves refuses an environment filter with a 400. The
// page must say so, not render the refusal as an empty list.
test('a refused trace query shows the server reason instead of "No traces found"', async () => {
  const reason =
    'Traces of project 17 in this time window are stored in Temps Cloud, which cannot filter them by environment 5.'
  client.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      (input: RequestInfo | URL) => {
        const url = new URL(input instanceof Request ? input.url : input)
        if (url.pathname.endsWith('/otel/has-traces/17'))
          return Promise.resolve(Response.json({ has_traces: true }))
        if (url.pathname.endsWith('/otel/trace-summaries'))
          return Promise.resolve(
            Response.json(
              {
                type: 'about:blank',
                title: 'Trace Filter Unavailable for Cloud Traces',
                status: 400,
                detail: reason,
              },
              {
                status: 400,
                headers: { 'content-type': 'application/problem+json' },
              }
            )
          )
        return new Promise<Response>(() => {})
      },
      { preconnect: fetch.preconnect }
    ),
  })
  const staging = {
    id: 5,
    name: 'staging',
    slug: 'staging',
  } as EnvironmentResponse
  const selected: string[] = []
  const bar = {
    environments: [staging],
    selection: { environment: staging, all: false, source: 'url' },
    select: (slug: string) => selected.push(slug),
  } as unknown as ProjectEnvironmentContextValue
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={['/traces?env=staging']}>
        <BreadcrumbProvider>
          <ProjectEnvironmentContext.Provider value={bar}>
            <TracesList
              project={{ id: 17, slug: 'synthetic' } as ProjectResponse}
            />
          </ProjectEnvironmentContext.Provider>
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )

  expect(await view.findByText('Could not load traces')).toBeTruthy()
  expect(view.container.textContent).toContain(reason)
  expect(view.container.textContent).not.toContain('No traces found')
  // Clearing the environment filter is one click away.
  fireEvent.click(view.getByRole('button', { name: 'All environments' }))
  expect(selected).toEqual([ALL_ENVIRONMENTS])
})

// A refresh that fails keeps the rows already loaded, under the reason, so
// the operator can still open them.
const loadedTraceId = 'a1b2c3d4e5f60718293a4b5c6d7e8f90'
test.each([
  {
    // A trace search over a fixed window: Refresh asks the same query again.
    label: 'a trace search over a custom range',
    entry: `/traces?q=${loadedTraceId}&range=${encodeURIComponent(
      'custom:2026-01-01T00:00:00.000Z/2026-01-02T00:00:00.000Z'
    )}`,
  },
  {
    // A custom range with no search: the window cannot move, so Refresh
    // must ask the same query again (before, it asked nothing).
    label: 'a custom range',
    entry: `/traces?range=${encodeURIComponent(
      'custom:2026-01-01T00:00:00.000Z/2026-01-02T00:00:00.000Z'
    )}`,
  },
  {
    // The default 24h range: Refresh re-anchors it on now, a new query.
    label: 'the default 24h range',
    entry: '/traces',
  },
])(
  'a failed refresh keeps the loaded traces visible under the reason ($label)',
  async ({ entry }) => {
    const traceId = loadedTraceId
    let summaries = 0
    client.setConfig({
      baseUrl: 'https://console.example.test/api',
      fetch: Object.assign(
        (input: RequestInfo | URL) => {
          const url = new URL(input instanceof Request ? input.url : input)
          if (url.pathname.endsWith('/otel/has-traces/17'))
            return Promise.resolve(Response.json({ has_traces: true }))
          if (url.pathname.endsWith('/otel/trace-summaries')) {
            summaries += 1
            if (summaries === 1)
              return Promise.resolve(
                Response.json({
                  data: [
                    {
                      trace_id: traceId,
                      root_span_name: 'GET /synthetic',
                      service_name: 'synthetic-api',
                      kind: 'server',
                      status_code: 'OK',
                      duration_ms: 12,
                      span_count: 3,
                      error_count: 0,
                      start_time: '2026-01-01T00:00:00Z',
                    },
                  ],
                  total: 1,
                })
              )
            return Promise.resolve(
              Response.json(
                {
                  type: 'about:blank',
                  title: 'Service Unavailable',
                  status: 503,
                  detail: 'The trace store is temporarily unavailable.',
                },
                {
                  status: 503,
                  headers: { 'content-type': 'application/problem+json' },
                }
              )
            )
          }
          return new Promise<Response>(() => {})
        },
        { preconnect: fetch.preconnect }
      ),
    })
    const bar = {
      environments: [],
      selection: { environment: null, all: true, source: 'default' },
      select: () => {},
    } as unknown as ProjectEnvironmentContextValue
    const view = render(
      <QueryClientProvider
        client={
          new QueryClient({ defaultOptions: { queries: { retry: false } } })
        }
      >
        <MemoryRouter initialEntries={[entry]}>
          <BreadcrumbProvider>
            <ProjectEnvironmentContext.Provider value={bar}>
              <TracesList
                project={{ id: 17, slug: 'synthetic' } as ProjectResponse}
              />
            </ProjectEnvironmentContext.Provider>
          </BreadcrumbProvider>
        </MemoryRouter>
      </QueryClientProvider>
    )

    expect(await view.findByText('GET /synthetic')).toBeTruthy()
    await waitFor(() =>
      expect(
        (view.getByRole('button', { name: 'Refresh' }) as HTMLButtonElement)
          .disabled
      ).toBe(false)
    )
    fireEvent.click(view.getByRole('button', { name: 'Refresh' }))
    expect(await view.findByText('Could not load traces')).toBeTruthy()
    expect(view.container.textContent).toContain(
      'The trace store is temporarily unavailable.'
    )
    expect(view.getByText('GET /synthetic')).toBeTruthy()
  }
)

// A refresh refused because the viewer lost access to the project (403)
// clears the rows they may no longer read, and their count, instead of
// keeping them under the error as a passing failure would.
test.each([
  { label: 'the default 24h range', entry: '/traces' },
  {
    label: 'a custom range',
    entry: `/traces?range=${encodeURIComponent(
      'custom:2026-01-01T00:00:00.000Z/2026-01-02T00:00:00.000Z'
    )}`,
  },
])(
  'a refresh refused for lost access clears the loaded traces ($label)',
  async ({ entry }) => {
    let summaries = 0
    client.setConfig({
      baseUrl: 'https://console.example.test/api',
      fetch: Object.assign(
        (input: RequestInfo | URL) => {
          const url = new URL(input instanceof Request ? input.url : input)
          if (url.pathname.endsWith('/otel/has-traces/17'))
            return Promise.resolve(Response.json({ has_traces: true }))
          if (url.pathname.endsWith('/otel/trace-summaries')) {
            summaries += 1
            if (summaries === 1)
              return Promise.resolve(
                Response.json({
                  data: [
                    {
                      trace_id: loadedTraceId,
                      root_span_name: 'GET /synthetic',
                      service_name: 'synthetic-api',
                      kind: 'server',
                      status_code: 'OK',
                      duration_ms: 12,
                      span_count: 3,
                      error_count: 0,
                      start_time: '2026-01-01T00:00:00Z',
                    },
                  ],
                  total: 1,
                })
              )
            return Promise.resolve(
              Response.json(
                {
                  type: 'about:blank',
                  title: 'Forbidden',
                  status: 403,
                  detail: 'You no longer have access to project 17.',
                },
                {
                  status: 403,
                  headers: { 'content-type': 'application/problem+json' },
                }
              )
            )
          }
          return new Promise<Response>(() => {})
        },
        { preconnect: fetch.preconnect }
      ),
    })
    const bar = {
      environments: [],
      selection: { environment: null, all: true, source: 'default' },
      select: () => {},
    } as unknown as ProjectEnvironmentContextValue
    const view = render(
      <QueryClientProvider
        client={
          new QueryClient({ defaultOptions: { queries: { retry: false } } })
        }
      >
        <MemoryRouter initialEntries={[entry]}>
          <BreadcrumbProvider>
            <ProjectEnvironmentContext.Provider value={bar}>
              <TracesList
                project={{ id: 17, slug: 'synthetic' } as ProjectResponse}
              />
            </ProjectEnvironmentContext.Provider>
          </BreadcrumbProvider>
        </MemoryRouter>
      </QueryClientProvider>
    )

    expect(await view.findByText('GET /synthetic')).toBeTruthy()
    expect(view.container.textContent).toContain('1 trace')
    await waitFor(() =>
      expect(
        (view.getByRole('button', { name: 'Refresh' }) as HTMLButtonElement)
          .disabled
      ).toBe(false)
    )
    fireEvent.click(view.getByRole('button', { name: 'Refresh' }))
    expect(await view.findByText('Could not load traces')).toBeTruthy()
    expect(view.container.textContent).toContain(
      'You no longer have access to project 17.'
    )
    expect(view.queryByText('GET /synthetic')).toBeNull()
    expect(view.container.textContent).not.toContain('1 trace')
  }
)
