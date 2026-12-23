// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, setSystemTime, test } from 'bun:test'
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

function renderLogins(
  client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
) {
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

test('a login that was turned off by itself says why', async () => {
  const status_detail = 'Turned off: another login already serves it.'
  const api = mockApi({
    'GET /registry-logins': () =>
      page([{ ...LOGIN, enabled: false, status: 'unchecked', status_detail }]),
  })
  const view = renderLogins()

  expect(await view.findByText(status_detail)).toBeTruthy()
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

test('an edit refused because someone else saved can be put on top of theirs', async () => {
  const sent: unknown[] = []
  const theirs = { ...LOGIN, name: 'Their name', revision: 4 }
  let stored: object = LOGIN
  const api = mockApi({
    'GET /registry-logins': () => page([stored]),
    'GET /registry-logins/7': () => jsonResponse(stored),
    'PATCH /registry-logins/7': async (request) => {
      const body = (await request.json()) as { expected_revision: number }
      sent.push(body)
      if (body.expected_revision === 4)
        return jsonResponse({ ...theirs, enabled: false })
      stored = theirs
      return jsonResponse({ title: 'Changed', detail: 'It changed.' }, 409)
    },
  })
  const view = renderLogins()
  fireEvent.click(await view.findByRole('button', { name: 'Edit' }))
  fireEvent.change(view.getByLabelText('Username'), {
    target: { value: 'robot-2' },
  })
  const save = () =>
    act(async () => {
      fireEvent.click(view.getByRole('button', { name: 'Save login' }))
    })
  await save()

  fireEvent.click(await view.findByRole('button', { name: 'Load latest' }))
  const value = (label: string) =>
    (view.getByLabelText(label) as HTMLInputElement).value
  expect(value('Name (optional)')).toBe('Their name')
  expect(value('Username')).toBe('robot-2')
  await save()

  expect(sent).toEqual([
    { username: 'robot-2', expected_revision: 3 },
    { username: 'robot-2', expected_revision: 4 },
  ])
  api.restore()
})

test('a late answer about one login leaves the form of another alone', async () => {
  let answer = (_: Response) => {}
  const api = mockApi({
    'GET /registry-logins': () =>
      page([LOGIN, { ...LOGIN, id: 8, name: 'Other', username: 'other' }]),
    'PATCH /registry-logins/7': () =>
      jsonResponse({ title: 'Changed', detail: 'It changed.' }, 409),
    'GET /registry-logins/7': () =>
      new Promise<Response>((resolve) => {
        answer = resolve
      }),
  })
  const view = renderLogins()
  await view.findByText('Other')
  const [first, second] = view.getAllByRole('button', { name: 'Edit' })
  fireEvent.click(first)
  fireEvent.change(view.getByLabelText('Username'), {
    target: { value: 'robot-2' },
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save login' }))
  })
  await view.findByText('It changed.')
  fireEvent.click(second)
  await act(async () => {
    answer(jsonResponse({ ...LOGIN, revision: 4 }))
    await new Promise((done) => setTimeout(done, 20))
  })

  expect(api.called('GET', '/registry-logins/7')).toBe(true)
  expect((view.getByLabelText('Username') as HTMLInputElement).value).toBe(
    'other'
  )
  expect(view.queryByRole('button', { name: 'Load latest' })).toBeNull()
  api.restore()
})

test('another login starts another draft', async () => {
  const api = mockApi({
    'GET /registry-logins': () =>
      page([LOGIN, { ...LOGIN, id: 8, name: 'Other', username: 'other' }]),
  })
  const view = renderLogins()
  await view.findByText('Other')
  const [first, second] = view.getAllByRole('button', { name: 'Edit' })
  const username = () => view.getByLabelText('Username') as HTMLInputElement
  fireEvent.click(first)
  fireEvent.change(username(), { target: { value: 'half-typed' } })
  fireEvent.change(view.getByLabelText('Password or token'), {
    target: { value: 'half-typed-too' },
  })
  fireEvent.click(second)

  expect(username().value).toBe('other')
  expect(
    (view.getByLabelText('Password or token') as HTMLInputElement).value
  ).toBe('')
  fireEvent.click(view.getByRole('button', { name: 'Cancel' }))
  expect(view.queryByLabelText('Username')).toBeNull()
  fireEvent.click(first)
  expect(username().value).toBe('robot')
  api.restore()
})

test('the logins stay in view when reading them again fails', async () => {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  let broken = false
  const api = mockApi({
    'GET /registry-logins': () =>
      broken
        ? jsonResponse({ title: 'Down', detail: 'Try later.' }, 500)
        : page([LOGIN]),
  })
  const view = renderLogins(client)
  await view.findByText('CI robot')
  broken = true
  await act(() => client.invalidateQueries())

  expect(await view.findByRole('button', { name: 'Retry' })).toBeTruthy()
  expect(view.getByText('CI robot')).toBeTruthy()
  api.restore()
})

test('a login expires while the page is open', async () => {
  const ticks: Array<() => void> = []
  const realSetInterval = globalThis.setInterval
  globalThis.setInterval = ((tick: () => void, ms?: number) => {
    if (ms === 60_000) ticks.push(tick)
    return realSetInterval(tick, ms)
  }) as typeof setInterval
  const api = mockApi({
    'GET /registry-logins': () =>
      page([
        { ...LOGIN, status: 'working', expires_at: '2030-01-31T10:00:00Z' },
      ]),
  })
  try {
    setSystemTime(new Date('2030-01-31T09:59:00Z'))
    const view = renderLogins()
    expect(await view.findByText('Expires soon')).toBeTruthy()
    setSystemTime(new Date('2030-01-31T10:01:00Z'))
    act(() => ticks.forEach((tick) => tick()))
    expect(view.getByText('Expired')).toBeTruthy()
  } finally {
    setSystemTime()
    globalThis.setInterval = realSetInterval
    api.restore()
  }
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
