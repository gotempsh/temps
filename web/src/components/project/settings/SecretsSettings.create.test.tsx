// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import type { ProjectResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { SecretsSettings } from './SecretsSettings'

installBrowserWindow()
afterEach(cleanup)

const project = { id: 3, slug: 'shop' } as ProjectResponse

function openForm(loadEnvironments: () => Promise<Response>) {
  const submitted: number[][] = []
  const api = mockApi({
    'GET /projects/3/secrets': () =>
      jsonResponse({ items: [], total: 0, page: 1, page_size: 20 }),
    'GET /projects/3/environments': loadEnvironments,
    'POST /projects/3/secrets': async (request) => {
      const body = (await request.json()) as { environment_ids: number[] }
      submitted.push(body.environment_ids)
      return jsonResponse({ id: 7 })
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <SecretsSettings project={project} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  fireEvent.click(view.getByRole('button', { name: /New secret/ }))
  fireEvent.change(view.getByLabelText('Key'), { target: { value: 'DEMO' } })
  fireEvent.change(view.getByLabelText('Value'), {
    target: { value: 'example' },
  })
  const submit = view.getByRole('button', { name: 'Create secret' })
  return { api, view, submit, submitted }
}

test('the first edit uses the defaults shown after environments load', async () => {
  let resolve!: (response: Response) => void
  const pending = new Promise<Response>((done) => {
    resolve = done
  })
  const { api, view, submit, submitted } = openForm(() => pending)
  expect(submit.hasAttribute('disabled')).toBe(true)
  resolve(
    jsonResponse([
      { id: 1, name: 'Production' },
      { id: 2, name: 'Preview' },
      { id: 3, name: 'Staging' },
    ])
  )

  const preview = await view.findByRole('checkbox', { name: 'Preview' })
  expect(preview.getAttribute('aria-checked')).toBe('true')
  fireEvent.click(preview)
  expect(
    view
      .getByRole('checkbox', { name: 'Production' })
      .getAttribute('aria-checked')
  ).toBe('true')
  fireEvent.click(submit)
  await waitFor(() => expect(submitted).toEqual([[1]]))
  api.restore()
})

test('a failed lookup is not treated as a project with no environments', async () => {
  let calls = 0
  const { api, view, submit, submitted } = openForm(async () =>
    ++calls === 1 ? jsonResponse({}, 500) : jsonResponse([])
  )
  const retry = await view.findByRole('button', { name: 'Retry' })
  expect(submit.hasAttribute('disabled')).toBe(true)
  fireEvent.click(retry)
  await waitFor(() => expect(submit.hasAttribute('disabled')).toBe(false))
  fireEvent.click(submit)
  await waitFor(() => expect(submitted).toEqual([[]]))
  api.restore()
})
