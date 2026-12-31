// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, mock, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { UserEditDialog } from './UserEditDialog'

installBrowserWindow()
afterEach(cleanup)

test('a new email address that needs the second factor is sent again after it', async () => {
  const sent: unknown[] = []
  let verified = false
  mockApi({
    'POST /auth/step-up': () => {
      verified = true
      return jsonResponse({ expires_at: '2030-01-01T00:00:00Z' })
    },
    'PATCH /users/4': async (request: Request) => {
      sent.push(await request.json())
      return verified
        ? jsonResponse({ user: { id: 4 }, roles: [] })
        : jsonResponse(
            {
              title: 'Additional Verification Required',
              error_code: 'STEP_UP_REQUIRED',
              mfa_setup_required: false,
            },
            428
          )
    },
  })
  const onEdit = mock(() => {})
  const onOpenChange = mock((_open: boolean) => {})
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <UserEditDialog
        user={{ id: 4, name: 'Pat', email: 'pat@example.test' }}
        open
        onOpenChange={onOpenChange}
        onEdit={onEdit}
      />
    </QueryClientProvider>
  )
  await act(async () => {
    fireEvent.change(screen.getByLabelText('Email'), {
      target: { value: 'pat.new@example.test' },
    })
  })
  await act(async () => {
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  })
  const verify = await waitFor(() =>
    screen.getByRole('button', { name: /verify/i })
  )
  // Nothing was saved, so the edit stays on screen.
  expect(onOpenChange).not.toHaveBeenCalled()
  const dialog = verify.closest('[role="dialog"]') as HTMLElement
  await act(async () => {
    fireEvent.change(dialog.querySelector('input')!, {
      target: { value: '123456' },
    })
  })
  await act(async () => {
    fireEvent.click(within(dialog).getByRole('button', { name: /verify/i }))
  })
  await waitFor(() => expect(onEdit).toHaveBeenCalledTimes(1))
  const change = { email: 'pat.new@example.test', username: 'Pat' }
  expect(sent).toEqual([change, change])
  expect(onOpenChange).toHaveBeenCalledWith(false)
})
