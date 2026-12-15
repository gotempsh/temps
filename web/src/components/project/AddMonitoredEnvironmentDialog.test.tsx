// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import type { EnvironmentResponse, ProjectResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { monitoredEnvironmentBranch } from '@/lib/monitored-environment'
import { AddMonitoredEnvironmentDialog } from './AddMonitoredEnvironmentDialog'

installBrowserWindow()
afterEach(cleanup)

const project = {
  id: 7,
  slug: 'monitored-app',
  name: 'Monitored app',
  main_branch: 'main',
  source_type: 'external',
} as ProjectResponse

function renderDialog(
  onCreated: (env: EnvironmentResponse) => void = () => {}
) {
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <AddMonitoredEnvironmentDialog
        project={project}
        open
        onOpenChange={() => {}}
        onCreated={onCreated}
      />
    </QueryClientProvider>
  )
}

test('an environment is added with only a name, then its DSN is created in place', async () => {
  const created: unknown[] = []
  const dsnRequests: unknown[] = []
  const api = mockApi({
    'POST /projects/7/environments': async (request) => {
      created.push(await request.json())
      return jsonResponse({ id: 12, name: 'staging', slug: 'staging' })
    },
    'GET /projects/7/environments': () => jsonResponse([]),
    'POST /projects/7/dsns/get-or-create': async (request) => {
      dsnRequests.push(await request.json())
      return jsonResponse({
        id: 4,
        project_id: 7,
        environment_id: 12,
        dsn: 'https://public@errors.example.com/7',
        public_key: 'public',
        name: 'staging',
        is_active: true,
        event_count: 0,
        created_at: '2026-01-01T00:00:00Z',
      })
    },
  })
  const selected: string[] = []
  renderDialog((environment) => selected.push(environment.slug))

  // A monitored project is never built: there is no branch to ask for.
  expect(screen.queryByText(/branch/i)).toBeNull()
  fireEvent.change(screen.getByLabelText('Environment name'), {
    target: { value: ' staging ' },
  })
  fireEvent.click(screen.getByRole('button', { name: 'Add environment' }))

  await waitFor(() => expect(created).toHaveLength(1))
  expect(created[0]).toEqual({ name: 'staging', branch: 'main' })
  await screen.findByText('staging is ready')
  await waitFor(() => expect(selected).toEqual(['staging']))

  fireEvent.click(screen.getByRole('button', { name: 'Create DSN' }))
  await screen.findByText('https://public@errors.example.com/7')
  expect(dsnRequests).toEqual([{ environment_id: 12 }])
  expect(api.called('POST', '/projects/7/dsns/get-or-create')).toBe(true)
})

test('an empty name is refused before anything is sent', async () => {
  const api = mockApi({})
  renderDialog()
  fireEvent.click(screen.getByRole('button', { name: 'Add environment' }))
  await screen.findByText('Environment name is required')
  expect(api.calls).toHaveLength(0)
})

test('the branch sent is the project main branch, or main without one', () => {
  expect(monitoredEnvironmentBranch(project)).toBe('main')
  expect(monitoredEnvironmentBranch({ ...project, main_branch: 'trunk' })).toBe(
    'trunk'
  )
  expect(
    monitoredEnvironmentBranch({
      ...project,
      main_branch: '',
    } as ProjectResponse)
  ).toBe('main')
})
