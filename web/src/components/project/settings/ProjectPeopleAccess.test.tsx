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
  assignableRoles,
  invalidateProjectAccess,
  lastPage,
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

function render(
  access: MyProjectAccessResponse | undefined,
  list: ProjectPeopleResponse,
  { refreshFailed = false }: { refreshFailed?: boolean } = {}
) {
  const client = new QueryClient({
    // retryOnMount off, so a seeded failure is rendered as a failure.
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
  const meKey = getMyProjectAccessOptions({ path: { project_id: 2 } }).queryKey
  if (access) {
    client.setQueryData(meKey, access)
  } else {
    // Failed to load: an errored query with no data.
    client
      .getQueryCache()
      .build(client, { queryKey: meKey })
      .setState({ status: 'error', error: new Error('access down') })
  }
  const peopleKey = listProjectPeopleOptions({
    path: { project_id: 2 },
    query: { page: 1, page_size: 20 },
  }).queryKey
  client.setQueryData(peopleKey, list)
  if (refreshFailed) {
    client
      .getQueryCache()
      .find({ queryKey: peopleKey })
      ?.setState({ status: 'error', error: new Error('down') })
  }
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

test('you may give and change roles up to your own; an instance administrator any', () => {
  expect(assignableRoles(me())).toEqual([
    'owner',
    'admin',
    'deployer',
    'viewer',
  ])
  expect(assignableRoles(me({ role: 'admin' }))).toEqual([
    'admin',
    'deployer',
    'viewer',
  ])
  expect(
    assignableRoles(me({ role: 'viewer', is_instance_admin: true }))
  ).toEqual(['owner', 'admin', 'deployer', 'viewer'])
  expect(assignableRoles(me({ can_manage_access: false }))).toEqual([])
  expect(assignableRoles(undefined)).toEqual([])
})

test('an admin cannot edit or remove an owner, and sees direct and effective roles apart', () => {
  const markup = render(me({ role: 'admin', is_creator: false }), people)
  expect(markup).not.toContain('Remove access for Ana')
  expect(markup).toContain('aria-label="Remove access for Bo"')
  expect(markup).toContain('Direct role. Effective:')
})

test('a failed refresh is reported on an open project too, keeping what was loaded', () => {
  const markup = render(
    me({ restricted: false }),
    { ...people, restricted: false, people: [], total: 0 },
    { refreshFailed: true }
  )
  expect(markup).toContain('Could not refresh people with access')
  expect(markup).toContain('Not shared with anyone yet')
  expect(markup).toContain('>Retry<')
})

test('the last page that exists after a removal', () => {
  expect(lastPage(20, 20)).toBe(1)
  expect(lastPage(21, 20)).toBe(2)
  expect(lastPage(0, 20)).toBe(1)
})

test('when your own access fails to load, the card says so and offers Retry, keeping the people', () => {
  const markup = render(undefined, people)
  expect(markup).toContain('Could not load your access')
  expect(markup).toContain('access down')
  expect(markup).toContain('Your role on this service could not be loaded.')
  expect(markup).not.toContain('Only owners and admins of this service')
  expect(markup).toContain('Bo')
})

test('a custom role that grants less than any fixed role is shown as custom', () => {
  const markup = render(me({ role: 'viewer', can_manage_access: false }), {
    ...people,
    people: [
      {
        ...people.people[1],
        role: null,
        teams: [{ team_id: 4, team_name: 'Operations', role: null }],
      },
    ],
    total: 1,
  })
  expect(markup).toContain('>custom<')
  expect(markup).toContain('Through Operations (custom)')
})
