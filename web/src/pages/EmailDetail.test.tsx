// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, Route, Routes } from 'react-router'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { EmailDetail } from './EmailDetail'

installBrowserWindow()
afterEach(cleanup)

const EMAIL = {
  id: 'e1',
  subject: 'Re: Invoice',
  from_address: 'billing@mail.example.com',
  to_addresses: ['someone@example.org'],
  text_body: 'Here it is.',
  status: 'sent',
  in_reply_to: '<b@example.net>',
  references: ['<a@example.net>', '<b@example.net>'],
  attachments: [
    {
      filename: 'invoice.pdf',
      content_type: 'application/pdf',
      size_bytes: 1536,
    },
  ],
  delivery_attempts: [] as object[],
  track_opens: false,
  track_clicks: false,
  open_count: 0,
  click_count: 0,
  created_at: '2026-10-12T00:00:00Z',
}

function renderEmail(email: object) {
  mockApi({ 'GET /emails/e1': () => jsonResponse(email) })
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <BreadcrumbProvider>
        <MemoryRouter initialEntries={['/email/e1']}>
          <Routes>
            <Route path="/email/:id" element={<EmailDetail />} />
          </Routes>
        </MemoryRouter>
      </BreadcrumbProvider>
    </QueryClientProvider>
  )
}

test('a sent email lists its files and the conversation it belongs to', async () => {
  const view = renderEmail(EMAIL)
  await view.findByText('invoice.pdf')
  view.getByText('application/pdf · 1.5 KB')
  view.getByText('<b@example.net>')
  view.getByText('<a@example.net> <b@example.net>')
  expect(view.queryByText(/Kept for up to 7 days/)).toBeNull()
})

test('a captured email says how long its files can be resent', async () => {
  const view = renderEmail({ ...EMAIL, status: 'captured' })
  await view.findByText(/Kept for up to 7 days/)
  view.getByRole('button', { name: 'Resend' })
})

test('an email without files has no attachments section', async () => {
  const view = renderEmail({ ...EMAIL, attachments: [] })
  await view.findByText('Message details')
  expect(view.queryByText('Attachments')).toBeNull()
})

const ACCEPTED = {
  provider_id: 2,
  provider_name: 'Backup SES',
  provider_type: 'ses',
  outcome: 'accepted',
  error: null,
  calls: 1,
  at: '2026-10-12T00:00:00Z',
}

test('an email a fallback sent shows what the first provider answered', async () => {
  const view = renderEmail({
    ...EMAIL,
    delivery_attempts: [
      {
        ...ACCEPTED,
        provider_id: 1,
        provider_name: 'Main relay',
        outcome: 'refused',
        error: 'The account is suspended',
      },
      ACCEPTED,
    ],
  })
  await view.findByText('Delivery attempts')
  view.getByText('Main relay')
  view.getByText('The account is suspended')
  view.getByText('Backup SES')
})

test('an email its provider accepted at once lists no attempts', async () => {
  const view = renderEmail({ ...EMAIL, delivery_attempts: [ACCEPTED] })
  await view.findByText('Message details')
  expect(view.queryByText('Delivery attempts')).toBeNull()
})
