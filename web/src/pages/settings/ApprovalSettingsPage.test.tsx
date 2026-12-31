// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { getApprovalSettingsOptions } from '@/api/client/@tanstack/react-query.gen'
import { client } from '@/api/client/client.gen'
import type { ApprovalSettingsResponse } from '@/api/client/types.gen'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { ApprovalSettingsPage } from './ApprovalSettingsPage'

installBrowserWindow()

const STORED: ApprovalSettingsResponse = {
  enabled: false,
  approver_mfa_min_age_hours: 24,
  request_ttl_hours: 24,
  can_edit: true,
  other_eligible_approvers: 1,
}

const originalFetch = globalThis.fetch
const originalBaseUrl = client.getConfig().baseUrl

beforeEach(() => {
  client.setConfig({ baseUrl: 'http://console.example.test/api' })
  globalThis.fetch = (async () =>
    new Response(JSON.stringify(STORED), {
      status: 200,
      headers: { 'Content-Type': 'application/json' },
    })) as unknown as typeof fetch
})

afterEach(() => {
  cleanup()
  globalThis.fetch = originalFetch
  client.setConfig({ baseUrl: originalBaseUrl })
})

function mount(queryClient: QueryClient) {
  return render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter>
        <BreadcrumbProvider>
          <ApprovalSettingsPage />
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

function field(view: ReturnType<typeof mount>, id: string) {
  return view.container.querySelector(`#${id}`) as HTMLInputElement
}

test('a refetch of the stored settings keeps a field being edited', async () => {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  const key = getApprovalSettingsOptions().queryKey
  queryClient.setQueryData(key, STORED)
  const view = mount(queryClient)
  await waitFor(() => expect(field(view, 'approvals-ttl').value).toBe('24'))

  fireEvent.change(field(view, 'approvals-ttl'), { target: { value: '48' } })
  await waitFor(() => expect(field(view, 'approvals-ttl').value).toBe('48'))

  // A background refresh brings a new response: another administrator
  // enrolled a factor, and the MFA minimum was changed elsewhere.
  act(() => {
    queryClient.setQueryData(key, {
      ...STORED,
      approver_mfa_min_age_hours: 72,
      other_eligible_approvers: 2,
    })
  })

  // The untouched field follows the stored value; the edit survives.
  await waitFor(() => expect(field(view, 'approvals-mfa-age').value).toBe('72'))
  expect(field(view, 'approvals-ttl').value).toBe('48')
})
