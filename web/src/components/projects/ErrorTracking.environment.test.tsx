// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { EnvironmentResponse, ProjectResponse } from '@/api/client'
import {
  AiAssistantContext,
  type AiAssistantValue,
} from '@/components/ai/AiAssistantContext-shared'
import {
  ProjectEnvironmentContext,
  type ProjectEnvironmentContextValue,
} from '@/components/project-frame/project-environment-context'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { ALL_ENVIRONMENTS } from '@/lib/project-environment-selection'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ErrorTracking } from './ErrorTracking'

installBrowserWindow()
afterEach(cleanup)

const production = {
  id: 3,
  name: 'production',
  slug: 'production',
} as EnvironmentResponse

function renderList(selected: string[]) {
  const bar = {
    environments: [production],
    isPending: false,
    isError: false,
    retry: () => {},
    scope: 'all',
    selection: { environment: production, all: false, source: 'default' },
    select: (value: string) => selected.push(value),
  } as unknown as ProjectEnvironmentContextValue
  render(
    <QueryClientProvider
      client={
        new QueryClient({
          defaultOptions: { queries: { retry: false, staleTime: Infinity } },
        })
      }
    >
      <MemoryRouter initialEntries={['/errors?filter=24hours']}>
        <AuthContext.Provider
          value={{
            user: {
              id: 1,
              name: 'Operator',
              username: 'operator',
              role: 'admin',
              avatar_url: '',
              mfa_enabled: false,
            },
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          <AiAssistantContext.Provider
            value={{ open: () => {} } as unknown as AiAssistantValue}
          >
            <ProjectEnvironmentContext.Provider value={bar}>
              <ErrorTracking
                project={{ id: 17, slug: 'demo' } as ProjectResponse}
              />
            </ProjectEnvironmentContext.Provider>
          </AiAssistantContext.Provider>
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

function stats() {
  return jsonResponse({
    start_time: '2026-01-01T00:00:00Z',
    end_time: '2026-01-02T00:00:00Z',
    error_groups: 0,
    error_groups_previous_period: 0,
    total_errors: 0,
    total_errors_change_percent: 0,
    total_errors_previous_period: 0,
  })
}

/** Groups stored with no environment (a DSN not tied to one) are only
 * listed for every environment: the production view says so. */
test('an empty environment names the groups elsewhere and switches to all of them', async () => {
  const reads: (string | null)[] = []
  mockApi({
    'GET /projects/17/has-error-groups': () =>
      jsonResponse({ has_error_groups: true }),
    'GET /projects/17/environments': () => jsonResponse([production]),
    'GET /projects/17/error-groups': (request) => {
      const environment = new URL(request.url).searchParams.get(
        'environment_id'
      )
      reads.push(environment)
      const total = environment === null ? 3 : 0
      return jsonResponse({
        data: [],
        pagination: {
          page: 1,
          page_size: 25,
          total_count: total,
          total_pages: total === 0 ? 0 : 1,
        },
      })
    },
    'GET /projects/17/error-dashboard-stats': stats,
    'GET /projects/17/deployments': () =>
      jsonResponse({ deployments: [], total: 0, page: 1, per_page: 50 }),
  })
  const selected: string[] = []
  renderList(selected)

  await screen.findByText('No unresolved errors in production')
  expect(
    screen.getByText(
      '3 groups match in other environments, or have none because their DSN is not tied to one.'
    )
  ).toBeTruthy()
  expect(reads).toContain('3')
  expect(reads).toContain(null)

  fireEvent.click(screen.getByRole('button', { name: 'All environments' }))
  expect(selected).toEqual([ALL_ENVIRONMENTS])
})

test('the count elsewhere is not read while the environment has groups', async () => {
  const reads: (string | null)[] = []
  mockApi({
    'GET /projects/17/has-error-groups': () =>
      jsonResponse({ has_error_groups: true }),
    'GET /projects/17/environments': () => jsonResponse([production]),
    'GET /projects/17/error-groups': (request) => {
      reads.push(new URL(request.url).searchParams.get('environment_id'))
      return jsonResponse({
        data: [
          {
            id: 1,
            project_id: 17,
            environment_id: 3,
            title: 'TypeError in checkout',
            error_type: 'TypeError',
            status: 'unresolved',
            total_count: 3,
            first_seen: '2026-01-01T00:00:00Z',
            last_seen: '2026-01-01T12:00:00Z',
            created_at: '2026-01-01T00:00:00Z',
            updated_at: '2026-01-01T12:00:00Z',
          },
        ],
        pagination: { page: 1, page_size: 25, total_count: 1, total_pages: 1 },
      })
    },
    'GET /projects/17/error-dashboard-stats': stats,
    'GET /projects/17/deployments': () =>
      jsonResponse({ deployments: [], total: 0, page: 1, per_page: 50 }),
  })
  renderList([])

  await screen.findByText('TypeError in checkout')
  expect(reads).toEqual(['3'])
  expect(screen.queryByText('No environment')).toBeNull()
})
