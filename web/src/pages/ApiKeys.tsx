// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { PageHeader } from '@/components/layout/PageContainer'

import { useState } from 'react'
import { useNavigate } from 'react-router'
import {
  keepPreviousData,
  useQuery,
  useMutation,
  useQueryClient,
} from '@tanstack/react-query'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { CreateActionButton } from '@/components/ui/create-action-button'
import { Skeleton } from '@/components/ui/skeleton'
import { toast } from 'sonner'
import {
  deleteApiKey,
  activateApiKey,
  deactivateApiKey,
  type ApiKeyListResponse,
  type ApiKeyResponse,
} from '@/api/client'
import { listApiKeysOptions } from '@/api/client/@tanstack/react-query.gen'
import {
  invalidateApiKeyQueries,
  keyChangeWasSaved,
} from '@/lib/api-key-queries'
import { ApiKeyTable } from '@/components/api-keys'
import { CredentialPolicyCard } from '@/components/api-keys/CredentialPolicyCard'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'

export const API_KEYS_PAGE_SIZE = 20
const API_KEYS_PAGE_SIZE_OPTIONS = [20, 50, 100] as const

interface StatCardProps {
  title: string
  value: number
  caption: string
}

function StatCard({ title, value, caption }: StatCardProps) {
  return (
    <Card>
      <CardHeader className="pb-3">
        <CardTitle className="text-sm font-medium">{title}</CardTitle>
      </CardHeader>
      <CardContent>
        <div className="text-2xl font-bold tabular-nums">{value}</div>
        <p className="text-xs text-muted-foreground">{caption}</p>
      </CardContent>
    </Card>
  )
}

const STATS_GRID = 'grid grid-cols-2 gap-3 md:grid-cols-4 sm:gap-4'

/**
 * Counts over every key the user owns, from the server's summary: the table
 * shows one page, so counting its rows would cap every card at the page size.
 */
function ApiKeyStats({ data }: { data: ApiKeyListResponse }) {
  const { summary, total } = data
  return (
    <div className={STATS_GRID}>
      <StatCard title="Total keys" value={total} caption="All API keys" />
      <StatCard
        title="Active keys"
        value={summary.active}
        caption="Working now"
      />
      <StatCard
        title="Expiring soon"
        value={summary.expiring_soon}
        caption={`Within ${summary.expiring_soon_days} days`}
      />
      <StatCard
        title="Expired"
        value={summary.expired}
        caption="No longer accepted"
      />
    </div>
  )
}

function ApiKeyStatsSkeleton() {
  return (
    <div className={STATS_GRID} aria-hidden>
      {[0, 1, 2, 3].map((i) => (
        <Card key={i}>
          <CardHeader className="pb-3">
            <Skeleton className="h-4 w-24" />
          </CardHeader>
          <CardContent className="space-y-2">
            <Skeleton className="h-7 w-12" />
            <Skeleton className="h-3 w-20" />
          </CardContent>
        </Card>
      ))}
    </div>
  )
}

