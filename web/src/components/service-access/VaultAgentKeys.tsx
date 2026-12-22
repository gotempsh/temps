// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { useCallback, useEffect, useState } from 'react'
import { Link, useSearchParams } from 'react-router'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { KeyRound, Plus } from 'lucide-react'
import { toast } from 'sonner'
import { Button, Skeleton } from '@temps-sdk/ui'
import {
  Callout,
  DataTable,
  PageState,
  RecordLink,
  ResponsivePagination,
  Status,
  fmtDateTime,
  fmtRelativeTime,
} from '@temps-sdk/ds'
import { revokeAgentKey, type AgentKeyResponse } from '@/api/client'
import { listAgentKeysOptions } from '@/api/client/@tanstack/react-query.gen'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { problemDetail } from '@/lib/api-problem'
import { AgentProxyNotice } from './AgentProxyNotice'
import {
  agentKeyStatus,
  invalidateAgentKeyQueries,
  issueAgentKeyPath,
} from './agent-keys'

const PAGE_SIZE = 20

function IssueButton({ vaultId }: { vaultId: string }) {
  return (
    <Button asChild>
      <Link to={issueAgentKeyPath(vaultId)}>
        <Plus className="size-4" />
        Issue agent key
      </Link>
    </Button>
  )
}

function bundlePath(vaultId: string, bundleId: string) {
  return `/vault/vaults/${encodeURIComponent(vaultId)}/bundles/${encodeURIComponent(bundleId)}`
}

function StatusCell({ agentKey }: { agentKey: AgentKeyResponse }) {
  const status = agentKeyStatus(agentKey)
  return (
    <span className="inline-flex flex-wrap items-center gap-1">
      <Status tone={status.tone} label={status.label} />
      {agentKey.live_sessions > 0 && (
        <span className="text-xs text-muted-foreground">
          · {agentKey.live_sessions} live
        </span>
      )}
    </span>
  )
}

