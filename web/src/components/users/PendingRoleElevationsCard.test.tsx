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
