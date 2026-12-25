// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  QueryClient,
  QueryClientProvider,
  useQuery,
} from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import type { ContainerSecurityResponse } from '@/api/client'
import { getContainerSecurityOptions } from '@/api/client/@tanstack/react-query.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ReadOnlyRootSetting } from './ReadOnlyRootSetting'

installBrowserWindow()
afterEach(cleanup)

const PATH = '/projects/9/container-security/read-only-root'

function security(
  overrides: Partial<ContainerSecurityResponse> = {}
): ContainerSecurityResponse {
  return {
    allowed_capabilities: [],
    options: [],
    always_enforced: [],
    can_edit: false,
    edit_requirement: '',
    read_only_root_paths: null,
    always_writable: ['/tmp'],
    can_edit_read_only_root: true,
    refuse_root_images: false,
    ...overrides,
  }
}

/** The page's own read of the setting, which a refused save repeats. */
function Loaded() {
  useQuery(getContainerSecurityOptions({ path: { id: 9 } }))
  return null
}

function renderSetting(data: ContainerSecurityResponse) {
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <ReadOnlyRootSetting projectId={9} data={data} />
    </QueryClientProvider>
  )
}

test('turning it on saves the folders that stay writable', async () => {
  const bodies: unknown[] = []
  mockApi({
    [`PUT ${PATH}`]: async (request) => {
      bodies.push(await request.json())
      return jsonResponse(security({ read_only_root_paths: ['/run'] }))
    },
  })
  const screen = renderSetting(security())
  const toggle = screen.getByRole('switch', {
    name: 'Read-only root filesystem',
  })
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  expect(screen.queryByRole('textbox')).toBeNull()
  fireEvent.click(toggle)
  fireEvent.change(await screen.findByRole('textbox'), {
    target: { value: ' /run \n\n/var/cache/nginx' },
  })
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(bodies.length).toBe(1))
  expect(bodies[0]).toEqual({
    writable_paths: ['/run', '/var/cache/nginx'],
    expected_writable_paths: null,
  })
})

test('a folder without its full path is refused before it is sent', async () => {
  const bodies: unknown[] = []
  mockApi({
    [`PUT ${PATH}`]: async (request) => {
      bodies.push(await request.json())
      return jsonResponse(security({ read_only_root_paths: ['/run'] }))
    },
  })
  const screen = renderSetting(security({ read_only_root_paths: [] }))
  const folders = screen.getByRole('textbox')
  fireEvent.change(folders, { target: { value: '/run\ncache' } })
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  expect((await screen.findByRole('alert')).textContent).toContain(
    "'cache' is not a full path"
  )
  const many = Array.from({ length: 33 }, (_, i) => `/data/${i}`).join('\n')
  fireEvent.change(folders, { target: { value: many } })
  await waitFor(() =>
    expect(screen.getByRole('alert').textContent).toContain('at most 32')
  )
  expect(bodies).toEqual([])
  fireEvent.change(folders, { target: { value: '/run' } })
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(bodies.length).toBe(1))
})

test('/tmp and repeated names do not count towards the limit', async () => {
  const bodies: { writable_paths: string[] }[] = []
  mockApi({
    [`PUT ${PATH}`]: async (request) => {
      bodies.push(await request.json())
      return jsonResponse(security({ read_only_root_paths: [] }))
    },
  })
  const screen = renderSetting(security({ read_only_root_paths: [] }))
  const named = Array.from({ length: 32 }, (_, i) => `/data/${i}`)
  const folders = [...named, '/tmp', '/tmp/', '/data/0/']
  fireEvent.change(screen.getByRole('textbox'), {
    target: { value: folders.join('\n') },
  })
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(bodies.length).toBe(1))
  expect(bodies[0].writable_paths).toEqual(folders)
})

test('turning it off sends no list, and the server says why it refuses', async () => {
  const bodies: unknown[] = []
  mockApi({
    [`PUT ${PATH}`]: async (request) => {
      bodies.push(await request.json())
      return jsonResponse(
        { title: 'Container security settings', detail: 'It changed.' },
        409
      )
    },
  })
  const screen = renderSetting(security({ read_only_root_paths: [] }))
  fireEvent.click(screen.getByRole('switch'))
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  expect((await screen.findByRole('alert')).textContent).toContain(
    'It changed.'
  )
  expect(bodies).toEqual([
    { writable_paths: null, expected_writable_paths: [] },
  ])
})

test('a change by someone else is refused once, then replaced knowingly', async () => {
  const bodies: { expected_writable_paths: string[] | null }[] = []
  const theirs = security({ read_only_root_paths: ['/data'] })
  mockApi({
    'GET /projects/9/container-security': () => jsonResponse(theirs),
    [`PUT ${PATH}`]: async (request) => {
      bodies.push(await request.json())
      return bodies.length === 1
        ? jsonResponse({ title: 'Changed', detail: 'Now: /cache' }, 409)
        : jsonResponse(security({ read_only_root_paths: ['/run'] }))
    },
  })
  const client = new QueryClient()
  const page = (data: ContainerSecurityResponse) => (
    <QueryClientProvider client={client}>
      <Loaded />
      <ReadOnlyRootSetting projectId={9} data={data} />
    </QueryClientProvider>
  )
  const screen = render(page(security()))
  fireEvent.click(screen.getByRole('switch'))
  fireEvent.change(await screen.findByRole('textbox'), {
    target: { value: '/run' },
  })
  // Read again in the background while it is being edited.
  screen.rerender(page(theirs))
  expect((screen.getByRole('textbox') as HTMLTextAreaElement).value).toBe(
    '/run'
  )
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  // What it names is what the next save replaces, not what the answer said.
  expect((await screen.findByRole('alert')).textContent).toContain(
    'read-only, with /data writable'
  )
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(bodies.length).toBe(2))
  expect(bodies.map((body) => body.expected_writable_paths)).toEqual([
    null,
    ['/data'],
  ])
})

test('a save keeps what was saved next to it in the meantime', async () => {
  // The answer still has a capability that another save has since removed.
  mockApi({
    [`PUT ${PATH}`]: () =>
      jsonResponse(
        security({
          allowed_capabilities: ['NET_BIND_SERVICE'],
          read_only_root_paths: [],
        })
      ),
  })
  const client = new QueryClient()
  const { queryKey } = getContainerSecurityOptions({ path: { id: 9 } })
  client.setQueryData(queryKey, security())
  const screen = render(
    <QueryClientProvider client={client}>
      <ReadOnlyRootSetting projectId={9} data={security()} />
    </QueryClientProvider>
  )
  fireEvent.click(screen.getByRole('switch'))
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  await waitFor(() =>
    expect(client.getQueryData(queryKey)).toEqual(
      security({ read_only_root_paths: [] })
    )
  )
})

test('a reader sees the setting and cannot change it', () => {
  const screen = renderSetting(
    security({ read_only_root_paths: ['/run'], can_edit_read_only_root: false })
  )
  const toggle = screen.getByRole('switch') as HTMLButtonElement
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  expect(toggle.disabled).toBe(true)
  expect(screen.queryByRole('button', { name: 'Save' })).toBeNull()
})
