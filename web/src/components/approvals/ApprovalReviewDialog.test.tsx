// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { client } from '@/api/client/client.gen'
import type {
  ApprovalRequestResponse,
  IssuedCredentialResponse,
} from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { ApprovalReviewDialog } from './ApprovalReviewDialog'

installBrowserWindow()

const LONG_COMMAND = `["sh","-c","${'echo step && '.repeat(60)}run-the-last-one"]`

const REQUEST: ApprovalRequestResponse = {
  id: 7,
  action: 'deploy_to_protected_environment',
  status: 'pending',
  summary: 'Deploy to production',
  details: [{ label: 'Environment', value: 'production' }],
  request_fields: [
    { name: 'command', value: LONG_COMMAND, masked: false },
    { name: 'environment.API_TOKEN', value: '***', masked: true },
  ],
  requester_kind: 'api_key',
  required_permission: 'deployments:create',
  request_method: 'POST',
  request_path: '/projects/1/environments/2/deploy/image',
  expires_at: '2026-12-24T00:00:00Z',
  created_at: '2026-12-23T00:00:00Z',
  can_decide: true,
  can_approve: true,
  can_cancel: false,
}

const originalFetch = globalThis.fetch
const originalBaseUrl = client.getConfig().baseUrl

function answerWith(body: unknown, status = 200) {
  globalThis.fetch = (async () =>
    new Response(JSON.stringify(body), {
      status,
      headers: { 'Content-Type': 'application/json' },
    })) as unknown as typeof fetch
}

beforeEach(() => {
  client.setConfig({ baseUrl: 'http://console.example.test/api' })
})

afterEach(() => {
  cleanup()
  globalThis.fetch = originalFetch
  client.setConfig({ baseUrl: originalBaseUrl })
})

function mount(issued: IssuedCredentialResponse | null = null) {
  const calls: string[] = []
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <ApprovalReviewDialog
        requestId={7}
        deciding={false}
        issued={issued}
        onApprove={(id) => calls.push(`approve ${id}`)}
        onReject={(id) => calls.push(`reject ${id}`)}
        onClose={() => calls.push('close')}
      />
    </QueryClientProvider>
  )
  const button = (name: string) =>
    view.getByRole('button', { name }) as HTMLButtonElement
  return { view, calls, button }
}

test('shows every field whole, names the secrets, then lets it be approved', async () => {
  answerWith(REQUEST)
  const { view, calls, button } = mount()
  // Nothing has been shown yet, so nothing can be approved.
  expect(button('Approve').disabled).toBe(true)

  await waitFor(() => expect(view.getByText(LONG_COMMAND)).toBeTruthy())
  expect(view.getByText(/environment\.API_TOKEN/).textContent).toContain(
    'hidden'
  )
  fireEvent.click(button('Approve'))
  fireEvent.click(button('Reject'))
  expect(calls).toEqual(['approve 7', 'reject 7'])
})

test('a request that could not be read cannot be approved', async () => {
  answerWith({ title: 'Server error', detail: 'no' }, 500)
  const { view, button } = mount()
  await waitFor(() => expect(view.getByText(/Approval request/)).toBeTruthy())
  expect(button('Approve').disabled).toBe(true)
})

test('a request without its fields can be rejected but not approved', async () => {
  answerWith({ ...REQUEST, request_fields: undefined })
  const { button } = mount()
  await waitFor(() => expect(button('Reject').disabled).toBe(false))
  expect(button('Approve').disabled).toBe(true)
})

test('shows a credential the change made in place of the review', () => {
  answerWith(REQUEST)
  const { view, calls, button } = mount({
    label: 'Temporary password for Sam',
    secret: 'one-time-value',
  })
  expect(view.getByTestId('issued-credential').textContent).toBe(
    'one-time-value'
  )
  expect(view.queryByRole('button', { name: 'Approve' })).toBeNull()
  fireEvent.click(button('Done'))
  expect(calls).toEqual(['close'])
})
