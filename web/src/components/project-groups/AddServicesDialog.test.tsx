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
import type { ProjectGroupResponse } from '@/api/client'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { installBrowserWindow } from '@/test/dom'
import { AddServicesDialog } from './AddServicesDialog'

installBrowserWindow()
afterEach(cleanup)

const STAMP = '2026-01-01T00:00:00Z'

function service(id: number, name: string) {
  return { id, name, slug: name, created_at: STAMP, updated_at: STAMP }
}

function group(id: number, name: string, members: number[]) {
  return {
    id,
    name,
    slug: name.toLowerCase(),
    description: null,
    projects: members.map((member) => service(member, `svc-${member}`)),
    created_at: STAMP,
    updated_at: STAMP,
  } as unknown as ProjectGroupResponse
}

const SHOP = group(1, 'Shop', [9])
const BACKOFFICE = group(2, 'Backoffice', [])

test('a service of another project is added with a move, a standalone one without', async () => {
  const moves: Record<string, string | null> = {}
  const added = (request: Request) => {
    const url = new URL(request.url)
    moves[url.pathname.replace(/^\/api/, '')] = url.searchParams.get('move')
    return jsonResponse(BACKOFFICE)
  }
  const api = mockApi({
    'GET /projects': () =>
      jsonResponse({
        projects: [service(3, 'web'), service(9, 'api')],
        total: 2,
        page: 1,
        per_page: 100,
      }),
    'GET /project-groups': () =>
      jsonResponse({
        groups: [SHOP, BACKOFFICE],
        page: 1,
        page_size: 100,
        total: 2,
      }),
    'PUT /project-groups/2/projects/3': added,
    'PUT /project-groups/2/projects/9': added,
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <AddServicesDialog group={BACKOFFICE} open onOpenChange={() => {}} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  const page = within(document.body)

  // The picker says what picking the service of another project does.
  await waitFor(() =>
    expect(page.getByText('In Shop · selecting it moves it here')).toBeTruthy()
  )
  for (const box of page.getAllByRole('checkbox')) {
    await act(async () => {
      fireEvent.click(box)
    })
  }
  await act(async () => {
    fireEvent.click(page.getByRole('button', { name: 'Add 2 services' }))
  })
  await waitFor(() => expect(Object.keys(moves)).toHaveLength(2))

  expect(moves).toEqual({
    '/project-groups/2/projects/3': null,
    '/project-groups/2/projects/9': 'true',
  })
  api.restore()
})
