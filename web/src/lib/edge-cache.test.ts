// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'

import {
  edgeCacheRequests,
  edgeCacheServedPercent,
  edgeCacheStats,
  nodeRegion,
} from './edge-cache'

const reported = {
  cpu_percent: 3,
  edge_cache: {
    hits: 70,
    stale_hits: 4,
    stale_error_hits: 1,
    misses: 25,
    stored: 12,
    not_stored: 13,
    too_large: 0,
    refresh_dropped: 2,
    prewarmed: 40,
    prewarm_failed: 1,
    entries: 52,
    bytes: 1048576,
    capacity_bytes: 67108864,
  },
}

describe('edgeCacheStats', () => {
  test('reads the counters an edge reports in its heartbeat', () => {
    expect(edgeCacheStats(reported)).toEqual({
      hits: 70,
      staleHits: 4,
      staleErrorHits: 1,
      misses: 25,
      notStored: 13,
      prewarmed: 40,
      prewarmFailed: 1,
      refreshDropped: 2,
      entries: 52,
      bytes: 1048576,
      capacityBytes: 67108864,
    })
  })

  test('is null for a node that reports no cache', () => {
    expect(edgeCacheStats({ cpu_percent: 3 })).toBeNull()
    expect(edgeCacheStats({ edge_cache: null })).toBeNull()
    expect(edgeCacheStats({ edge_cache: 'on' })).toBeNull()
    expect(edgeCacheStats({ edge_cache: [] })).toBeNull()
    expect(edgeCacheStats(null)).toBeNull()
    expect(edgeCacheStats(undefined)).toBeNull()
    expect(edgeCacheStats('edge_cache')).toBeNull()
  })

  test('treats a missing or malformed counter as zero', () => {
    const stats = edgeCacheStats({
      edge_cache: { hits: '7', misses: -3, bytes: Number.NaN, entries: 2 },
    })
    expect(stats?.hits).toBe(0)
    expect(stats?.misses).toBe(0)
    expect(stats?.bytes).toBe(0)
    expect(stats?.entries).toBe(2)
    expect(stats?.prewarmed).toBe(0)
  })
})

describe('edgeCacheServedPercent', () => {
  test('counts fresh and stale answers against every cacheable request', () => {
    const stats = edgeCacheStats(reported)
    expect(stats).not.toBeNull()
    if (!stats) return
    expect(edgeCacheRequests(stats)).toBe(100)
    expect(edgeCacheServedPercent(stats)).toBe(75)
  })

  test('is null before the first request, not zero', () => {
    const stats = edgeCacheStats({ edge_cache: { prewarmed: 40 } })
    expect(stats).not.toBeNull()
    if (!stats) return
    expect(edgeCacheServedPercent(stats)).toBeNull()
  })
})

describe('nodeRegion', () => {
  test('reads the region label', () => {
    expect(nodeRegion({ 'temps.sh/role': 'edge', region: 'us-east' })).toBe(
      'us-east'
    )
    expect(nodeRegion({ region: '  ap-south ' })).toBe('ap-south')
  })

  test('is null without one', () => {
    expect(nodeRegion({ 'temps.sh/role': 'edge' })).toBeNull()
    expect(nodeRegion({ region: '' })).toBeNull()
    expect(nodeRegion({ region: 3 })).toBeNull()
    expect(nodeRegion(null)).toBeNull()
    expect(nodeRegion(['us-east'])).toBeNull()
  })
})
