// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, Routes, Route } from 'react-router'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { PlatformAccessContext } from '@/contexts/PlatformAccessContext-shared'
import {
  getDomainByIdOptions,
  listRenewalAttemptsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import { DomainDetail } from './DomainDetail'

const domain = {
  id: 1,
  domain: '*.preview.example.test',
  status: 'active',
  verification_method: 'dns-01',
  is_wildcard: true,
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
}
const MANUAL_REASON =
  'No active DNS provider in Temps has a verified zone covering *.preview.example.test'
const FAILURE =
  'DNS provider example-dns could not publish the DNS-01 challenge'

function render() {
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
  client.setQueryData(
    getDomainByIdOptions({ path: { domain: 1 } }).queryKey,
    domain
  )
  client.setQueryData(
    listRenewalAttemptsOptions({
      path: { domain: domain.domain },
      query: { page: 1, page_size: 10 },
    }).queryKey,
    {
      attempts: [
        {
          id: 3,
          stage: 'dns_automation',
          outcome: 'manual',
          verification_method: 'dns-01',
          error: MANUAL_REASON,
          error_type: 'no_dns_provider',
          created_at: '2026-01-03T00:00:00Z',
        },
        {
          id: 2,
          stage: 'dns_automation',
          outcome: 'failed',
          verification_method: 'dns-01',
          error: FAILURE,
          error_type: 'dns_automation_failed',
          created_at: '2026-01-02T00:00:00Z',
        },
        {
          id: 1,
          stage: 'complete_challenge',
          outcome: 'success',
          verification_method: 'dns-01',
          error: null,
          error_type: null,
          created_at: '2026-01-01T00:00:00Z',
        },
      ],
      total: 3,
      page: 1,
      page_size: 10,
    }
  )
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/domains/1']}>
        <PlatformAccessContext.Provider
          value={{
            accessInfo: undefined,
            isLoading: false,
            error: null,
            refetch: () => {},
            isLocal: false,
            isNat: false,
            isCloudflare: false,
            isDirect: true,
          }}
        >
          <BreadcrumbProvider>
            <Routes>
              <Route path="/domains/:id" element={<DomainDetail />} />
            </Routes>
          </BreadcrumbProvider>
        </PlatformAccessContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  client.clear()
  return html
}

/** The class attribute of the element whose text is exactly `text`. */
function classOf(html: string, text: string): string | undefined {
  const escaped = text
    .replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
    .replace(/&/g, '&amp;')
  return html.match(new RegExp(`class="([^"]*)"[^>]*>${escaped}<`))?.[1]
}

test('a manual fallback reads as action needed, not as a failure', () => {
  const html = render()

  expect(html).toContain('Renewal history')
  expect(html).toContain('Manual action needed')
  expect(html).toContain('Failed')
  expect(html).toContain('Succeeded')

  const manual = classOf(html, MANUAL_REASON)
  expect(manual).toBeDefined()
  expect(manual).not.toContain('text-destructive')
  expect(manual).toContain('text-muted-foreground')

  expect(classOf(html, FAILURE)).toContain('text-destructive')
})
