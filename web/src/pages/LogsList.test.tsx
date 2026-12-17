// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render, waitFor } from '@testing-library/react'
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
  path = '/logs?env=staging'
) {
  const requests: URL[] = []
  client.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      (input: RequestInfo | URL) => {
        const url = new URL(input instanceof Request ? input.url : input)
        if (url.pathname.endsWith('/otel/logs')) requests.push(url)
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
