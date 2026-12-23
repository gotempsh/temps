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

const CONNECTED = {
  configured: true,
  provider: 'github',
  repository: 'acme/shop',
}
const NOT_CONNECTED = {
  configured: false,
  reason: 'This project has no repository connected.',
  setup_path: '/projects/shop/settings/git',
}

test('a new rule can open an issue and fire only past an event count', async () => {
  let sent: Record<string, unknown> | null = null
  mockApi({
    'GET /projects/3/error-tracking/source-control': () =>
      jsonResponse(CONNECTED),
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

test('the repository issues would open in is named', async () => {
  mockApi({
    'GET /projects/3/error-tracking/source-control': () =>
      jsonResponse(CONNECTED),
  })
  const view = renderNewRule()
  await view.findByText('acme/shop')
})

test('without a repository the switch stays off and says what to connect', async () => {
  mockApi({
    'GET /projects/3/error-tracking/source-control': () =>
      jsonResponse(NOT_CONNECTED),
  })
  const view = renderNewRule()
  await view.findByText('This project has no repository connected.')
  const link = view.getByRole('link', { name: 'Connect a repository' })
  expect(link.getAttribute('href')).toBe('/projects/shop/settings/git')

  const toggle = view.getByRole('switch', {
    name: 'Open an issue when the rule fires',
  })
  expect(toggle.getAttribute('aria-disabled')).toBe('true')
  fireEvent.click(toggle)
  expect(toggle.getAttribute('aria-checked')).toBe('false')
})

test('a rule that opens issues without a repository warns and can turn it off', async () => {
  let sent: Record<string, unknown> | null = null
  mockApi({
    'GET /projects/3/error-tracking/source-control': () =>
      jsonResponse(NOT_CONNECTED),
    'GET /projects/3/error-alert-rules/5': () =>
      jsonResponse({
        id: 5,
        project_id: 3,
        name: 'Checkout crashes',
        enabled: true,
        trigger_type: 'new_issue',
        trigger_config: {},
        cooldown_minutes: 60,
        notification_priority: 'High',
        open_issue: true,
        created_at: '2026-10-12T00:00:00Z',
        updated_at: '2026-10-12T00:00:00Z',
      }),
    'PUT /projects/3/error-alert-rules/5': async (request) => {
      sent = (await request.json()) as Record<string, unknown>
      return jsonResponse({ id: 5 })
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter
        initialEntries={['/projects/shop/errors/alert-rules/5/edit']}
      >
        <Routes>
          <Route
            path="/projects/:slug/errors/alert-rules/:ruleId/edit"
            element={<AlertRuleForm projectId={3} />}
          />
          <Route path="*" element={<p>left the form</p>} />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )
  await view.findByText(
    'This rule cannot open issues: This project has no repository connected. It still notifies.'
  )
  const toggle = view.getByRole('switch', {
    name: 'Open an issue when the rule fires',
  })
  expect(toggle.getAttribute('aria-disabled')).toBeNull()
  fireEvent.click(toggle)
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Update Rule' }))
  })
  await waitFor(() => expect(sent).not.toBeNull())
  expect(sent).toMatchObject({ open_issue: false })
})

test('a failed repository check still lets the rule save', async () => {
  let sent: Record<string, unknown> | null = null
  mockApi({
    'GET /projects/3/error-tracking/source-control': () =>
      jsonResponse({ title: 'Internal Server Error' }, 500),
    'POST /projects/3/error-alert-rules': async (request) => {
      sent = (await request.json()) as Record<string, unknown>
      return jsonResponse({ id: 1 }, 201)
    },
  })
  const view = renderNewRule()
  await view.findByText(
    'Could not check the repository. The rule saves; issues open once a repository is connected.'
  )
  fireEvent.change(view.getByLabelText('Name'), {
    target: { value: 'Checkout crashes' },
  })
  fireEvent.click(
    view.getByRole('switch', { name: 'Open an issue when the rule fires' })
  )
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Create Rule' }))
  })
  await waitFor(() => expect(sent).not.toBeNull())
  expect(sent).toMatchObject({ open_issue: true })
})
