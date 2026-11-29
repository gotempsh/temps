// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render } from '@testing-library/react'

import type { NodeInfoResponse } from '@/api/client/types.gen'
import { EdgeCacheCard } from './EdgeCacheCard'

afterEach(cleanup)

function node(overrides: Partial<NodeInfoResponse>): NodeInfoResponse {
  return {
    id: 7,
    name: 'edge-1',
    role: 'worker',
    status: 'active',
    labels: {},
    capacity: {},
    public_ingress_enabled: false,
    public_ingress_unsupported_reasons: [],
    ...overrides,
  } as NodeInfoResponse
}

const edgeLabels = { 'temps.sh/role': 'edge', region: 'us-east' }

test('a worker that is not an edge is told what one is and how to become it', () => {
  const view = render(<EdgeCacheCard node={node({})} />)
  expect(view.getByText(/This worker is not an edge/)).toBeTruthy()
  expect(
    view.getByText('temps agent labels set temps.sh/role=edge region=us-east')
  ).toBeTruthy()
  expect(view.queryByText('Served from cache')).toBeNull()
})

test('an edge shows its region and what its cache served', () => {
  const view = render(
    <EdgeCacheCard
      node={node({
        labels: edgeLabels,
        public_ingress_enabled: true,
        capacity: {
          edge_cache: {
            hits: 70,
            stale_hits: 4,
            stale_error_hits: 1,
            misses: 25,
            not_stored: 13,
            prewarmed: 40,
            prewarm_failed: 1,
            refresh_dropped: 0,
            entries: 52,
            bytes: 1048576,
            capacity_bytes: 67108864,
          },
        },
      })}
    />
  )
  expect(view.getByText('us-east')).toBeTruthy()
  expect(
    view.getByText('75% of 100 requests the cache could answer')
  ).toBeTruthy()
  expect(view.getByText(/1\.00 MiB of 64\.0 MiB/)).toBeTruthy()
  expect(view.getByText('40 assets')).toBeTruthy()
  expect(view.getByText(/1 asset could not be stored/)).toBeTruthy()
  expect(view.getByText('5 responses')).toBeTruthy()
  expect(view.queryByText('Refreshes skipped')).toBeNull()
  expect(view.queryByText(/This worker is not an edge/)).toBeNull()
})

test('an edge with no traffic yet says so instead of showing zero percent', () => {
  const view = render(
    <EdgeCacheCard
      node={node({
        labels: edgeLabels,
        public_ingress_enabled: true,
        capacity: { edge_cache: { prewarmed: 3, capacity_bytes: 67108864 } },
      })}
    />
  )
  expect(view.getByText('No cacheable requests yet')).toBeTruthy()
  expect(view.queryByText('Served stale')).toBeNull()
})

test('an edge that takes no traffic is told its cache is off and where to turn it on', () => {
  const view = render(<EdgeCacheCard node={node({ labels: edgeLabels })} />)
  expect(view.getByText(/this edge takes no traffic yet/)).toBeTruthy()
  const link = view.getByText('Open its ports')
  expect(link.getAttribute('href')).toBe('#public-ingress')
})

test('an edge that has not reported a cache says what is missing', () => {
  const view = render(
    <EdgeCacheCard
      node={node({ labels: edgeLabels, public_ingress_enabled: true })}
    />
  )
  expect(view.getByText(/No report yet/)).toBeTruthy()
})

test('an edge without a region label is shown how to set one', () => {
  const view = render(
    <EdgeCacheCard
      node={node({
        labels: { 'temps.sh/role': 'edge' },
        public_ingress_enabled: true,
      })}
    />
  )
  expect(view.getByText('temps agent labels set region=us-east')).toBeTruthy()
})
