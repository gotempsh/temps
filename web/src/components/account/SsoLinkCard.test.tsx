// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, cleanup, render, waitFor } from '@testing-library/react'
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
        link_allowed_until: null,
        link_requires_permission: false,
      }),
  })
  const view = render(card())
  expect(await view.findByText('Example SSO')).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Allow next link' })).toBeNull()
  expect(view.queryByText(/confirms admin access/)).toBeNull()
})

test('the protection is described as the confirming providers’ only', async () => {
  mockApi({
    'GET /users/me/sso-link': () =>
      jsonResponse({
        identities: linked,
        link_allowed_until: null,
        link_requires_permission: true,
      }),
  })
  const view = render(card())
  expect(
    await view.findByRole('button', { name: 'Allow next link' })
  ).toBeTruthy()
  expect(
    view.getByText(
      'A provider that confirms admin access links to this account only after you allow the next link.'
    )
  ).toBeTruthy()
  expect(view.queryByText(/^Administrator accounts are not linked/)).toBeNull()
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
            link_allowed_until: null,
            link_requires_permission: false,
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
            link_allowed_until: null,
            link_requires_permission: false,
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
