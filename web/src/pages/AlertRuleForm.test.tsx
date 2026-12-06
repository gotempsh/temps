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
import { MemoryRouter, Route, Routes } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { AlertRuleForm } from './AlertRuleForm'

installBrowserWindow()
afterEach(cleanup)

function renderNewRule() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/projects/shop/errors/alert-rules/new']}>
        <Routes>
          <Route
            path="/projects/:slug/errors/alert-rules/new"
            element={<AlertRuleForm projectId={3} />}
          />
          <Route path="*" element={<p>left the form</p>} />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('a new rule can open an issue and fire only past an event count', async () => {
  let sent: Record<string, unknown> | null = null
  mockApi({
    'POST /projects/3/error-alert-rules': async (request) => {
      sent = (await request.json()) as Record<string, unknown>
      return jsonResponse({ id: 1 }, 201)
    },
  })
  const view = renderNewRule()
  fireEvent.change(view.getByLabelText('Name'), {
    target: { value: 'Checkout crashes' },
  })
  fireEvent.change(view.getByLabelText('Minimum events'), {
    target: { value: '25' },
  })
  fireEvent.click(
    view.getByRole('switch', { name: 'Open an issue when the rule fires' })
  )
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Create Rule' }))
  })
  await waitFor(() => expect(sent).not.toBeNull())
  expect(sent).toMatchObject({
    name: 'Checkout crashes',
    open_issue: true,
    min_event_count: 25,
    min_level: null,
  })
})

test('an event count of zero is refused before saving', async () => {
  const api = mockApi({})
  const view = renderNewRule()
  fireEvent.change(view.getByLabelText('Name'), {
    target: { value: 'Any' },
  })
  fireEvent.change(view.getByLabelText('Minimum events'), {
    target: { value: '0' },
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Create Rule' }))
  })
  await view.findByText('At least 1 event; leave it empty for any count.')
  expect(api.called('POST', '/projects/3/error-alert-rules')).toBe(false)
})
