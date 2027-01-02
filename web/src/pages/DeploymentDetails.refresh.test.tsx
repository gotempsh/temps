// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, cleanup, render } from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import {
  AiAssistantContext,
  type AiAssistantValue,
} from '@/components/ai/AiAssistantContext-shared'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { DeploymentDetails } from './DeploymentDetails'

installBrowserWindow()
afterEach(cleanup)

const ASSISTANT = {
  isOpen: false,
  open: () => {},
  setPageContext: () => {},
  setCurrentProject: () => {},
} as unknown as AiAssistantValue

const deployment = {
  id: 9,
  project_id: 7,
  environment_id: 3,
  status: 'running',
  is_current: false,
  created_at: '2026-01-01T00:00:00Z',
  url: 'hello-1.example.test',
  environment: {
    id: 3,
    name: 'production',
    slug: 'production',
    domains: [],
  },
}

function open(respond: () => Response) {
  mockApi({ 'GET /projects/7/deployments/9': () => respond() })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/deployments/9']}>
        <AiAssistantContext.Provider value={ASSISTANT}>
          <BreadcrumbProvider>
            <Routes>
              <Route
                path="/deployments/:deploymentId"
                element={
                  <DeploymentDetails
                    project={
                      {
                        id: 7,
                        slug: 'hello',
                        name: 'hello',
                        source_type: 'manual',
                      } as unknown as ProjectResponse
                    }
                  />
                }
              />
            </Routes>
          </BreadcrumbProvider>
        </AiAssistantContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  return { view, client }
}

const serverDown = (): Response => {
  throw new TypeError('Failed to fetch')
}

test('a failed refresh keeps the deployment on screen with a note', async () => {
  let respond = () => jsonResponse(deployment)
  const { view, client } = open(() => respond())
  await view.findAllByText('production')
  expect(view.getByText('Live')).toBeTruthy()

  respond = serverDown
  await act(() => client.refetchQueries())
  await view.findByText(/Latest deployment status unavailable/)
  expect(view.getAllByText('production').length).toBeGreaterThan(0)
  expect(view.queryByText('Failed to load deployment details')).toBeNull()
  expect(view.queryByText('Live')).toBeNull()

  // Gone is an answer about the deployment, not an outage.
  respond = () => jsonResponse({ title: 'Not Found' }, 404)
  await act(() => client.refetchQueries())
  await view.findByText('Failed to load deployment details')
})

test('a deployment that never loaded shows the full error', async () => {
  const { view } = open(serverDown)
  await view.findByText('Failed to load deployment details')
  expect(view.queryByText(/Latest deployment status unavailable/)).toBeNull()
})
