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
import { MemoryRouter } from 'react-router'
import { Toaster, toast } from 'sonner'
import {
  enforceConsequence,
  projectIsolationRefreshInterval,
  type ProjectIsolation as Isolation,
  type ProjectIsolationNode,
} from '@/lib/network-policy'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ProjectIsolation } from './ProjectIsolation'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
})

const READ = 'GET /network-policy/project-isolation'
const WRITE = 'PUT /network-policy/project-isolation'
const OFF_REASON =
  'Project isolation is off: workloads of different projects can open connections to each other.'

function node(
  overrides: Partial<ProjectIsolationNode> = {}
): ProjectIsolationNode {
  return {
    node_id: 0,
    name: 'control-plane',
    node_mode: 'enforce',
    state: 'enforcing',
    reason: null,
    unattributed_containers: 0,
    ...overrides,
  }
}

function isolation(overrides: Partial<Isolation> = {}): Isolation {
  return {
    mode: 'off',
    configured: false,
    reason: OFF_REASON,
    setup_path: '/settings/network-policy',
    nodes: [node({ state: 'off' })],
    flows: [],
    ...overrides,
  }
}

const flow = {
  from: { kind: 'deployment', id: 4, name: 'shop / production' },
  to: { kind: 'service', id: 9, name: 'ledger-db' },
  protocol: 'tcp',
  port: 5432,
}

function renderCard(canEdit = true) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <ProjectIsolation canEdit={canEdit} />
      </MemoryRouter>
      <Toaster />
    </QueryClientProvider>
  )
}

function pressed(view: ReturnType<typeof render>, name: RegExp) {
  return view.getByRole('button', { name }).getAttribute('aria-pressed')
}

test('off explains what is open and offers observe and enforce', async () => {
  const api = mockApi({ [READ]: () => jsonResponse(isolation()) })
  const view = renderCard()

  await waitFor(() => expect(pressed(view, /^Off/)).toBe('true'))
  expect(view.getByText(OFF_REASON)).toBeTruthy()
  expect(view.getByRole('button', { name: /^Observe/ })).toBeTruthy()
  expect(view.getByRole('button', { name: /^Enforce/ })).toBeTruthy()
  api.restore()
})

test('observe is one click and lists nodes and flows as they come in', async () => {
  let sent: unknown
  let stored = isolation()
  const api = mockApi({
    [READ]: () => jsonResponse(stored),
    [WRITE]: async (request) => {
      sent = await request.json()
      stored = isolation({
        mode: 'observe',
        reason: 'Project isolation is observing.',
        nodes: [
          node({ state: 'observing', unattributed_containers: 2 }),
          node({
            node_id: 3,
            name: 'worker-1',
            state: 'pending',
            reason: 'Not confirmed yet.',
          }),
        ],
        flows: [flow],
      })
      return jsonResponse(stored)
    },
  })
  const view = renderCard()
  await waitFor(() => expect(pressed(view, /^Off/)).toBe('true'))

  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: /^Observe/ }))
  })

  await waitFor(() => expect(pressed(view, /^Observe/)).toBe('true'))
  expect(sent).toEqual({ mode: 'observe' })
  expect(view.getByText('observing')).toBeTruthy()
  expect(view.getByText('Not confirmed yet.')).toBeTruthy()
  expect(
    view.getByText(
      '2 containers here belong to no project and are not isolated.'
    )
  ).toBeTruthy()
  expect(view.getByText('shop / production → ledger-db')).toBeTruthy()
  expect(view.getByText('tcp/5432')).toBeTruthy()
  api.restore()
})

test('enforce is sent only after the consequence is confirmed', async () => {
  let writes = 0
  let stored = isolation({ mode: 'observe', flows: [flow] })
  const api = mockApi({
    [READ]: () => jsonResponse(stored),
    [WRITE]: () => {
      writes += 1
      stored = isolation({
        mode: 'enforce',
        reason:
          '1 of 1 nodes do not isolate projects: control-plane (pending).',
        nodes: [node({ state: 'pending' })],
      })
      return jsonResponse(stored)
    },
  })
  const view = renderCard()
  await waitFor(() => expect(pressed(view, /^Observe/)).toBe('true'))

  fireEvent.click(view.getByRole('button', { name: /^Enforce/ }))
  const dialog = await view.findByRole('alertdialog')
  expect(dialog.textContent).toContain(
    '1 connection between projects seen in the last hour will be blocked'
  )
  expect(writes).toBe(0)

  await act(async () => {
    const confirm = Array.from(dialog.querySelectorAll('button')).find(
      (button) => button.textContent === 'Enforce'
    )
    if (!confirm) throw new Error('no confirm button')
    fireEvent.click(confirm)
  })
  await waitFor(() => expect(writes).toBe(1))
  // Saved is not enforced: the card says so until the node confirms.
  expect(await view.findByText('Not isolated on every node')).toBeTruthy()
  api.restore()
})

test('a refused change says why and keeps the stored setting', async () => {
  const api = mockApi({
    [READ]: () => jsonResponse(isolation()),
    [WRITE]: () =>
      jsonResponse({ title: 'Forbidden', detail: 'Admins only.' }, 403),
  })
  const view = renderCard()
  await waitFor(() => expect(pressed(view, /^Off/)).toBe('true'))
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: /^Observe/ }))
  })
  expect(await view.findByText('Admins only.')).toBeTruthy()
  expect(pressed(view, /^Off/)).toBe('true')
  api.restore()
})

test('a reader sees the state and cannot change it', async () => {
  const api = mockApi({
    [READ]: () =>
      jsonResponse(
        isolation({
          mode: 'enforce',
          configured: true,
          reason: null,
          nodes: [node()],
        })
      ),
  })
  const view = renderCard(false)
  await waitFor(() => expect(pressed(view, /^Enforce/)).toBe('true'))
  for (const name of [/^Off/, /^Observe/, /^Enforce/]) {
    expect(view.getByRole('button', { name }).hasAttribute('disabled')).toBe(
      true
    )
  }
  expect(
    view.getByText(
      'Every node confirmed that it blocks traffic between projects.'
    )
  ).toBeTruthy()
  expect(view.queryByText('Not isolated on every node')).toBeNull()
  api.restore()
})

test('enforcing unobserved traffic is described as unknown, not as safe', () => {
  expect(enforceConsequence(isolation())).toContain(
    'Nothing has been observed yet'
  )
  expect(
    enforceConsequence(
      isolation({
        mode: 'observe',
        nodes: [node({ state: 'observing' }), node({ state: 'failed' })],
      })
    )
  ).toContain('on 1 of 2 nodes observing')
})

test('the card follows nodes that have yet to confirm more closely', () => {
  expect(projectIsolationRefreshInterval(undefined)).toBe(false)
  expect(projectIsolationRefreshInterval(isolation())).toBe(false)
  expect(
    projectIsolationRefreshInterval(
      isolation({ mode: 'enforce', nodes: [node()] })
    )
  ).toBe(30_000)
  expect(
    projectIsolationRefreshInterval(
      isolation({ mode: 'enforce', nodes: [node({ state: 'pending' })] })
    )
  ).toBe(5_000)
})
