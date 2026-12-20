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
} from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { PendingRoleElevationsCard } from './PendingRoleElevationsCard'

installBrowserWindow()
afterEach(cleanup)

function card() {
  return (
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <PendingRoleElevationsCard enabled />
    </QueryClientProvider>
  )
}

test('a failed read says so and can be retried, instead of looking empty', async () => {
  let fail = true
  const api = mockApi({
    'GET /users/sso-role-elevations': () =>
      fail
        ? jsonResponse(
            {
              title: 'Internal Server Error',
              status: 500,
              detail: 'The role requests could not be read.',
            },
            500
          )
        : jsonResponse({ items: [], total: 0, page: 1, page_size: 20 }),
  })
  const view = render(card())
  expect(
    await view.findByText('The role requests could not be read.')
  ).toBeTruthy()

  fail = false
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Retry' }))
  })
  await waitFor(() =>
    expect(view.queryByText('The role requests could not be read.')).toBeNull()
  )
  expect(
    api.calls.filter((call) => call.path === '/users/sso-role-elevations')
      .length
  ).toBe(2)
})

test('a failed refresh keeps the loaded requests and offers a retry', async () => {
  let fail = false
  mockApi({
    'GET /users/sso-role-elevations': () =>
      fail
        ? jsonResponse(
            {
              title: 'Internal Server Error',
              status: 500,
              detail: 'The role requests could not be read.',
            },
            500
          )
        : jsonResponse({
            items: [
              {
                user_id: 4,
                user_name: 'Pat',
                user_email: 'pat@example.test',
                provider_id: 2,
                provider_name: 'Example SSO',
                requested_role: 'admin',
                granted_role: 'user',
                requested_at: '2026-01-15T10:30:00Z',
              },
            ],
            total: 1,
            page: 1,
            page_size: 20,
          }),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <PendingRoleElevationsCard enabled />
    </QueryClientProvider>
  )
  expect(await view.findByText('Pat')).toBeTruthy()

  fail = true
  await act(async () => {
    await client.refetchQueries()
  })
  await waitFor(() =>
    expect(view.getByText('The role requests could not be read.')).toBeTruthy()
  )
  expect(view.getByText('Pat')).toBeTruthy()
  expect(view.getByRole('button', { name: 'Confirm' })).toBeTruthy()
  expect(view.getByRole('button', { name: 'Retry' })).toBeTruthy()
})

test('a failed refresh of an empty list says so and offers a retry', async () => {
  let fail = false
  mockApi({
    'GET /users/sso-role-elevations': () =>
      fail
        ? jsonResponse({ title: 'Internal Server Error', status: 500 }, 500)
        : jsonResponse({ items: [], total: 0, page: 1, page_size: 20 }),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <PendingRoleElevationsCard enabled />
    </QueryClientProvider>
  )
  await waitFor(() => expect(client.isFetching()).toBe(0))
  expect(view.queryByText('Role requests from single sign-on')).toBeNull()

  fail = true
  await act(async () => {
    await client.refetchQueries()
  })
  await waitFor(() =>
    expect(view.getByText('Could not refresh the role requests.')).toBeTruthy()
  )
  expect(view.getByRole('button', { name: 'Retry' })).toBeTruthy()
})
