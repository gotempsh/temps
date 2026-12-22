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
                request_id: '0b7f3f2e-8f0c-4a55-9b6e-2a1c4d5e6f70',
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

/** The card with Pat's request open, and what the server got and answers. */
function pendingRequest(decide: (path: string, attempt: number) => Response): {
  view: ReturnType<typeof render>
  decided: string[]
  /** How often the list was read. */
  listed: () => number
} {
  const decided: string[] = []
  let requestId = 'request-seen'
  const answer = async (request: Request) => {
    const path = new URL(request.url).pathname.replace(/^\/api/, '')
    decided.push(`${request.method} ${path}`)
    const response = decide(path, decided.length)
    // Whatever the decision, a later sign-in has replaced the request.
    requestId = 'request-newer'
    return response
  }
  const api = mockApi({
    'GET /users/sso-role-elevations': () =>
      jsonResponse({
        items: [
          {
            user_id: 4,
            request_id: requestId,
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
    'POST /users/4/sso-role-elevation/request-seen/confirm': answer,
    'POST /users/4/sso-role-elevation/request-newer/confirm': answer,
    'DELETE /users/4/sso-role-elevation/request-seen': answer,
    'DELETE /users/4/sso-role-elevation/request-newer': answer,
    'POST /auth/step-up': () => jsonResponse({}),
  })
  const listed = () =>
    api.calls.filter((call) => call.path === '/users/sso-role-elevations')
      .length
  return { view: render(card()), decided, listed }
}

const REPLACED = {
  type: 'https://temps.sh/probs/role-request-replaced',
  title: 'Role Request Replaced',
  status: 409,
  detail: 'The request was replaced by a newer one.',
}

test('a decision names the request on screen, and a replaced one is reloaded', async () => {
  const { view, decided, listed } = pendingRequest(() =>
    jsonResponse(REPLACED, 409)
  )
  await view.findByText('Pat')
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Confirm' }))
  })
  await waitFor(() =>
    expect(decided).toEqual([
      'POST /users/4/sso-role-elevation/request-seen/confirm',
    ])
  )
  // The refused decision reloads the list; the next one is on the new request.
  const dismiss = view.getByRole('button', { name: 'Dismiss' })
  await waitFor(() => {
    expect(dismiss.hasAttribute('disabled')).toBe(false)
    expect(listed()).toBe(2)
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Dismiss' }))
  })
  await waitFor(() =>
    expect(decided[decided.length - 1]).toBe(
      'DELETE /users/4/sso-role-elevation/request-newer'
    )
  )
})

test('the retry after identity verification confirms the same request', async () => {
  const { view, decided } = pendingRequest((_path, attempt) =>
    attempt === 1
      ? jsonResponse(
          {
            title: 'Additional Verification Required',
            status: 403,
            error_code: 'STEP_UP_REQUIRED',
            mfa_setup_required: false,
          },
          403
        )
      : jsonResponse({ granted: true, requested_role: 'admin' })
  )
  await view.findByText('Pat')
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Confirm' }))
  })
  const code = await view.findByLabelText('TOTP or recovery code')
  await act(async () => {
    fireEvent.change(code, { target: { value: '123456' } })
  })
  await act(async () => {
    fireEvent.submit(code.closest('form')!)
  })
  await waitFor(() =>
    expect(decided).toEqual([
      'POST /users/4/sso-role-elevation/request-seen/confirm',
      'POST /users/4/sso-role-elevation/request-seen/confirm',
    ])
  )
})
