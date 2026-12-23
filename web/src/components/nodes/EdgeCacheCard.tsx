// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// What an edge node's cache is doing (ADR-119), from its last heartbeat.
// Shown on every worker: one that is not an edge is told what an edge is
// and how to make it one, and an edge whose cache is off is told why.

import { Zap } from 'lucide-react'
import type { ReactNode } from 'react'

import type { NodeInfoResponse } from '@/api/client/types.gen'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { CopyButton } from '@/components/ui/copy-button'
import {
  EDGE_ROLE_COMMAND,
  type EdgeCacheStats,
  edgeCacheRequests,
  edgeCacheServedPercent,
  edgeCacheStats,
  nodeRegion,
} from '@/lib/edge-cache'
import { nodeSchedulingRole } from '@/lib/node-role'
import { formatBytesBinary } from '@/lib/server-monitoring'

const REGION_COMMAND = 'temps agent labels set region=us-east'

function Row({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="grid gap-1 sm:grid-cols-[10rem_1fr] sm:gap-4">
      <dt className="text-sm text-muted-foreground">{label}</dt>
      <dd className="min-w-0 space-y-1 text-sm">{children}</dd>
    </div>
  )
}

function Command({ value }: { value: string }) {
  return (
    <div className="flex items-center gap-2 rounded-md border bg-muted/40 px-2 py-1">
      <code className="min-w-0 flex-1 font-mono text-xs [overflow-wrap:anywhere]">
        {value}
      </code>
      <CopyButton minimal className="h-6 w-6 shrink-0" value={value} />
    </div>
  )
}

function plural(count: number, one: string, many: string): string {
  return `${count.toLocaleString('en-US')} ${count === 1 ? one : many}`
}

function served(stats: EdgeCacheStats): string {
  const percent = edgeCacheServedPercent(stats)
  if (percent === null) return 'No cacheable requests yet'
  return `${Math.round(percent)}% of ${plural(
    edgeCacheRequests(stats),
    'request',
    'requests'
  )} the cache could answer`
}

function Stats({ stats }: { stats: EdgeCacheStats }) {
  const stale = stats.staleHits + stats.staleErrorHits
  return (
    <>
      <Row label="Served from cache">
        <p>{served(stats)}</p>
        {stats.notStored > 0 && (
          <p className="text-xs text-muted-foreground">
            {plural(stats.notStored, 'response was', 'responses were')} not
            marked cacheable by the app and went through untouched.
          </p>
        )}
      </Row>
      <Row label="Memory">
        {formatBytesBinary(stats.bytes)} of{' '}
        {formatBytesBinary(stats.capacityBytes)} ·{' '}
        {plural(stats.entries, 'response', 'responses')}
      </Row>
      <Row label="Warmed on deploy">
        <p>{plural(stats.prewarmed, 'asset', 'assets')}</p>
        {stats.prewarmFailed > 0 && (
          <p className="text-xs text-muted-foreground">
            {plural(stats.prewarmFailed, 'asset', 'assets')} could not be
            stored: the app did not mark them cacheable, or did not answer.
          </p>
        )}
      </Row>
      {stale > 0 && (
        <Row label="Served stale">
          <p>{plural(stale, 'response', 'responses')}</p>
          {stats.staleErrorHits > 0 && (
            <p className="text-xs text-muted-foreground">
              {stats.staleErrorHits.toLocaleString('en-US')} of them while the
              app could not answer.
            </p>
          )}
        </Row>
      )}
      {stats.refreshDropped > 0 && (
        <Row label="Refreshes skipped">
          {plural(stats.refreshDropped, 'refresh', 'refreshes')}: the refresh
          queue was full, and the next request asked again.
        </Row>
      )}
    </>
  )
}

export function EdgeCacheCard({ node }: { node: NodeInfoResponse }) {
  const isEdge =
    nodeSchedulingRole(node.labels) === 'edge' || node.role === 'edge'
  const stats = edgeCacheStats(node.capacity)
  const region = nodeRegion(node.labels)

  return (
    <Card className="shadow-none" id="edge-cache">
      <CardHeader className="px-4 py-3">
        <CardTitle className="flex items-center gap-2 text-sm">
          <Zap className="h-4 w-4" />
          Edge cache
        </CardTitle>
      </CardHeader>
      <CardContent className="space-y-3 px-4 pb-4">
        {!isEdge && (
          <>
            <p className="text-sm text-muted-foreground">
              This worker is not an edge. An edge sits near visitors, answers
              what apps mark cacheable from memory, fetches each new
              deployment&apos;s assets before anyone asks, and runs no
              applications. To make it one, run on the worker, then approve the
              labels under Scheduling:
            </p>
            <Command value={EDGE_ROLE_COMMAND} />
          </>
        )}
        {isEdge && (
          <dl className="space-y-3">
            <Row label="Region">
              {region ? (
                <span className="font-mono text-xs">{region}</span>
              ) : (
                <>
                  <p className="text-muted-foreground">
                    Not set. Name the region your DNS steers to this edge:
                  </p>
                  <Command value={REGION_COMMAND} />
                </>
              )}
            </Row>
            {stats && <Stats stats={stats} />}
            {!stats && !node.public_ingress_enabled && (
              <Row label="Cache">
                Off: this edge takes no traffic yet.{' '}
                <a
                  href="#public-ingress"
                  className="underline underline-offset-2"
                >
                  Open its ports
                </a>{' '}
                to turn it on.
              </Row>
            )}
            {!stats && node.public_ingress_enabled && (
              <Row label="Cache">
                No report yet. The agent sends it with its next heartbeat; an
                agent older than this release has no cache and needs updating.
              </Row>
            )}
          </dl>
        )}
      </CardContent>
    </Card>
  )
}
