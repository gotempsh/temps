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
import { SsoLinkCard } from './SsoLinkCard'

installBrowserWindow()
afterEach(cleanup)

function card() {
  return (
    <QueryClientProvider client={new QueryClient()}>
      <SsoLinkCard />
    </QueryClientProvider>
  )
}

const linked = [
  {
    provider_id: 1,
    provider_name: 'Example SSO',
    linked_at: '2026-01-15T10:30:00Z',
  },
]

test('an account no provider holds back is not told it is protected', async () => {
  mockApi({
    'GET /users/me/sso-link': () =>
      jsonResponse({
        identities: linked,
        withheld: [],
      }),
  })
  const view = render(card())
  expect(await view.findByText('Example SSO')).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Allow next link' })).toBeNull()
  expect(view.queryByText(/confirms admin access/)).toBeNull()
})

test('allowing a link names the one provider it is for', async () => {
  const bodies: unknown[] = []
  mockApi({
    'GET /users/me/sso-link': () =>
      jsonResponse({
        identities: linked,
        withheld: [
          {
            provider_id: 2,
            provider_name: 'Contractor directory',
            link_allowed_until: null,
          },
          {
            provider_id: 3,
            provider_name: 'Partner directory',
            link_allowed_until: '2026-01-15T11:30:00Z',
          },
        ],
      }),
    'POST /users/me/sso-link/allow': async (request) => {
      bodies.push(await request.json())
      return jsonResponse({
        provider_id: 2,
        provider_name: 'Contractor directory',
        link_allowed_until: '2026-01-15T11:30:00Z',
      })
    },
  })
  const view = render(card())
  const buttons = await view.findAllByRole('button', {
    name: 'Allow next link',
  })
  expect(buttons).toHaveLength(2)
  // Only the provider that was allowed says so.
  expect(view.getAllByText(/^Allowed until/)).toHaveLength(1)

  await act(async () => {
    fireEvent.click(buttons[0])
  })
  await waitFor(() => expect(bodies).toEqual([{ provider_id: 2 }]))
})

test('a failed refresh keeps the loaded identities and says it failed', async () => {
  let fail = false
  mockApi({
    'GET /users/me/sso-link': () =>
      fail
        ? jsonResponse(
            {
              title: 'Internal Server Error',
              status: 500,
              detail: 'The sign-in links could not be read.',
            },
            500
          )
        : jsonResponse({
            identities: linked,
            withheld: [],
          }),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <SsoLinkCard />
    </QueryClientProvider>
  )
  expect(await view.findByText('Example SSO')).toBeTruthy()

  fail = true
  await act(async () => {
    await client.refetchQueries()
  })
  await waitFor(() =>
    expect(view.getByText('The sign-in links could not be read.')).toBeTruthy()
  )
  expect(view.getByText('Could not refresh your sign-in links.')).toBeTruthy()
  expect(view.getByText('Example SSO')).toBeTruthy()
})

test('a failed refresh without a server explanation still says it failed', async () => {
  let fail = false
  mockApi({
    'GET /users/me/sso-link': () =>
      fail
        ? jsonResponse({ title: 'Internal Server Error', status: 500 }, 500)
        : jsonResponse({
            identities: linked,
            withheld: [],
          }),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <SsoLinkCard />
    </QueryClientProvider>
  )
  expect(await view.findByText('Example SSO')).toBeTruthy()

  fail = true
  await act(async () => {
    await client.refetchQueries()
  })
  await waitFor(() =>
    expect(view.getByText('Could not refresh your sign-in links.')).toBeTruthy()
  )
  expect(view.getByText('Example SSO')).toBeTruthy()
})
