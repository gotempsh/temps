// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import type { GetUnenforcedRulesResponse } from '@/api/client'
import { getUnenforcedRulesOptions } from '@/api/client/@tanstack/react-query.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { UnenforcedRulesBanner } from './UnenforcedRulesBanner'

installBrowserWindow()
afterEach(cleanup)

const RULE = {
  key: 'work-hours',
  label: 'Deployments in work hours',
  since: '2026-01-15T12:30:00Z',
}

function banner({
  rules = [RULE],
  role = 'admin',
  answer = { rules } as unknown,
} = {}) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(
    getUnenforcedRulesOptions().queryKey,
    answer as GetUnenforcedRulesResponse
  )
  return render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider value={{ user: { role } } as never}>
        <UnenforcedRulesBanner />
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

test('names the rules nothing enforces', () => {
  const text = banner().getByRole('alert').textContent
  expect(text).toContain('not enforced')
  expect(text).toContain('Deployments in work hours')
})

test('shows nothing when every rule is enforced, or to anybody else', () => {
  expect(banner({ rules: [] }).container.textContent).toBe('')
  cleanup()
  expect(banner({ role: 'user' }).container.textContent).toBe('')
})

// The banner is outside every error boundary: what it throws blanks the page.
test('shows nothing when the answer has no list of rules', () => {
  for (const answer of [{}, [], { rules: null }]) {
    expect(banner({ answer }).container.textContent).toBe('')
    cleanup()
  }
})

test('dismisses one rule only after asking', async () => {
  let dismissed = 0
  mockApi({
    'GET /settings/unenforced-rules': () => jsonResponse({ rules: [] }),
    'DELETE /settings/unenforced-rules/work-hours': () => {
      dismissed += 1
      return new Response(null, { status: 204 })
    },
  })
  const view = banner()
  fireEvent.click(
    view.getByRole('button', {
      name: 'Dismiss the warning about Deployments in work hours',
    })
  )
  expect(dismissed).toBe(0)
  fireEvent.click(view.getByRole('button', { name: 'Dismiss warning' }))
  await waitFor(() => expect(view.container.textContent).toBe(''))
  expect(dismissed).toBe(1)
})
