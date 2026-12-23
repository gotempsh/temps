// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, cleanup, fireEvent, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { Toaster, toast } from 'sonner'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { RegistryLogins } from './RegistryLogins'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
})

const LOGIN = {
  id: 7,
  name: 'CI robot',
  registry: 'registry.example.com',
  plain_http: false,
  username: 'robot',
  has_password: true,
  enabled: true,
  from_settings: true,
  status: 'unchecked',
  revision: 3,
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
}

function page(items: object[]) {
  return jsonResponse({ items, total: items.length, page: 1, page_size: 20 })
}

function renderLogins() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <RegistryLogins />
        <Toaster />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('without a login the page says what that means, and one can be added', async () => {
  const sent: unknown[] = []
  let stored: object[] = []
  const api = mockApi({
    'GET /registry-logins': () => page(stored),
    'POST /registry-logins': async (request) => {
      sent.push(await request.json())
      stored = [LOGIN]
      return jsonResponse(LOGIN, 201)
    },
    'POST /registry-logins/7/check': () =>
      jsonResponse({
        ...LOGIN,
        status: 'rejected',
        status_detail: 'The registry refused the username and password.',
      }),
  })
  const view = renderLogins()

  fireEvent.click(await view.findByRole('button', { name: 'Add login' }))
  const type = (label: string, value: string) =>
    fireEvent.change(view.getByLabelText(label), { target: { value } })
  type('Registry', 'registry.example.com')
  type('Username', 'robot')
  type('Password or token', 's3cret-one')
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save login' }))
  })

  // A wrong password shows now, not at the next deployment.
  expect(
    await view.findByText('Saved, but the registry does not accept this login')
  ).toBeTruthy()
  expect(sent).toEqual([
    {
      registry: 'registry.example.com',
      username: 'robot',
      password: 's3cret-one',
    },
  ])
  expect(await view.findByText('CI robot')).toBeTruthy()
  api.restore()
})

test('a login says who uses it and that a copy is kept', async () => {
  const api = mockApi({
    'GET /registry-logins': () =>
      page([
        LOGIN,
        { ...LOGIN, id: 8, from_settings: false, project_ids: [4] },
      ]),
  })
  const view = renderLogins()

  expect(await view.findByText(/every service/)).toBeTruthy()
  expect(view.getByText(/1 service/)).toBeTruthy()
  expect(view.getAllByText(/unencrypted copy/)).toHaveLength(1)
  api.restore()
})

test('an edit is sent with the revision it is based on', async () => {
  const sent: unknown[] = []
  const api = mockApi({
    'GET /registry-logins': () => page([LOGIN]),
    'PATCH /registry-logins/7': async (request) => {
      sent.push(await request.json())
      return jsonResponse({ title: 'Changed', detail: 'It changed.' }, 409)
    },
  })
  const view = renderLogins()

  fireEvent.click(await view.findByRole('button', { name: 'Edit' }))
  fireEvent.change(view.getByLabelText('Username'), {
    target: { value: 'robot-2' },
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save login' }))
  })

  expect(await view.findByText('It changed.')).toBeTruthy()
  expect(sent).toEqual([{ username: 'robot-2', expected_revision: 3 }])
  api.restore()
})

test('deleting the last login of the last page shows the page before it', async () => {
  let stored = Array.from({ length: 21 }, (_, index) => ({
    ...LOGIN,
    id: index + 1,
    name: `Robot ${index + 1}`,
  }))
  const api = mockApi({
    'GET /registry-logins': (request) => {
      const number = Number(new URL(request.url).searchParams.get('page'))
      return jsonResponse({
        items: stored.slice((number - 1) * 20, number * 20),
        total: stored.length,
        page: number,
        page_size: 20,
      })
    },
    'DELETE /registry-logins/21': () => {
      stored = stored.slice(0, 20)
      return new Response(null, { status: 204 })
    },
  })
  const view = renderLogins()
  await view.findByText('Robot 1')
  fireEvent.click(view.getAllByRole('button', { name: /next/i })[0])
  await view.findByText('Robot 21')

  const actions = view.getByRole('button', { name: 'Actions for Robot 21' })
  fireEvent.pointerDown(actions, { button: 0, ctrlKey: false })
  fireEvent.click(await view.findByRole('menuitem', { name: 'Delete' }))
  const confirm = view.queryByRole('textbox')
  if (confirm) fireEvent.change(confirm, { target: { value: 'Robot 21' } })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Delete login' }))
  })

  expect(await view.findByText('Robot 1')).toBeTruthy()
  api.restore()
})
