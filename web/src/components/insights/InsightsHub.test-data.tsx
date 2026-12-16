// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import {
  getInsightsCapabilitiesOptions,
  listSavedInsightsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  InsightsCapabilities,
  ProjectResponse,
  SavedInsightListResponse,
} from '@/api/client/types.gen'
import { InsightsHub } from './InsightsHub'

const project = { id: 4, slug: 'shop' } as ProjectResponse
const NOW = Date.parse('2026-12-07T12:00:00Z')

export function hubClient(saved: Partial<SavedInsightListResponse> = {}) {
  const c = new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
  c.setQueryData(
    getInsightsCapabilitiesOptions({ path: { project_id: 4 } }).queryKey,
    {
      features: [
        { feature: 'retention', configured: true, supported_on_backend: true },
        {
          feature: 'ai_cost_per_customer',
          configured: false,
          supported_on_backend: true,
          reason: 'No AI gateway request in the last 30 days.',
        },
      ],
    } as unknown as InsightsCapabilities
  )
  c.setQueryData(
    listSavedInsightsOptions({
      path: { project_id: 4 },
      query: { kind: undefined, page: 1, page_size: 20 },
    }).queryKey,
    { items: [], page: 1, page_size: 20, total: 0, total_pages: 0, ...saved }
  )
  return c
}

export function renderHub(c: QueryClient, url = '/') {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter initialEntries={[url]}>
        <InsightsHub project={project} now={NOW} />
      </MemoryRouter>
    </QueryClientProvider>
  )
}
