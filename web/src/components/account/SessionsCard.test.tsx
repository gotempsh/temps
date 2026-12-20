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
import { SessionsCard } from './SessionsCard'

installBrowserWindow()
afterEach(cleanup)

const sessions = {
  items: [
    {
      id: 1,
      created_at: '2026-01-15T10:30:00Z',
      expires_at: '2026-01-22T10:30:00Z',
      sso_provider_id: null,
      sso_provider_name: null,
      current: true,
    },
    {
      id: 2,
      created_at: null,
      expires_at: '2026-01-22T10:30:00Z',
      sso_provider_id: 3,
      sso_provider_name: 'Example SSO',
      current: false,
    },
  ],
  total: 2,
  page: 1,
  page_size: 20,
}

function card() {
  return (
    <QueryClientProvider client={new QueryClient()}>
      <SessionsCard />
    </QueryClientProvider>
  )
}

test('signing out another session asks first, then signs out only that one', async () => {
  const api = mockApi({
    'GET /users/me/sessions': () => jsonResponse(sessions),
    'DELETE /users/me/sessions/2': () => jsonResponse({ sessions_revoked: 1 }),
  })
  const view = render(card())
  const signOut = await view.findByRole('button', { name: 'Sign out' })
  await act(async () => {
    fireEvent.click(signOut)
  })
  expect(
    await view.findByText('Sign out the Single sign-on (Example SSO) session?')
  ).toBeTruthy()
  expect(api.called('DELETE', '/users/me/sessions/2')).toBe(false)

  const confirm = view
    .getAllByRole('button', { name: 'Sign out' })
    .find((button) => button.closest('[role="alertdialog"]'))
  expect(confirm).toBeTruthy()
  await act(async () => {
    fireEvent.click(confirm as HTMLElement)
  })
  await waitFor(() =>
    expect(api.called('DELETE', '/users/me/sessions/2')).toBe(true)
  )
})

test('signing out every other browser asks first', async () => {
  const api = mockApi({
    'GET /users/me/sessions': () => jsonResponse(sessions),
  })
  const view = render(card())
  const others = await view.findByRole('button', { name: 'Sign out others' })
  await waitFor(() =>
    expect((others as HTMLButtonElement).disabled).toBe(false)
  )
  await act(async () => {
    fireEvent.click(others)
  })
  expect(
    await view.findByText('Sign out every session but this browser?')
  ).toBeTruthy()
  expect(api.called('POST', '/users/me/sessions/revoke-others')).toBe(false)
})
