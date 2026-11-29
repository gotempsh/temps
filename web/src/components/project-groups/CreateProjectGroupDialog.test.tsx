// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, cleanup, fireEvent, render, within } from '@testing-library/react'
import type { ReactElement } from 'react'
import { MemoryRouter } from 'react-router'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { installBrowserWindow } from '@/test/dom'
import { CreateProjectGroupDialog } from './CreateProjectGroupDialog'
import type { PickedService } from './ServicePicker'

installBrowserWindow()
afterEach(cleanup)

function wrap(ui: ReactElement) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  return (
    <QueryClientProvider client={client}>
      <MemoryRouter>{ui}</MemoryRouter>
    </QueryClientProvider>
  )
}

function dialog(open: boolean, initialServices?: PickedService[]) {
  return wrap(
    <CreateProjectGroupDialog
      open={open}
      onOpenChange={() => {}}
      initialServices={initialServices}
    />
  )
}

function nameInput(): HTMLInputElement | null {
  return document.body.querySelector<HTMLInputElement>('#group-name')
}

test('reopening the dialog starts from an empty form, not the last draft', async () => {
  const api = mockApi({
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
  })
  const view = render(dialog(true))
  expect(nameInput()?.value).toBe('')

  await act(async () => {
    fireEvent.change(nameInput()!, { target: { value: 'Acme Shop' } })
  })
  expect(nameInput()?.value).toBe('Acme Shop')

  await act(async () => {
    view.rerender(dialog(false))
  })
  await act(async () => {
    view.rerender(dialog(true))
  })
  expect(nameInput()?.value).toBe('')
  api.restore()
})

const GROUP = {
  id: 7,
  name: 'Acme Shop',
  slug: 'acme-shop',
  description: null,
  projects: [],
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
}

async function submit() {
  // "Create project", or "Create with N services" once some are picked.
  const button = within(document.body).getByRole('button', {
    name: /^create (project|with \d+ services?)$/i,
  })
  await act(async () => {
    fireEvent.click(button)
  })
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 20))
  })
}

test('a blank name is refused with a message and nothing is sent', async () => {
  const api = mockApi({
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
    'POST /project-groups': () => jsonResponse(GROUP, 201),
  })
  render(dialog(true))

  await act(async () => {
    fireEvent.change(nameInput()!, { target: { value: '   ' } })
  })
  await submit()

  expect(
    within(document.body).getByText('Give the project a name.')
  ).toBeTruthy()
  expect(api.called('POST', '/project-groups')).toBe(false)
  api.restore()
})

test('creates the project with the trimmed name and description', async () => {
  const bodies: Record<string, unknown>[] = []
  const api = mockApi({
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
    'POST /project-groups': async (request) => {
      bodies.push((await request.json()) as Record<string, unknown>)
      return jsonResponse(GROUP, 201)
    },
  })
  render(dialog(true))

  await act(async () => {
    fireEvent.change(nameInput()!, { target: { value: '  Acme Shop  ' } })
    fireEvent.change(document.body.querySelector('#group-description')!, {
      target: { value: '  Storefront  ' },
    })
  })
  await submit()

  expect(bodies).toEqual([
    {
      name: 'Acme Shop',
      description: 'Storefront',
      project_ids: [],
    },
  ])
  api.restore()
})

test('shows the server error and keeps what was typed', async () => {
  const api = mockApi({
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
    'POST /project-groups': () =>
      jsonResponse(
        { title: 'Conflict', detail: 'A project named Acme Shop exists' },
        409
      ),
  })
  render(dialog(true))

  await act(async () => {
    fireEvent.change(nameInput()!, { target: { value: 'Acme Shop' } })
  })
  await submit()

  expect(within(document.body).getByRole('alert').textContent).toContain(
    'A project named Acme Shop exists'
  )
  expect(nameInput()?.value).toBe('Acme Shop')
  api.restore()
})

test('asks to move a picked service that is in another project, and only then', async () => {
  const moves: (string | null)[] = []
  const api = mockApi({
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
    'POST /project-groups': (request) => {
      moves.push(new URL(request.url).searchParams.get('move'))
      return jsonResponse(GROUP, 201)
    },
  })

  const standalone = render(dialog(true, [{ id: 3, name: 'web' }]))
  await act(async () => {
    fireEvent.change(nameInput()!, { target: { value: 'Acme Shop' } })
  })
  await submit()
  standalone.unmount()

  render(
    dialog(true, [
      { id: 3, name: 'web' },
      { id: 9, name: 'api', moves: true },
    ])
  )
  await act(async () => {
    fireEvent.change(nameInput()!, { target: { value: 'Acme Shop' } })
  })
  await submit()

  expect(moves).toEqual([null, 'true'])
  api.restore()
})
