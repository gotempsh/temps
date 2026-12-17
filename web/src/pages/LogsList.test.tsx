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
import { installBrowserWindow } from '@/test/dom'
import LogsList from './LogsList'

installBrowserWindow()
const originalConfig = client.getConfig()
afterEach(() => {
  cleanup()
  restoreApiClient(originalConfig)
})

/** Renders the logs page under a project bar and records every log query. */
function renderWithBar(
  selection: ProjectEnvironmentContextValue['selection'],
  path = '/logs?env=staging',
  respond?: (url: URL) => Response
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