export default function ApiKeys() {
  usePageTitle('API keys')
  const navigate = useNavigate()
  const isInstanceAdmin = useIsInstanceAdmin()
  const [keyToDelete, setKeyToDelete] = useState<ApiKeyResponse | null>(null)
  const [page, setPage] = useState(1)
  const [pageSize, setPageSize] = useState<number>(API_KEYS_PAGE_SIZE)
  const queryClient = useQueryClient()

  // The generated options throw the server's Problem Details on a non-2xx
  // response, so a refused or failed read reaches react-query as an error
  // instead of resolving to `undefined` and looking like an empty list.
  const apiKeysQuery = useQuery({
    ...listApiKeysOptions({ query: { page, page_size: pageSize } }),
    // Keep the current rows on screen while the next page loads.
    placeholderData: keepPreviousData,
  })
  const { data: apiKeysData, isLoading } = apiKeysQuery

  // The last page that loaded. When a request for another page fails, react-
  // query drops the placeholder, so the cards and pager keep this response
  // instead and the user can page back to rows that did load.
  const [lastLoaded, setLastLoaded] = useState<typeof apiKeysData>(undefined)
  if (
    apiKeysData &&
    !apiKeysQuery.isPlaceholderData &&
    apiKeysData !== lastLoaded
  )
    setLastLoaded(apiKeysData)
  const listData =
    apiKeysData ?? (apiKeysQuery.isError ? lastLoaded : undefined)

  const apiKeys = apiKeysData?.api_keys
  const total = listData?.total ?? 0
  const totalPages = Math.max(1, Math.ceil(total / pageSize))
  // Deleting the last key on the last page leaves it past the end: move to
  // the last page that still has rows rather than showing an empty one.
  if (apiKeysData && !apiKeysQuery.isPlaceholderData && page > totalPages)
    setPage(totalPages)

  // Delete mutation
  const deleteMutation = useMutation({
    mutationFn: (id: number) =>
      deleteApiKey({ path: { id }, throwOnError: true }),
    meta: {
      errorTitle: 'Failed to delete API key',
    },
    onSuccess: () => {
      invalidateApiKeyQueries(queryClient)
      setKeyToDelete(null)
      toast.success('API key deleted successfully')
    },
    // A deletion saved before the agent proxy confirmed the cut is gone all
    // the same: refresh, and close the confirmation.
    onSettled: (_data, error) => {
      if (!error) return
      void invalidateApiKeyQueries(queryClient)
      if (keyChangeWasSaved(error)) setKeyToDelete(null)
    },
  })

  // Activate mutation
  const activateMutation = useMutation({
    mutationFn: (id: number) =>
      activateApiKey({ path: { id }, throwOnError: true }),
    meta: {
      errorTitle: 'Failed to activate API key',
    },
    onSuccess: () => {
      invalidateApiKeyQueries(queryClient)
      toast.success('API key activated')
    },
  })

  // Deactivate mutation
  const deactivateMutation = useMutation({
    mutationFn: (id: number) =>
      deactivateApiKey({ path: { id }, throwOnError: true }),
    meta: {
      errorTitle: 'Failed to deactivate API key',
    },
    onSuccess: () => {
      invalidateApiKeyQueries(queryClient)
      toast.success('API key deactivated')
    },
    onSettled: (_data, error) => {
      if (error) void invalidateApiKeyQueries(queryClient)
    },
  })

  // Handlers
  const handleView = (key: ApiKeyResponse) => {
    navigate(`/settings/keys/${key.id}`)
  }

  const handleEdit = (key: ApiKeyResponse) => {
    navigate(`/settings/keys/${key.id}/edit`)
  }

  const handleDelete = (key: ApiKeyResponse) => {
    setKeyToDelete(key)
  }

  const handleCreateClick = () => {
    navigate('/settings/keys/new')
  }

  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader
        title="API keys"
        description="Manage your API keys for programmatic access"
        actions={
          <CreateActionButton
            onClick={handleCreateClick}
            label="Create API key"
          />
        }
      />

      {isLoading && <ApiKeyStatsSkeleton />}
      {listData && total > 0 && <ApiKeyStats data={listData} />}

      {/* API Keys Table */}
      <Card>
        <CardContent className="pt-6">
          <ApiKeyTable
            apiKeys={apiKeys}
            total={listData?.total}
            expiringSoonDays={listData?.summary.expiring_soon_days}
            unusedWarningDays={listData?.policy?.unused_warning_days}
            pagination={
              total > API_KEYS_PAGE_SIZE_OPTIONS[0]
                ? {
                    page,
                    pageSize,
                    total,
                    totalPages,
                    onPageChange: setPage,
                    onPageSizeChange: (size) => {
                      setPageSize(size)
                      setPage(1)
                    },
                    pageSizeOptions: API_KEYS_PAGE_SIZE_OPTIONS,
                    ariaLabel: 'API key pages',
                  }
                : undefined
            }
            // A page change keeps the cards and pager (placeholder data) but
            // the table shows it is loading instead of the previous page's rows.
            isLoading={isLoading || apiKeysQuery.isPlaceholderData}
            error={apiKeysQuery.isError ? apiKeysQuery.error : undefined}
            onRetry={() => apiKeysQuery.refetch()}
            retrying={apiKeysQuery.isFetching}
            onView={handleView}
            onEdit={handleEdit}
            onDelete={handleDelete}
            onActivate={(id) => activateMutation.mutate(id)}
            onDeactivate={(id) => deactivateMutation.mutate(id)}
            onCreateClick={handleCreateClick}
          />
        </CardContent>
      </Card>

      {isInstanceAdmin && <CredentialPolicyCard />}

      <ConfirmDeleteDialog
        open={keyToDelete !== null}
        onOpenChange={(open) => {
          if (!open) setKeyToDelete(null)
        }}
        resourceType="API key"
        resourceName={keyToDelete?.name ?? ''}
        consequences={
          keyToDelete
            ? `Key ${keyToDelete.key_prefix}... (${keyToDelete.role_type}) stops working immediately; any application using it loses access.`
            : undefined
        }
        isPending={deleteMutation.isPending}
        onConfirm={() => {
          if (keyToDelete) deleteMutation.mutate(keyToDelete.id)
        }}
      />
    </div>
  )
}
