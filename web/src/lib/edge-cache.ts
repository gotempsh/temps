// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The cache of an edge node (ADR-119), as its agent reports it in the
 * heartbeat's `capacity.edge_cache`. Mirrors `CacheStats` in
 * `crates/temps-node-agent/src/edge_cache/mod.rs`. Counters start at zero
 * when the node's listener starts.
 */
export interface EdgeCacheStats {
  /** Answered from the cache, fresh. */
  hits: number
  /** Answered stale while a refresh ran. */
  staleHits: number
  /** Answered stale because the app could not. */
  staleErrorHits: number
  /** Cacheable requests that went to the app. */
  misses: number
  /** Responses the app did not mark for a shared cache. */
  notStored: number
  /** Assets stored ahead of visitors when a deployment went live. */
  prewarmed: number
  prewarmFailed: number
  /** Refreshes dropped because the refresh queue was full. */
  refreshDropped: number
  entries: number
  bytes: number
  capacityBytes: number
}

function count(value: unknown): number {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0
    ? value
    : 0
}

/** The reported cache counters, or `null` when the node runs no cache. */
export function edgeCacheStats(capacity: unknown): EdgeCacheStats | null {
  if (!capacity || typeof capacity !== 'object' || Array.isArray(capacity)) {
    return null
  }
  const raw = (capacity as Record<string, unknown>).edge_cache
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null
  const stats = raw as Record<string, unknown>
  return {
    hits: count(stats.hits),
    staleHits: count(stats.stale_hits),
    staleErrorHits: count(stats.stale_error_hits),
    misses: count(stats.misses),
    notStored: count(stats.not_stored),
    prewarmed: count(stats.prewarmed),
    prewarmFailed: count(stats.prewarm_failed),
    refreshDropped: count(stats.refresh_dropped),
    entries: count(stats.entries),
    bytes: count(stats.bytes),
    capacityBytes: count(stats.capacity_bytes),
  }
}

/** Requests the cache was asked about: every `GET` it could have answered. */
export function edgeCacheRequests(stats: EdgeCacheStats): number {
  return stats.hits + stats.staleHits + stats.staleErrorHits + stats.misses
}

/**
 * Share of those requests answered without the app, 0 to 100, or `null`
 * before the first one. Requests the app keeps private count against it:
 * the figure is what visitors got from the edge, not how well cacheable
 * content is cached.
 */
export function edgeCacheServedPercent(stats: EdgeCacheStats): number | null {
  const requests = edgeCacheRequests(stats)
  if (requests === 0) return null
  return (
    ((stats.hits + stats.staleHits + stats.staleErrorHits) / requests) * 100
  )
}

/** The node's `region` label, the name its GeoDNS record is steered by. */
export function nodeRegion(labels: unknown): string | null {
  if (!labels || typeof labels !== 'object' || Array.isArray(labels)) {
    return null
  }
  const region = (labels as Record<string, unknown>).region
  return typeof region === 'string' && region.trim() !== ''
    ? region.trim()
    : null
}

/** The command, run on a worker, that makes it an edge in `region`. */
export const EDGE_ROLE_COMMAND =
  'temps agent labels set temps.sh/role=edge region=us-east'
