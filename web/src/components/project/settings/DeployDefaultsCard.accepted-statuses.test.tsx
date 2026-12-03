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
  within,
} from '@testing-library/react'
import { Toaster, toast } from 'sonner'
import type { HealthCheckConfig, ProjectResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { DeployDefaultsCard } from './DeployDefaultsCard'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
  restoreAllMockApis()
})

function renderCard(health: HealthCheckConfig | null) {
  const sent: Array<{ health: HealthCheckConfig }> = []
  const project = {
    id: 3,
    slug: 'app',
    deployment_config: { health },
  } as unknown as ProjectResponse
  mockApi({
    'PATCH /projects/3/deployment-config': async (request) => {
      sent.push((await request.json()) as { health: HealthCheckConfig })
      return jsonResponse(project)
    },
  })
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({
          defaultOptions: {
            queries: { retry: false },
            mutations: { retry: false },
          },
        })
      }
    >
      <DeployDefaultsCard project={project} refetch={() => {}} />
      <Toaster />
    </QueryClientProvider>
  )
  return { view, sent }
}

type View = ReturnType<typeof render>

function checked(view: View): string | null {
  const group = view.getByRole('radiogroup', { name: 'Healthy status codes' })
  const id = group
    .querySelector('[aria-checked="true"]')
    ?.getAttribute('aria-labelledby')
  return id
    ? (view.container.querySelector(`[id="${id}"]`)?.textContent ?? null)
    : null
}

async function choose(view: View, name: string) {
  await act(async () => {
    fireEvent.click(view.getByRole('radio', { name }))
  })
}

async function change(view: View, label: string, value: string) {
  await act(async () => {
    fireEvent.change(view.getByLabelText(label), { target: { value } })
  })
}

async function save(view: View) {
  const form = view.getByLabelText('Port').closest('form') as HTMLFormElement
  await act(async () => {
    fireEvent.click(within(form).getByRole('button', { name: 'Save' }))
  })
}

test('an unset check shows the default and saving another field keeps it unset', async () => {
  const { view, sent } = renderCard(null)
  expect(checked(view)).toBe('Any response below 500 (default)')
  await change(view, 'Port', '8080')
  await save(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0].health.accepted_statuses).toEqual([])
  // The 200 nobody chose, which this card used to store on every save.
  expect('status' in sent[0].health).toBe(false)
})

test('each preset saves its list', async () => {
  for (const [name, patterns] of [
    ['2xx and 3xx', ['2xx', '3xx']],
    ['Only 200', ['200']],
  ] as const) {
    const { view, sent } = renderCard(null)
    await choose(view, name)
    await save(view)
    await waitFor(() => expect(sent).toHaveLength(1))
    expect(sent[0].health.accepted_statuses).toEqual([...patterns])
    cleanup()
    restoreAllMockApis()
  }
})

test('a stored exact code reads as that code and is kept', async () => {
  const { view, sent } = renderCard({ path: '/ready', status: 204 })
  expect(checked(view)).toBe('Custom')
  expect((view.getByLabelText('Status codes') as HTMLInputElement).value).toBe(
    '204'
  )
  await change(view, 'Port', '8080')
  await save(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0].health.accepted_statuses).toEqual(['204'])
  expect('status' in sent[0].health).toBe(false)
})

test('a custom list is validated before anything is sent', async () => {
  const { view, sent } = renderCard({ accepted_statuses: ['2xx', '401'] })
  expect(checked(view)).toBe('Custom')
  await change(view, 'Status codes', '6xx')
  await save(view)
  expect(await view.findByText(/“6xx” is not a code/)).toBeTruthy()
  expect(sent).toHaveLength(0)
  await change(view, 'Status codes', '200-204, 401')
  await save(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0].health.accepted_statuses).toEqual(['200-204', '401'])
})

test('accepting server errors says what it hides', async () => {
  const { view } = renderCard({ accepted_statuses: ['2xx', '401'] })
  expect(view.queryByText('This list accepts server errors')).toBeNull()
  await change(view, 'Status codes', '2xx, 503')
  expect(view.getByText('This list accepts server errors')).toBeTruthy()
})

test('a check that is never HTTP has no status codes', async () => {
  for (const type of ['tcp', 'process', 'exec']) {
    const { view } = renderCard({ type, command: ['check'] })
    expect(
      view.queryByRole('radiogroup', { name: 'Healthy status codes' })
    ).toBeNull()
    cleanup()
    restoreAllMockApis()
  }
})