/** The agent keys issued for a vault's bundles, for its "Agent keys" tab. */
export function VaultAgentKeys({
  vaultId,
  active = true,
}: {
  vaultId: string
  active?: boolean
}) {
  const client = useQueryClient()
  const [search, setSearch] = useSearchParams()
  const raw = Number(search.get('keys_page'))
  const page =
    Number.isSafeInteger(raw) && raw > 0 ? Math.min(raw, 1_000_000) : 1
  const setPage = useCallback(
    (nextPage: number, replace = false) => {
      setSearch(
        (current) => {
          const next = new URLSearchParams(current)
          if (nextPage === 1) next.delete('keys_page')
          else next.set('keys_page', String(nextPage))
          return next
        },
        { replace }
      )
    },
    [setSearch]
  )
  const [revoking, setRevoking] = useState<AgentKeyResponse>()
  const keys = useQuery({
    ...listAgentKeysOptions({
      path: { vault_id: vaultId },
      query: { page, page_size: PAGE_SIZE },
    }),
    enabled: active,
  })
  useEffect(() => {
    if (!active || !keys.isSuccess) return
    const lastPage = Math.max(1, Math.ceil(keys.data.total / PAGE_SIZE))
    if (page > lastPage) setPage(lastPage, true)
  }, [active, keys.isSuccess, keys.data?.total, page, setPage])
  const revoke = useMutation({
    mutationFn: (key: AgentKeyResponse) =>
      revokeAgentKey({
        path: { vault_id: vaultId, key_id: key.id },
        throwOnError: true,
      }),
    onSuccess: async () => {
      toast.success('Agent key revoked')
      await invalidateAgentKeyQueries(client)
    },
  })
  const total = keys.data?.total ?? 0
  return (
    <section className="space-y-3" aria-label="Agent keys">
      <AgentProxyNotice active={active} />
      {total > 0 && (
        <div className="flex justify-end">
          <IssueButton vaultId={vaultId} />
        </div>
      )}
      {keys.isError && (
        // A failed refresh keeps the rows already loaded below it.
        <Callout
          tone="error"
          title={
            keys.data
              ? 'Could not refresh agent keys'
              : 'Could not load agent keys'
          }
        >
          <Button onClick={() => void keys.refetch()}>Retry</Button>
        </Callout>
      )}
      {keys.isPending ? (
        <div
          role="status"
          aria-label="Loading agent keys"
          className="space-y-3"
        >
          {[0, 1, 2].map((row) => (
            <div
              key={row}
              className="flex items-center justify-between border-b p-3"
            >
              <Skeleton className="h-5 w-40" />
              <Skeleton className="h-9 w-20" />
            </div>
          ))}
        </div>
      ) : total === 0 && !keys.isError ? (
        <PageState
          variant="empty"
          size="compact"
          icon={KeyRound}
          title="No agent keys"
          description="Let a coding agent on your laptop call the Anthropic API without holding the key."
          action={<IssueButton vaultId={vaultId} />}
        />
      ) : keys.data ? (
        <DataTable
          aria-label="Agent keys"
          rows={keys.data.items}
          rowKey={(row) => String(row.id)}
          columns={[
            {
              key: 'key',
              header: 'Key',
              render: (row) => (
                <div className="min-w-0">
                  <p className="font-medium [overflow-wrap:anywhere]">
                    {row.name}
                  </p>
                  <p className="font-mono text-xs text-muted-foreground">
                    {row.key_prefix}…
                  </p>
                  <p className="text-xs text-muted-foreground @xl:hidden [overflow-wrap:anywhere]">
                    {row.bundle_name}
                    {row.expires_at &&
                      ` · expires ${fmtDateTime(row.expires_at)}`}
                  </p>
                </div>
              ),
            },
            {
              key: 'bundle',
              header: 'Bundle',
              className: 'hidden @xl:table-cell',
              render: (row) => (
                <RecordLink
                  className="[overflow-wrap:anywhere]"
                  to={bundlePath(vaultId, row.bundle_id)}
                >
                  {row.bundle_name}
                </RecordLink>
              ),
            },
            {
              key: 'status',
              header: 'Status',
              render: (row) => <StatusCell agentKey={row} />,
            },
            {
              key: 'expires',
              header: 'Expires',
              className: 'hidden @xl:table-cell',
              render: (row) =>
                row.expires_at ? (
                  <time dateTime={row.expires_at}>
                    {fmtDateTime(row.expires_at)}
                  </time>
                ) : (
                  '—'
                ),
            },
            {
              key: 'used',
              header: 'Last used',
              className: 'hidden @lg:table-cell',
              render: (row) =>
                row.last_used_at ? (
                  <time
                    dateTime={row.last_used_at}
                    title={fmtDateTime(row.last_used_at)}
                  >
                    {fmtRelativeTime(row.last_used_at)}
                  </time>
                ) : (
                  <span className="text-muted-foreground">Never</span>
                ),
            },
            {
              key: 'action',
              header: '',
              render: (row) =>
                row.active ? (
                  <Button variant="outline" onClick={() => setRevoking(row)}>
                    Revoke
                  </Button>
                ) : null,
            },
          ]}
        />
      ) : null}
      {total > PAGE_SIZE && (
        <ResponsivePagination
          page={page}
          pageSize={PAGE_SIZE}
          total={total}
          totalPages={Math.ceil(total / PAGE_SIZE)}
          onPageChange={(nextPage) => setPage(nextPage)}
        />
      )}
      <ConfirmDeleteDialog
        open={!!revoking}
        onOpenChange={(next) => {
          if (!next) {
            setRevoking(undefined)
            revoke.reset()
          }
        }}
        resourceType="agent key"
        resourceName={revoking?.name ?? ''}
        verb="Revoke"
        confirmLabel="Revoke key"
        isPending={revoke.isPending}
        consequences={
          <>
            <p>
              Key <code className="text-xs">{revoking?.key_prefix}…</code> stops
              working now.
            </p>
            {(revoking?.live_sessions ?? 0) > 0 && (
              <p>
                Its {revoking?.live_sessions} live sessions end and the agent
                loses access.
              </p>
            )}
            {revoke.isError && (
              <Callout tone="error" title="Could not revoke agent key">
                {problemDetail(revoke.error, 'Retry revoking.')}
              </Callout>
            )}
          </>
        }
        onConfirm={() => {
          if (revoking)
            revoke.mutate(revoking, {
              onSuccess: () => setRevoking(undefined),
            })
        }}
      />
    </section>
  )
}
