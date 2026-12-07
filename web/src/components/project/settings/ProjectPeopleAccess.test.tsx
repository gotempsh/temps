// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { MemoryRouter } from 'react-router'
import {
  getMyProjectAccessOptions,
  listProjectAccessQueryKey,
  listProjectPeopleOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  MyProjectAccessResponse,
  ProjectPeopleResponse,
} from '@/api/client/types.gen'
import { ProjectPeopleAccess } from './ProjectPeopleAccess'
import {
  invalidateProjectAccess,
  lookupQueryFor,
} from './ProjectPeopleAccess-shared'

const people: ProjectPeopleResponse = {
  project_id: 2,
  restricted: true,
  created_by: { id: 1, name: 'Ana' },
  people: [
    {
      user: { id: 1, name: 'Ana' },
      role: 'owner',
      direct_role: 'owner',
      granted_by: null,
      teams: [],
      since: '2026-12-01T00:00:00Z',
    },
    {
      user: { id: 7, name: 'Bo' },
      role: 'deployer',
      direct_role: 'viewer',
      granted_by: { id: 1, name: 'Ana' },
      teams: [{ team_id: 4, team_name: 'Operations', role: 'deployer' }],
      since: '2026-12-02T00:00:00Z',
    },
  ],
  total: 2,
  page: 1,
  page_size: 20,
}

function me(
  overrides: Partial<MyProjectAccessResponse> = {}
): MyProjectAccessResponse {
  return {
    project_id: 2,
    restricted: true,
    role: 'owner',
    permissions: ['projects:read', 'projects:write'],
    can_manage_access: true,
    is_creator: true,
    is_instance_admin: false,
    ...overrides,
  }
}

function render(access: MyProjectAccessResponse, list: ProjectPeopleResponse) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(
    getMyProjectAccessOptions({ path: { project_id: 2 } }).queryKey,
    access
  )
  client.setQueryData(
    listProjectPeopleOptions({
      path: { project_id: 2 },
      query: { page: 1, page_size: 20 },
    }).queryKey,
    list
  )
  const markup = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <ProjectPeopleAccess projectId={2} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  client.clear()
  return markup
}

test('owners see the share form, names, who shared and team access', () => {
  const markup = render(me(), people)
  expect(markup).toContain('Email or name')
  expect(markup).toContain('>Share<')
  expect(markup).toContain('aria-label="People with access"')
  expect(markup).toContain('Shared by Ana')
  expect(markup).toContain('Through Operations (deployer)')
  expect(markup).toContain('aria-label="Remove access for Bo"')
})

test('people without the right to share see the list but no controls', () => {
  const markup = render(
    me({ role: 'viewer', can_manage_access: false, is_creator: false }),
    people
  )
  expect(markup).toContain(
    'Only owners and admins of this service can share it.'
  )
  expect(markup).not.toContain('Email or name')
  expect(markup).not.toContain('Remove access for')
  expect(markup).toContain('Bo')
})

test('an open project says it is not shared yet and who created it', () => {
  const markup = render(me({ restricted: false }), {
    ...people,
    restricted: false,
    people: [],
    total: 0,
  })
  expect(markup).toContain('Not shared with anyone yet')
  expect(markup).toContain('Created by Ana.')
  expect(markup).toContain('You stay its owner.')
})

test('an email is looked up by email, anything else by exact name', () => {
  expect(lookupQueryFor(' ana@example.com ')).toEqual({
    email: 'ana@example.com',
  })
  expect(lookupQueryFor('Ana Ruiz')).toEqual({ name: 'Ana Ruiz' })
})

test('a change refreshes every page of people, your access and team grants, of that project only', async () => {
  const client = new QueryClient()
  const pageKey = (project_id: number, page: number) =>
    listProjectPeopleOptions({
      path: { project_id },
      query: { page, page_size: 20 },
    }).queryKey
  const meKey = getMyProjectAccessOptions({ path: { project_id: 2 } }).queryKey
  const grantsKey = listProjectAccessQueryKey({ path: { project_id: 2 } })
  const keys = [pageKey(2, 1), pageKey(2, 2), meKey, grantsKey]
  for (const key of [...keys, pageKey(3, 1)]) client.setQueryData(key, {})

  await invalidateProjectAccess(client, 2)

  for (const key of keys) {
    expect(client.getQueryState(key)?.isInvalidated).toBe(true)
  }
  expect(client.getQueryState(pageKey(3, 1))?.isInvalidated).toBe(false)
  client.clear()
})
