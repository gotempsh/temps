// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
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
      last_seen_at: '2026-01-16T08:00:00Z',
      sso_provider_id: null,
      sso_provider_name: null,
      current: true,
    },
    {
      id: 2,
      created_at: null,
      expires_at: '2026-01-22T10:30:00Z',
      last_seen_at: '2026-01-16T08:00:00Z',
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

test('a failed refresh keeps the sessions on screen and says it failed', async () => {
  let fail = false
  mockApi({
    'GET /users/me/sessions': () =>
      fail
        ? jsonResponse({ title: 'Internal Server Error', status: 500 }, 500)
        : jsonResponse(sessions),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <SessionsCard />
    </QueryClientProvider>
  )
  expect(await view.findByText('This browser')).toBeTruthy()

  fail = true
  await act(async () => {
    await client.refetchQueries()
  })
  await waitFor(() =>
    expect(view.getByText('Could not refresh your sessions.')).toBeTruthy()
  )
  expect(view.getByText('This browser')).toBeTruthy()
  expect(view.getByRole('button', { name: 'Sign out' })).toBeTruthy()
})

test('a session that already ended leaves the list when signing it out fails', async () => {
  let ended = false
  mockApi({
    'GET /users/me/sessions': () =>
      jsonResponse(
        ended
          ? { ...sessions, items: sessions.items.slice(0, 1), total: 1 }
          : sessions
      ),
    'DELETE /users/me/sessions/2': () =>
      jsonResponse({ title: 'Session Not Found', status: 404 }, 404),
  })
  const view = render(card())
  const signOut = await view.findByRole('button', { name: 'Sign out' })
  // It ends elsewhere while the page is open.
  ended = true
  await act(async () => {
    fireEvent.click(signOut)
  })
  const dialog = await view.findByRole('alertdialog')
  await act(async () => {
    fireEvent.click(within(dialog).getByRole('button', { name: 'Sign out' }))
  })
  await waitFor(() =>
    expect(view.queryByRole('button', { name: 'Sign out' })).toBeNull()
  )
  expect(view.getByText('This browser')).toBeTruthy()
})

test('says when each session was last used, and moves on when the list is read again', async () => {
  const start = Date.now()
  const lastUsed = new Date(start - 23 * 60 * 60 * 1000)
  const list = {
    ...sessions,
    total: 1,
    items: [{ ...sessions.items[0], last_seen_at: lastUsed.toISOString() }],
  }
  mockApi({ 'GET /users/me/sessions': () => jsonResponse(list) })
  const client = new QueryClient()
  const view = render(
    <QueryClientProvider client={client}>
      <SessionsCard />
    </QueryClientProvider>
  )
  expect((await view.findByText(/Last used/)).textContent).toContain('ago')

  const clock = spyOn(Date, 'now').mockReturnValue(start + 2 * 60 * 60 * 1000)
  try {
    await act(() => client.refetchQueries())
    await waitFor(() =>
      expect(view.getByText(/Last used/).textContent).toBe(
        `Last used ${lastUsed.toLocaleDateString()}`
      )
    )
  } finally {
    clock.mockRestore()
  }
})
