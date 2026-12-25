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
} from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { toast } from 'sonner'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { TooltipProvider } from '@/components/ui/tooltip'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { CreateUser } from './CreateUser'

installBrowserWindow()
afterEach(() => {
  cleanup()
  spyOn(toast, 'error').mockRestore()
})

test('a user that could not be created says why', async () => {
  const failure = spyOn(toast, 'error').mockImplementation(() => 'id')
  const api = mockApi({
    'GET /api-keys/permissions': () =>
      jsonResponse({
        permissions: [],
        roles: [{ name: 'user', description: 'User', permissions: [] }],
      }),
    'GET /teams': () => jsonResponse({ teams: [], total: 0 }),
    'POST /users': () =>
      jsonResponse(
        { title: 'Conflict', detail: 'That email is already in use' },
        409
      ),
  })
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <BreadcrumbProvider>
        <MemoryRouter>
          <TooltipProvider>
            <CreateUser />
          </TooltipProvider>
        </MemoryRouter>
      </BreadcrumbProvider>
    </QueryClientProvider>
  )
  const type = (placeholder: string, value: string) =>
    fireEvent.change(view.getByPlaceholderText(placeholder), {
      target: { value },
    })
  const submit = () =>
    view.container.querySelector<HTMLButtonElement>('button[type="submit"]')
  await waitFor(() => expect(submit()?.disabled).toBe(false))
  await act(async () => {
    type('Alex Morgan', 'Alex Morgan')
    type('alex@example.com', 'alex@example.com')
    type('Enter a temporary password', 'Example-Password-1!')
  })
  await act(async () => {
    fireEvent.submit(view.container.querySelector('form') as HTMLFormElement)
  })
  await waitFor(() => expect(api.called('POST', '/users')).toBe(true))
  await waitFor(() =>
    expect(failure.mock.calls[0]?.[1]).toEqual({
      description: 'That email is already in use',
    })
  )
})
