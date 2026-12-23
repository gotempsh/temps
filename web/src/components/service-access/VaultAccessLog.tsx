// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { useCallback, useEffect, useMemo, useState } from 'react'
import { Link, useSearchParams } from 'react-router'
import { useQuery } from '@tanstack/react-query'
import { ScrollText } from 'lucide-react'
import { Button, Skeleton } from '@temps-sdk/ui'
import {
  Callout,
  DataTable,
  ResponsivePagination,
  Status,
  fmtDateTime,
  fmtRelativeTime,
} from '@temps-sdk/ds'
import type { VaultAccessEventResponse } from '@/api/client'
import { listVaultAccessEventsOptions } from '@/api/client/@tanstack/react-query.gen'
import { EmptyState } from '@/components/ui/empty-state'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import {
  ACCESS_LOG_PAGE_SIZE,
  OUTCOME_FILTERS,
  RANGE_FILTERS,
  describeAction,
  describeRequest,
  outcomeLabel,
  outcomeTone,
  parseOutcome,
  parseRange,
  rangeSince,
} from './vault-access-log'

/**
 * Requests made with vault credentials, newest first: on a vault page every
 * sandbox's, on a sandbox page that sandbox's own. Admin-only, like the rest
 * of vault management.
 */
export function VaultAccessLog({
  vaultId,
  sandboxId,
  workerNode,
  active = true,
}: {
  vaultId?: string
  sandboxId?: string
  /** Name of the worker node the sandbox runs on, if not the control plane. */
  workerNode?: string
  active?: boolean
}) {
  const [search, setSearch] = useSearchParams()
  const outcome = parseOutcome(search.get('log_outcome'))
  const range = parseRange(search.get('log_range'))
  const pageValue = Number(search.get('log_page'))
  const page =
    Number.isSafeInteger(pageValue) && pageValue > 0
      ? Math.min(pageValue, 1_000_000)
      : 1
  const setParam = useCallback(
    (key: string, value: string | undefined, replace = false) =>
      setSearch(
        (current) => {
          const next = new URLSearchParams(current)
          if (value === undefined) next.delete(key)
          else next.set(key, value)
          if (key !== 'log_page') next.delete('log_page')
          return next
        },
        { replace }
      ),
    [setSearch]
  )
  // The window ends when the page opened or the range last changed, rounded
  // to the minute, so the query key stays stable while the page is open.
  const [windowEnd, setWindowEnd] = useState(() => Date.now())
  const since = useMemo(() => rangeSince(range, windowEnd), [range, windowEnd])
  const events = useQuery({
    ...listVaultAccessEventsOptions({
      query: {
        vault_id: vaultId,
        sandbox_id: sandboxId,
        outcome: outcome === 'all' ? undefined : outcome,
        since,
        page,
        page_size: ACCESS_LOG_PAGE_SIZE,
      },
    }),
    enabled: active && !workerNode,
  })
  const total = events.data?.total ?? 0
  const totalPages = Math.max(1, Math.ceil(total / ACCESS_LOG_PAGE_SIZE))
  useEffect(() => {
    if (active && events.isSuccess && page > totalPages)
      setParam('log_page', String(totalPages), true)
  }, [active, events.isSuccess, page, totalPages, setParam])
  const filtered = outcome !== 'all' || range !== '24h'

  if (workerNode) {
    return (
      <Callout tone="info" title="Not logged yet on worker nodes">
        This sandbox runs on {workerNode}. Requests it makes with vault
        credentials are not recorded yet; only sandboxes on the control plane
        are.
      </Callout>
    )
  }

  return (
    <section className="space-y-3" aria-label="Access log">
      <div className="flex flex-col gap-2 sm:flex-row sm:flex-wrap">
        <Select
          value={outcome}
          onValueChange={(value) =>
            setParam('log_outcome', value === 'all' ? undefined : value)
          }
        >
          <SelectTrigger className="w-full sm:w-[180px]" aria-label="Outcome">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {OUTCOME_FILTERS.map((option) => (
              <SelectItem key={option.value} value={option.value}>
                {option.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <Select
          value={range}
          onValueChange={(value) => {
            setWindowEnd(Date.now())
            setParam('log_range', value === '24h' ? undefined : value)
          }}
        >
          <SelectTrigger
            className="w-full sm:w-[180px]"
            aria-label="Time range"
          >
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {RANGE_FILTERS.map((option) => (
              <SelectItem key={option.value} value={option.value}>
                {option.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        {!sandboxId && (
          <p className="text-sm text-muted-foreground sm:ml-auto sm:self-center">
            Sandboxes on worker nodes are not logged yet.
          </p>
        )}
      </div>
      {events.isError && (
        // A failed refresh keeps the rows already loaded below it.
        <Callout
          tone="error"
          title={
            events.data
              ? 'Could not refresh the access log'
              : 'Could not load the access log'
          }
        >
          <Button onClick={() => void events.refetch()}>Retry</Button>
        </Callout>
      )}
      {events.isError && !events.data ? null : events.isPending ? (
        <div
          role="status"
          aria-label="Loading access log"
          className="space-y-2"
        >
          {[0, 1, 2, 3].map((row) => (
            <div key={row} className="flex items-center gap-4 border-b p-3">
              <Skeleton className="h-4 w-28" />
              <Skeleton className="h-4 flex-1" />
              <Skeleton className="h-4 w-16" />
            </div>
          ))}
        </div>
      ) : total === 0 && events.data?.coverage.recorded === false ? (
        // A sandbox on a worker node: an empty list would read as one that
        // made no requests.
        <div className="rounded-lg border bg-card text-card-foreground">
          <EmptyState
            size="compact"
            icon={ScrollText}
            title="Requests not recorded"
            description={
              events.data.coverage.reason ??
              'Requests from this sandbox are not recorded in the access log yet.'
            }
          />
        </div>
      ) : total === 0 ? (
        <div className="rounded-lg border bg-card text-card-foreground">
          <EmptyState
            size="compact"
            icon={ScrollText}
            title={filtered ? 'No matching requests' : 'No requests yet'}
            description={
              filtered
                ? 'Widen the time range or show all outcomes.'
                : 'Each request made with these credentials appears here for 30 days.'
            }
          />
        </div>
      ) : (
        <DataTable
          aria-label="Access log"
          rows={events.data?.items ?? []}
          rowKey={(row) => row.event_id}
          columns={[
            {
              key: 'request',
              header: 'Request',
              render: (row) => (
                <RequestCell event={row} showSandbox={!sandboxId} />
              ),
            },
            {
              key: 'outcome',
              header: 'Result',
              render: (row) => (
                <Status
                  variant="dot"
                  tone={outcomeTone(row)}
                  label={outcomeLabel(row)}
                />
              ),
            },
            {
              key: 'via',
              header: sandboxId ? 'Vault' : 'Consumer',
              className: 'hidden @xl:table-cell',
              render: (row) =>
                sandboxId ? (
                  <VaultCell event={row} />
                ) : (
                  <SandboxCell event={row} />
                ),
            },
            {
              key: 'at',
              header: 'When',
              className: 'hidden @lg:table-cell',
              render: (row) => (
                <time dateTime={row.at} title={fmtDateTime(row.at)}>
                  {fmtRelativeTime(row.at)}
                </time>
              ),
            },
          ]}
        />
      )}
      {total > ACCESS_LOG_PAGE_SIZE && (
        <ResponsivePagination
          page={page}
          pageSize={ACCESS_LOG_PAGE_SIZE}
          total={total}
          totalPages={totalPages}
          onPageChange={(next) =>
            setParam('log_page', next === 1 ? undefined : String(next))
          }
        />
      )}
    </section>
  )
}

function RequestCell({
  event,
  showSandbox,
}: {
  event: VaultAccessEventResponse
  showSandbox: boolean
}) {
  const reason = event.detail.reason
  return (
    <div className="min-w-0 space-y-0.5">
      <div className="font-mono text-sm [overflow-wrap:anywhere]">
        {describeRequest(event)}
      </div>
      <div className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
        {describeAction(event.action)}
        {event.service_name ? ` · ${event.service_name}` : ''}
        {event.duration_ms != null ? ` · ${event.duration_ms} ms` : ''}
        {/* Hidden columns' facts, below @xl / @lg. */}
        <HiddenColumnFact event={event} showSandbox={showSandbox} />
        <span className="@lg:hidden"> · {fmtRelativeTime(event.at)}</span>
      </div>
      {reason && event.outcome !== 'success' && (
        <div className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
          {reason}
        </div>
      )}
    </div>
  )
}

/**
 * What the sandbox or vault column says, inline below `@xl` where that column
 * is hidden: the same link, so the way to it stays on narrow screens.
 */
function HiddenColumnFact({
  event,
  showSandbox,
}: {
  event: VaultAccessEventResponse
  showSandbox: boolean
}) {
  const present = showSandbox
    ? event.sandbox_id || event.consumer_id
    : event.vault_id
  if (!present) return null
  return (
    <span className="@xl:hidden">
      {' · '}
      {showSandbox ? (
        <SandboxCell event={event} />
      ) : (
        <VaultCell event={event} />
      )}
    </span>
  )
}

function SandboxCell({ event }: { event: VaultAccessEventResponse }) {
  if (event.sandbox_id) {
    return (
      <Link
        className="[overflow-wrap:anywhere] hover:underline"
        to={`/sandboxes/${encodeURIComponent(event.sandbox_id)}?tab=access-log`}
      >
        {event.sandbox_name ?? event.sandbox_id}
      </Link>
    )
  }
  if (event.api_key_name) {
    return (
      <span className="[overflow-wrap:anywhere]">
        {event.api_key_name}
        <span className="text-muted-foreground">
          {' · agent key'}
          {event.api_key_issuer_name
            ? `, issued by ${event.api_key_issuer_name}`
            : ''}
        </span>
      </span>
    )
  }
  return (
    <span className="text-muted-foreground [overflow-wrap:anywhere]">
      {event.consumer_id ?? '—'}
    </span>
  )
}

function VaultCell({ event }: { event: VaultAccessEventResponse }) {
  if (!event.vault_id) return <span className="text-muted-foreground">—</span>
  return (
    <Link
      className="[overflow-wrap:anywhere] hover:underline"
      to={`/vault/vaults/${encodeURIComponent(event.vault_id)}?tab=access-log`}
    >
      {event.vault_name ?? event.vault_id}
    </Link>
  )
}
